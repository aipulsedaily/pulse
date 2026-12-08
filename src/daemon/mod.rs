//! The daemon: a PTY broker that owns every terminal session.
//!
//! The GUI is only a client. Closing it changes nothing for the terminals.
//! All state mutations happen here; clients receive Snapshot broadcasts.

// Public: the GUI reuses `blocks::BlockScanner` + `HookVerb` verbatim for
// offset→row anchoring (P2) — a second scanner implementation would drift.
pub mod anchors;
pub mod blocks;
pub mod claude_registry;
// pub(crate): gui/drop.rs reuses `wsl_mnt_path` (the golden-tested drive →
// /mnt translation) — a second implementation would drift (QOL §4.4).
pub(crate) mod bootstrap;
mod completion;
mod control;
mod ctl_tokens;
pub(crate) mod frame;
mod journal;
pub mod perf;
pub mod procinfo;
mod reconnect;
use reconnect::Reconnect;
mod nesthook;
pub(crate) mod persist;
pub(crate) mod pipelane;
// r2-03 wiring: OSC 7501 agent program status (query answer + report parse).
pub(crate) mod program_status;
use nesthook::{NestHook, NestState};
mod reestablish;
use reestablish::Reestablish;
mod remote_probe;
mod remote_hist;
/// r3-01: the one secret-shaped-command classifier, shared with the GUI's
/// history suggestions (Up / Ctrl-R / the ghost / the History popup).
pub(crate) use remote_hist::{looks_secret, mask_secrets};
pub mod serialize;
mod session;
pub(crate) mod tracker;
mod waiters;
#[cfg(test)]
mod lockorder_tests;
#[cfg(test)]
mod r10_a_tests;
#[cfg(test)]
mod r11_a_tests;
#[cfg(test)]
mod r12_a_tests;
#[cfg(test)]
mod r13_a_tests;
#[cfg(test)]
mod r14_a_tests;
#[cfg(test)]
mod r15_a_tests;
#[cfg(test)]
mod r16_a_tests;
#[cfg(test)]
mod r10_c_tests;
#[cfg(test)]
mod r2_06_tests;
#[cfg(test)]
mod r2_int_tests;
#[cfg(test)]
mod r3_09_tests;

/// TEST ONLY: named contested points on production paths. A test ARMS a
/// point and gets told the moment the production path reaches it (right
/// before the lock it may have to wait for) — a deterministic premise, no
/// sleep standing in for "it is blocked there by now".
#[cfg(test)]
pub(crate) mod testpoint {
    // Every point names its terminal — tests running in parallel never take
    // (or block on) each other's points.
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::mpsc::{channel, Receiver, Sender};

    use uuid::Uuid;

    type Key = (&'static str, Uuid);
    static POINTS: Mutex<Option<HashMap<Key, Sender<()>>>> = Mutex::new(None);
    type Pause = (Sender<()>, Receiver<()>);
    static PAUSES: Mutex<Option<HashMap<Key, Pause>>> = Mutex::new(None);

    /// Tell (once) when terminal `id`'s path reaches `name`.
    pub fn arm_for(name: &'static str, id: Uuid) -> Receiver<()> {
        let (tx, rx) = channel();
        POINTS.lock().get_or_insert_with(HashMap::new).insert((name, id), tx);
        rx
    }

    /// Hold terminal `id`'s path AT `name` until the returned sender fires;
    /// the receiver tells when it got there.
    pub fn pause_for(name: &'static str, id: Uuid) -> (Receiver<()>, Sender<()>) {
        let (rtx, rrx) = channel();
        let (gtx, grx) = channel();
        PAUSES.lock().get_or_insert_with(HashMap::new).insert((name, id), (rtx, grx));
        (rrx, gtx)
    }

    /// Every point hit, in order (tests assert orderings on it).
    static TRACE: Mutex<Vec<Key>> = Mutex::new(Vec::new());

    /// The order in which terminal `id`'s points were hit so far.
    pub fn trace_for(id: Uuid) -> Vec<&'static str> {
        TRACE.lock().iter().filter(|(_, i)| *i == id).map(|(n, _)| *n).collect()
    }

    /// Generation-labelled events, in order (`hit_gen`).
    static GTRACE: Mutex<Vec<(&'static str, Uuid, u64)>> = Mutex::new(Vec::new());

    /// The generation-labelled events of terminal `id` so far, in order.
    pub fn gtrace_for(id: Uuid) -> Vec<(&'static str, u64)> {
        GTRACE.lock().iter().filter(|(_, i, _)| *i == id).map(|(n, _, g)| (*n, *g)).collect()
    }

    /// Record a generation-labelled event WITHOUT any pause or signal — for
    /// points reached with a lock held (the record's place in the order is
    /// then fixed by that lock).
    pub fn note_gen(name: &'static str, id: Uuid, gen: u64) {
        GTRACE.lock().push((name, id, gen));
    }

    /// `hit_for`, with the event also recorded under generation `gen`.
    pub fn hit_gen(name: &'static str, id: Uuid, gen: u64) {
        note_gen(name, id, gen);
        hit_for(name, id);
    }

    /// One receiver told the NAME of whichever of `names` terminal `id`'s
    /// path reaches first (then any later ones, in order).
    static ANY: Mutex<Option<HashMap<Key, Sender<&'static str>>>> = Mutex::new(None);

    pub fn arm_any(names: &[&'static str], id: Uuid) -> Receiver<&'static str> {
        let (tx, rx) = channel();
        let mut g = ANY.lock();
        let m = g.get_or_insert_with(HashMap::new);
        for n in names {
            m.insert((*n, id), tx.clone());
        }
        rx
    }

    /// Points armed to PANIC (`arm_panic`): a production path's unwind,
    /// on demand.
    static PANICS: Mutex<Vec<Key>> = Mutex::new(Vec::new());

    /// Make terminal `id`'s path panic (once) when it reaches `name`.
    pub fn arm_panic(name: &'static str, id: Uuid) {
        PANICS.lock().push((name, id));
    }

    /// Panics if `arm_panic` armed this point.
    pub fn panic_if_armed(name: &'static str, id: Uuid) {
        let armed = {
            let mut p = PANICS.lock();
            let at = p.iter().position(|k| *k == (name, id));
            at.map(|i| p.remove(i)).is_some()
        };
        if armed {
            panic!("testpoint {name}: the injected panic");
        }
    }

    /// Terminal `id`'s path is at `name`.
    pub fn hit_for(name: &'static str, id: Uuid) {
        let k = (name, id);
        TRACE.lock().push(k);
        let tx = POINTS.lock().as_mut().and_then(|m| m.remove(&k));
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
        let any = ANY.lock().as_mut().and_then(|m| m.remove(&k));
        if let Some(tx) = any {
            let _ = tx.send(name);
        }
        let go = PAUSES.lock().as_mut().and_then(|m| m.remove(&k));
        if let Some((reached, go)) = go {
            let _ = reached.send(());
            let _ = go.recv();
        }
    }
}
pub(crate) mod privfile;

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
use alacritty_terminal::vte::ansi::{Processor, Timeout};
use parking_lot::Mutex;
use uuid::Uuid;

use session::EventProxy;

use crate::protocol::{
    read_frame, C2D, CtlEvent, D2C, DaemonInfo, EV_BLOCKS, EV_EXIT, EV_STATE, MAX_FRAME,
    SCOPE_FULL,
};
use crate::state::{
    daemon_info_path, daemon_log_path, data_dir, CliConfidence, SharedState, TermKind, TermStatus,
    TerminalMeta,
};
use journal::Journal;
use session::Session;

/// Depth of each client's outbound queue. A client that stops draining its
/// socket fills this and is dropped; it reconnects and rebuilds losslessly
/// from journal replay. One dedicated thread owns the socket write half, so a
/// wedged client can never block a PTY reader or another client.
const CLIENT_QUEUE_DEPTH: usize = 1024;

/// r2-06: how long a new connection may take to say its Hello.
const HELLO_WAIT: Duration = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(10) };

/// D14 output-quiet threshold for Cmd-family at-prompt evidence (P6b §5.3):
/// conhost's async text frames arrive on a 16–33ms cadence and the pwsh
/// bootstrap's drain sleeps are 15ms, so 300ms of true silence proves nothing
/// is mid-render (the same constant the shutdown drain trusts).
const CMD_QUIET_MS: u64 = 300;

/// SLEEP S7: the controller busy gate's output-quiet threshold. An idle
/// claude REPL is alt-screen and quiet (the headline sleep target — alt
/// alone never gates, DO-NOT 9); a streaming claude is output-active. 3s
/// rides out prompt-render noise while catching anything mid-stream.
const SLEEP_QUIET_MS: u64 = 3000;

/// Restore pacing, shared by boot auto-restore and folder wake (S17/Q2):
/// N simultaneous `claude --resume` spawns are the login-storm the lanes
/// were built to pace — reusing the constants inherits their measured
/// tuning (perf-wave-3: 20 sessions ≈ 1.9s to all-spawned).
const RESTORE_LANES: usize = 4;
const RESTORE_STAGGER: Duration = Duration::from_millis(300);
/// Folder-wake pacing (r2 boot-perf 4b): wake is INTERACTIVE — the machine
/// is awake and the user is watching — so it paces tighter than login
/// boot-restore (burst wake ×10 measured fine with no pacing at all).
const WAKE_STAGGER: Duration = Duration::from_millis(100);

/// r2-06: the PowerShell that hosts an inner-CLI resume (`-NoExit -Command
/// <bootstrap>; <resume>`): a PowerShell tab's OWN program, so a pwsh 7
/// tab running claude comes back as pwsh 7 (it came back as Windows
/// PowerShell 5.1: other modules, other profile, other defaults, until the
/// next plain restart). Any other family keeps the Windows PowerShell host
/// it always had (the bootstrap is a PowerShell script).
pub(crate) fn resume_host_program(family: &crate::state::ShellFamily, program: &str) -> String {
    match family {
        crate::state::ShellFamily::Pwsh => program.to_string(),
        _ => "powershell.exe".into(),
    }
}

/// The boot auto-restore filter (S4), pure so the sleep skip is pinned by
/// unit test: `asleep` is the stronger "not until I say so" intent and wins
/// over auto_restore while set (inv. 6 — a terminal asleep at reboot stays
/// asleep after it).
pub(crate) fn should_boot_restore(t: &TerminalMeta) -> bool {
    // r3-09: and a terminal whose program ended (by itself, or by the user's
    // Kill) stays exited — a service restart (crash, end, update) used to
    // bring the user's `exit` back as a fresh "active" shell.
    t.auto_restore && t.launched_once && !t.asleep && t.stays_exited_ms.is_none()
}

/// r3-09: terminals whose CURRENT spawn the user is killing (Kill, from the
/// GUI or `pulse-ctl kill`): stamped in `kill_handle` beside the expected-
/// exit stamp, taken by that spawn's exit (`stamp_ended`). A Kill is the
/// user ending it — it stays exited like an `exit` — while the other
/// deliberate ends (restart, delete, sleep, a takeover) must not stamp.
static USER_KILLED: Mutex<Option<HashSet<Uuid>>> = Mutex::new(None);

/// r3-09: the service is going down with the user's session (logoff,
/// reboot, shutdown): set at WM_QUERYENDSESSION / WM_ENDSESSION(TRUE),
/// cleared by a vetoed end. Shells the session end kills exit before the
/// service does, and those exits are the session's doing, never the
/// user's — `exit_stays_ended` refuses them, so they boot-restore.
static SESSION_ENDING: AtomicBool = AtomicBool::new(false);

/// r3-09: how far back `shutdown_flush` un-stamps own exits: a shell the
/// session end killed BEFORE the service heard WM_QUERYENDSESSION (no order
/// between processes at one shutdown level) looks like an `exit` typed a
/// moment ago. Worst case, an `exit` typed in the last 30s before a reboot
/// restores as it always did.
const SESSION_END_GRACE_MS: u64 = 30_000;

/// r3-09 (pure): must this exit leave the terminal exited across a service
/// restart? Yes when the user ended it — by Kill (`user_killed`), or by
/// itself: the user's `exit`, a finished command, a remote shell ended on
/// purpose. Never at the session's end (logoff/reboot kills the shells),
/// and otherwise never for an exit the service caused (`expected`: restart,
/// delete, sleep, a takeover, a held exit whose end was not seen), one
/// still supervised (`reconnecting`), a held remote session still alive
/// somewhere, an unknown code, or ssh's own failure (255: the LINK died,
/// the remote shell did not say so — the reboot restore reconnects it, as
/// before).
fn exit_stays_ended(
    user_killed: bool,
    expected: bool,
    held: &persist::HeldExit,
    reconnecting: bool,
    is_ssh: bool,
    code: Option<u32>,
    session_ending: bool,
) -> bool {
    if session_ending {
        return false;
    }
    if user_killed {
        return true;
    }
    if expected || reconnecting || code.is_none() {
        return false;
    }
    match held {
        persist::HeldExit::Alive | persist::HeldExit::Elsewhere => false,
        persist::HeldExit::Ended => true,
        persist::HeldExit::Ordinary => !(is_ssh && code == Some(255)),
    }
}

/// r3-09 (pure): the session-end top-up's un-stamp — own exits stamped in
/// the last `SESSION_END_GRACE_MS` before `now` are forgotten (see the
/// constant). Returns whether anything changed.
fn forget_recent_ends(state: &mut SharedState, now: u64) -> bool {
    let mut changed = false;
    for t in &mut state.terminals {
        if t.stays_exited_ms.is_some_and(|ms| now.saturating_sub(ms) < SESSION_END_GRACE_MS) {
            t.stays_exited_ms = None;
            changed = true;
        }
    }
    changed
}

/// P6b §5.2: a SubmitCommand payload must be ONE non-empty line — cmd
/// executes each line at its own prompt, so a multi-line record would lie
/// (Q2 defers the multi-line ledger), and an empty record has nothing to
/// key history on. Pure so U7 pins it.
pub fn validate_submit_command(cmd: &str) -> Result<(), &'static str> {
    if cmd.contains('\n') || cmd.contains('\r') {
        return Err("multi-line command; cmd runs one line at a time");
    }
    if cmd.trim().is_empty() {
        return Err("empty command");
    }
    Ok(())
}

/// Raw journal bytes read for one C2D::BlockText request. MAX_FRAME is 32 MiB
/// but a clipboard copy of more than ~1 MiB of text has no use and stalls the
/// client queue; the raw cap is higher because ANSI/OSC stripping shrinks it.
const BLOCK_TEXT_RAW_CAP: usize = 4 * 1024 * 1024;
/// Stripped-text cap for the D2C::BlockText reply.
const BLOCK_TEXT_CAP: usize = 1024 * 1024;

/// vte `Timeout` that never engages: with it, DECSET 2026 (synchronized
/// output) never enters vte's deferral path and every byte parses the moment
/// it arrives. The daemon wants exactly that: its mirror Term answers DSR/DA
/// queries (a query inside a sync block would otherwise sit buffered until
/// the block ends — deadlocking an app that awaits the reply before emitting
/// the terminating ESU) and is serialized on Attach (which must see current
/// state, or the attacher misses the in-flight block entirely). Presentation
/// atomicity is the CLIENT's concern: the raw BSU/ESU bytes still fan out
/// untouched, and the GUI's own default-`Processor` defers the present
/// (`TermBackend::pump_sync` enforces vte's 150ms cap).
#[derive(Default)]
pub struct NoSync;

impl Timeout for NoSync {
    fn set_timeout(&mut self, _: Duration) {}
    fn clear_timeout(&mut self) {}
    fn pending_timeout(&self) -> bool {
        false
    }
}

/// A VT processor that applies synchronized-output blocks immediately.
pub type ImmediateProcessor = Processor<NoSync>;

pub struct ClientConn {
    tx: SyncSender<Arc<[u8]>>,
    attached: Mutex<HashSet<Uuid>>,
    alive: AtomicBool,
    /// SCOPE_* rights resolved at the handshake (Hello = FULL; HelloCtl =
    /// per its token) and immutable for the connection's lifetime.
    scope: u32,
    /// TC_SESSION_ID of the terminal this controller runs inside, if any —
    /// the recursion guard's target (see control.rs).
    self_session: Option<Uuid>,
    /// The client's protocol generation, resolved at the handshake
    /// (`Hello2` carries it; legacy `Hello`/`HelloCtl` ⇒ 0). Proto ≥ 12
    /// clients re-attach themselves on `D2C::Reset`, so the restore resync
    /// must not race them with its own blind-size Replay push (the
    /// width-mismatch garble fix — see protocol::C2D::Hello2).
    proto: u32,
    /// r2-06: a handle on the connection's socket, so a client the daemon
    /// gives up on (`drop_conn`) is CLOSED, not merely muted. A muted
    /// connection stayed open: the peer kept sending into a daemon that
    /// still served it, and waited, frozen, on frames that never came (a
    /// GUI until its 30s silence check, a `pulse-ctl wait` for ever).
    /// None for socketless test clients.
    sock: Option<TcpStream>,
    /// r2-06: the SCOPED token this controller authenticated with (None:
    /// the master token, or a GUI). Its rights are resolved once, at the
    /// handshake, so a revoke (or a rotation by name) must end the live
    /// connections that still carry it: a revoked token kept working on
    /// every connection opened before the revoke.
    token: Option<String>,
}

impl ClientConn {
    /// Non-blocking. A full or disconnected queue drops the client
    /// (`drop_conn`); it reconnects and rebuilds from replay.
    fn enqueue(&self, frame: &Arc<[u8]>) {
        if !self.alive.load(Ordering::Relaxed) {
            return;
        }
        match self.tx.try_send(frame.clone()) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                log::warn!(
                    "a client fell {CLIENT_QUEUE_DEPTH} frames behind: closing its connection \
                     (it reconnects and rebuilds from replay)"
                );
                self.drop_conn();
            }
            Err(TrySendError::Disconnected(_)) => self.drop_conn(),
        }
    }

    /// r2-06: give up on this client. Nothing is queued for it again, its
    /// further requests are not served (the read loop checks `alive`), and
    /// its socket is shut down so the PEER learns it now: a GUI reconnects
    /// and rebuilds from replay at once, instead of sitting on an open,
    /// mute connection.
    fn drop_conn(&self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Some(s) = &self.sock {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

/// Serialize a message into a length-prefixed frame once, so a broadcast pays
/// for encoding a single time and every client shares the same Arc.
/// Validate the PEB CurrentDirectory (0x38) offset on this build by reading our
/// own process's cwd and comparing to the real one. Used by `--probe peb`.
pub fn verify_peb_offset() -> bool {
    procinfo::verify_self_offset()
}

/// Total CPU ms (kernel + user) of `pid`. Used by `--probe flood`.
pub fn process_cpu_ms(pid: u32) -> Option<u64> {
    procinfo::process_cpu_ms(pid)
}

/// Build an `{id, bytes}` D2C frame from a BORROWED payload, skipping the
/// derive path's costs: `bincode::serialize` runs a size pre-pass and then
/// walks a `Vec<u8>` payload byte-by-byte (serde seq), and `frame_bytes`
/// copies the encoding again behind the length prefix — with a `.to_vec()`
/// the old fanout paid FOUR traversals of every output byte. Here the
/// payload is emitted with `serialize_bytes` (one bulk copy) straight into
/// the final frame buffer, and the length prefix is patched in place.
///
/// Wire-format identical to the derive for the same variant: bincode encodes
/// a byte seq and `serialize_bytes` the same way (u64 len + raw bytes), and
/// the caller passes the variant index/name matching D2C — pinned
/// bit-for-bit by `sync_tests::byte_frames_match_derived_encoding` for both
/// users (`output_frame`, `replay_frame`).
fn bytes_frame(
    variant_index: u32,
    variant_name: &'static str,
    id: Uuid,
    bytes: &[u8],
) -> Option<Arc<[u8]>> {
    struct RawBytes<'a>(&'a [u8]);
    impl serde::Serialize for RawBytes<'_> {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            s.serialize_bytes(self.0)
        }
    }
    struct FrameRef<'a>(u32, &'static str, Uuid, &'a [u8]);
    impl serde::Serialize for FrameRef<'_> {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeStructVariant;
            let mut sv = s.serialize_struct_variant("D2C", self.0, self.1, 2)?;
            sv.serialize_field("id", &self.2)?;
            sv.serialize_field("bytes", &RawBytes(self.3))?;
            sv.end()
        }
    }
    let mut buf: Vec<u8> = Vec::with_capacity(4 + 4 + 16 + 8 + bytes.len() + 16);
    buf.extend_from_slice(&[0u8; 4]);
    bincode::serialize_into(&mut buf, &FrameRef(variant_index, variant_name, id, bytes)).ok()?;
    let len = (buf.len() - 4) as u64;
    if len > MAX_FRAME as u64 {
        log::error!(
            "dropping oversized outbound frame: {len} bytes > MAX_FRAME {MAX_FRAME} (D2C::{variant_name})"
        );
        return None;
    }
    let len_le = (len as u32).to_le_bytes();
    buf[..4].copy_from_slice(&len_le);
    Some(buf.into())
}

fn output_frame(id: Uuid, bytes: &[u8]) -> Option<Arc<[u8]>> {
    bytes_frame(2, "Output", id, bytes)
}

/// The attach/resync Replay from a borrowed payload — lets the serialized
/// grid move on into the anchor-hint job instead of being cloned for it.
fn replay_frame(id: Uuid, bytes: &[u8]) -> Option<Arc<[u8]>> {
    bytes_frame(1, "Replay", id, bytes)
}

fn frame_bytes<T: serde::Serialize>(msg: &T) -> Option<Arc<[u8]>> {
    let data = bincode::serialize(msg).ok()?;
    if data.len() as u32 > MAX_FRAME {
        // L-6: never drop a frame silently — the realistic producer is a
        // pathological D2C::Replay (wide grid × 2000 history lines × per-cell
        // SGR churn), and the symptom without this line is a permanently
        // blank terminal with no diagnostic anywhere.
        log::error!(
            "dropping oversized outbound frame: {} bytes > MAX_FRAME {} ({})",
            data.len(),
            MAX_FRAME,
            std::any::type_name::<T>(),
        );
        return None;
    }
    let mut buf = Vec::with_capacity(4 + data.len());
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(&data);
    Some(buf.into())
}

/// One deferred anchor-hint computation (r2 boot-perf 1). `compute_hints`
/// costs ~23-32ms per hooked 2MB-tail terminal and used to run SERIAL on the
/// single GUI-conn thread — ~500ms of a 20-terminal cold-boot attach cycle,
/// twice that in crash recovery (dead attach + resync). Inputs are owned
/// snapshots taken under the journal lock exactly as before; the GUI already
/// tolerates late-arriving `ReplayAnchors` (per-hint grid verification,
/// re-base by history growth, drop-whole-batch on resize/alt/shrink), so
/// only the frame's position in the client queue changes.
struct HintJob {
    /// Perf-log label ("attach" / "resync") — the boot-measurement greps
    /// key on it.
    label: &'static str,
    id: Uuid,
    tail: Vec<u8>,
    tail_base: u64,
    replay: Vec<u8>,
    recs: Vec<crate::state::BlockRec>,
    cols: u16,
    rows: u16,
    /// Weak: a client gone before the hints are ready just misses them.
    targets: Vec<Weak<ClientConn>>,
}

impl HintJob {
    /// Compute and enqueue (worker thread; a full queue DROPS the job —
    /// see `HintPool::submit`).
    fn run(self) {
        let t0 = perf::on().then(Instant::now);
        let items = anchors::compute_hints(
            &self.tail,
            self.tail_base,
            &self.replay,
            &self.recs,
            self.cols,
            self.rows,
        );
        if let Some(t0) = t0 {
            log::info!(
                "[perf] {} anchors id={} hints={} us={}",
                self.label,
                self.id,
                items.len(),
                t0.elapsed().as_micros()
            );
        }
        if items.is_empty() {
            return;
        }
        let Some(f) = frame_bytes(&D2C::ReplayAnchors { id: self.id, items }) else {
            return;
        };
        for t in &self.targets {
            if let Some(c) = t.upgrade() {
                c.enqueue(&f);
            }
        }
    }
}

/// A queued job holds ~2.5MB of owned inputs; beyond the cap the job is
/// DROPPED and logged (r3-latency 5) — never computed inline on the conn
/// thread. Clients tolerate absent hints (covers degrade to honest raw rows
/// until the next attach resubmits).
const HINT_WORKERS: usize = 3;
const HINT_QUEUE_CAP: usize = 24;

/// What `HintPool::submit` did with a job — returned so the overflow
/// contract is unit-pinned (T3); production callers ignore it.
#[derive(Debug, PartialEq, Eq)]
enum HintSubmit {
    Queued,
    DroppedFull,
    RanInline,
}

struct HintPool {
    tx: SyncSender<HintJob>,
    /// The pool holds the receiver too, so `submit` can never observe
    /// Disconnected while the pool is alive (and tests can build a
    /// worker-less pool to pin the overflow drop — T3).
    _rx: Arc<Mutex<std::sync::mpsc::Receiver<HintJob>>>,
}

impl HintPool {
    fn new() -> Self {
        Self::with_shape(HINT_QUEUE_CAP, HINT_WORKERS)
    }

    fn with_shape(cap: usize, workers: usize) -> Self {
        let (tx, rx) = sync_channel::<HintJob>(cap);
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..workers {
            let rx = rx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("hints-{i}"))
                .spawn(move || loop {
                    // Hold the receiver lock only across the recv itself —
                    // the winner releases it before computing, so idle
                    // workers park on the recv, not behind a computation.
                    let job = rx.lock().recv();
                    match job {
                        Ok(job) => {
                            let _ = catch_unwind(AssertUnwindSafe(|| job.run()));
                        }
                        Err(_) => break, // pool dropped (daemon exit)
                    }
                });
        }
        Self { _rx: rx, tx }
    }

    fn submit(&self, job: HintJob) -> HintSubmit {
        match self.tx.try_send(job) {
            Ok(()) => HintSubmit::Queued,
            // Overflow DROPS the job instead of running it inline on the conn
            // thread (a ≥25-terminal recovery storm can exceed the cap; each
            // inline run put ~25ms between that connection's queued Input
            // frames). Clients fully tolerate absent hints — covers degrade
            // to honest raw rows until the next attach resubmits.
            Err(TrySendError::Full(job)) => {
                log::info!("hint job '{}' for {} dropped: queue full", job.label, job.id);
                HintSubmit::DroppedFull
            }
            // Unreachable while the pool is alive (we hold the receiver);
            // kept as a safety net for process teardown.
            Err(TrySendError::Disconnected(job)) => {
                job.run();
                HintSubmit::RanInline
            }
        }
    }
}

/// pw5-F3: trailing coalesce window for RELABEL-class state.json saves.
/// A power cut then restores a ≤(window + one flush tick)-stale cwd label /
/// heuristic adapter verdict — never a lost session or wrong resume token
/// (identity saves stay inline at their sites).
const STATE_SAVE_COALESCE: Duration = Duration::from_secs(2);

/// pw5-F3: state.json save debounce for relabel-class changes ONLY
/// (live_cwd folds, tracker inner_cli verdicts). An agent-driven session
/// flips cwd/children constantly — measured 242 full serialize+fsync
/// rewrites/hour under ONE active claude, each under the state mutex on the
/// ingest/tracker threads (r1-F6's lock-tail shape). Sites mark dirty here
/// instead; the 250ms flush tick performs one coalesced save. K8: every
/// save — this one and the immediate identity-save sites — serializes under
/// the state mutex, which hands it its sequence, and is written after the
/// mutex is released; the per-file save mutex writes only a snapshot newer
/// than the one on disk, so saves stay ordered.
/// The deadline anchors at the FIRST unsaved change: later marks never
/// extend it, so the power-loss staleness bound is hard. Identity classes
/// (claude pins, inner_cli set/explicit/beacon, nested chain open/append/
/// clear, create, mutate_state, resize catch-up) keep capture-on-change
/// inline saves — and any such full save flushes pending relabel changes by
/// construction (the whole state serializes), so shutdown / sleep /
/// WM_ENDSESSION finals close the window for free. The blocks sidecar
/// (ssh open-record + exit saves, r3-disk) is a DIFFERENT persistence
/// contract — never generalize this debounce to it.
#[derive(Default)]
struct StateSaveDebounce {
    dirty_since: Mutex<Option<Instant>>,
}

impl StateSaveDebounce {
    fn mark(&self) {
        self.mark_at(Instant::now());
    }

    fn mark_at(&self, now: Instant) {
        let mut d = self.dirty_since.lock();
        if d.is_none() {
            *d = Some(now);
        }
    }

    fn take_due_at(&self, now: Instant) -> bool {
        let mut d = self.dirty_since.lock();
        match *d {
            Some(t0) if now.saturating_duration_since(t0) >= STATE_SAVE_COALESCE => {
                *d = None;
                true
            }
            _ => false,
        }
    }
}

/// M2: what `launch` did — returned, never inferred from state afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LaunchOutcome {
    /// Nothing was launched: the terminal is gone, or not Dead.
    NotLaunched,
    /// Another launch of it is in flight.
    Coalesced,
    /// R10: an exit of the terminal is still being retired, and this
    /// launch was asked not to wait (a connection thread): nothing was done
    /// — the caller hands the launch to a worker, which waits.
    Retiring,
    /// R10: the previous spawn's retirement did not end within the bound:
    /// nothing was launched. Never silent — a ladder re-queues its rung, a
    /// user's restore is told (`probe_aware_launch`).
    RetireTimedOut,
    /// The spawn failed SYNCHRONOUSLY (no process ever ran).
    SpawnFailed,
    /// A process was spawned and published. Its exit — however fast — is
    /// `on_exit`'s to judge (the reconnect ladder included).
    Spawned,
}

/// One live nested episode (`Core::nested_life`).
#[derive(Debug, Clone, Copy)]
struct NestedLife {
    opened: Instant,
    /// Its nested shell reported its hooks (`nesthook_on_init`).
    established: bool,
}

/// # Lock order (global, outermost first)
///
/// A thread holding a lock may only acquire locks LISTED AFTER it. Locks on
/// one line are siblings: never two of them at once.
///
///  1. `Session.writer` — the terminal's PTY writer (every byte typed into a
///     terminal, by the user or by Pulse, is serialized on it). PER SESSION:
///     it is the only lock held across a PTY write (no global lock ever is),
///     and the hook ingest takes a terminal's own writer only for that
///     terminal (VT replies, the `hauth` line, held-input release).
///  2. `snapshot_order`
///  3. `state`
///  4. `sessions`
///  5. `Session.master` (taken with `state` and `sessions` released — the
///     debug dump, resizes, launch's catch-up resize)
///     R13 (r13-b, its branch): `persist::RT_OWNERS`, a terminal's runtime
///     owner, ranks here — after `Session.master`, before the journals map
///     (`persist_splice` and `persist_append_for` hold it across journal →
///     term → preface → clients → persist; runtime installs take it, then
///     `persist`). R14 (r14-b): every RETIREMENT of a runtime takes it too
///     (exit, a launch giving its spawn up, delete, the typed retirements:
///     owner → persist). It is taken with no `state`, `sessions`, writer or
///     journal held, and `state` / `sessions` are NEVER taken under it (the
///     splice reads its session before taking it). Disk work under it is
///     that terminal's own: the journal rewrite and its block sidecar save.
///  6. the `journals` map, then a terminal's `Journal`
///  7. `Session.term`, then `Session.preface` (a serialization reads the
///     preface under the term); `Session.prompt` · `Session.osc_cwd` are
///     leaves of the session
///  8. `clients` → `SUSPENDED` (R13: which clients a launch's suspension
///     holds; R14: each client's desired-subscription generations and the
///     deleted terminals; map operations and non-blocking enqueues only) →
///     `ClientConn.attached`. R14 (CD-2): `clients` is the block
///     publication boundary — a subscription's full sync reads `blocks`
///     (a leaf) and enqueues in the same hold as every Blocks publication.
///     R15 (CD-5): so do the P5 controller events (`subs`, a leaf, after
///     `blocks` is released) and a controller's `ReadBlocks` reply; and a
///     launch's modern Reset (`Suspension::while_held`) is sent in it
///  9. `persist`
/// 10. `nesthooks` · `reestablish` · `nested_life` · `nested_retry`
/// 11. leaf maps: `blocks` · `completion` · `comp_quiet` · `nested_open` ·
///     `cli_blocks` · `expected_exits` · `waiters` · … (and every other map
///     on `Core` not named above)
/// 12. module statics: persist's `UPLOADS`, `KILL_PHASE`, `TYPED_DOWN`,
///     `ASKED`, the promotion maps, the small per-host stores `HOSTS` /
///     `CONSENT` / `VAULT`, `SAVED_SEQ` (one checkpoint file's write),
///     `PENDING_LOCK` (the kill queue file), a spawn's publication gates,
///     and state.json's per-file save mutex (`state::state_file`; its path
///     map is held only for the lookup); R13 (r13-b, its branch):
///     `remote_probe::SIDECAR_GUARD`, held across one probe sidecar's write
///     or removal — R14 (r14-b): one guard PER TERMINAL (its sidecar file
///     and its owner reservation), the table held only for the lookup.
///     R15 (r15-b, integration): `persist::LAUNCH_REV` (the per-file launch
///     revocation counter) is a leaf taken under `persist` or under a
///     checkpoint file's commit guard (read with the record it authorizes,
///     bumped in the hold of the End/Kill/Delete it accompanies), never
///     held across anything; `remote_probe::SIDECAR_GONE` (the deleted
///     terminals' tombstones) is a leaf under a terminal's sidecar guard;
///     `persist::RETIRE_DUE` (owed token retirements) is a leaf, now also
///     taken under `persist` (the settlement's hold). R15 (r15-b2):
///     `nesthook::CLOSING` (the terminals being deleted) is a leaf under
///     `nesthooks` (the mark and the router's lookup, one order) and read
///     alone under a terminal's `Session.writer` by every producer that
///     captured it; `nesthook::INGEST_MARKS` and the per-terminal discard
///     publication slots (`PUBLISHED`: a slot is taken with nothing held and
///     ranks before everything above — under it, the status update's
///     `state` hold, then the broadcast's `snapshot_order` → `state` →
///     `clients`; nothing takes a slot under any lock) are leaves.
///     R16 (r16-b, integration): `persist::SESSION_GONE` (spawns whose
///     session was removed — recorded by `on_exit` in its `sessions` hold,
///     read under `persist` in the splice/append admissions) is a leaf;
///     `persist::DELETED_IDS` and `persist::DELETE_RETRY` (the delete
///     tombstones and the removals still owed) are leaves under a
///     checkpoint file's guard (`DELETED_IDS` is also read alone, by a plain
///     `load`); the test-only `TEST_QUEUE_LOCK` serializes the kill-queue
///     tests and is held across nothing else. `persist_before_hook`'s
///     retarget takes `blocks` under `persist` (the order above).
///     R16 integration: `persist::ABSENT_RECREATE` (terminals whose known
///     session an attach-only launch proved absent) is a leaf, taken with
///     nothing held.
///
/// Blocking calls and the locks held across them (the complete list):
/// - a PTY write: that session's `Session.writer` only;
/// - a ConPTY resize (`ResizePseudoConsole`): that session's `Session.master`
///   only;
/// - small local file writes: `HOSTS` / `CONSENT` / `VAULT` / `SAVED_SEQ` /
///   `PENDING_LOCK` — nothing is acquired under them, and none is taken
///   while `persist` or `state` is held;
/// - `state.json` (K8): that file's save mutex only, taken after `state` is
///   released (the snapshot is serialized under `state`, written after it);
///   nothing is acquired under it;
/// - a terminal's OWN journal file: its `Journal` lock is held across ALL of
///   that file's I/O — every append (the ingest thread's writes), every read
///   (attach/replay tails, `delta_from`, block text), its rewrites (the
///   transactional splice's copy, `sync_all` and rename; compaction's copy,
///   `sync_all` and rename) and the in-lock syncs (the exit's dying-tail
///   flush; the degraded certify sync when a handle cannot be duplicated).
///   Only that terminal's own paths (its ingest, attaches, certifiers, its
///   exit) ever wait on it; what is taken under it ranks after it in the
///   order above (term/preface for an attach's serialization, clients'
///   `attached` sets, persist for a certification's commit);
/// - everything else runs with no lock held: the certify fsync (on a ticket's
///   duplicated handle), checkpoint files (`persist::SaveJob`, after the
///   persist lock), block sidecar reads (`block_store_preload`) and writes
///   (after `blocks`; R12: each under its own file's save sequence —
///   `blocks::SIDECAR_SAVES`, a per-file leaf held across that one file's
///   write and rename, nothing taken under it), frame sidecar removal
///   (after `state`), process
///   snapshots (Toolhelp), ssh subprocesses and network I/O.
///
/// Leaf maps taken under a NON-leaf (all documented): `size_want` under
/// `state` (written with the size) and under `Session.master` (read by the
/// resize that applies it, K13). The held-shells snapshot reads its leaves
/// one statement at a time (`blocks`, `completion`, `nested_open`,
/// `cli_blocks` — never two at once, K14). R10: the lifecycle static
/// `LIFE` under `sessions` (an exit's claim and its retirement are one
/// step; R11: the expected-exit stamp's judgement and its read by the exit
/// — `exit_stamp_open`, `take_expected_exit` — released before `persist` /
/// next to `expected_exits`, never nested with either); reconnect's `SHOWN_LAST` under `state` (a ladder publication is
/// judged and applied in one state hold); the `reconnects` map under
/// `sessions` (R-C1: a link proof resolves a supervision judged against the
/// spawn running now, in one hold; R11: the pump's adoption and a launch's
/// `NotLaunched` adoption compare-and-bind the running spawn the same way).
/// R11: the `reconnects` map under `state` (a ladder attempt's launch binds
/// its spawn to its rung in the publication's state hold — a revoked
/// reservation publishes nothing); reconnect's `MANUAL_SUCCESS` under
/// `reconnects` (so `sessions → reconnects → MANUAL_SUCCESS` and
/// `state → reconnects` are the only chains through the ladder map); the
/// hook witness `HOOKED` (a leaf, alone). R12 (CD-6): apart from that one
/// `reconnects → MANUAL_SUCCESS` edge, nothing is acquired under any of
/// them — and nothing is LOGGED under them either (the logger writes a
/// file: every ladder transition builds its line in the hold and emits it
/// after release).
/// Waits with no lock held: a launch waiting out a retirement (`LIFE`'s
/// condvar releases it) — on a worker, never a connection thread.
///
/// R11, the other blocking calls: a sleep's `kill()` (TerminateProcess) runs
/// with no lock held (its killers are snapshotted under `sessions`); a
/// pipe-lane session's child-stdin mutex (`pipelane::PipeMaster::stdin`, a
/// per-session leaf) is held across the blocking pipe write of one input or
/// resize frame — taken under that session's `Session.writer` (input) or
/// `Session.master` (resize), nothing under it; the frame sidecar is read
/// before an attach takes the journal lock, and a legacy resync reads the
/// journal tail with the mirror (`Session.term`) released. The hook path
/// writes a held session's checkpoint (`persist_sync_held`) on that
/// terminal's own ingest thread with no lock held; every pump that may type
/// into a terminal runs on the `pump-io` tick, never the shared flush tick.
/// R12 (CD-5): and per terminal — `pump-io` only dispatches; each
/// terminal's steps run on its own lane (`IoLane`), so a writer blocked on
/// one terminal holds back that terminal's lane alone. Shared workers that
/// still touch files: the flush tick's journal fsync (on a duplicated
/// handle, no lock) and its certification's checkpoint write (after every
/// lock) — run after the tick's timers, ladder and exit finalizers.
///
/// The deterministic tests in `lockorder_tests` hold one lock of each
/// formerly inverted pair (or pause the production path inside its lock
/// region) and prove the path never waits on it while holding the other.
/// The scanners in `scratchpad/` (`lockscan.py`, `heldcalls.py`) are search
/// aids — lexical heuristics, not proof.
pub struct Core {
    state: Mutex<SharedState>,
    /// K8: where `state` is saved (state.json; a per-core file in tests).
    state_file: std::path::PathBuf,
    sessions: Mutex<HashMap<Uuid, Session>>,
    journals: Mutex<HashMap<Uuid, Arc<Mutex<Journal>>>>,
    clients: Mutex<Vec<Arc<ClientConn>>>,
    /// Per-terminal block records (Journal Blocks). LEAF lock: nothing else —
    /// journals map, a Journal, state, sessions, clients — is ever locked
    /// while this is held.
    blocks: Mutex<HashMap<Uuid, blocks::BlockStore>>,
    /// Consecutive fast (< 3s) exits per terminal, to warn in the restore marker.
    fast_exits: Mutex<HashMap<Uuid, u32>>,
    /// K13: each terminal's DESIRED grid — the size state holds, mirrored
    /// here in the same `state` critical section that writes it (a leaf
    /// map). Every PTY resize applies THIS, read under the session's
    /// `master` lock (the per-session resize boundary): whichever resize
    /// runs last applies the newest desired size, never its own stale one.
    size_want: Mutex<HashMap<Uuid, (u16, u16)>>,
    /// Wall-clock ms of the last error broadcast (throttle guard).
    last_error_ms: AtomicU64,
    /// P5 wait engine (LEAF lock, blocks doctrine). `waiter_count` mirrors
    /// its len so the hot ingest path pays one relaxed load when idle.
    waiters: Mutex<Vec<waiters::Waiter>>,
    waiter_count: AtomicUsize,
    /// P5 event subscriptions (LEAF lock) + its emission gate.
    subs: Mutex<Vec<waiters::Sub>>,
    sub_count: AtomicUsize,
    /// Scoped controller tokens (LEAF lock; loaded once in run()).
    ctl_tokens: Mutex<ctl_tokens::TokenFile>,
    /// Terminal ids with a `launch()` currently in flight (LEAF lock).
    /// launch() spans a slow spawn (bootstrap write + journal tail read +
    /// CreateProcess, easily 100-500ms) and only flips Dead→Running at the
    /// END — without this guard, boot auto-restore racing a GUI Restore
    /// click or `tc restart` both pass the Dead check, double-spawn, and
    /// the second `sessions.insert` drops the first Session. (The first
    /// session's exit-watcher can no longer tear down the second — on_exit
    /// is gen-stamped, r3-F9 — but the double-spawn itself still wastes a
    /// process and flickers state.) Concurrent launches for one id must
    /// COALESCE.
    launching: Mutex<HashSet<Uuid>>,
    /// P6a hook-based inner-CLI lifecycle (LEAF lock): per terminal, the
    /// (epoch, start_off) key of the block whose exec hook set `inner_cli` —
    /// when THAT record closes, the CLI exited back to a prompt and
    /// `inner_cli` is cleared (the same lifecycle the Win32 process tracker
    /// gives pwsh). Runtime-only: a daemon restart drops it, which is
    /// correct — a dangling open block at restore means the CLI was still
    /// running, so the resume wrapper fires and re-announces itself through
    /// a fresh exec hook. on_exit drops the entry for the same reason
    /// (nested-cli-resume: a dead spawn's key must not divert the nested
    /// beacon lane in `on_beacon`).
    cli_blocks: Mutex<HashMap<Uuid, (u32, u64)>>,
    /// F1 nested-shell episodes LIVE in the current spawn (LEAF lock):
    /// terminals whose last hook-fed exec classified as a nested shell
    /// (`sudo su`…) and whose outer shell has not spoken since. While set,
    /// D2 synthetic submissions append to `meta.nested_chain` and a tcbeacon
    /// may mint a nested-tagged inner_cli; the outer shell's next
    /// token-checked hook ends the episode (hooks are process-local to the
    /// outer shell — its voice returning means the nested world is gone).
    /// Runtime-only ON PURPOSE: a restore never re-marks it, so a restored
    /// terminal's fresh hooks can NOT retire the persisted breadcrumb — it
    /// survives until the user re-enters a nested shell (fresh chain) or a
    /// new outer-shell CLI launch supersedes it.
    nested_open: Mutex<HashSet<Uuid>>,
    /// Per-terminal spawn/exit wall-clock window of the CURRENT/most-recent
    /// process (LEAF lock; runtime-only). Powers the claude session-id
    /// re-pin at wake: a transcript jsonl BORN inside this window belongs to
    /// this terminal's run (fork-on-resume / `/clear` rotate the id under
    /// the pin; resuming the frozen original replays a stale fork point).
    /// Runtime-only is correct: across a daemon restart the window is
    /// unknowable and the re-pin abstains (never guess).
    spawn_times: Mutex<HashMap<Uuid, (u64, Option<u64>)>>,
    /// Terminals whose next exit is DELIBERATE (kill/restart/delete/sleep):
    /// stamped immediately before `killer.kill()` at every such site and
    /// consumed by on_exit (LEAF lock). An UN-expected ssh death is the
    /// auto-reconnect trigger; without this marker a user-clicked Kill on an
    /// ssh tab would fight the user by reconnecting it.
    expected_exits: Mutex<HashSet<Uuid>>,
    /// SSH auto-reconnect supervisions (LEAF lock): terminal → attempt state.
    /// See `maybe_schedule_reconnect` for the qualification rules and
    /// `pump_reconnects` (250ms flush tick) for the backoff engine.
    reconnects: Mutex<HashMap<Uuid, Reconnect>>,
    /// F2 nested-chain auto re-establish supervisions (LEAF lock): terminal
    /// → step state. Armed by launch() for a hooked spawn carrying a
    /// nested-shell breadcrumb (opt-out: ShellCfg.auto_reestablish); the
    /// first token-checked `pre` types the first recorded chain command,
    /// `pump_reestablish` (250ms flush tick) gates each further step on
    /// output quiescence and ABORTS on any credential-prompt tail line.
    reestablish: Mutex<HashMap<Uuid, Reestablish>>,
    /// nested-death reinstate: how many times the opener of a nested episode
    /// has been replayed because the link under it DIED while the outer shell
    /// stayed alive (LEAF lock). Drives the backoff ladder — the same
    /// `reconnect_backoff_after(.., manual)` table the ssh retry ladder uses,
    /// so it never gives up on its own. Reset when the nested world comes
    /// back (its own hooks report in) and when the user cancels.
    nested_retry: Mutex<HashMap<Uuid, u32>>,
    /// nested-death reinstate: the live nested episode's own record (LEAF
    /// lock) — when it opened, and whether its shell was ever REACHED (its
    /// hooks reported in). Only an established episode's death is a dropped
    /// link worth replaying; one that never got there is a failed command.
    nested_life: Mutex<HashMap<Uuid, NestedLife>>,
    /// nested-shell-hooks: in-flight hook injections (LEAF lock): terminal →
    /// phase state. Armed by `open_nested_chain` the moment a nested-shell
    /// episode is WITNESSED in an already-hooked terminal, driven by
    /// `pump_nesthook` (250ms flush tick). See `nesthook` for the whole
    /// contract — why the nested shell needs its own token, why the payload
    /// is written in two phases, and every honest abort.
    nesthooks: Mutex<HashMap<Uuid, NestHook>>,
    /// remote-persistence: the runtime of each HELD ssh spawn (LEAF lock) —
    /// holder token, session secret, staged fresh-shell side effects, the
    /// last mark seen, the re-delivery window. See `persist`.
    persist: Mutex<HashMap<Uuid, persist::PersistRt>>,
    /// remote-completion: per-terminal directory-listing cache + the
    /// in-flight query (LEAF lock). Filled by the hooked shell's own prompt
    /// hook (the prefetch lane) and by `pump_completion`'s bash-only query
    /// lane; read by `C2D::RequestCompletion`. Keyed to (spawn generation,
    /// hook scope depth) so a relaunch or a collapsed nested world can never
    /// serve a listing from a world that is gone. See `completion`.
    completion: Mutex<HashMap<Uuid, completion::CompState>>,
    /// remote-completion: terminal → (journal length, when it last changed) —
    /// the output-quiescence clock the query gate reads. Separate from
    /// `completion` because the gate samples it BEFORE taking that lock
    /// (LEAF lock, nothing else held).
    comp_quiet: Mutex<HashMap<Uuid, (u64, Instant)>>,
    /// Remote CLI-resume probe bookkeeping (LEAF locks inside): the §4.6
    /// auth-dead cache + the 30s listing cooldown. Arc so probe worker
    /// threads (M0 snapshot legs) borrow no Core.
    probe_rt: Arc<remote_probe::Runtime>,
    /// Terminal ids with a `probe-launch-<id>` worker in flight (LEAF lock):
    /// coalesces restore double-clicks during the probe window BEFORE
    /// launch()'s own LaunchGuard engages (§6.2). Claimed with an explicit
    /// if/else — NOT `insert(id).then_some(..)`, the LaunchGuard
    /// eager-construction trap.
    probing: Mutex<HashSet<Uuid>>,
    /// Attribution Layer 1 (WSL): the `home` each hook-fed shell reported in
    /// its init hook (LEAF lock; runtime-only — re-reported on every spawn's
    /// init). Keys the `\\wsl$\<distro>\<home>\.claude\sessions` registry
    /// scan; entries drop with the terminal.
    hook_homes: Mutex<HashMap<Uuid, String>>,
    /// Attribution Layer 1 (WSL) scan throttle: per terminal, the earliest
    /// Instant the next `\\wsl$` registry scan may run (LEAF lock). UNC
    /// reads cost ~ms — the activity-gated tracker tick would otherwise
    /// re-scan a streaming claude every 250ms.
    wsl_reg_next: Mutex<HashMap<Uuid, Instant>>,
    /// Attribution: the most recent ACCEPTED self-report per terminal
    /// (sid, wall-clock ms) — hook report / beacon (LEAF lock). The event
    /// hooks fire ~100ms BEFORE claude rewrites its registry file, so a
    /// tracker tick landing in that gap would read the STALE registry and
    /// flap the pin backwards (observed live: report → stale-registry
    /// revert → registry catch-up, three saves in one tick cycle — and a
    /// sleep inside the gap would persist the WRONG pin). A registry
    /// verdict that contradicts a report younger than
    /// `CLAUDE_REPORT_FRESH_MS` is ignored; agreement or age lets the
    /// registry rule again (hook-less claudes keep working).
    claude_reports: Mutex<HashMap<Uuid, (Uuid, u64)>>,
    /// r2-F10: serializes `broadcast_snapshot`'s clone→enqueue span. The
    /// state is cloned under the state lock but enqueued later under the
    /// clients lock; two racing broadcasts could otherwise interleave as
    /// clone(new)/clone(old)…enqueue(new)/enqueue(old) and a stale snapshot
    /// would transiently regress terminal metas GUI-side (apply_snapshot is
    /// wholesale). Taken FIRST, before state/clients — never while any other
    /// lock is held it could nest under.
    snapshot_order: Mutex<()>,
    /// r2 boot-perf 1: anchor-hint worker pool — see `HintJob`.
    hints: HintPool,
    /// pw5-F3: relabel-class state.json save coalescer (LEAF lock; only
    /// ever held alone). Flushed by the 250ms flush tick.
    state_save: StateSaveDebounce,
}

/// How long an accepted claude self-report outranks a contradicting
/// registry read (the registry-file write lag is ~100ms; generous).
const CLAUDE_REPORT_FRESH_MS: u64 = 5_000;

/// RAII in-flight-launch marker: `try_begin` claims the id or reports another
/// launch already owns it; the claim is released on drop, covering every
/// early-return path of `launch()`.
struct LaunchGuard<'a> {
    set: &'a Mutex<HashSet<Uuid>>,
    id: Uuid,
}

impl<'a> LaunchGuard<'a> {
    fn try_begin(set: &'a Mutex<HashSet<Uuid>>, id: Uuid) -> Option<Self> {
        // NOT `insert(id).then_some(Self{..})`: then_some constructs its
        // value EAGERLY, so the losing path would build a LaunchGuard and
        // immediately drop it — re-locking the mutex inside the still-held
        // lock statement (self-deadlock) and erasing the WINNER's claim.
        if set.lock().insert(id) {
            Some(Self { set, id })
        } else {
            None
        }
    }
}

/// R12 (CD-1): the clients a launch unsubscribed from its terminal for the
/// world rewrite's resync. Taken only once the spawn is published (nothing
/// before that can fan out to them: the spawn's ingest is gated), and on
/// EVERY way out that did not resync them — an unwind included — they are
/// subscribed again (their old view still stands). R11 unsubscribed them
/// before spawning and its revoked-reservation return left every attached
/// GUI deaf to the terminal until it reconnected.
///
/// R13 (CD-1, Astra 12a): a client's subscription to a terminal is what IT
/// asked for: `attached`, plus the hold of a live suspension (`SUSPENDED`)
/// that took it out of `attached` only to keep output off its stale grid.
/// Its own `Detach` ends both, so a suspension gives back (rolls back or
/// resyncs) ONLY the clients it still holds. R12 re-inserted every client
/// it had taken out: a GUI that detached from the terminal during the
/// launch was subscribed again behind its back.
struct Suspension {
    id: Uuid,
    /// This suspension's serial (its entries in `SUSPENDED`).
    serial: u64,
    clients: Vec<Arc<ClientConn>>,
    armed: bool,
}

/// R13 (CD-1): the clients each live `Suspension` holds out of a terminal's
/// fan-out — `(terminal, client) → the holding suspension's serial`. Order
/// 8: `clients` → `SUSPENDED` → `ClientConn.attached`. Every judgement of a
/// hold and the `attached` change it decides are made in ONE hold of it:
/// `Suspension::begin` (taken out), a client's `Detach` (released, never
/// given back), and the rollback and legacy resync (given back while still
/// held). Map operations and a non-blocking enqueue only.
///
/// R14 (CD-1, Astra 10a): the same hold also keeps each client's DESIRED-
/// SUBSCRIPTION GENERATION per terminal (`desired`): a fresh serial (one
/// global counter, so a reused connection address never repeats one) at
/// every `Attach` and `Detach` the client sends. A reset that unsubscribes
/// a client (the splice's, a launch's modern resync) reads it in the hold
/// that takes the client out and sends it in `D2C::Reset { sub }`; the
/// client's `C2D::Reattach { sub }` is served only while it is still
/// current. A `Detach` after the reset was queued therefore withdraws the
/// re-attach the reset asks for. R13's splice collected its clients and
/// enqueued `Reset` later, from a private list, and the GUI re-attached on
/// any Reset — a detach in between could not withdraw it.
///
/// R14 (CD-3, Neon 1 R13-7): a terminal's deletion (`forget_terminal_subs`)
/// drops its entries here and its id from every client's `attached` in one
/// hold — a suspension that gives back afterwards finds nothing to give.
#[derive(Default)]
struct Subscriptions {
    held: HashMap<(Uuid, usize), u64>,
    desired: HashMap<(Uuid, usize), u64>,
    /// R14 (CD-3): deleted terminals (ids are never reused): no client is
    /// ever subscribed to one again. 16 bytes per deletion.
    deleted: HashSet<Uuid>,
}
static SUSPENDED: Mutex<Option<Subscriptions>> = Mutex::new(None);
static NEXT_SUSPENSION: AtomicU64 = AtomicU64::new(1);
/// R14 (CD-1): the desired-subscription serials (0 = never asked: a client
/// that has sent no Attach/Detach of the terminal).
static NEXT_DESIRE: AtomicU64 = AtomicU64::new(1);

fn suspended_key(id: Uuid, c: &Arc<ClientConn>) -> (Uuid, usize) {
    // The address names the connection: the suspension (or the Detach's
    // caller) holds the Arc for as long as the key is in use. (A `desired`
    // entry outliving its connection is dropped at disconnect —
    // `forget_client_subs` — and could not mislead a successor at the same
    // address anyway: serials are never reused.)
    (id, Arc::as_ptr(c) as usize)
}

/// R14 (CD-1): `client`'s desired-subscription generation for `id`, read
/// in the caller's `SUSPENDED` hold.
fn desired_sub(subs: &Option<Subscriptions>, id: Uuid, c: &Arc<ClientConn>) -> u64 {
    subs.as_ref()
        .and_then(|s| s.desired.get(&suspended_key(id, c)).copied())
        .unwrap_or(0)
}

/// R14 (CD-1): is `sub` still `client`'s desired-subscription generation
/// for `id` (no Attach/Detach of it since the reset that carried `sub`)?
fn sub_current(client: &Arc<ClientConn>, id: Uuid, sub: u64) -> bool {
    desired_sub(&SUSPENDED.lock(), id, client) == sub
}

/// R13 (CD-1): `client` asked to stop receiving `id`: unsubscribed, and
/// released from any suspension holding it (which then never gives it
/// back) — one `SUSPENDED` hold. R14 (CD-1): and a new desired-subscription
/// generation in the same hold, so a reset already queued to it can no
/// longer re-subscribe it (its `C2D::Reattach` is refused).
fn detach_client(client: &Arc<ClientConn>, id: Uuid) {
    let serial = NEXT_DESIRE.fetch_add(1, Ordering::SeqCst);
    let mut held = SUSPENDED.lock();
    let subs = held.get_or_insert_with(Subscriptions::default);
    let key = suspended_key(id, client);
    subs.held.remove(&key);
    subs.desired.insert(key, serial);
    client.attached.lock().remove(&id);
}

/// R14 (CD-1): the connection is gone — its entries go too.
fn forget_client_subs(client: &Arc<ClientConn>) {
    let addr = Arc::as_ptr(client) as usize;
    if let Some(subs) = SUSPENDED.lock().as_mut() {
        subs.desired.retain(|(_, a), _| *a != addr);
        subs.held.retain(|(_, a), _| *a != addr);
    }
}

impl Suspension {
    fn begin(core: &Core, id: Uuid) -> Self {
        let serial = NEXT_SUSPENSION.fetch_add(1, Ordering::SeqCst);
        let clients = {
            let clients = core.clients.lock();
            let mut held = SUSPENDED.lock();
            let map = &mut held.get_or_insert_with(Subscriptions::default).held;
            clients
                .iter()
                .filter(|c| c.alive.load(Ordering::Relaxed) && c.attached.lock().remove(&id))
                .inspect(|c| {
                    map.insert(suspended_key(id, c), serial);
                })
                .cloned()
                .collect()
        };
        Suspension { id, serial, clients, armed: true }
    }

    /// Give `c` back to the terminal if this suspension still holds it (it
    /// did not `Detach` meanwhile): subscribed again and `then` run, both in
    /// the hold that judged it. Returns whether it was given back.
    fn give_back(&self, c: &Arc<ClientConn>, then: impl FnOnce(u64)) -> bool {
        let mut held = SUSPENDED.lock();
        let key = suspended_key(self.id, c);
        let ours = held.as_ref().and_then(|m| m.held.get(&key)) == Some(&self.serial);
        if ours {
            if let Some(m) = held.as_mut() {
                m.held.remove(&key);
            }
            c.attached.lock().insert(self.id);
            then(desired_sub(&held, self.id, c));
        }
        ours
    }

    /// Run `then` for `c` only while this suspension still holds it (a
    /// modern client's Reset: never to one that detached), with `c`'s
    /// desired-subscription generation read in that hold (R14 CD-1: the
    /// Reset carries it).
    ///
    /// R15 (CD-1, Neon 2 R14-4): and `c` is UNSUBSCRIBED in that same hold.
    /// A held client that sent a plain `Attach` mid-launch (no `Detach`
    /// first) is subscribed again (`subscribe_synced`) while the hold
    /// stays armed — its attach may have served the pre-spawn world, so
    /// the launch's resync still owes it the Reset. R14 sent that Reset
    /// with the client still in `attached`: live Output could land on the
    /// grid the Reset cleared, ahead of the re-attach's Replay. Now a
    /// modern client is never subscribed between a Reset and its
    /// re-attach, whichever way it re-subscribed during the launch. Taken
    /// under `clients` (the fan-out's hold, order 8: `clients` →
    /// `SUSPENDED` → `attached`), so no Output whose recipient check passed
    /// before the removal is enqueued after the Reset.
    fn while_held(&self, core: &Core, c: &Arc<ClientConn>, then: impl FnOnce(u64)) {
        let _fanout = core.clients.lock();
        let held = SUSPENDED.lock();
        if held.as_ref().and_then(|m| m.held.get(&suspended_key(self.id, c))) == Some(&self.serial) {
            c.attached.lock().remove(&self.id);
            then(desired_sub(&held, self.id, c));
        }
    }

    /// The resync owns them now (legacy clients re-subscribed under the
    /// journal lock; modern ones re-attach on their Reset).
    fn settle(&mut self) {
        self.armed = false;
    }
}

impl std::ops::Deref for Suspension {
    type Target = Vec<Arc<ClientConn>>;
    fn deref(&self) -> &Self::Target {
        &self.clients
    }
}

impl Drop for Suspension {
    fn drop(&mut self) {
        if self.armed {
            // R13 (CD-1): only the clients it still holds — never one that
            // detached meanwhile.
            for c in &self.clients {
                self.give_back(c, |_| {});
            }
        }
        // Whatever it still holds (settled: the modern clients, which
        // re-attach on their Reset) is released.
        let mut held = SUSPENDED.lock();
        if let Some(subs) = held.as_mut() {
            for c in &self.clients {
                let key = suspended_key(self.id, c);
                if subs.held.get(&key) == Some(&self.serial) {
                    subs.held.remove(&key);
                }
            }
        }
    }
}

/// R12 (CD-5): which part of a terminal-io tick (`Core::io_tick`) this
/// thread runs. The io pumps visit each terminal's step only when it is
/// `io_mine`, and their shared upkeep only when `io_shared`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IoScope {
    /// Everything (a test driving `io_tick` directly).
    All,
    /// The dispatcher: the pumps' shared upkeep, no terminal's steps.
    Shared,
    /// One terminal's lane: that terminal's steps only.
    Terminal(Uuid),
}

thread_local! {
    static IO_SCOPE: std::cell::Cell<IoScope> = const { std::cell::Cell::new(IoScope::All) };
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: `start_io_pump` on this thread finds no thread to start.
    pub(super) static TEST_IO_PUMP_REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// TEST ONLY (R15 CD-5): the next lane start of each terminal named
    /// here, on this thread, finds no thread to start (once per entry).
    pub(super) static TEST_IO_LANE_REFUSED: std::cell::RefCell<HashSet<Uuid>> = std::cell::RefCell::new(HashSet::new());
}

/// R12 (CD-5): does this thread's io tick run terminal `id`'s steps?
fn io_mine(id: Uuid) -> bool {
    IO_SCOPE.with(|s| match s.get() {
        IoScope::All => true,
        IoScope::Shared => false,
        IoScope::Terminal(t) => t == id,
    })
}

/// R12 (CD-5): does this thread's io tick run the pumps' shared upkeep?
fn io_shared() -> bool {
    IO_SCOPE.with(|s| !matches!(s.get(), IoScope::Terminal(_)))
}

/// Run `f` in io scope `scope` (restored however `f` ends).
fn in_io_scope<R>(scope: IoScope, f: impl FnOnce() -> R) -> R {
    struct Restore(IoScope);
    impl Drop for Restore {
        fn drop(&mut self) {
            IO_SCOPE.with(|s| s.set(self.0));
        }
    }
    let _restore = Restore(IO_SCOPE.with(|s| s.replace(scope)));
    f()
}

/// R15 (CD-2, Astra lock audit): an attach's diagnostics — the
/// serialization's perf line, a refused subscription — emitted with its
/// journal hold released (the daemon's logger writes a file synchronously:
/// never under a terminal's `Journal`, which its ingest waits on).
fn attach_diag(id: Uuid, ser_perf: Option<(usize, u128)>, refused: bool) {
    #[cfg(test)]
    testpoint::hit_for("attach-diag", id);
    if let Some((bytes, us)) = ser_perf {
        log::info!("[perf] attach serialize id={id} bytes={bytes} us={us}");
    }
    if refused {
        log::info!("terminal {id}: attach refused (deleted, or a stale re-attach)");
    }
}

/// R12 (CD-5): one terminal's terminal-io lane — a thread that runs that
/// terminal's steps of each tick it is handed (`busy` from the hand-off
/// until the tick returns). It ends when the dispatcher drops it.
pub(super) struct IoLane {
    tx: SyncSender<()>,
    busy: Arc<AtomicBool>,
}

impl IoLane {
    fn start(core: &Arc<Core>, id: Uuid) -> Option<Self> {
        #[cfg(test)]
        if TEST_IO_LANE_REFUSED.with(|r| r.borrow_mut().remove(&id)) {
            return None;
        }
        let (tx, rx) = sync_channel::<()>(1);
        let busy = Arc::new(AtomicBool::new(false));
        let lane_busy = busy.clone();
        let core = core.clone();
        std::thread::Builder::new()
            .name(format!("pump-io-{id}"))
            .spawn(move || {
                while rx.recv().is_ok() {
                    let tick = catch_unwind(AssertUnwindSafe(|| in_io_scope(IoScope::Terminal(id), || core.io_tick())));
                    if let Err(e) = tick {
                        log::error!("terminal {id}: its terminal-io tick panicked: {}", session::panic_payload(&e));
                    }
                    lane_busy.store(false, Ordering::SeqCst);
                    #[cfg(test)]
                    testpoint::hit_for("io-lane-done", id);
                }
            })
            .ok()?;
        Some(IoLane { tx, busy })
    }
}

/// R12 (CD-5): the dispatcher's lanes, by terminal (owned by the thread
/// that dispatches: `pump-io`, or the flush thread when `pump-io` could not
/// start).
#[derive(Default)]
pub(super) struct IoLanes {
    lanes: HashMap<Uuid, IoLane>,
    /// R15 (CD-5, Astra lock audit): terminals whose lane could not start
    /// (said once, until one starts) — retried on the next tick.
    refused: HashSet<Uuid>,
}

/// N5 / R10: each terminal's LIFECYCLE — the exit being retired (that
/// spawn's generation) and the last generation whose retirement ended.
///
/// From the moment an exit is claimed (in the same `sessions` hold that
/// removes its session) until its last cleanup step, no new spawn of the
/// terminal may be ADMITTED: every step of the retirement acts on the
/// terminal by id (captures its shells, cancels its injection, forgets its
/// completion, settles its held runtime, decides its ladder) and must only
/// ever see the spawn that exited (R8: a restore attached B in that window
/// and A's retirement froze B's identity and cleaned B up).
///
/// Admission is ONE transition with the launch's own `Dead` read: the
/// launch claims its id (`LaunchGuard`), reads `Dead`, and only THEN asks
/// this record (`admit_launch`). `Dead` is written only inside a
/// retirement, after its `begin`; so a launch that read `Dead` either finds
/// that retirement still registered here (and waits, then reads the state
/// again) or finds it ended. R9 asked this record FIRST and read `Dead`
/// afterwards: a launch that passed the check while A was still running
/// read the `Dead` A's retirement published moments later and started B
/// inside A's cleanup (R9-2).
///
/// LEAF (a module static): nothing is acquired under it except the
/// test-only trace; never held across a wait (the condvar releases it).
#[derive(Default)]
struct Life {
    retiring: Option<u64>,
    retired: u64,
    /// R11 (integration): the newest generation whose exit has READ its
    /// expected-exit stamp (`take_expected_exit`).
    judged: u64,
}

/// R11 (integration): spawn `gen`'s exit is retiring and has not yet read
/// its expected-exit stamp. Its session is already out of the map then (the
/// retirement begins in the hold that removes it) while the DRAIN BARRIER
/// still lets its ingest deliver the trailing holder verdicts (`hexit`,
/// `hkick`) — exactly the verdicts the stamp carries. Asked under
/// `sessions` (with `take_expected_exit`'s read under it too, the two are
/// one order).
fn exit_stamp_open(id: Uuid, gen: u64) -> bool {
    LIFE.lock().as_ref().and_then(|m| m.get(&id)).is_some_and(|l| l.retiring == Some(gen) && l.judged < gen)
}

static LIFE: parking_lot::Mutex<Option<HashMap<Uuid, Life>>> = parking_lot::Mutex::new(None);
static LIFE_CHANGED: parking_lot::Condvar = parking_lot::Condvar::new();

fn retiring_of(g: &Option<HashMap<Uuid, Life>>, id: Uuid) -> Option<u64> {
    g.as_ref().and_then(|m| m.get(&id)).and_then(|l| l.retiring)
}

/// The retirement of one exit (generation `gen`); ends — only if it is
/// still THIS generation's — and wakes waiting launches on drop, on every
/// path out of `on_exit`.
struct Retiring {
    id: Uuid,
    gen: u64,
}

impl Retiring {
    /// Called in the `sessions` hold that claims the exit's session (a
    /// leaf taken under it).
    fn begin(id: Uuid, gen: u64) -> Self {
        LIFE.lock().get_or_insert_with(HashMap::new).entry(id).or_default().retiring = Some(gen);
        Retiring { id, gen }
    }
}

impl Drop for Retiring {
    fn drop(&mut self) {
        {
            let mut g = LIFE.lock();
            if let Some(l) = g.as_mut().and_then(|m| m.get_mut(&self.id)) {
                if l.retiring == Some(self.gen) {
                    l.retiring = None;
                    l.retired = l.retired.max(self.gen);
                }
            }
            // Recorded under the lifecycle lock: no admission can be
            // decided (and recorded) before it.
            #[cfg(test)]
            testpoint::note_gen("retire-end", self.id, self.gen);
        }
        LIFE_CHANGED.notify_all();
    }
}

/// What `admit_launch` decided.
enum Admit {
    /// No exit of the terminal is being retired: admitted, past the
    /// retirement of this generation (0 = none so far).
    Clear(u64),
    /// A retirement was running and has ended: read the state again.
    Waited,
    /// A retirement is running and the caller may not wait.
    Busy,
    /// A retirement is still running at the deadline.
    TimedOut,
}

/// R10: launch admission, asked AFTER the launch read `Dead` (see `Life`).
/// `deadline` None = never wait (a connection thread).
fn admit_launch(id: Uuid, deadline: Option<Instant>) -> Admit {
    {
        let g = LIFE.lock();
        match retiring_of(&g, id) {
            None => {
                let after = g.as_ref().and_then(|m| m.get(&id)).map_or(0, |l| l.retired);
                return Admit::Clear(after);
            }
            Some(_) if deadline.is_none() => return Admit::Busy,
            Some(_) => {}
        }
    }
    #[cfg(test)]
    testpoint::hit_for("launch-awaits-retirement", id);
    let Some(deadline) = deadline else { return Admit::Busy };
    let mut g = LIFE.lock();
    while retiring_of(&g, id).is_some() {
        if LIFE_CHANGED.wait_until(&mut g, deadline).timed_out() && retiring_of(&g, id).is_some() {
            return Admit::TimedOut;
        }
    }
    Admit::Waited
}

/// A deleted terminal's lifecycle record (kept while an exit retires).
fn life_forget(id: Uuid) {
    if let Some(m) = LIFE.lock().as_mut() {
        if m.get(&id).is_some_and(|l| l.retiring.is_none()) {
            m.remove(&id);
        }
    }
}

/// R11 (Astra 8): per terminal, the newest spawn generation whose OWN
/// ingest carried a token-checked hook — the witness the reconnect
/// qualification asks for ("the dying connection had hooked"), per INGEST
/// GENERATION. R10 asked the block store, whose verification can belong to
/// an earlier connection: a held launch keeps the old store (its rotation is
/// only staged), so a new spawn that exited 255 before authenticating
/// anything still "qualified" on its predecessor's hooks. LEAF (a module
/// static): written by the hook path (`on_block_event_inner`), read by
/// `on_exit` after its drain barrier (every hook the dying spawn's ingest
/// parsed was processed by then).
static HOOKED: parking_lot::Mutex<Option<HashMap<Uuid, u64>>> = parking_lot::Mutex::new(None);

fn hook_witness(id: Uuid, gen: u64) {
    let mut g = HOOKED.lock();
    let w = g.get_or_insert_with(HashMap::new).entry(id).or_insert(0);
    *w = (*w).max(gen);
}

/// Did spawn `gen`'s own ingest carry a token-checked hook?
fn hooked_spawn(id: Uuid, gen: u64) -> bool {
    HOOKED.lock().as_ref().and_then(|m| m.get(&id)) == Some(&gen)
}

fn hook_witness_forget(id: Uuid) {
    if let Some(m) = HOOKED.lock().as_mut() {
        m.remove(&id);
    }
}

/// How long a launch waits out a retirement (a retirement is bounded by
/// its drain, `session::drain_max`, plus its state and certify writes).
const ADMIT_MAX: Duration = Duration::from_secs(15);

/// TEST ONLY: a shorter admission bound for one terminal.
#[cfg(test)]
pub(super) static TEST_ADMIT_MAX: Mutex<Option<HashMap<Uuid, Duration>>> = Mutex::new(None);

fn admit_max(_id: Uuid) -> Duration {
    #[cfg(test)]
    if let Some(d) = TEST_ADMIT_MAX.lock().as_ref().and_then(|m| m.get(&_id).copied()) {
        return d;
    }
    ADMIT_MAX
}

impl Drop for LaunchGuard<'_> {
    fn drop(&mut self) {
        self.set.lock().remove(&self.id);
    }
}

impl Core {
    /// K8: the state as it is now, serialized under the caller's state lock
    /// (pass the guard's content). Write it with the lock RELEASED.
    fn state_snapshot(&self, state: &SharedState) -> crate::state::state_file::StateSave {
        state.snapshot_to(&self.state_file)
    }

    /// K8: write a snapshot taken under the state lock, now released. L: a
    /// failure is logged AND marks the state dirty — the flush tick's
    /// coalesced save retries it (a transient failure is not the last word).
    fn write_state(&self, save: Option<crate::state::state_file::StateSave>, what: &str) {
        if let Some(save) = save {
            if let Err(e) = save.write() {
                log::error!("state.json save failed ({what}): {e}");
                self.state_save.mark();
            }
        }
    }

    fn journal(&self, id: Uuid) -> anyhow::Result<Arc<Mutex<Journal>>> {
        self.journal_with(id, None)
    }

    /// R16 (B7, Astra 9): `journal`, for an operation that may change the
    /// terminal's durable history only under an ADMISSION (`admit`: a held
    /// splice or append bound to the live spawn). A cold open is itself
    /// durable recovery — it creates the file and may save a repaired
    /// blocks sidecar — so it runs only while `admit` holds: asked before
    /// the open and again before the repair is saved. A warm journal is
    /// returned as is (the caller judges again under its ownership). R15
    /// cold-opened first and judged after.
    pub(super) fn journal_admitted(&self, id: Uuid, admit: &dyn Fn() -> bool) -> anyhow::Result<Arc<Mutex<Journal>>> {
        self.journal_with(id, Some(admit))
    }

    fn journal_with(&self, id: Uuid, admit: Option<&dyn Fn() -> bool>) -> anyhow::Result<Arc<Mutex<Journal>>> {
        if let Some(j) = self.journals.lock().get(&id) {
            return Ok(j.clone());
        }
        anyhow::ensure!(admit.is_none_or(|a| a()), "terminal {id}: not admitted to open its journal");
        // Miss: do the file IO (open + sidecar rehydrate + the r2-F6
        // reconcile save below) OUTSIDE the map lock — every terminal's
        // ingest calls journal() per chunk, so one terminal's first-open
        // (ms) or reconcile fsync under the map lock would stall the whole
        // fleet's ingest. Double-checked insert at the end keeps one-Arc-
        // per-id semantics; two racing opens of an append-only file are
        // benign (the loser's handle just drops).
        //
        // Never lazily create a journal for a terminal that no longer
        // exists: a killed session's reader thread keeps delivering buffered
        // output after DeleteTerminal; re-opening here would resurrect the
        // deleted file forever. The deletion race is closed by RE-CHECKING
        // state under the map lock at insert time (delete removes state
        // first, then the map entry, then the file).
        anyhow::ensure!(
            self.state.lock().terminal(id).is_some(),
            "terminal {id} deleted"
        );
        // KNOWN RESIDUAL (wave1 F3, LOW — fix here if this code is touched):
        // a delete completing between the state check above and the
        // `block_store_base` call below re-inserts a blocks-map entry for the
        // deleted id (memory-only, until restart) and `Journal::open`'s
        // create(true) leaves an empty orphan `<id>.log` (reaped on the next
        // HEALTHY boot). The double-checked re-ensure below correctly refuses
        // the journals-map insert, so nothing else leaks. The complete fix is
        // on THIS side: re-check state immediately before `block_store_base`
        // (or fold the state check into block_store_base under the blocks
        // lock), mirroring the journals-map double-check.
        //
        // First open since daemon start: rehydrate the block sidecar here (the
        // single Journal construction site) so the journal starts life with
        // the persisted compaction base — block offsets stay aligned across
        // restarts.
        let base = self.block_store_base(id);
        let j = Arc::new(Mutex::new(Journal::open(id, base)?));
        // r2-F6: the compaction rename and the sidecar save are two separate
        // commits — a power cut between them restarts with `base` one
        // compaction behind the file. Records pointing beyond the file's
        // real head are the tell; the honest degrade drops the ledger
        // (journal bytes are intact, only block chrome is lost) instead of
        // minting colliding offsets and returning cross-wired Copy-output.
        let head = j.lock().absolute_len();
        // R16 (B7): the repair is durable — only under the admission.
        anyhow::ensure!(admit.is_none_or(|a| a()), "terminal {id}: not admitted to recover its journal");
        #[cfg(test)]
        testpoint::hit_for("journal-cold-recover", id);
        let snap = {
            let mut map = self.blocks.lock();
            map.get_mut(&id)
                .and_then(|s| s.reconcile_with_journal_head(head).then(|| s.snapshot()))
        };
        if let Some(s) = snap {
            log::warn!(
                "terminal {id}: block sidecar inconsistent with journal head {head} \
                 (crash between compaction and sidecar save?) — block records dropped"
            );
            s.save(id);
        }
        // Lock order: `state` before the journals map (G11). Both held for
        // the double-checked insert, so a delete (state first, then the map)
        // can never interleave between the check and the insert.
        let state = self.state.lock();
        #[cfg(test)]
        testpoint::hit_for("journal-insert", id);
        let mut journals = self.journals.lock();
        if let Some(existing) = journals.get(&id) {
            return Ok(existing.clone());
        }
        anyhow::ensure!(state.terminal(id).is_some(), "terminal {id} deleted");
        journals.insert(id, j.clone());
        Ok(j)
    }

    /// The persisted compaction base for `id`, loading the block store from
    /// its sidecar on first touch.
    fn block_store_base(&self, id: Uuid) -> u64 {
        let pre = self.block_store_preload(id);
        let mut map = self.blocks.lock();
        map.entry(id).or_insert_with(|| pre.unwrap_or_else(blocks::BlockStore::empty)).base
    }

    /// J15: `id`'s block store read from its sidecar with NO lock held —
    /// only when the map does not have it yet. The caller inserts it under
    /// `blocks` (`or_insert_with(|| pre.unwrap_or_else(BlockStore::empty))`):
    /// no file I/O ever runs under the global blocks lock.
    pub(super) fn block_store_preload(&self, id: Uuid) -> Option<blocks::BlockStore> {
        let have = self.blocks.lock().contains_key(&id);
        (!have).then(|| blocks::BlockStore::load(id))
    }

    /// Reader-thread output path: parse into the session's headless Term,
    /// journal, and fan out — atomically under the journal lock. An Attach
    /// serialization takes the same lock, so it can never observe a chunk in
    /// the Term that hasn't been fanned out yet (the client would otherwise
    /// receive that chunk twice: once inside the serialized replay and once
    /// live).
    /// Returns the absolute stream offset (see `Journal::absolute_len`) at
    /// which `bytes` begins — read BEFORE the append — so the caller can
    /// anchor block events to journal coordinates.
    /// `mute` (SLEEP freeze-frame): journal + mirror as always, but skip the
    /// live fanout — set on the dying session between the pre-kill frame
    /// capture and the kill, so attached clients keep the frozen frame
    /// instead of parsing the TUI's graceful-exit wipe. The bytes are still
    /// in the journal; the Exited re-attach replay reflects them (under the
    /// frame overlay), so nothing is ever lost.
    pub fn ingest(
        &self,
        id: Uuid,
        term: &FairMutex<Term<EventProxy>>,
        parser: &mut ImmediateProcessor,
        bytes: &[u8],
        mute: bool,
    ) -> u64 {
        let Ok(journal) = self.journal(id) else { return 0 };
        let mut j = journal.lock();
        let chunk_off = j.absolute_len();
        perf::time(&perf::PARSE_NS, || {
            let mut t = term.lock();
            parser.advance(&mut *t, bytes);
        });
        let new_base = perf::time(&perf::APPEND_NS, || j.append(bytes));
        let new_error = j.take_new_error();
        if !mute {
            self.fanout(id, bytes);
        }
        drop(j);
        if perf::on() {
            perf::INGEST_BYTES.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            perf::INGEST_CHUNKS.fetch_add(1, Ordering::Relaxed);
        }
        // Compaction eviction happens with the journal lock released — the
        // blocks lock is a leaf and never nests inside it.
        if let Some(base) = new_base {
            self.on_journal_compact(id, base);
        }
        // P5 OutputMatch waiters: fed strictly AFTER the journal lock is
        // released (waiters is a leaf). One relaxed load when nobody waits.
        if self.waiter_count.load(Ordering::Relaxed) > 0 {
            self.feed_output_waiters(id, bytes, chunk_off);
        }
        if new_error {
            self.report_error("Terminal output could not be saved (disk full?)");
        }
        chunk_off
    }

    /// Enqueue an Output frame to every attached client. Callers must hold the
    /// terminal's journal lock (the output serialization point).
    fn fanout(&self, id: Uuid, bytes: &[u8]) {
        let clients = self.clients.lock();
        // LOW-11: build the frame only when someone is attached — a headless
        // flood (GUI closed) otherwise pays two ~64KiB copies per chunk for
        // nobody (~200MB of memcpy per 50MB of output). Holding the clients
        // lock across the serialize is fine: broadcast() already does, and
        // the recipient set must not change between the check and the send.
        if !clients
            .iter()
            .any(|c| c.alive.load(Ordering::Relaxed) && c.attached.lock().contains(&id))
        {
            return;
        }
        let frame = perf::time(&perf::FRAME_NS, || output_frame(id, bytes));
        if let Some(frame) = frame {
            perf::time(&perf::ENQUEUE_NS, || {
                for client in clients.iter() {
                    if client.alive.load(Ordering::Relaxed) && client.attached.lock().contains(&id)
                    {
                        client.enqueue(&frame);
                    }
                }
            });
        }
    }

    /// Daemon-authored output for a terminal WITHOUT a live session (e.g. a
    /// spawn failure). Journal + fanout only; never touches a mirror Term —
    /// the mirror must contain exactly what conhost emitted, nothing else.
    pub fn emit_output(&self, id: Uuid, bytes: &[u8]) {
        let Ok(journal) = self.journal(id) else { return };
        let mut j = journal.lock();
        let new_base = j.append(bytes);
        let new_error = j.take_new_error();
        self.fanout(id, bytes);
        drop(j);
        if let Some(base) = new_base {
            self.on_journal_compact(id, base);
        }
        if new_error {
            self.report_error("Terminal output could not be saved (disk full?)");
        }
    }

    /// A compaction moved the journal's head: evict/flag block records that
    /// now point before it, then persist the sidecar (it is what carries the
    /// base across restarts). Called with NO other lock held.
    fn on_journal_compact(&self, id: Uuid, new_base: u64) {
        let sidecar = {
            let mut map = self.blocks.lock();
            let Some(store) = map.get_mut(&id) else { return };
            store.evict(new_base);
            // Persist whenever the store was ever hooked (epoch > 0), even if
            // eviction emptied recs: the sidecar is the sole carrier of `base`
            // across restarts, and an already-saved sidecar left holding the
            // OLD base + evicted recs would rehydrate ghost records mapping
            // onto the wrong bytes after the next restart. An empty-recs
            // sidecar with the right base is exactly what keeps restart
            // consistent. Never-hooked terminals (claude, cmd: epoch 0, no
            // recs, no sidecar ever written) stay file-free — base=0 on
            // restart is safe when there are no records to misalign.
            (store.epoch > 0 || !store.recs.is_empty()).then(|| store.snapshot())
        };
        if let Some(s) = sidecar {
            s.save(id);
            // L-11: tell attached clients about the eviction — a GUI holding
            // evicted records would offer Copy-output clicks the daemon then
            // silently drops. Full sync (attach-style state transfer, no
            // events); once per ~8MB of output, not a hot path.
            self.notify_blocks(id, true, Vec::new());
        }
    }

    /// A block hook scanned out of the session's output stream. `abs_off` is
    /// the absolute journal offset just after the hook's OSC terminator.
    /// Runs AFTER ingest returned (journal lock released); takes only the
    /// leaf blocks lock, then notifies attached clients lock-free of it.
    /// (Tests: a hook of the session running now.)
    #[cfg(test)]
    pub fn on_block_event(&self, id: Uuid, abs_off: u64, ev: blocks::BlockEvent) {
        self.on_block_event_of(id, None, abs_off, ev);
    }

    /// `gen`: the spawn whose output carried the hook (the ingest's own;
    /// `None` = the session running now). R10 (R-C1): what the hook proves
    /// about the link resolves only that spawn's supervision.
    pub fn on_block_event_of(&self, id: Uuid, gen: Option<u64>, abs_off: u64, ev: blocks::BlockEvent) {
        // J2: a markless reattach's re-delivered past rebuilds records in
        // its own scratch and has NO live effect (completion, checkpoint,
        // cwd, waiters, CLI blocks, liveness, retirement, typing).
        if self.persist_history_apply(id, abs_off, &ev) {
            return;
        }
        self.on_block_event_inner(id, gen, abs_off, ev);
        // remote-persistence (G3): a hook can change the held shells'
        // identity — a nested shell retiring (depth shrinks), the nested
        // marker, the CLI block key. Into the checkpoint as it changes
        // (change-gated: nothing is written when nothing changed).
        if self.persist_held_spawn(id) {
            self.persist_sync_held(id);
        }
    }

    fn on_block_event_inner(&self, id: Uuid, gen: Option<u64>, abs_off: u64, ev: blocks::BlockEvent) {
        // PromptEnd (OSC 133;B) is a GUI-side prompt-end marker: it carries
        // no token, mutates nothing, notifies nothing — return BEFORE the
        // token comparison so it can never log a spoof warning (P3 §5.1).
        if matches!(ev.verb, blocks::HookVerb::PromptEnd) {
            return;
        }
        // D* (perf-wave-3): 133;A — the deferred block-close anchor. It is
        // tokenless by construction (it rides the rendered prompt string),
        // so it is handled BEFORE the token comparison too; it can only
        // ever LAND a close that a token-checked pre armed (the
        // spurious-marker guard lives in BlockStore::on_prompt_start) —
        // never open, forge, or mark hooks live.
        if matches!(ev.verb, blocks::HookVerb::PromptStart) {
            self.resolve_pre_close(id, Some(abs_off));
            return;
        }
        // Attribution Layer 3: the remote claude-session beacon is tokenless
        // by construction (the consent-installed remote script is persistent;
        // hook tokens rotate per spawn) — handled BEFORE the token check
        // behind its own advisory-trust gates. It mutates only inner_cli /
        // the claude pin, never the block store.
        if let blocks::HookVerb::Beacon { adapter, event, source, sid, cwd } = &ev.verb {
            self.on_beacon(id, adapter, event, source, sid, cwd.as_deref());
            return;
        }
        // remote-persistence: holder verbs are routed by the ingest loop
        // (`on_holder_event`, which needs the stream's alt state and returns
        // the splice shift); they never reach the shell-token check.
        if matches!(ev.verb, blocks::HookVerb::Holder { .. }) {
            return;
        }
        // remote-persistence: a held launch STAGED today's fresh-shell
        // rotation; the fresh shell speaking with the staged token commits it
        // (the holder created a new session, or was missing on the host).
        self.persist_before_hook(id, &ev.token);
        // remote-persistence: a reattach that asked for no mark gets the
        // session's WHOLE hook past re-delivered; the shells' current
        // identity came from the checkpoint. (J2/L: those hooks never reach
        // here — `on_block_event` routes them to the history scratch first.)
        // remote-persistence: inside a reattach's re-delivery window the
        // hooks describe what ran while Pulse was away — they update blocks
        // and cwd, but nothing may TYPE into the reattached session.
        let replaying = self.persist_replaying(id);
        let now = now_ms();
        let is_pre = matches!(ev.verb, blocks::HookVerb::Pre { .. });
        // nested-death reinstate: the outer shell's status for the command it
        // just finished. When that command was the opener of a nested episode,
        // this is how the episode ended — see `tracker::nested_end_verdict`.
        // Captured here because the match below moves the payload.
        //
        // PowerShell's folded `e` cannot be trusted for this: its wrapper
        // reads `$LASTEXITCODE` only when it CHANGED, so a second identical
        // link loss (-1 again) folded to a plain failure (1) and a reconnected
        // session's next drop read as a deliberate exit. The raw value is
        // exact here — the command that just finished is the native ssh that
        // set it — so it wins where the hook supplies it.
        let pre_exit: Option<i64> = match &ev.verb {
            blocks::HookVerb::Pre { exit, native, .. } => native.or(*exit),
            _ => None,
        };
        let is_init = matches!(ev.verb, blocks::HookVerb::Init { .. });
        // M8: the shell a record opened here belongs to (its hook's token).
        let exec_shell = blocks::shell_id(&ev.token);
        // P6a §7.2: the exec hook's command line, captured for the hook-based
        // inner-CLI fold below (WSL/remote process trees are invisible to the
        // Win32 tracker — the hooks are the only truthful witness).
        let exec_cmd = match &ev.verb {
            blocks::HookVerb::Exec { cmd } => Some(cmd.clone()),
            _ => None,
        };
        // Attribution Layer 1 (WSL): the init hook's `home` keys the
        // \\wsl$ claude-registry scan. Captured here, stored AFTER the
        // token check below (blocks is a leaf lock — nothing else may be
        // taken while it's held).
        let init_home = match &ev.verb {
            blocks::HookVerb::Init { home, .. } if !home.is_empty() => Some(home.clone()),
            _ => None,
        };
        // remote-completion: the init's `shell` field is the ONLY witness for
        // whether the query lane may ever type into this shell (bash yes, zsh
        // and everything else no — `bootstrap::comp_query_supported`), and a
        // `comp` is the listing itself. Captured here because the match below
        // moves the payload; applied after the leaf blocks lock releases.
        let init_shell = match &ev.verb {
            blocks::HookVerb::Init { shell, .. } => Some(shell.clone()),
            _ => None,
        };
        let comp_payload = match &ev.verb {
            blocks::HookVerb::Comp { dir, trunc, list } => {
                Some((dir.clone(), *trunc, list.clone()))
            }
            _ => None,
        };
        // r2-04: a shell's own history report (side-channel data, like a
        // listing), filed with the blocks lock released.
        let hist_payload = match &ev.verb {
            blocks::HookVerb::Hist { shell, user, host, list } => Some(remote_hist::HistIn {
                shell: shell.clone(),
                user: user.clone(),
                host: host.clone(),
                list: list.clone(),
            }),
            _ => None,
        };
        let mut hook_cwd: Option<std::path::PathBuf> = None;
        // P6b §3.3.1: cmd's static PROMPT pre carries no cwd payload ($P
        // cannot be hex-encoded by PROMPT macros), but the adjacent tokenless
        // OSC 9;9 — rendered by the same PROMPT string, microseconds earlier
        // in the stream — already updated Session.osc_cwd (the ingest thread
        // feeds the OSC scanner before the block scan). Substitute it so the
        // record cwd stays real. Read BEFORE the blocks lock (sessions is not
        // a leaf; blocks is).
        let pre_cwd_fill: Option<std::path::PathBuf> = match &ev.verb {
            blocks::HookVerb::Pre { cwd, .. } if cwd.is_empty() => self
                .sessions
                .lock()
                .get(&id)
                .and_then(|s| s.osc_cwd.lock().clone()),
            _ => None,
        };
        // Prompt-time live_cwd witness (lane-label freshness): the payload
        // cwd when the hook carries one (pwsh/bash `d` field, verbatim like
        // BlockRec.cwd), else the adjacent OSC 9;9 fill (cmd). Applied after
        // the blocks lock releases — but only for a TOKEN-CHECKED pre, so the
        // value is captured here and gated on `outcome`-side acceptance
        // below via `pre_accepted`.
        let pre_live_cwd: Option<std::path::PathBuf> = match &ev.verb {
            blocks::HookVerb::Pre { cwd, .. } if !cwd.is_empty() => {
                Some(std::path::PathBuf::from(cwd.clone()))
            }
            blocks::HookVerb::Pre { .. } => pre_cwd_fill.clone(),
            _ => None,
        };
        // nested-shell-hooks: which shell emitted this hook (filled under
        // the blocks lock by `classify_token`; the early returns above all
        // happen before any use of it).
        let scope: blocks::HookScope;
        // remote-persistence: the hook tokens the OUTER shell's speaking is
        // about to retire (captured under the lock, before the pop).
        let mut retiring: Option<(String, Vec<String>)> = None;
        // (and their verification, read with them — R10 B6)
        let mut retiring_verified: Vec<String> = Vec::new();
        // J4: the held identity's generation, read before the tokens the
        // retirement captures.
        let retire_gen = self.persist_shells_gen(id);
        // (epoch, changed recs, store snapshot to persist) — built under the
        // leaf blocks lock, acted on after it is released.
        let outcome = {
            let mut map = self.blocks.lock();
            let Some(store) = map.get_mut(&id) else { return };
            // classify_token also marks the bootstrap live (P5 hooks_live).
            // nested-shell-hooks: it additionally NAMES the shell that spoke
            // — the outer login shell Pulse spawned, or a nested shell it
            // witnessed being opened and injected hooks into. Both are
            // accepted; only the outer one may retire the nested world.
            match store.classify_token(&ev.token) {
                Some(sc) => scope = sc,
                None => {
                    log::warn!("terminal {id}: block hook with wrong token rejected");
                    return;
                }
            }
            // A shell speaking proves every world INSIDE it is gone: drop
            // the deeper nested tokens so a dead shell's token can never
            // accept a hook again (`exit` out of `su - deploy`).
            if scope.is_outer() && !store.tokens().1.is_empty() {
                retiring = Some(store.tokens());
                retiring_verified = store.verified_tokens();
            }
            let dropped = store.pop_nested_below(scope.depth());
            if dropped > 0 {
                log::debug!(
                    "terminal {id}: {dropped} nested hook token(s) retired (depth {} spoke)",
                    scope.depth()
                );
            }
            match ev.verb {
                blocks::HookVerb::Init { pid, shell, home, user } => {
                    // shell/home/user are advisory diagnostics today; the
                    // \\wsl$ correlation (P6a.2 §7.3) will consume home. The
                    // log line is what probe `wsl_hooks` pins.
                    if shell.is_empty() && home.is_empty() {
                        log::info!("terminal {id}: block hooks active (shell pid {pid})");
                    } else {
                        log::info!(
                            "terminal {id}: block hooks active (shell pid {pid}, shell={shell}, home={home}, user={user})"
                        );
                    }
                    None
                }
                blocks::HookVerb::Exec { cmd } => {
                    // Freshest hook-reported cwd (POSIX-verbatim for WSL),
                    // read before open_block stamps it into the record.
                    hook_cwd = store.last_cwd.clone();
                    let changed = store.open_block_from(exec_shell, cmd, abs_off, now);
                    let recs: Vec<_> = changed
                        .into_iter()
                        .filter_map(|i| store.recs.get(i).cloned())
                        .collect();
                    // Sidecar persists on close, not open; a dangling close
                    // folded into this exec rides along with the next save.
                    Some((store.epoch, recs, None))
                }
                blocks::HookVerb::Pre { exit, n, cwd, .. } => {
                    if let Some(fill) = pre_cwd_fill {
                        store.last_cwd = Some(fill);
                    }
                    // D*: this ARMS the close — end_off waits for the 133;A
                    // anchor (resolve_pre_close lands it, or the ingest
                    // loop's quiescence fallback flushes it at abs_off). A
                    // record comes back only when a PREVIOUS armed close had
                    // to flush first (lost marker).
                    match store.on_pre_from(exec_shell, exit, n, cwd, abs_off, now) {
                        Some(i) => {
                            let rec = store.recs.get(i).cloned();
                            Some((store.epoch, rec.into_iter().collect(), Some(store.snapshot())))
                        }
                        None => None, // cwd refresh, or close armed
                    }
                }
                blocks::HookVerb::PromptEnd => None, // early-returned above
                blocks::HookVerb::PromptStart => None, // early-returned above
                blocks::HookVerb::Beacon { .. } => None, // early-returned above
                // remote-completion: a listing touches NOTHING in the block
                // store — no record, no open block, no cwd, no busy signal.
                // It is pure side-channel data, filed below once this leaf
                // lock is released.
                blocks::HookVerb::Comp { .. } => None,
                blocks::HookVerb::Holder { .. } => None, // early-returned above
                // r2-04: a history report touches nothing in the block store
                // either — it is filed below (`rhist_on_hook`).
                blocks::HookVerb::Hist { .. } => None,
            }
        };
        // remote-persistence: on a typed-ssh tab the outer (local) shell
        // speaking means the link to the held session is gone — not its
        // shells. Capture what they carry BEFORE the completion lane and the
        // token store retire it here.
        if let Some(tokens) = retiring {
            self.persist_capture_held(id, tokens, retiring_verified, retire_gen, true);
        }
        // remote-completion: everything the lane learns from a hook, applied
        // with the blocks lock released (its own lock is a leaf too, and two
        // leaves are never held at once). The epoch/depth pair is what keys
        // the cache, so a relaunch or a collapsed nested world wipes it.
        {
            let epoch = self.blocks.lock().get(&id).map(|s| s.epoch).unwrap_or(0);
            let depth = scope.depth();
            if let Some(shell) = &init_shell {
                self.comp_on_init(id, epoch, depth, shell);
            }
            if is_pre {
                self.comp_on_pre(id, epoch, depth);
            }
            let learned = init_shell.is_some() || comp_payload.is_some();
            if let Some((dir, trunc, list)) = comp_payload {
                self.comp_on_listing(id, epoch, depth, &dir, trunc, &list);
            }
            // remote-persistence: what the completion lane learned about a
            // held session's shells goes into its checkpoint now.
            if learned {
                self.persist_sync_held(id);
            }
        }
        // r2-04: which shell is in front now (the one whose token-checked
        // hook this is) and, from a `hist`, that shell's world and its own
        // history — the composer's Up-arrow scope.
        self.rhist_on_hook(id, &ev.token, scope, hist_payload);
        // ANY token-checked hook (init/exec/pre) proves the link is
        // interactive again — a CLI-resume trailing occupies the shell
        // BEFORE its first prompt, so waiting for a `pre` alone left a
        // resumed ssh reconnect "reconnecting…" into the 30s supervision
        // window (probe ssh_cli_resume pinned it). Same witness clears the
        // probe auth-dead cache (§4.6: a spawn that hooked without anyone
        // typing proves non-interactive auth). Reaching here implies
        // accept_token passed — spoofed hooks returned above.
        // R10 (R-C1): the supervision of THIS hook's spawn only.
        if let Some(g) = gen.or_else(|| self.sessions.lock().get(&id).map(|s| s.gen)) {
            // R11 (Astra 8): THIS spawn hooked — its own witness.
            hook_witness(id, g);
            self.resolve_reconnect_for(id, g);
        }
        self.probe_rt.clear_auth_dead(id);
        // Token-checked init: remember the shell's home for the WSL
        // claude-registry scan (runtime-only, re-reported every spawn).
        if let Some(home) = init_home {
            self.hook_homes.lock().insert(id, home);
        }
        // nested-shell-hooks: the injected shell's OWN init is the proof the
        // hooks took — it flips the injection to Hooked, which is what the
        // parked inner-CLI resume waits on.
        if is_init {
            if let blocks::HookScope::Nested { depth } = scope {
                // remote-persistence Phase 2: a typed `ssh host` landed in a
                // hooked bash — promote it into a session holder (when the
                // user allowed that host; ask once otherwise). A promotion
                // that is due is flagged BEFORE the injection flips to
                // Hooked: the chain re-establish waits on that flag, so it
                // can never type its next step into the login shell the
                // promotion is about to replace.
                let shell = init_shell.as_deref().unwrap_or("");
                if !replaying {
                    self.typed_promotion_precheck(id, depth, shell);
                }
                // R13 (Astra 8): an acknowledgement only when EXACT and LIVE
                // — this hook's own token, its spawn, not a re-delivery.
                self.nesthook_init_ack(id, depth, &ev.token, gen.or_else(|| self.sessions.lock().get(&id).map(|s| s.gen)), replaying);
                if !replaying {
                    self.typed_on_nested_init(id, depth, shell);
                }
            }
        }
        // P5 Prompt waiters resolve on EVERY token-checked `pre` — including
        // a cwd-refresh pre with no open block (the first-prompt case), which
        // yields no record outcome at all. Runs with the blocks lock released.
        if is_pre && self.waiter_count.load(Ordering::Relaxed) > 0 {
            self.resolve_prompt_waiters(id);
        }
        // Lane-label freshness: fold the token-checked pre's cwd into
        // live_cwd and broadcast ONE Snapshot when it actually changed (a cd
        // changes it once — never a storm). Runs before the outcome
        // early-return: the common `cd` lands as a cwd-refresh pre with no
        // open block. (Reaching here implies accept_token passed — spoofed
        // hooks returned above.)
        if is_pre {
            if let Some(cwd) = pre_live_cwd {
                if self.apply_hook_cwd(id, cwd) {
                    self.broadcast_snapshot();
                }
            }
        }
        // F1 nested-shell episode END — the SINGLE clear mechanism (spec
        // §2.5): a token-checked pre can only come from the OUTER shell
        // (hooks are process-local to it), so its prompt returning means the
        // nested world is gone — runtime marker, breadcrumb, and any
        // nested-tagged inner_cli all retire. Deliberately NOT keyed to the
        // opener rec's close (a D2 synthetic submission dangling-closes it
        // mid-chain) and deliberately unconditional-change-gated: a restored
        // terminal's FIRST pre retires the persisted breadcrumb too — after
        // launch() already fed it to the re-establish preface (one-shot
        // honesty, then a clean slate). Runs BEFORE the outcome early-return
        // (the common return-to-prompt can be a cwd-refresh pre with no open
        // block).
        if is_pre {
            // F2: the settled hooked prompt is the chain re-establish
            // trigger (AwaitPrompt → type step 0) — and, mid-chain, an OUTER
            // prompt returning means the nested step collapsed (abort).
            //
            // Nested-cli-resume (hypothesis-c fix): a pre the engine
            // CONSUMED (trigger / send re-base) must NOT retire the
            // breadcrumb — the auto-typed chain is about to recreate
            // exactly the world it records, and clearing here destroyed
            // the resume identity (sid + cli_cwd) every reconnect cycle
            // (the post-v0.1.12 tracking gap). Retirement now belongs to
            // the chain's abort paths and to the first pre the engine does
            // not consume — the nested world really ending. Un-armed
            // spawns (opt-out / hookless / no chain) keep the pre-F2
            // one-shot retirement byte-identical.
            // nested-shell-hooks: BOTH rules below are true only for the
            // OUTER shell. A nested `pre` is the injected shell's own prompt
            // — the nested world is very much alive, and the F2 chain
            // trigger must never fire on it. Instead it is the settled
            // HOOKED nested prompt the parked inner-CLI resume waits for.
            if replaying {
                // The nested world ended while Pulse was away (a re-delivered
                // OUTER pre): retire the breadcrumb honestly — never replay
                // an opener into a session nobody is watching.
                if scope.is_outer() {
                    self.clear_nested_chain(id, "hooked prompt returned while detached");
                }
            } else if scope.is_outer() {
                // remote-persistence Phase 2: a typed episode's attach client
                // is gone once the outer prompt is back. If the held session
                // ENDED on purpose (`exit`, even `exit 255`), the nested
                // world is over: never replay it.
                let ended = self.persist_on_outer_pre(id);
                if ended {
                    self.cancel_reestablish(id, "the held session was ended on purpose");
                    self.clear_nested_chain(id, "the held session was ended on purpose");
                } else if !self.reestablish_on_pre(id) {
                    // nested-death reinstate: the nested world just ended.
                    // Did the user leave it, or did the link under it die?
                    // Only a death earns a replay — a session closed on
                    // purpose must never be resurrected.
                    if !self.reinstate_nested_chain(id, pre_exit) {
                        self.clear_nested_chain(id, "hooked prompt returned");
                    }
                }
            } else {
                self.reestablish_on_nested_pre(id);
            }
        }
        let Some((epoch, recs, snap)) = outcome else { return };
        self.clear_cli_block_on_close(id, &recs);
        if let Some(cmd) = &exec_cmd {
            // Re-delivered execs were already tracked live (or ran unseen):
            // opening a nested episode here would arm hook INJECTION — typing
            // into the reattached session. Never inside the window.
            if !replaying {
                self.track_hook_exec(id, epoch, abs_off, cmd, hook_cwd, scope);
            }
        }
        if let Some(s) = snap {
            s.save(id);
        }
        if !recs.is_empty() {
            // P5 BlockClose/Run waiters: any record that just CLOSED (a
            // flushed armed close, or exec closing a dangling predecessor)
            // can resolve them.
            let closed: Vec<crate::state::BlockRec> = recs
                .iter()
                .filter(|r| r.end_off.is_some())
                .cloned()
                .collect();
            self.notify_blocks(id, false, recs);
            self.resolve_block_close(id, &closed);
        }
    }

    /// P6a §7.2 inner-CLI lifecycle, hook-fed (WslShell family only inside
    /// the helpers; all leaf/state locks taken sequentially, never nested):
    /// a closing record that matches the remembered CLI block clears
    /// inner_cli (the CLI exited back to a prompt). Shared by the exec
    /// dangling-close path and the D* deferred close resolution.
    fn clear_cli_block_on_close(&self, id: Uuid, recs: &[crate::state::BlockRec]) {
        if let Some(key) = recs
            .iter()
            .find(|r| r.end_off.is_some())
            .map(|r| (r.epoch, r.start_off))
        {
            // M1 (remote-cli-resume-spec): the CLI exited back to a prompt —
            // nothing to resume, the M0 snapshot basis is obsolete. NO
            // connection here, just the sidecar delete. R13 (B3, Astra 5):
            // compared and removed in ONE hold, and the follow-ons (inner_cli,
            // the sidecar) judged against their own owner — never by id.
            self.cli_block_close_if(id, key);
        }
    }

    /// D* (perf-wave-3): land a deferred block close — at the 133;A anchor
    /// offset (`anchor = Some`, just past the marker: after the full output
    /// tail, before the prompt text), or at the armed pre position
    /// (`anchor = None`, the ingest loop's quiescence fallback — today's
    /// sleep-era end_off, byte-identical). Runs the same close side effects
    /// the pre used to run inline: inner-CLI retirement, sidecar persist,
    /// Blocks notify, and the P5 BlockClose/Run waiters.
    fn resolve_pre_close(&self, id: Uuid, anchor: Option<u64>) {
        let outcome = {
            let mut map = self.blocks.lock();
            let Some(store) = map.get_mut(&id) else { return };
            let idx = match anchor {
                Some(off) => store.on_prompt_start(off, now_ms()),
                None => store.flush_pending_close(),
            };
            idx.and_then(|i| store.recs.get(i).cloned())
                .map(|rec| (vec![rec], store.snapshot()))
        };
        let Some((recs, snap)) = outcome else { return };
        self.clear_cli_block_on_close(id, &recs);
        snap.save(id);
        let closed = recs.clone();
        self.notify_blocks(id, false, recs);
        self.resolve_block_close(id, &closed);
    }

    /// Leaf-lock peek for the ingest loop (D*): is a pre-armed close still
    /// awaiting its 133;A on this terminal?
    pub fn block_pre_close_armed(&self, id: Uuid) -> bool {
        self.blocks
            .lock()
            .get(&id)
            .is_some_and(|s| s.pre_close_armed())
    }

    /// The ingest loop's quiescence fallback (D*; see session.rs
    /// PRE_CLOSE_QUIESCE): the armed close's 133;A never came — close at the
    /// pre position, byte-identical to the pre-sleep era.
    pub fn flush_block_pre_close(&self, id: Uuid) {
        self.resolve_pre_close(id, None);
    }

    /// R14 (CD-2, Astra 10b): subscribe `client` to `id`, then enqueue
    /// `frames` and the terminal's full block state read NOW — in ONE hold
    /// of `clients`, the boundary every block publication enqueues under
    /// (`notify_blocks`, `notify_blocks_if_current`). A publication either
    /// completed before (its state is in this read) or enqueues after this
    /// frame, to the subscribed client: the client never ends on an older
    /// block state than the store's. `reattach`: the `sub` of the reset
    /// this answers (R14 CD-1) — refused unless still the client's desired
    /// generation; a plain Attach mints a new one. A deleted terminal (R14
    /// CD-3) is refused. `None` = refused (nothing enqueued); else the
    /// records published (for the hint job).
    fn subscribe_synced(
        &self,
        client: &Arc<ClientConn>,
        id: Uuid,
        reattach: Option<u64>,
        frames: &[Arc<[u8]>],
    ) -> Option<Option<(u32, Vec<crate::state::BlockRec>)>> {
        let _boundary = self.clients.lock();
        {
            let mut held = SUSPENDED.lock();
            let subs = held.get_or_insert_with(Subscriptions::default);
            if subs.deleted.contains(&id) {
                return None;
            }
            let key = suspended_key(id, client);
            match reattach {
                Some(sub) if subs.desired.get(&key).copied().unwrap_or(0) != sub => return None,
                Some(_) => {}
                None => {
                    subs.desired.insert(key, NEXT_DESIRE.fetch_add(1, Ordering::SeqCst));
                }
            }
            client.attached.lock().insert(id);
        }
        for f in frames {
            client.enqueue(f);
        }
        let full = self.blocks.lock().get(&id).map(|s| (s.epoch, s.recs.clone()));
        Some(full.map(|(epoch, recs)| {
            // r4 perf-daemon LOW-2: serialize from the MOVED recs, then
            // recover them for the hint job — one recs clone per attach.
            let msg = D2C::Blocks { id, epoch, full: true, recs };
            if let Some(f) = frame_bytes(&msg) {
                client.enqueue(&f);
            }
            // r2-04: the shell worlds the composer scopes its Up arrow by,
            // read in this same hold (`rhist_on_hook` enqueues under it too).
            if let Some(f) = remote_hist::attach_frame(id, client.proto) {
                client.enqueue(&f);
            }
            let D2C::Blocks { recs, .. } = msg else { unreachable!() };
            (epoch, recs)
        }))
    }

    /// R14 (CD-1, Astra 10a): discard-and-replace for every client
    /// subscribed to `id` (the splice's): each is unsubscribed and sent
    /// `Reset { sub }` — its desired-subscription generation — in ONE hold
    /// (`clients` → `SUSPENDED` → its `attached`). A `Detach` (which takes
    /// `SUSPENDED`) is therefore either before it (not subscribed: no
    /// Reset) or after it (a new generation: the client's re-attach on this
    /// Reset is refused). R13 collected the clients, released, and enqueued
    /// the Reset from its private list later.
    pub(super) fn reset_attached(&self, id: Uuid) {
        #[cfg(test)]
        testpoint::hit_for("splice-reset", id);
        let clients = self.clients.lock();
        let held = SUSPENDED.lock();
        for c in clients.iter().filter(|c| c.alive.load(Ordering::Relaxed)) {
            let mut a = c.attached.lock();
            if a.remove(&id) {
                if let Some(f) = frame_bytes(&D2C::Reset { id, sub: desired_sub(&held, id, c) }) {
                    c.enqueue(&f);
                }
            }
        }
    }

    /// r2-06: `reset_attached` for the modern clients (proto ≥ 12, which
    /// re-attach on Reset) subscribed to `id` that `suspended` does not
    /// hold: they subscribed during the launch, after it was taken. The
    /// suspension's own clients get their resync from the launch. Legacy
    /// clients (never re-attach on Reset) are left as they were.
    fn reset_late_attachers(&self, id: Uuid, suspended: &Suspension) {
        let clients = self.clients.lock();
        let held = SUSPENDED.lock();
        for c in clients.iter().filter(|c| c.alive.load(Ordering::Relaxed) && c.proto >= 12) {
            if suspended.iter().any(|s| Arc::ptr_eq(s, c)) {
                continue;
            }
            if c.attached.lock().remove(&id) {
                if let Some(f) = frame_bytes(&D2C::Reset { id, sub: desired_sub(&held, id, c) }) {
                    c.enqueue(&f);
                }
            }
        }
    }

    /// R14 (CD-3, Neon 1 R13-7): `id` was deleted — no client is subscribed
    /// to it again: every client's subscription and every suspension's
    /// hold of it end, and later subscriptions are refused, in one hold
    /// (`clients` → `SUSPENDED` → `attached`). A launch that gives its
    /// spawn up (or resyncs) after this finds nothing to give back; one
    /// that gave back before is undone here. R13 left a suspension's
    /// rollback to re-insert the deleted id into `attached`.
    fn forget_terminal_subs(&self, id: Uuid) {
        let clients = self.clients.lock();
        let mut held = SUSPENDED.lock();
        let subs = held.get_or_insert_with(Subscriptions::default);
        subs.deleted.insert(id);
        subs.held.retain(|(t, _), _| *t != id);
        subs.desired.retain(|(t, _), _| *t != id);
        for c in clients.iter() {
            c.attached.lock().remove(&id);
        }
    }

    /// Enqueue a Blocks frame to every client attached to `id` (same
    /// recipient filter as fanout(), but callable without the journal lock).
    fn notify_blocks(&self, id: Uuid, full: bool, recs: Vec<crate::state::BlockRec>) {
        // R15 (CD-5, Astra residual): the whole publication — the P5
        // controller events included — happens after this point, in the
        // boundary below.
        #[cfg(test)]
        testpoint::hit_for("blocks-publish", id);
        // R13 (CD-4, Astra 5's publication part): every block publication
        // of a terminal is enqueued under `clients` and carries the store's
        // state READ IN THAT HOLD (clients → blocks, forward) — the records
        // it names as they stand now, and the store's epoch now. A publisher
        // that stalled after its save (an ingest close, an eviction, a
        // staged rotation) therefore never enqueues an older state after a
        // newer publication, and a record gone from the store meanwhile
        // (evicted, spliced away) is not published again. R12 enqueued the
        // caller's snapshot, after every lock was released.
        let clients = self.clients.lock();
        let live = {
            let map = self.blocks.lock();
            map.get(&id).map(|s| {
                let recs: Vec<crate::state::BlockRec> = if full {
                    s.recs.clone()
                } else {
                    recs.iter()
                        .filter_map(|r| s.recs.iter().find(|x| (x.epoch, x.start_off) == (r.epoch, r.start_off)).cloned())
                        .collect()
                };
                (s.epoch, recs)
            })
        };
        // P5 events ride the incremental notifications only: a full sync is
        // attach-time state transfer, not news. R15 (CD-5, Astra residual):
        // emitted HERE, in the publication boundary, from the records as
        // they stand in this hold (the same order argument as the Blocks
        // frames, R14 CD-2): a controller's event stream never shows a
        // record older than one it already showed. A publication whose
        // record moved on meanwhile (an open publisher that stalled while
        // the record closed) announces nothing — the newer publication
        // announces the record as it stands (before this one, or after it).
        // R14 emitted from the caller's snapshot, outside every hold: a
        // stalled opener's `BlockOpened` landed after the `BlockClosed`.
        // Controllers' point reads (`ctl_read_blocks`) read and reply in
        // this boundary too.
        if !full {
            if let Some((_, now)) = &live {
                for rec in &recs {
                    let Some(cur) = now.iter().find(|x| (x.epoch, x.start_off) == (rec.epoch, rec.start_off)) else { continue };
                    if cur.end_off.is_some() != rec.end_off.is_some() {
                        continue;
                    }
                    let ev = if cur.end_off.is_none() {
                        CtlEvent::BlockOpened { id, rec: cur.clone() }
                    } else {
                        CtlEvent::BlockClosed { id, rec: cur.clone() }
                    };
                    self.emit_event(Some(id), EV_BLOCKS, &ev);
                }
            }
        }
        let Some((epoch, recs)) = live.filter(|(_, recs)| full || !recs.is_empty()) else { return };
        if let Some(frame) = frame_bytes(&D2C::Blocks { id, epoch, full, recs }) {
            for client in clients.iter() {
                if client.alive.load(Ordering::Relaxed) && client.attached.lock().contains(&id) {
                    client.enqueue(&frame);
                }
            }
        }
    }

    /// R15 (CD-5, Astra residual): a controller's `ReadBlocks` — the last
    /// `last` records of `id`, read and replied in ONE hold of the block
    /// publication boundary (`clients`, `notify_blocks`'s). Every P5 event
    /// a subscribed controller receives is therefore either before this
    /// reply (and in it) or after it (and newer than it): a controller that
    /// takes the reply as its base and folds the events that follow never
    /// ends on an older record than the store's. R14 read and replied
    /// outside the boundary: an event could precede an older reply.
    pub(super) fn ctl_read_blocks(&self, client: &ClientConn, req_id: u64, id: Uuid, last: u32) {
        let _boundary = self.clients.lock();
        let recs = {
            let map = self.blocks.lock();
            map.get(&id)
                .map(|s| {
                    let n = (last as usize).min(s.recs.len());
                    s.recs[s.recs.len() - n..].to_vec()
                })
                .unwrap_or_default()
        };
        #[cfg(test)]
        testpoint::hit_for("ctl-read-blocks", id);
        self.ctl_reply(client, req_id, crate::protocol::CtlBody::Blocks { recs });
    }

    /// R11 (integration): spawn `gen`'s exit reads (and consumes) the
    /// terminal's expected-exit stamp and, in the same `sessions` hold,
    /// closes it for that spawn: a holder verdict of `gen` processed later
    /// (a drain that timed out) stamps nothing, so no stamp is ever left for
    /// a successor's exit. One order with `mark_expected_exit_for`, which
    /// judges under `sessions` too.
    fn take_expected_exit(&self, id: Uuid, gen: u64) -> bool {
        let _order = self.sessions.lock();
        let stamped = self.expected_exits.lock().remove(&id);
        if let Some(l) = LIFE.lock().as_mut().and_then(|m| m.get_mut(&id)) {
            l.judged = l.judged.max(gen);
        }
        stamped
    }

    /// `gen` is the caller's spawn generation (`Session.gen`): a late exit or
    /// panic handler from a PREVIOUS process must not tear down a successor
    /// session that a fast relaunch already put in the map under the same id.
    pub fn on_exit(&self, id: Uuid, gen: u64, code: Option<u32>) {
        // G4: ONE finalizer per generation. A later report of the same exit
        // (a panic path, the waiter), or one of a superseded generation,
        // finalizes nothing — R11: not even the upload teardown below (R10
        // ran it first, for every report: a repeated report, landing while
        // a successor's launch was between admission and publication — no
        // session in the map — tore down the typed lane's state by id).
        let Some(drain) = session::claim_exit(id, gen) else {
            #[cfg(test)]
            testpoint::hit_gen("exit-unclaimed", id, gen);
            log::info!("terminal {id}: exit of gen {gen} already finalized (or superseded) — ignored");
            return;
        };
        #[cfg(test)]
        testpoint::hit_for("exit-claimed", id);
        // N5 / R10: the session's removal and the retirement's start are
        // ONE step (the same `sessions` hold): from here to the end of this
        // function no successor spawn of the terminal is admitted (`Life`)
        // — every by-id step below acts on THIS spawn only.
        let (removed, _retiring) = {
            let mut sessions = self.sessions.lock();
            if sessions.get(&id).is_some_and(|s| s.gen != gen) {
                drop(sessions);
                log::info!("terminal {id}: stale exit (gen {gen}) ignored — a successor session is live");
                // Only this generation's own upload ends (the successor's
                // typed-lane state is its own: `inband_on_teardown` leaves
                // it while another generation runs).
                self.inband_on_teardown(id, Some(gen));
                return;
            }
            // R16 (B7, Astra 9): recorded in the hold that removes the
            // session (a leaf): a held splice or append judged from here on
            // changes nothing of this spawn's history; one admitted before
            // publishes before `persist_on_exit` retires the runtime (it
            // takes the terminal's ownership after the drain below).
            persist::session_removed(id, gen);
            (sessions.remove(&id), Retiring::begin(id, gen))
        };
        #[cfg(test)]
        testpoint::hit_gen("retire-begin", id, gen);
        // An in-band upload belongs to its spawn: this spawn's teardown ends
        // it. R11: inside the retirement (no successor can be admitted until
        // it ends), by the one finalizer of this generation.
        self.inband_on_teardown(id, Some(gen));
        // The dying session's screen, kept past its drop: the reconnect
        // ladder stops on an auth wall it can only see there — N4: read
        // AFTER the drain below (R8 read it before, so a "Permission denied"
        // still in the ingest queue was never seen, and the ladder retried a
        // rejected login — fail2ban).
        let dying_term = removed.as_ref().map(|s| s.term.clone());
        // Session drop closes the ConPTY (cross-process) — do it OUTSIDE the
        // sessions mutex, like every other blockable per-session syscall.
        drop(removed);
        #[cfg(test)]
        testpoint::hit_for("exit-before-drain", id);
        // The DRAIN BARRIER: closing the ConPTY flushes conhost's last frames
        // and ends the reader with EOF; nothing below runs until THIS
        // generation's ingest has consumed all of it. A held session's
        // `hexit` / `hkick` (the deliberate-end / taken-over verdicts) can
        // therefore never arrive after the exit was classified — however
        // long the ingest is busy. A pipeline that does not drain is said so
        // and classified as "not proven ended", never as drained.
        let outcome = session::wait_drain(&drain, session::drain_max());
        let drain_ok = outcome == session::DrainState::Drained;
        // N4: the tail of everything the pipeline delivered. (R10: every
        // spawn that exits while its terminal still exists was PUBLISHED —
        // an early exit included, `launch` — so its ingest parsed all of
        // it: the pipe lane's child CAN write before publication. A
        // CANCELLED ingest belongs only to a spawn given up: its terminal
        // deleted, its spawn failed part-way, its launch unwound.)
        let tail = dying_term.map(|t| reestablish::term_tail(&t, 8)).unwrap_or_default();
        if !drain_ok {
            log::warn!(
                "terminal {id}: its output pipeline {} — its final output was not all seen",
                if outcome == session::DrainState::Failed { "failed" } else { "did not drain within 10s of the exit" }
            );
        }
        // A kicked attach client's exit code alone also says "elsewhere".
        self.persist_exit_settle(id, gen, code, drain_ok);
        // A HELD session whose final output was not all seen may have been
        // ended on purpose (its `hexit` can be what is missing): that is
        // never a reason to recreate it automatically — the user decides
        // (Retry reattaches if it is still there).
        let unconfirmed = !drain_ok && self.persist_unconfirmed_exit(id, gen);
        if unconfirmed {
            // Not even a supervision already running may recreate it.
            self.cancel_reconnect(id);
        }
        log::info!("terminal {id} exited with {code:?}");
        let expected = self.take_expected_exit(id, gen) || unconfirmed;
        // Hook liveness of the DYING epoch, read before anything rotates it:
        // the ssh reconnect qualification (a hooked session proved its auth
        // completes without interaction).
        // (A held spawn that ATTACHED proved the same: its attach client
        // authenticated over this very link without interaction — hooks
        // are no longer marked live by a reattach alone, G2.)
        // R10 (integration): ANY shell's token-checked hook is the witness —
        // a nested shell's hook crossed this same link.
        // R11 (Astra 8): and only a hook THIS spawn's ingest carried
        // (`HOOKED`, per ingest generation), never the block store's
        // verification — a held launch keeps its predecessor's store until
        // a fresh shell speaks, so a held B that died before authenticating
        // anything qualified on A's hooks. The attach evidence is exact-
        // generation too (`persist_attached_spawn`).
        let hooks_were_live = hooked_spawn(id, gen) || self.persist_attached_spawn(id, gen);
        self.spawn_times
            .lock()
            .entry(id)
            .and_modify(|w| w.1 = Some(now_ms()));
        let save = {
            let mut state = self.state.lock();
            if let Some(t) = state.terminal_mut(id) {
                t.status = TermStatus::Dead;
            } else {
                return; // deleted terminal
            }
            self.state_snapshot(&state)
        };
        // K8: written with the state lock released.
        if let Err(e) = save.write() {
            self.report_error(&format!("failed to save state on exit: {e}"));
            self.state_save.mark();
        }
        #[cfg(test)]
        testpoint::hit_for("exit-dead-published", id);
        // remote-persistence: a held session's shells outlive this process —
        // capture what they carry before the local teardown below (the
        // completion cache, the chain, the injections) forgets it.
        // (Read into a local: an `if let` scrutinee's guard would stay held
        // through the body — persist, completion and a checkpoint write.)
        let read_gen = self.persist_shells_gen(id);
        let tokens = self.blocks.lock().get(&id).map(|s| (s.tokens(), s.verified_tokens()));
        if let Some((tokens, verified)) = tokens {
            self.persist_capture_held(id, tokens, verified, read_gen, false);
        }
        self.maybe_schedule_reconnect(id, gen, code, expected, hooks_were_live, &tail);
        // F2: a dying session ends any in-flight chain re-establish (the
        // relaunch re-arms from the persisted breadcrumb when one survives).
        self.cancel_reestablish(id, "session exited");
        self.cancel_nesthook(id, "session exited");
        // remote-completion: the cache describes a world that just died.
        self.comp_forget(id);
        // Flush this terminal's journal so the tail survives a crash. No
        // in-stream "process exited" marker: the sidebar status dot and the
        // Restore affordance already say it, and any seam text would survive
        // in scrollback forever — persistence should read as if the process
        // never went away.
        // Durable up to `abs` only if the fsync actually succeeded: the
        // remote checkpoint is certified from this, in the same journal-lock
        // hold (no splice can come between).
        let abs = self.persist_certify(id);
        // remote-persistence: a held session whose LINK died is still
        // running remotely — its open block (claude) stays open and its CLI
        // key stays, so the reattach finds them; a deliberate end (`hexit`)
        // takes today's path below.
        let held = self.persist_on_exit(id, gen);
        let remote_alive = matches!(held, persist::HeldExit::Alive | persist::HeldExit::Elsewhere);
        // r3-09: an exit that ended by itself is remembered (persisted), so
        // a service restart leaves the terminal exited instead of restoring
        // it "active". Judged after the reconnect verdict and the held
        // verdict above, both of which it needs.
        self.stamp_ended(id, &held, expected, code);
        // Close a block the dying session left open (exit=None) and persist
        // the sidecar. Journal lock released first; blocks is a leaf.
        if !remote_alive {
            let outcome = {
                let mut map = self.blocks.lock();
                map.get_mut(&id).and_then(|store| {
                    let changed = store.close_dangling(abs, now_ms());
                    (!changed.is_empty()).then(|| {
                        let recs: Vec<_> = changed
                            .into_iter()
                            .filter_map(|i| store.recs.get(i).cloned())
                            .collect();
                        (recs, store.snapshot())
                    })
                })
            };
            if let Some((recs, snap)) = outcome {
                snap.save(id);
                // P5: dangling closes first (a Run composite gets its honest
                // RunDone with exit None), then the exit resolution below.
                let closed = recs.clone();
                self.notify_blocks(id, false, recs);
                self.resolve_block_close(id, &closed);
            }
        }
        // Nested-cli-resume (hypothesis-b hardening): the CLI-block key dies
        // with its session. The record it pointed at just dangling-closed
        // (or will be flushed by the next launch's rotation), so the key can
        // never match a future close — but while it lingered it made
        // `on_beacon` treat every beacon as ordinary-lane traffic, silently
        // eating the NESTED lane's SessionStart after a reconnect (the
        // ordinary lane refuses to CREATE cli state). `inner_cli` is
        // deliberately kept: the restore path still composes the resume
        // wrapper from it, and a resumed CLI re-announces through a fresh
        // exec hook that re-inserts its own key (the documented contract on
        // the `cli_blocks` field).
        if !remote_alive {
            self.cli_blocks.lock().remove(&id);
        }
        // P5: Exit waiters resolve; every other waiter for this id fails
        // "exited" (its condition can no longer occur); subscribers get the
        // event alongside the legacy broadcast.
        self.resolve_exit_waiters(id, code);
        self.emit_event(Some(id), EV_EXIT, &CtlEvent::Exited { id, code });
        self.broadcast(&D2C::Exited { id, code });
        self.broadcast_snapshot();
        #[cfg(test)]
        testpoint::hit_for("on-exit-done", id);
    }

    /// Stamp a terminal's NEXT exit as deliberate (kill/delete/sleep — every
    /// site that calls killer.kill() on purpose). on_exit consumes the stamp;
    /// an UN-stamped ssh death is the auto-reconnect trigger.
    fn mark_expected_exit(&self, id: Uuid) {
        self.expected_exits.lock().insert(id);
    }

    /// r3-09: stamp `stays_exited_ms` on a terminal whose program the user
    /// ended — by itself or by Kill (`exit_stays_ended`) — and save it, so
    /// boot restore leaves it exited. Runs inside the exit's retirement (no
    /// successor spawn can have published Running meanwhile; the Dead check
    /// is belt and braces). The Kill mark and the reconnect map are read on
    /// their own (leaves), never under `state`.
    fn stamp_ended(&self, id: Uuid, held: &persist::HeldExit, expected: bool, code: Option<u32>) {
        let user_killed = USER_KILLED.lock().as_mut().is_some_and(|s| s.remove(&id));
        let reconnecting = self.reconnects.lock().contains_key(&id);
        let ending = SESSION_ENDING.load(Ordering::SeqCst);
        let save = {
            let mut state = self.state.lock();
            let stamped = match state.terminal_mut(id) {
                Some(t) if t.status == TermStatus::Dead && !t.asleep => {
                    let is_ssh = matches!(
                        crate::state::shell_family(&t.kind, &t.program, &t.args),
                        crate::state::ShellFamily::Ssh { .. }
                    );
                    if exit_stays_ended(user_killed, expected, held, reconnecting, is_ssh, code, ending) {
                        t.stays_exited_ms = Some(now_ms());
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if !stamped {
                return;
            }
            self.state_snapshot(&state)
        };
        if let Err(e) = save.write() {
            // Not stamped on disk: the restart restores it, as before.
            log::warn!("terminal {id}: failed to save that it stays exited: {e}");
            self.state_save.mark();
        }
        #[cfg(test)]
        testpoint::hit_for("ended-stamped", id);
    }

    /// r2-06: a deliberate kill's handle on terminal `id`'s CURRENT spawn,
    /// its deliberate-end stamp set in the same `sessions` hold (as sleep
    /// does): that spawn's exit, which removes it from the map later,
    /// consumes the stamp. Stamped after the hold, a spawn that exited in
    /// between had already been finalized, and the stamp waited for the
    /// NEXT spawn: its unexpected death (an ssh link drop) was taken as
    /// deliberate and never auto-reconnected. None: nothing running.
    fn kill_handle(&self, id: Uuid) -> Option<Box<dyn portable_pty::ChildKiller + Send + Sync>> {
        let sessions = self.sessions.lock();
        let s = sessions.get(&id)?;
        self.mark_expected_exit(id);
        // r3-09: every kill_handle caller is the user's Kill (C2D and ctl):
        // this spawn's exit leaves the terminal exited across a restart.
        USER_KILLED.lock().get_or_insert_with(HashSet::new).insert(id);
        Some(s.killer.clone_killer())
    }


    fn broadcast(&self, msg: &D2C) {
        let Some(frame) = frame_bytes(msg) else { return };
        let mut clients = self.clients.lock();
        clients.retain(|c| c.alive.load(Ordering::Relaxed));
        for client in clients.iter() {
            client.enqueue(&frame);
        }
    }

    fn broadcast_snapshot(&self) {
        // r2-F10: hold the order lock across clone→enqueue so two racing
        // broadcasts can never enqueue an older state after a newer one.
        let _order = self.snapshot_order.lock();
        let snapshot = self.state.lock().clone();
        self.broadcast(&D2C::Snapshot { state: snapshot });
        // P5: coarse "something changed, List if you care" event — the daemon
        // computes no diffs, and List is O(terminals) with no IO.
        self.emit_event(None, EV_STATE, &CtlEvent::StateChanged);
    }

    /// launch() for CONN-THREAD entry points (C2D::RestartTerminal, Ctl
    /// Wake/Restart): when a remote CLI-resume probe is DUE (spec §6.2 D9 —
    /// a probe on a client-conn handler thread would stall that GUI's other
    /// traffic for up to the 25s probe bound), the launch moves to a
    /// `probe-launch-<id>` worker; otherwise it runs inline exactly as
    /// before. The `probing` claim coalesces double-clicks across the probe
    /// window; launch()'s own LaunchGuard still protects launch() itself.
    fn launch_from_conn(self: &Arc<Self>, id: Uuid) {
        self.probe_aware_launch(id, None);
    }

    /// The probe-due/worker routing shared by conn-thread launches and the
    /// reconnect pump. `reconnect_attempt` = Some(n) when this launch IS
    /// reconnect attempt n: after the launch, a SYNCHRONOUS spawn failure
    /// advances the backoff ladder — there is no process then, so no on_exit
    /// ever will (a spawned-but-dying attempt is advanced by
    /// maybe_schedule_reconnect when it exits). That accounting must run
    /// with the launch, wherever the launch runs.
    fn probe_aware_launch(self: &Arc<Self>, id: Uuid, reconnect_attempt: Option<reconnect::Rung>) {
        // What a launch's outcome means for its caller.
        let settle = move |core: &Arc<Self>, outcome: LaunchOutcome| {
            // M2: only a SYNCHRONOUS spawn failure is this attempt's to
            // account (and only while the ladder is still at this attempt).
            // A spawned process — however fast it exits — is `on_exit`'s:
            // it may have stopped the ladder (an auth wall) before this
            // line runs; R7 inferred failure from "Dead" here and re-armed
            // it.
            match (reconnect_attempt, outcome) {
                (Some(rung), LaunchOutcome::SpawnFailed) => {
                    core.advance_reconnect_current(id, rung);
                }
                (Some(rung), LaunchOutcome::Coalesced | LaunchOutcome::Retiring | LaunchOutcome::RetireTimedOut) => {
                    core.requeue_reconnect(id, rung)
                }
                // R11 (Opus A low 1): nothing launched FOR the rung — a
                // spawn running now becomes the attempt, else it waits again
                // (a revoked reservation is left alone).
                (Some(rung), LaunchOutcome::NotLaunched) => core.adopt_or_requeue(id, rung),
                // R10 (R9-2): a user's (or a restore lane's) launch that
                // could not be admitted is SAID — never a silent Coalesced.
                (None, LaunchOutcome::RetireTimedOut | LaunchOutcome::Retiring) => core.report_launch_refused(id),
                _ => {}
            }
            #[cfg(test)]
            testpoint::hit_for("probe-launch-done", id);
        };
        let run = move |core: &Arc<Self>| {
            let outcome = core.launch_with(id, reconnect_attempt, true);
            settle(core, outcome);
        };
        // Reconnect attempts ALWAYS route through the worker: the caller is
        // the 250ms flush tick, and a plain launch() (bootstrap write +
        // journal tail read + CreateProcess, 100-500ms) would stall every
        // journal's fsync and all wait timeouts once per backoff rung. The
        // `probing` claim + requeue below already coalesce concurrent
        // attempts for one id.
        // remote-persistence: a launch that must first DELIVER the session
        // holder (a side-lane ssh, seconds) is worker-routed like a probe.
        if reconnect_attempt.is_none()
            && !remote_probe::probe_due(self, id)
            && !self.delivery_due(id)
            && !self.pipe_lane_wanted(id)
        {
            // R10 (R9-2): inline, the launch NEVER waits out a retirement —
            // this may be a GUI connection's thread, and every frame of that
            // GUI would wait behind it. A retirement in progress hands the
            // launch to the worker below, which waits.
            let outcome = self.launch_with(id, None, false);
            if outcome != LaunchOutcome::Retiring {
                settle(self, outcome);
                return;
            }
            log::info!("launch({id}) handed to a worker: the previous spawn's exit is still being retired");
        }
        // NOT `insert(id).then_some(..)`: then_some constructs eagerly (the
        // LaunchGuard trap) — claim with an explicit if/else.
        let claimed = self.probing.lock().insert(id);
        if !claimed {
            log::info!("launch({id}) coalesced: a probe-launch is in flight");
            // r2-F9: the pump already marked this attempt `watching` — but
            // nothing launched FOR THE LADDER, so if the coalesced-into
            // launch doesn't revive the terminal the entry would just expire
            // 30s later ("interactive auth?") and supervision stops. Put the
            // rung back so the backoff engine stays in charge.
            if let Some(rung) = reconnect_attempt {
                self.requeue_reconnect(id, rung);
            }
            return;
        }
        let core = self.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("probe-launch-{id}"))
            .spawn(move || {
                let _ = catch_unwind(AssertUnwindSafe(|| persist::with_pipe_lane(|| run(&core))));
                core.probing.lock().remove(&id);
                #[cfg(test)]
                testpoint::hit_for("probe-launch-released", id);
            });
        if spawned.is_err() {
            self.probing.lock().remove(&id);
            // Never strand a restore on thread exhaustion — and never wait
            // out a retirement on this (caller's) thread either: a refusal
            // is said or re-queued.
            settle(self, self.launch_with(id, reconnect_attempt, false));
        }
    }

    /// R12 (CD-1): commit what a launch STAGED for its spawn, once that spawn
    /// is published and before its (gated) ingest is released: the unheld
    /// block-store rotation (fresh token, epoch bump, the dead session's
    /// dangling close) and the journal seam (with a dead-in-alt tail's
    /// closure fix ahead of it). Locks: `blocks` (leaf, map ops only — the
    /// sidecar is written after it) and the terminal's own `Journal` (its
    /// append). Nothing else is held.
    fn commit_launch_world(&self, id: Uuid, seam: Option<(u64, Vec<u8>, Vec<u8>)>, rotation: Option<(String, u64)>) {
        if let Some((token, abs)) = rotation {
            let pre = self.block_store_preload(id);
            let snap = {
                let mut map = self.blocks.lock();
                let store = map.entry(id).or_insert_with(|| pre.unwrap_or_else(blocks::BlockStore::empty));
                // Epoch bump + fresh token + hooks_live reset (P5).
                store.rotate(token);
                store.close_dangling(abs, now_ms());
                (!store.recs.is_empty() || store.epoch > 1).then(|| store.snapshot())
            };
            if let Some(s) = snap {
                s.save(id);
            }
        }
        let Some((built_at, alt_fix, seam)) = seam else { return };
        let Ok(journal) = self.journal(id) else { return };
        let (new_base, note) = {
            let mut j = journal.lock();
            // The alt closure was computed from the tail as it stood at
            // `built_at`; appended after anything else it would close a
            // region that is no longer the tail's — then the seam alone.
            let (bytes, note) = if alt_fix.is_empty() {
                (seam, None)
            } else if j.absolute_len() == built_at {
                let n = alt_fix.len();
                let mut fixed = alt_fix;
                fixed.extend_from_slice(&seam);
                (fixed, Some(format!("closing dead alt-screen region in journal (+{n} bytes frame preserve)")))
            } else {
                (seam, Some("the journal moved since the restore preface was built — its alt-screen closure is not appended".to_string()))
            };
            (j.append(&bytes), note)
        };
        if let Some(note) = note {
            log::info!("terminal {id}: {note}");
        }
        if let Some(base) = new_base {
            self.on_journal_compact(id, base);
        }
    }

    /// TEST ONLY: `launch_with`, not a ladder attempt, allowed to wait out
    /// a retirement (production enters through `probe_aware_launch`).
    #[cfg(test)]
    fn launch(self: &Arc<Self>, id: Uuid) -> LaunchOutcome {
        self.launch_with(id, None, true)
    }

    /// Spawn (or resume) a terminal's process. Appends a restore marker if the
    /// journal already has history.
    /// M2: what happened is RETURNED, never inferred afterwards from state
    /// (a fast exit is finalized on its own thread and may already have set
    /// the terminal Dead — and stopped its ladder — by the time this
    /// returns).
    /// R10: as reconnect attempt `rung` when it is one (its spawn is
    /// bound to that rung before its exit can be finalized: only THAT
    /// spawn's exit may advance or stop the ladder). `wait`: whether
    /// this thread may wait out a retirement of the terminal's previous
    /// exit (false on a connection thread: `Retiring` comes back instead).
    pub(super) fn launch_with(self: &Arc<Self>, id: Uuid, rung: Option<reconnect::Rung>, wait: bool) -> LaunchOutcome {
        // Coalesce concurrent launches (see `Core::launching`): the loser
        // returns immediately; the winner's Snapshot broadcast updates
        // everyone once the spawn lands.
        let Some(_launch_guard) = LaunchGuard::try_begin(&self.launching, id) else {
            log::info!("launch({id}) coalesced: another launch is in flight");
            return LaunchOutcome::Coalesced;
        };
        #[cfg(test)]
        testpoint::hit_for("launch-claimed", id);
        // N5 / R10: admission — the `Dead` read FIRST, then the lifecycle
        // (see `Life`): an exit still being retired finishes first, and the
        // state it leaves is read again.
        let deadline = wait.then(|| Instant::now() + admit_max(id));
        let mut meta = loop {
            let meta = {
                let state = self.state.lock();
                match state.terminal(id) {
                    Some(t) if t.status == TermStatus::Dead => t.clone(),
                    _ => return LaunchOutcome::NotLaunched,
                }
            };
            match admit_launch(id, deadline) {
                Admit::Clear(_after) => {
                    #[cfg(test)]
                    testpoint::hit_gen("launch-admitted", id, _after);
                    #[cfg(test)]
                    testpoint::hit_for("launch-past-retirement", id);
                    // R11 (Astra 7): a ladder attempt's launch carries its
                    // rung's RESERVATION — revalidated now (a launch queued
                    // behind a retirement may have outlived a Cancel, a
                    // sleep, a deletion of its ladder) and bound at
                    // publication. A ladder never wakes a sleeping terminal.
                    if let Some(r) = rung {
                        if meta.asleep || !self.rung_reserved(id, r) {
                            log::info!("launch({id}) of reconnect attempt {} dropped: its reservation was revoked while it was queued", r.attempt());
                            return LaunchOutcome::NotLaunched;
                        }
                    }
                    break meta;
                }
                Admit::Waited => continue,
                Admit::Busy => return LaunchOutcome::Retiring,
                Admit::TimedOut => {
                    log::warn!(
                        "launch({id}) refused: the previous spawn's exit is still being retired after {:?}",
                        admit_max(id)
                    );
                    return LaunchOutcome::RetireTimedOut;
                }
            }
        };
        // Claude session-id RE-PIN (wake/restore): a `--resume` FORKS in some
        // claude versions and `/clear` rotates the id — the pinned one then
        // replays a frozen fork point ("does not resume properly"). If the
        // previous run's window shows the pinned transcript went untouched
        // while exactly ONE new session jsonl was born, that one is this
        // terminal's live conversation: re-pin to it. Abstains (never
        // guesses) without a window, with an actively-written pinned file,
        // or with ≠1 candidates.
        if let TermKind::Claude {
            session_id,
            extra_args,
        } = meta.kind.clone()
        {
            let window = self.spawn_times.lock().get(&id).copied();
            if let Some((spawn_ms, exit_ms)) = window {
                let end_ms = exit_ms.unwrap_or_else(now_ms);
                if let Some(new_id) =
                    tracker::claude_repin_candidate(&meta.cwd, session_id, spawn_ms, end_ms)
                {
                    log::info!(
                        "terminal {id}: claude session id re-pinned {session_id} -> {new_id} (rotated during the previous run)"
                    );
                    meta.kind = TermKind::Claude {
                        session_id: new_id,
                        extra_args,
                    };
                    let mut state = self.state.lock();
                    if let Some(t) = state.terminal_mut(id) {
                        t.kind = meta.kind.clone();
                        let save = self.state_snapshot(&state);
                        drop(state);
                        self.write_state(Some(save), "claude session re-pin");
                    }
                }
            }
        }
        // Clamped like C2D::Resize: a state.json written by an older build
        // could hold arbitrary u16s, and these go straight into a grid alloc.
        let (cols, rows) = if meta.last_cols >= 2 && meta.last_rows >= 2 {
            (meta.last_cols.clamp(2, 1000), meta.last_rows.clamp(2, 1000))
        } else {
            (session::DEFAULT_COLS, session::DEFAULT_ROWS)
        };

        // Build the spawn plan. Shell/Custom terminals resume where their tree
        // last was; a confidently-tracked inner CLI (claude) is re-launched via
        // a direct powershell -Command — or, for WSL shells, a restore
        // trailing baked into the fresh rcfile (never keystroke injection).
        // Claude-kind terminals keep their stronger pinned-id path untouched.
        //
        // `hooked`: this spawn injects the block-hook bootstrap — a plain
        // PowerShell shell or WSL-bash shell (spawn() injects it per family),
        // a cmd shell (PROMPT env, P6b — pre/9;9/133 hooks only, no exec),
        // an ssh shell with remote_hooks on (one-shot remote rc, P6c), or the
        // powershell restore wrapper below (baked into its -Command). All
        // other programs (opted-out ssh, claude, non-pwsh Custom,
        // prompt-clobbering shells) run in degraded mode: no hooks, zero
        // block records — they render exactly as today.
        let family = crate::state::shell_family(&meta.kind, &meta.program, &meta.args);
        let is_wsl = matches!(family, crate::state::ShellFamily::WslShell { .. });
        let is_cmd = matches!(family, crate::state::ShellFamily::Cmd);
        // P6c: remote hooks are a per-terminal opt-in defaulting ON
        // (ShellCfg.remote_hooks; None = the serde default = on).
        let is_ssh = matches!(family, crate::state::ShellFamily::Ssh { .. });
        let ssh_hooks = is_ssh
            && meta
                .shell_cfg
                .as_ref()
                .is_none_or(|c| c.remote_hooks);
        let mut hooked = ssh_hooks
            || matches!(
                family,
                crate::state::ShellFamily::Pwsh
                    | crate::state::ShellFamily::WslShell { .. }
                    | crate::state::ShellFamily::Cmd
            );
        // Remote CLI-resume seam (remote-cli-resume-spec §6.1): for an ssh
        // shell with a tracked inner CLI, run the correlate leg (M3/M4 — a
        // bounded read-only sftp listing diffed against the M0 sidecar) or
        // the M5 re-pin belt BEFORE the inner_cli match below. On Correlated
        // it mutates + persists meta.inner_cli and the ordinary Explicit/
        // Correlated restore path takes over byte-identically; on definitive
        // ambiguity it clears inner_cli and returns the §6.4 candidates text
        // (pushed into the preface after spawn). We run this before the
        // meta.kind gate check inside — it self-gates on family/inner_cli.
        let probe_notice: Option<String> = if matches!(meta.kind, TermKind::Shell | TermKind::Custom)
        {
            remote_probe::upgrade_before_launch(self, id, &mut meta)
        } else {
            None
        };
        let mut spawn_meta = meta.clone();
        let mut ambiguous_adapter: Option<String> = None;
        // WSL/ssh inner-CLI resume rides the rcfile tail (§7.4), built below
        // and handed to the rcfile writer at the rotation site.
        let mut bash_trailing: Option<String> = None;
        if matches!(meta.kind, TermKind::Shell | TermKind::Custom) {
            // live_cwd validity is namespace-aware (§4): a POSIX cwd is
            // trusted verbatim — `.is_dir()` on "/tmp" resolves against the
            // daemon's own drive on Windows, and a stale remote dir simply
            // makes the shell start in $HOME with cd's error visible.
            let base_cwd = match crate::state::path_namespace(&family) {
                crate::state::PathNamespace::Win => meta
                    .live_cwd
                    .clone()
                    .filter(|p| p.is_dir())
                    .unwrap_or_else(|| meta.cwd.clone()),
                crate::state::PathNamespace::Posix => meta
                    .live_cwd
                    .clone()
                    .unwrap_or_else(|| meta.cwd.clone()),
            };
            // Adapter-generic: any confidently-tracked CLI whose registry entry
            // can produce a resume command gets relaunched in place (claude,
            // codex, copilot, qwen, goose, …). Ambiguity is surfaced, never
            // guessed. F1 (I1): `cli_wants_resume` additionally excludes a
            // nested-tagged identity from BOTH arms — it falls through to
            // the plain-shell arm (cd-only trailing) and the honest
            // re-establish preface below; auto-resuming it would run as the
            // ssh login user against the nested account's session store
            // (wrong-user hazard, investigation §2c).
            match &meta.inner_cli {
                Some(cli) if tracker::cli_wants_resume(cli) => {
                    match tracker::restore_trailing(&cli.adapter, cli.resume_token.as_deref()) {
                        Some(resume_cmd) if is_wsl => {
                            // §7.4 WslShell row: same wsl argv with the
                            // cd+resume appended to the freshly-rotated
                            // rcfile. The CLI runs, and on exit the user is
                            // at a hooked prompt (pwsh -NoExit parity). The
                            // cli cwd is POSIX-verbatim (hook-tracked).
                            let cli_cwd = cli.cwd.to_string_lossy();
                            bash_trailing = bootstrap::bash_restore_trailing(&cli_cwd, &resume_cmd)
                                .or_else(|| {
                                    // Unquotable resume (never true for
                                    // registry adapters): degrade to cd-only.
                                    log::warn!(
                                        "terminal {id}: resume command not embeddable; restoring shell only"
                                    );
                                    None
                                });
                            spawn_meta.cwd = base_cwd;
                        }
                        Some(resume_cmd) if is_ssh => {
                            // §7.4 Ssh row: cd (best-effort — the remote dir
                            // may be gone; the shell must still come up
                            // hooked) + resume baked into the one-shot rc,
                            // announced through a real exec hook so the
                            // resumed CLI gets a block and inner_cli clears
                            // when it closes. The cli cwd is remote-POSIX
                            // verbatim (hook-tracked).
                            let cli_cwd = cli.cwd.to_string_lossy();
                            bash_trailing =
                                bootstrap::ssh_restore_trailing(&cli_cwd, &resume_cmd).or_else(
                                    || {
                                        log::warn!(
                                            "terminal {id}: resume command not embeddable; restoring shell only"
                                        );
                                        Some(bootstrap::ssh_cd_trailing(&cli_cwd))
                                    },
                                );
                            spawn_meta.cwd = base_cwd;
                        }
                        Some(resume_cmd) if is_cmd => {
                            // §7.4 Cmd row: `cmd.exe /K <resume>` spawned in
                            // the CLI's cwd (CommandBuilder.cwd — no `cd /d`
                            // quoting gymnastics needed) with the PROMPT env
                            // re-injected per family by spawn(): the CLI
                            // runs, and on exit the user lands at a hooked
                            // cmd prompt (pwsh -NoExit parity). kind stays
                            // Shell and the program stays cmd.exe so the
                            // family classifier still says Cmd (args are
                            // ignored for cmd — only wsl argv shapes gate).
                            let cli_cwd = if cli.cwd.is_dir() {
                                cli.cwd.clone()
                            } else {
                                base_cwd.clone()
                            };
                            spawn_meta.args = vec!["/K".into(), resume_cmd];
                            spawn_meta.cwd = cli_cwd;
                        }
                        Some(resume_cmd) => {
                            let cli_cwd = if cli.cwd.is_dir() {
                                cli.cwd.clone()
                            } else {
                                base_cwd.clone()
                            };
                            spawn_meta.kind = TermKind::Custom; // wrapper baked into the script
                            spawn_meta.program = resume_host_program(&family, &meta.program);
                            spawn_meta.args = session::powershell_restore_command(
                                Some(&bootstrap::script_path(id)),
                                Some(&cli_cwd),
                                Some(&resume_cmd),
                            );
                            spawn_meta.cwd = cli_cwd;
                            hooked = true; // bootstrap baked into the -Command
                        }
                        None => spawn_meta.cwd = base_cwd,
                    }
                }
                Some(cli) if matches!(cli.confidence, CliConfidence::Ambiguous) && !cli.nested => {
                    spawn_meta.cwd = base_cwd;
                    ambiguous_adapter = Some(cli.adapter.clone());
                }
                _ => spawn_meta.cwd = base_cwd,
            }
            // P6c §8: a plain ssh restore lands in the tracked remote cwd via
            // a best-effort cd baked into the one-shot rc (ssh has no --cd
            // transport). Only a posix-absolute cwd qualifies — the first
            // spawn's Windows-side meta.cwd means "remote default $HOME", so
            // no cd is emitted at all; a stale remote dir prints cd's own
            // error and the shell still comes up hooked (honest).
            if is_ssh && bash_trailing.is_none() {
                let cwd = spawn_meta.cwd.to_string_lossy();
                if cwd.starts_with('/') {
                    bash_trailing = Some(bootstrap::ssh_cd_trailing(&cwd));
                }
            }
        }
        // F1 (I2/I4): a terminal that had a nested-shell chain restores
        // SHELL-ONLY (the arms above never composed a resume for it) but
        // never silently — the honest re-establish preface is printed after
        // spawn. Keyed on the persisted breadcrumb: a bare chain without an
        // attributed identity still notices (variant C); a nested identity
        // without its chain (not producible) would stay quiet.
        //
        // F2 (ssh-reestablish): when this spawn is HOOKED and the terminal
        // opted in (default ON), the recorded chain commands are auto-typed
        // once the hooked prompt settles — the preface then says so (the
        // "auto" variants) and keeps the inner-CLI resume hint (the CLI is
        // never auto-resumed across the boundary, I1 unchanged). The
        // credential-abort/quiescence gates live in reestablish.rs.
        let reestablish_steps: Vec<String> = meta
            .nested_chain
            .as_ref()
            .map(|c| c.cmds.clone())
            .unwrap_or_default();
        let auto_reestablish = reestablish::reestablish_should_arm(
            !reestablish_steps.is_empty(),
            hooked,
            meta.shell_cfg.as_ref().is_none_or(|c| c.auto_reestablish),
        );
        // Nested-cli-resume: the final auto-typed resume step — composed
        // ONLY from a complete breadcrumb (nested identity + safe concrete
        // token + beacon-witnessed cli_cwd; never a guess) and armed ONLY
        // when the chain re-establish itself arms (one opt-out switch for
        // the whole sequence). The engine types it strictly after the
        // chain's last command confirmed (reestablish.rs Done edge — inside
        // the re-established nested shell, resolving the spec-I1
        // wrong-session-store concern); the launch-time restore arms above
        // keep refusing nested identities (`cli_wants_resume`) unchanged.
        let nested_step: Option<(tracker::NestedFinalStep, String)> = if auto_reestablish {
            meta.nested_chain.as_ref().and_then(|chain| {
                let cli = meta.inner_cli.as_ref().filter(|c| c.nested)?;
                let step = tracker::nested_resume_step(chain, Some(cli))?;
                let hint = tracker::nested_resume_abort_hint(&cli.adapter, &step);
                Some((step, hint))
            })
        } else {
            None
        };
        let nested_resume: Option<(String, String)> = nested_step
            .as_ref()
            .map(|(step, hint)| (step.cmd.clone(), hint.clone()));
        let nested_notice: Option<String> = meta.nested_chain.as_ref().map(|chain| {
            // Say what was actually DECIDED (the pre-fix line claimed
            // "shell-only restore" unconditionally — even on the very
            // restores that were about to auto-resume the inner CLI).
            match (&nested_resume, auto_reestablish) {
                (Some((step, _)), _) => log::info!(
                    "terminal {id}: nested-shell breadcrumb present — re-establishing the chain, then resuming the inner CLI ({step})"
                ),
                (None, true) => log::info!(
                    "terminal {id}: nested-shell breadcrumb present — re-establishing the chain; shell-only (no complete inner-CLI identity to resume)"
                ),
                (None, false) => log::info!(
                    "terminal {id}: nested-shell breadcrumb present — shell-only restore (auto re-establish is off for this terminal)"
                ),
            }
            tracker::nested_restore_notice(
                chain,
                meta.inner_cli.as_ref().filter(|c| c.nested),
                auto_reestablish,
                nested_step.as_ref().map(|(step, _)| step),
            )
        });

        // Journal Blocks spawn rotation: mint a fresh hook token, regenerate
        // the bootstrap file, bump the store's epoch, and close any block the
        // previous session left open (exit=None — it never reported one).
        // Only hooked spawns rotate; degraded-mode terminals keep no store
        // state and no sidecar.
        // remote-persistence: is this an ssh spawn inside a session holder?
        // (May deliver the holder first — a launch that must is routed to
        // the probe-launch worker by `delivery_due`.) The journal length
        // before this launch's seam is the splice point of last resort.
        let mut held_plan = if is_ssh && ssh_hooks {
            self.persist_plan(id, &meta)
        } else {
            None
        };
        // TEST ONLY: a local terminal spawned as if held (its publication
        // gate, its held runtime), without a host.
        #[cfg(test)]
        if held_plan.is_none() && TEST_FAKE_HELD.lock().contains(&id) {
            held_plan = Some(persist::test_plan(id));
        }
        let launch_off = self
            .journal(id)
            .map(|j| j.lock().absolute_len())
            .unwrap_or(0);
        // R12 (CD-1): what this launch rewrites in the terminal's world is
        // STAGED and committed only once the spawn is published — the
        // unheld block-store rotation `(token, abs)` and the journal seam
        // (below). A launch that gives its spawn up (a revoked reconnect
        // reservation, a deleted terminal, a failed spawn) has then changed
        // nothing but bootstrap files of its own token. R11 rotated, appended
        // the seam and unsubscribed every attached client BEFORE spawning,
        // and its revoked-reservation return undid none of it.
        let mut rotation: Option<(String, u64)> = None;
        let bootstrap_path = if hooked {
            // A held spawn's token was decided (and recorded) by its plan.
            let token = held_plan.as_ref().map(|p| p.rc_token.clone()).unwrap_or_else(bootstrap::mint_token);
            let write_result = if is_wsl {
                // v0.1.2 WSL welcome banner: fresh creates print the motd
                // when the creating surface opted in at create time
                // (ShellCfg.wsl_motd — the GUI stamps its Settings pref;
                // ctl/probe creates default off). Restores/relaunches
                // (launched_once) NEVER show it — and must never CONSUME the
                // distro's once-a-day stamp either, so they pre-set
                // MOTD_SHOWN instead of running the stock login chain bare.
                let motd = if meta.launched_once {
                    bootstrap::WslMotd::Restore
                } else if meta.shell_cfg.as_ref().is_some_and(|c| c.wsl_motd) {
                    bootstrap::WslMotd::Banner
                } else {
                    bootstrap::WslMotd::Stock
                };
                bootstrap::write_bashrc(id, &token, bash_trailing.as_deref(), motd)
            } else if is_ssh {
                bootstrap::write_bashrc_remote(id, &token, bash_trailing.as_deref())
            } else if is_cmd {
                bootstrap::write_cmd_prompt(id, &token)
            } else {
                // Banner-visibility fix: `-Command` suppresses PowerShell's
                // logo, so the bootstrap reproduces it (top of the script)
                // on the FIRST-EVER spawn only, unless the terminal's own
                // args say -NoLogo. Respawns/restores (launched_once — the
                // same flag that gates the seam + journal replay below)
                // NEVER reprint it: the replayed scrollback already carries
                // the first launch's banner, and a fresh copy under the seam
                // broke the continuous-terminal illusion on every daemon
                // restart (respawn-banner field bug; pwsh mirror of the
                // WslMotd::Restore rule above). Checked on the PERSISTED
                // meta args (the user's), not spawn_meta's synthesized tail.
                bootstrap::write_script(
                    id,
                    &token,
                    bootstrap::pwsh_banner_for_spawn(!meta.launched_once, &meta.args),
                )
            };
            let path = match write_result {
                Ok(p) => Some(p),
                Err(e) => {
                    // pwsh spawns fall back to the inline prompt wrapper
                    // (cwd tracking survives, blocks don't); WSL spawns
                    // degrade to plain `bash -i` (spawn()'s guard); cmd
                    // spawns degrade to no PROMPT env (hookless, working);
                    // ssh spawns degrade to plain `ssh <args> <host>`; the
                    // restore wrapper's dot-source will error once and
                    // continue.
                    log::error!("bootstrap script write failed for {id}: {e}");
                    None
                }
            };
            // Absolute offset for the dangling close, read before the seam
            // append below so it stays inside the dead session's bytes.
            let abs = self
                .journal(id)
                .map(|j| j.lock().absolute_len())
                .unwrap_or(0);
            if let Some(p) = held_plan.as_mut() {
                // remote-persistence: the shells inside a surviving holder
                // still carry the OLD token, and claude's block is still
                // running — so the rotation (and the dangling close) is
                // STAGED: it commits only if a fresh shell actually speaks.
                p.staged.rotation = Some((token, abs));
            } else {
                // R12 (CD-1): STAGED until the spawn is published (a launch
                // that gives its spawn up — a revoked reconnect
                // reservation — leaves the store exactly as it was). The
                // spawn's ingest is gated until then, so its first hook
                // still finds the new token.
                rotation = Some((token, abs));
            }
            path
        } else {
            None
        };

        // Suspend attached clients for this id during the world-rewrite; live
        // fanout would hit their stale pre-restore grids. R12 (CD-1): held
        // by a guard that subscribes them again on EVERY way out that does
        // not resync them (a spawn given up, a failed spawn, an unwind) —
        // R11's revoked-reservation return left every attached GUI deaf to
        // the terminal until it reconnected.
        let mut suspended = Suspension::begin(self, id);
        #[cfg(test)]
        testpoint::hit_for("launch-suspended", id);
        let mut preface = serialize::Preface::default();
        // R12 (CD-1): the journal seam — `(the journal length it was built
        // against, alt-closure fix + seam bytes)` — appended when the
        // spawn's ingest may run (`commit_launch_world`).
        let mut staged_seam: Option<(u64, Vec<u8>, Vec<u8>)> = None;
        if meta.launched_once {
            // Journal-only seam: a concealed sentinel + pad + home separates
            // this session's raw stream from the previous one so a future
            // scratch-parse (the preface build below) can't let absolute
            // cursor moves interleave sessions. NOTHING here touches the
            // mirror Term or clients — the mirror mirrors conhost exactly.
            let fast_exits = *self.fast_exits.lock().get(&id).unwrap_or(&0);
            let marker = format!("\r\n\x1b[8m{}\x1b[28m", serialize::SEAM_SENTINEL);
            let mut seam: Vec<u8> = marker.into_bytes();
            seam.extend(std::iter::repeat_n(b"\r\n".as_slice(), rows as usize).flatten());
            seam.extend_from_slice(b"\x1b[H");
            if let Ok(journal) = self.journal(id) {
                // R12: the tail and the length it ends at, one hold; the
                // preface is built with the journal released.
                let (tail, built_at) = {
                    let j = journal.lock();
                    (j.tail(), j.absolute_len())
                };
                // Older sessions' content, pre-rendered (seams erased) for
                // attach-time prepending — built BEFORE the seam append so a
                // dead-in-alt tail's closure fix (`?1049l` + the killed
                // frame re-printed as scrollback) can be journaled AHEAD of
                // the seam: future re-parses then see a properly closed alt
                // region as real bytes (the "sleeping claude wipes the
                // history" fix — an unexited alt ENTER used to swallow every
                // later session into the frozen alt grid).
                let pre_t0 = perf::on().then(Instant::now);
                let (p, alt_fix) = serialize::preface_with_alt_fix(&tail, cols, rows);
                preface = p;
                // Respawn-seam continuity (respawn-banner fix, second half):
                // when the dead session provably ended at an EMPTY prompt
                // (hook byte truth — last 133;B followed by nothing visible),
                // drop its trailing bare prompt line from the preface NOW,
                // at build time. The attach-time dangling matcher only fires
                // once the new shell's first prompt is in the mirror, and
                // the GUI's boot attach beats a cold pwsh's first prompt by
                // seconds — so the dead `PS C:\>` rode every boot replay and
                // stacked above the composer (field screenshots, pre- AND
                // post-banner-fix). Journal untouched; typed-but-unrun text
                // after the prompt fails the byte test and keeps everything.
                // final-c: or by rendered proof — the final line renders
                // exactly the last prompt (a resize repaint after it defeats
                // the byte test; banner-back's stale `PS …>` row).
                if serialize::tail_ends_at_bare_prompt(&tail)
                    || serialize::tail_last_prompt_text(&tail)
                        .is_some_and(|p| preface.ends_at_prompt(&p))
                {
                    preface.truncate_trailing_prompt();
                }
                if let Some(t0) = pre_t0 {
                    log::info!(
                        "[perf] preface_from_raw id={id} tail_bytes={} us={}",
                        tail.len(),
                        t0.elapsed().as_micros()
                    );
                }
                // R12 (CD-1): staged, appended at publication — never by a
                // launch that gives its spawn up.
                staged_seam = Some((built_at, alt_fix, seam));
            }
            if fast_exits >= 2 {
                preface.push_info_line(&format!(
                    "── exited immediately {fast_exits}× — check the command ──"
                ));
            }
        }
        // remote-persistence: the held runtime is installed BEFORE the spawn —
        // the holder's first verb (`hauth`) must find it, however fast the
        // link is. A failed spawn removes it again.
        // R12 (CD-1): with the epoch it was installed under — a launch that
        // gives the spawn up removes exactly that runtime.
        let (held_spawn, held_epoch, held_mode) = match held_plan.take() {
            Some(plan) => {
                let spawn = plan.spawn.clone();
                let mode = persist::held_mode_of(&plan);
                let epoch = self.persist_install(id, 0, plan, launch_off);
                (Some(spawn), Some(epoch), mode)
            }
            None => (None, None, bootstrap::HeldMode::Create),
        };
        // R12 (CD-1): a spawn that publication may still GIVE UP while its
        // terminal lives — a reconnect attempt (its reservation can be
        // revoked) — is ingested only once published, like a held one: the
        // world it would rewrite stays staged until then, and nothing it
        // wrote is ever journaled, hooked or parsed into a terminal it was
        // never published to. Every other spawn is ingested from the start
        // (a ConPTY child waits on its console's startup reply, which only
        // the ingest gives) — its staged world is committed now, before it
        // can write a byte.
        let gated = held_spawn.is_some() || rung.is_some();
        if !gated {
            self.commit_launch_world(id, staged_seam.take(), rotation.take());
        }
        let spawned = session::spawn_with(
            self.clone(),
            &spawn_meta,
            cols,
            rows,
            preface,
            session::SpawnIo { bootstrap: bootstrap_path.as_deref(), held: held_spawn.as_ref(), held_mode, gate_ingest: gated },
        );
        if let (Err(_), Some(epoch)) = (&spawned, held_epoch) {
            self.persist_uninstall_launch(id, epoch);
        }
        let outcome = match spawned {
            Ok(s) => {
                // This spawn's generation and publish gate, read before the
                // session is published: a child that exits at once is
                // removed from the map by on_exit, and a lookup after the
                // insert would then miss — leaving the ingest (and that
                // exit's drain barrier) waiting out the gate's timeout.
                let spawned_gen = s.gen;
                let spawned_gate = s.publish_gate.clone();
                let exit_gate = s.exit_gate.clone();
                // J8: every path out of here resolves both gates — an early
                // return or an unwind cancels them (finalizing any exit
                // reported meanwhile).
                let mut gate_guard = session::GateGuard {
                    core: self.clone(),
                    id,
                    gen: spawned_gen,
                    gates: std::iter::once(exit_gate.clone()).chain(spawned_gate.clone()).collect(),
                };
                // The terminal may have been deleted while the process spawned;
                // if so, kill what we just started instead of resurrecting it.
                #[cfg(test)]
                testpoint::hit_for("launch-spawned", id);
                let save = {
                let mut state = self.state.lock();
                let save;
                // R11 (Astra 7): a ladder attempt publishes only while its
                // rung's reservation stands — the spawn is bound to the rung
                // HERE, in the same `state` hold that publishes Running (the
                // map a leaf under it), so a Cancel or a sleep is either seen
                // (nothing published, nothing woken: the spawn is killed) or
                // lands after (an in-flight attempt, cancelled as such). The
                // hook window starts at this bind. R10 published first,
                // cleared `asleep`, then ignored a failed bind.
                // (R12 CD-6: judged here, logged after the hold.)
                let revoked;
                let target = match state.terminal_mut(id) {
                    Some(t) if rung.is_some_and(|r| t.asleep || !self.bind_reconnect_spawn(id, r, spawned_gen)) => {
                        revoked = true;
                        None
                    }
                    other => {
                        revoked = false;
                        other
                    }
                };
                match target {
                    Some(t) => {
                        t.status = TermStatus::Running;
                        t.launched_once = true;
                        // SLEEP S3: waking IS launching — clear the flag in
                        // the SAME mutate that sets Running, so (Running,
                        // asleep) can never be produced by a wake and every
                        // wake spelling (Ctl Wake, GUI Restore/↻, tc
                        // restart, folder wake) shares the one clear-point.
                        t.asleep = false;
                        // r3-09: running again — a later service restart
                        // restores it (the same one clear-point).
                        t.stays_exited_ms = None;
                        // Persist the hooked verdict so a client's very first
                        // attach already knows to reserve the composer strip
                        // (kills the 49↔52 boot resize flip — the epoch used
                        // to arrive only with the Blocks sync, one drain too
                        // late for the attach-at-size announcement).
                        t.hooked = hooked;
                        // The size this PTY actually spawned at is
                        // authoritative until a client resizes: write it back
                        // when meta was unknown, so a Snapshot can never
                        // advertise an unknown grid for a RUNNING session.
                        // (An unknown left the GUI's attach at the 160×42
                        // default, yanking a live PTY to it on every boot —
                        // the conhost repaint-storm / Bug-B raw material.)
                        if t.last_cols < 2 || t.last_rows < 2 {
                            t.last_cols = cols;
                            t.last_rows = rows;
                        }
                        // K13: the desired grid's mirror, written with it.
                        self.size_want.lock().insert(id, (t.last_cols, t.last_rows));
                        // A Resize can land while the process is spawning: its
                        // session lookup misses (nothing in the map yet), so
                        // only state was updated. state is authoritative — it
                        // is applied to the fresh PTY+Term right after the
                        // session is published (`apply_state_size`, J15:
                        // never a ConPTY call under the global state lock).
                        // K8: serialized here, written once the state
                        // lock is released (below).
                        save = self.state_snapshot(&state);
                        // Fresh spawn window (claude re-pin evidence base).
                        self.spawn_times.lock().insert(id, (now_ms(), None));
                        // F1: the runtime nested-episode marker belongs to
                        // the DEAD spawn — the fresh session must not accept
                        // beacons (or D2 appends) against it. The persisted
                        // breadcrumb stays until the first token-checked pre
                        // (it already fed the preface above).
                        self.nested_open.lock().remove(&id);
                        self.sessions.lock().insert(id, s);
                        #[cfg(test)]
                        testpoint::hit_for("publish", id);
                        // K7: in the map, but NOT yet published — an exit
                        // reported from here on is recorded, never finalized
                        // until launch has finished staging (below).
                    }
                    None => {
                        drop(state);
                        if revoked {
                            log::info!("launch({id}): reconnect attempt's reservation was revoked before publication — its spawn is ended");
                        } else {
                            log::info!("launch({id}): the terminal was deleted while it spawned — its spawn is ended");
                        }
                        // R12 (CD-1): the spawn was never published, so
                        // nothing of it is finalized — exactly
                        // `SpawnGuard`'s give-up (Neon 1 F1, Neon 2 N11-1,
                        // Astra 7). Its exit is CLAIMED first: no reporter
                        // (its waiter after the kill, a reader or ingest
                        // panic) and no gate resolution can then run
                        // `on_exit` for it — R11 let that teardown close a
                        // living terminal's open blocks and CLI key, end its
                        // held runtime and broadcast `Exited`, and stamped
                        // an expected exit BY ID that the next spawn's death
                        // consumed (its ladder suppressed). Nothing this
                        // launch staged was committed (a gated spawn's seam
                        // and rotation wait for publication), the suspended
                        // clients are subscribed again as this returns
                        // (`Suspension`), and what it installed is removed
                        // by identity.
                        let _ = session::claim_exit(id, spawned_gen);
                        #[cfg(test)]
                        testpoint::hit_for("launch-gave-up", id);
                        // Every gate resolves Cancelled (the ingest drains,
                        // deciding nothing, and ends) — after the claim, so
                        // an exit reported before or after finalizes
                        // nothing — and before the kill, so the kill's own
                        // exit report is never left deferred.
                        for g in gate_guard.gates.drain(..) {
                            session::resolve_gate(&g, session::Publication::Cancelled);
                        }
                        let mut s = s;
                        let _ = s.killer.kill();
                        // K7: the held runtime this launch installed goes
                        // with it (no successor may match its gen 0).
                        if let Some(epoch) = held_epoch {
                            self.persist_uninstall_launch(id, epoch);
                        }
                        return LaunchOutcome::NotLaunched;
                    }
                }
                save
                };
                // SLEEP freeze-frame: waking IS launching — the frame
                // sidecar dies in the SAME success path that clears the
                // asleep flag (a failed spawn keeps both, so the view stays
                // honest). The successor TUI repaints from scratch; v1
                // accepts the brief blank. K14: a file removal, so after the
                // state lock is released.
                frame::remove(id);
                if let Err(e) = save.write() {
                    self.report_error(&format!("failed to save state: {e}"));
                    self.state_save.mark();
                }
                // R10: a reconnect attempt's spawn was bound to its rung
                // BEFORE its exit can be finalized (the exit gate is still
                // pending) — R11: in the publication hold above.
                // K7: an exit already reported (the child died at once) is
                // checked BEFORE anything is applied to the session: nothing
                // fresh is staged into a dead one. The exit is published and
                // finalized off this thread.
                // R10: a HELD spawn's ingest is nevertheless PUBLISHED (its
                // runtime bound to this generation, nothing staged): what
                // the child wrote before it died is ingested — holder
                // verdicts (`hexit`/`hkick`/`hattach`), notes, diagnostics —
                // before the exit's drain barrier lets `on_exit` classify it.
                // The pipe lane's child can write before publication (no
                // console waits on a startup reply there); R9 cancelled the
                // ingest, which discarded a real `hexit`, and a watching
                // ladder retried a session that had ended on purpose.
                // M2: never an early return here — the suspended clients are
                // re-synced and the snapshot broadcast below either way (R7
                // returned, leaving every attached GUI detached for good).
                // R12 (CD-1): a gated spawn's staged world rewrite is
                // committed only now that it is published (its ingest still
                // waits: the seam precedes its first byte, its first hook
                // finds the rotated token). (An ungated one's was committed
                // before it spawned: nothing is left to commit.)
                self.commit_launch_world(id, staged_seam.take(), rotation.take());
                let early_exit = session::gate_deferred(&exit_gate);
                if early_exit {
                    if held_spawn.is_some() {
                        self.persist_after_spawn(id, spawned_gen, None, Vec::new());
                    }
                    if let Some(g) = &spawned_gate {
                        session::resolve_gate(g, session::Publication::Published);
                    }
                }
                if !early_exit {
                    // J15: the size state holds (a Resize may have landed while
                    // the process spawned) — applied with no global lock held.
                    self.apply_state_size(id, (cols, rows));
                    // remote-persistence: a held spawn STAGES every fresh-shell
                    // side effect below — the re-establish notice, F2's chain
                    // auto-typing, the ambiguous/probe lines. They apply,
                    // verbatim, only if the holder reports a NEW session (or the
                    // plain shell speaks because the holder was missing); a
                    // REATTACH drops them: typing `sudo su` into a running claude
                    // would be the bug.
                    let mut notices: Vec<String> = Vec::new();
                    if let Some(text) = &nested_notice {
                        // F1 (I4): the honest re-establish line — preface-space
                        // like the ambiguous line below (mutually exclusive with
                        // it by composition: a nested identity never reaches the
                        // ambiguous arm), never the mirror/PTY stream, never
                        // keystrokes (the F2 auto-typing lane is gated + armed
                        // separately below and types only the recorded chain).
                        notices.push(text.clone());
                    }
                    if let Some(adapter) = &ambiguous_adapter {
                        // A CLI session was running here but its identity was
                        // ambiguous; never guess — tell the user how to resume.
                        // Preface-space (not the mirror/PTY stream): informational
                        // lines must never shift the mirror's coordinates away
                        // from conhost's. The resync below carries it to clients.
                        notices.push(format!(
                            "── a {adapter} session was running here but its identity was ambiguous; resume it manually (e.g. {adapter} --resume <session-id>) ──"
                        ));
                    }
                    if let Some(text) = &probe_notice {
                        // Remote correlate leg ended definitively ambiguous: the
                        // §6.4 candidates block (up to 5 paste-able resume
                        // commands, newest-first). Preface-space like the line
                        // above; inner_cli was already cleared (DO-NOT 9), so
                        // the generic ambiguous arm can never double-report.
                        notices.push(text.clone());
                    }
                    match held_spawn.is_some() {
                        true => {
                            let f2 = auto_reestablish
                                .then(|| (reestablish_steps.clone(), nested_resume.clone()));
                            self.persist_after_spawn(id, spawned_gen, f2, notices);
                            // Only now may the ingest thread act on holder verbs:
                            // the session is published and its staged fresh-shell
                            // effects are in place (a fast `hattach` must never
                            // find no session to splice or release input into).
                            if let Some(g) = &spawned_gate {
                                session::resolve_gate(g, session::Publication::Published);
                            }
                        }
                        false => {
                            if let Some(s) = self.sessions.lock().get(&id) {
                                let mut preface = s.preface.lock();
                                for text in &notices {
                                    for line in text.lines() {
                                        preface.push_info_line(line);
                                    }
                                }
                            }
                            if auto_reestablish {
                                // F2: arm the chain re-establish — the first token-
                                // checked `pre` (hooked prompt settled) types step 0;
                                // a complete breadcrumb also carries the final
                                // inner-CLI resume step (nested-cli-resume).
                                self.arm_reestablish(id, reestablish_steps.clone(), nested_resume.clone());
                            }
                        }
                    }
                }
                // R12 (CD-1): a gated unheld spawn's (a reconnect attempt's)
                // ingest starts here — the session is published and
                // everything staged for it is in place. (A held spawn's was
                // released above; first resolution wins.)
                if let Some(g) = &spawned_gate {
                    session::resolve_gate(g, session::Publication::Published);
                }
                // K7: published LAST — after the size, the staging and the
                // held ingest's release: an exit reported before this point
                // was recorded and is finalized now, off this thread (its
                // drain wait never runs on a launching connection thread).
                // N3: what the suspended clients' resync needs is captured
                // BEFORE the exit is published: the finalizer's `on_exit`
                // removes the session at once, and a resync that looked it
                // up afterwards skipped every client (left detached for
                // good) — whichever thread won.
                let resync = if suspended.is_empty() {
                    None
                } else {
                    let arcs = self
                        .sessions
                        .lock()
                        .get(&id)
                        .map(|s| (s.term.clone(), s.preface.clone(), s.win32_input.clone()));
                    arcs.zip(self.journal(id).ok())
                };
                #[cfg(test)]
                testpoint::hit_for("exit-publish", id);
                if let Some(code) = session::resolve_gate(&exit_gate, session::Publication::Published) {
                    self.finalize_exit_async(id, spawned_gen, code);
                }
                gate_guard.gates.clear();
                #[cfg(test)]
                testpoint::hit_for("exit-resync", id);
                // r2-06: a client that attached DURING the launch (after the
                // suspension was taken, so it is not in it) was served the
                // PRE-spawn world, and the seam, preface and new spawn
                // that followed reached it as bare Output on that grid,
                // its stream offsets short by the seam: block anchors
                // and covers drifted for good. The GUI's boot attach
                // racing the daemon's boot restore is exactly this.
                // Re-synced like the suspension's own modern clients.
                self.reset_late_attachers(id, &suspended);
                // Re-sync the suspended clients onto the rewritten world:
                // discard-and-replace via Reset + a serialized Replay, ordered
                // against live output by the journal lock (same guarantee as
                // Attach).
                if !suspended.is_empty() {
                    // WIDTH-MISMATCH GARBLE FIX (proto 12): the push below
                    // serializes at the MIRROR's size, blind to each client's
                    // grid — the restored-claude field garble. Proto ≥ 12
                    // clients instead re-attach themselves on Reset: their
                    // C2D::Attach announces the client's REAL grid and the
                    // attach arm resizes ConPTY to it BEFORE serializing, so
                    // the replay is width-correct by contract. They get Reset
                    // ONLY and stay detached until that Attach lands (no live
                    // Output can beat their Replay). Legacy clients keep the
                    // pre-12 push — they never re-attach on Reset and would
                    // otherwise stare at a blank grid forever.
                    let legacy: Vec<Arc<ClientConn>> = suspended
                        .iter()
                        .filter(|c| c.proto < 12)
                        .cloned()
                        .collect();
                    // Hint inputs (proto 7), snapshotted under the journal
                    // lock exactly like Attach's; computed after it drops.
                    let mut hint_job: Option<(Vec<u8>, u64, Vec<u8>)> = None;
                    // N3: a modern client re-attaches itself on Reset (the
                    // attach arm serves a dead terminal's replay too): it
                    // needs nothing of the live session — sent whatever.
                    // R13 (CD-1): only to a client the suspension still
                    // holds — one that detached asked for nothing more.
                    // R14 (CD-1): carrying its desired-subscription
                    // generation, read in the hold that judged it.
                    for c in suspended.iter().filter(|c| c.proto >= 12) {
                        suspended.while_held(self, c, |sub| {
                            if let Some(f) = frame_bytes(&D2C::Reset { id, sub }) {
                                c.enqueue(&f);
                            }
                        });
                    }
                    // R13 (CD-1): the legacy clients actually given back
                    // (those that did not detach meanwhile) — the only ones
                    // the block sync and the hints below go to.
                    let mut resubscribed: Vec<Arc<ClientConn>> = Vec::new();
                    if let Some(((term, preface, win32), journal)) = resync {
                        if !legacy.is_empty() {
                            let j = journal.lock();
                            let mut raw_tail_replay = false;
                            let mut bytes = {
                                let t = term.lock();
                                if serialize::is_alt_screen(&t) {
                                    // R11 (Astra lock table): the mirror is
                                    // released before the journal tail is
                                    // read (a file read under `Session.term`
                                    // stalled this terminal's ingest and
                                    // every serializer). The journal lock,
                                    // still held, keeps the tail and the
                                    // routing one instant.
                                    drop(t);
                                    #[cfg(test)]
                                    testpoint::hit_for("resync-tail-read", id);
                                    // Live alt-screen: a raw journal tail is
                                    // width-honest only at its recorded
                                    // geometry (the restored-claude garble).
                                    // Serialize instead: scratch-parse the
                                    // tail at its own XTWINOPS-reported sizes
                                    // and emit the primary underlay + the
                                    // frozen alt frame — replayable at ANY
                                    // client size (clip semantics). Frame
                                    // overlay ⇒ no hints (rows point into the
                                    // hidden primary grid), like the sleep arm.
                                    raw_tail_replay = true;
                                    serialize::serialize_live_alt(&j.tail(), cols, rows)
                                } else {
                                    serialize::serialize_term(&t, Some(&preface.lock()))
                                }
                            };
                            // Private mode 9001 (win32-input-mode) isn't part
                            // of the mirror's serializable state; re-assert it
                            // so the client's key encoder sees it
                            // (term_backend scans its own bytes for this).
                            if win32.load(Ordering::Relaxed) {
                                bytes.extend_from_slice(b"\x1b[?9001h");
                            }
                            // Same guarantee as Attach: captured under the
                            // journal lock, so live Output resumes exactly
                            // here.
                            let stream_off = j.absolute_len();
                            // ONE shared Replay frame for every legacy client
                            // (borrowed payload — see replay_frame): encodes
                            // the serialized grid once and lets `bytes` MOVE
                            // into the hint job instead of being cloned per
                            // consumer.
                            let rframe = replay_frame(id, &bytes);
                            if !raw_tail_replay {
                                let tail = j.tail();
                                if !tail.is_empty() {
                                    let tail_base = j.absolute_len() - tail.len() as u64;
                                    hint_job = Some((tail, tail_base, bytes));
                                }
                            }
                            for c in &legacy {
                                // R13 (CD-1): subscribed again (and sent
                                // its resync) only while the suspension
                                // still holds it, in the hold that judged
                                // it — R12 re-subscribed a GUI that had
                                // detached during the launch.
                                let given = suspended.give_back(c, |sub| {
                                    if let Some(f) = frame_bytes(&D2C::Reset { id, sub }) {
                                        c.enqueue(&f);
                                    }
                                    if let Some(f) = &rframe {
                                        c.enqueue(f);
                                    }
                                    if let Some(f) =
                                        frame_bytes(&D2C::StreamPos { id, off: stream_off })
                                    {
                                        c.enqueue(&f);
                                    }
                                });
                                if given {
                                    resubscribed.push(c.clone());
                                }
                            }
                            drop(j);
                        }
                    }
                    // Blocks full sync after the resync (journal lock
                    // dropped; blocks is a leaf). Fixes a real P1 gap:
                    // launch() close_dangling()s BEFORE clients are suspended
                    // and never notified them, so a reconnected GUI kept a
                    // stale open record forever — wrongly disabling Re-run.
                    // R14 (CD-2, Astra 10b): read and enqueued in ONE
                    // publication boundary (`clients`, notify_blocks's): the
                    // clients given back are subscribed already, so a close
                    // published before it reached them (and is in this
                    // read), and one published after it follows this frame.
                    // R13 read here and enqueued after: a close published in
                    // between landed BEFORE the older full state, which then
                    // replaced it.
                    #[cfg(test)]
                    testpoint::hit_for("resync-sync", id);
                    let full = {
                        let _boundary = self.clients.lock();
                        let full = {
                            let map = self.blocks.lock();
                            map.get(&id).map(|s| (s.epoch, s.recs.clone()))
                        };
                        // r4 perf-daemon LOW-2 (same shape as the attach
                        // arm): serialize ONCE from the moved recs — shared
                        // across all legacy clients — then recover them for
                        // the hint job. Proto ≥ 12 clients get their full
                        // sync from the attach arm.
                        match full {
                            Some((epoch, recs)) => {
                                let msg = D2C::Blocks { id, epoch, full: true, recs };
                                if let Some(f) = frame_bytes(&msg) {
                                    // R13 (CD-1): to the clients given back
                                    // that are still subscribed (judged in
                                    // the `attached` hold the enqueue runs
                                    // in — a `Detach` takes it too).
                                    for c in &resubscribed {
                                        let a = c.attached.lock();
                                        if a.contains(&id) {
                                            c.enqueue(&f);
                                        }
                                    }
                                }
                                let D2C::Blocks { recs, .. } = msg else { unreachable!() };
                                Some((epoch, recs))
                            }
                            None => None,
                        }
                    };
                    // Restored-history anchors: computed on the hint worker
                    // pool (r2 boot-perf 1 — crash recovery resyncs every
                    // terminal, previously ~29ms each serial on this thread);
                    // the GUI re-bases rows by its history growth since the
                    // Replay and re-verifies each hint against its grid.
                    if let (Some((tail, tail_base, replay)), Some((epoch, recs))) =
                        (hint_job, full.filter(|(e, _)| *e > 0))
                    {
                        let _ = epoch;
                        self.hints.submit(HintJob {
                            label: "resync",
                            id,
                            tail,
                            tail_base,
                            replay,
                            recs,
                            cols,
                            rows,
                            targets: resubscribed.iter().map(Arc::downgrade).collect(),
                        });
                    }
                }
                // Resynced: the legacy clients re-subscribed above, the
                // modern ones re-attach on their Reset.
                suspended.settle();
                LaunchOutcome::Spawned
            }
            Err(e) => {
                log::error!("spawn failed for {id}: {e}");
                // Their old view still stands; resubscribe before the error
                // line (R12: the guard's own rollback, here explicitly).
                drop(suspended);
                self.emit_output(id, format!("\r\n\x1b[31mspawn failed: {e}\x1b[0m\r\n").as_bytes());
                LaunchOutcome::SpawnFailed
            }
        };
        self.broadcast_snapshot();
        #[cfg(test)]
        testpoint::hit_for("launch-return", id);
        outcome
    }

    /// Fold a tracker pass into a Shell/Custom terminal. Identity changes
    /// (the claude-registry re-pin) save inline (capture-on-change is the
    /// power-loss guarantee for resume identity); relabel-class changes
    /// (cwd label, heuristic adapter verdict) coalesce via the pw5-F3
    /// debounce — a ≤2s-stale label on a power cut, never a lost identity.
    /// Returns whether GUI-visible metadata (live_cwd / inner_cli) changed —
    /// the caller coalesces one Snapshot broadcast per tracker tick so the
    /// lane/row labels update without waiting for an unrelated broadcast
    /// (the stale-`cd`-label bug), without storming snapshots per terminal.
    fn apply_track_sample(&self, id: Uuid, sample: tracker::TrackSample) -> bool {
        let mut state = self.state.lock();
        let Some(t) = state.terminal_mut(id) else {
            return false;
        };
        if let TermKind::Claude { session_id, extra_args } = &t.kind {
            // Attribution Layer 1, Claude-KIND: the pid registry says the
            // LIVE conversation rotated away from the pin (in-TUI /clear or
            // /resume switch — the wrong-resume-after-sleep bug). Re-target
            // the pin NOW, while the evidence is a gated self-report of the
            // running process, instead of guessing at wake time.
            if let Some(sid) = sample.claude_live {
                // Report-freshness guard: the SessionStart hook fires
                // ~100ms before claude rewrites the registry file — a tick
                // in that gap reads the STALE registry and would flap the
                // just-reported pin backwards (see `claude_reports`).
                let stale_vs_report = self.claude_reports.lock().get(&id).is_some_and(
                    |(rep_sid, at)| {
                        *rep_sid != sid && now_ms().saturating_sub(*at) < CLAUDE_REPORT_FRESH_MS
                    },
                );
                if stale_vs_report {
                    return false;
                }
                if sid != *session_id {
                    log::info!(
                        "terminal {id}: claude session pin follows the live registry \
                         {session_id} -> {sid}"
                    );
                    t.kind = TermKind::Claude {
                        session_id: sid,
                        extra_args: extra_args.clone(),
                    };
                    let save = self.state_snapshot(&state);
                    drop(state);
                    self.write_state(Some(save), "claude pin follows live registry");
                    return true;
                }
            }
            return false;
        }
        let mut changed = false;
        if let Some(cwd) = sample.live_cwd {
            if t.live_cwd.as_ref() != Some(&cwd) {
                t.live_cwd = Some(cwd);
                changed = true;
            }
        }
        // HOOK-STICKY EXPLICIT (codex, and any adapter without a live pid
        // registry): a SessionStart hook/beacon upgrades inner_cli to
        // Explicit(<live sid>). The Win32 tracker's birth-correlation is only
        // a LAUNCH heuristic — once the process is >30s old codex_extract can
        // no longer birth-match and returns Ambiguous(token:None), which would
        // otherwise CLOBBER the hook's Explicit id every tick (and, worse,
        // discard the in-TUI /resume switch the hook just captured). So a
        // same-adapter incoming sample that is NOT Explicit must not overwrite
        // an existing Explicit token; a genuinely new codex session re-fires
        // its own SessionStart and refines again. claude is unaffected — its
        // tracker sample is registry-Explicit, so this guard never trips.
        let keep_explicit = matches!(
            (&t.inner_cli, &sample.inner_cli),
            (Some(cur), Some(new))
                if cur.adapter == new.adapter
                    && cur.confidence == CliConfidence::Explicit
                    && new.confidence != CliConfidence::Explicit
        );
        if !keep_explicit && t.inner_cli != sample.inner_cli {
            t.inner_cli = sample.inner_cli;
            changed = true;
        }
        if changed {
            // pw5-F3: relabel-class — a cwd label or a heuristic adapter
            // verdict, never a resume identity (the claude-registry re-pin
            // above returns via its own inline save, and the keep_explicit
            // guard protects hook-set Explicit tokens from tracker clobber).
            // Coalesced: an agent-driven session sustained ~4 full
            // serialize+fsync rewrites/min through this site.
            self.state_save.mark();
        }
        changed
    }

    /// P6: cwd-only tracker fold for hook-fed families (WslShell P6a, Ssh
    /// P6c). The Win32 tracker's inner_cli verdict is meaningless there
    /// (Linux/remote processes are invisible to Toolhelp), so this must NOT
    /// touch inner_cli — the hook lifecycle in on_block_event owns it.
    /// Returns whether live_cwd changed (same coalesced-broadcast contract
    /// as apply_track_sample).
    fn apply_posix_cwd(&self, id: Uuid, cwd: Option<std::path::PathBuf>) -> bool {
        let Some(cwd) = cwd else { return false };
        let mut state = self.state.lock();
        let Some(t) = state.terminal_mut(id) else {
            return false;
        };
        if t.live_cwd.as_ref() != Some(&cwd) {
            t.live_cwd = Some(cwd);
            // pw5-F3: relabel-class, coalesced (the GUI label rides the
            // caller's Snapshot broadcast — only the disk write debounces).
            self.state_save.mark();
            return true;
        }
        false
    }

    /// Prompt-time live_cwd fold from a token-checked `pre` hook (Bug: the
    /// input-lane label went stale — apply_track_sample persisted the cwd
    /// without broadcasting, so the GUI label waited for an UNRELATED
    /// Snapshot). The hook is the freshest possible witness (it renders with
    /// the prompt itself); the caller broadcasts one Snapshot when this
    /// returns true. A `cd` changes the cwd exactly once, so this can never
    /// storm — Enter-spam at the same cwd is a no-op.
    fn apply_hook_cwd(&self, id: Uuid, cwd: std::path::PathBuf) -> bool {
        let mut state = self.state.lock();
        let Some(t) = state.terminal_mut(id) else {
            return false;
        };
        if matches!(t.kind, TermKind::Claude { .. }) {
            return false; // pinned-id terminals never track cwd
        }
        if t.live_cwd.as_ref() != Some(&cwd) {
            t.live_cwd = Some(cwd);
            // pw5-F3: relabel-class, coalesced (the caller broadcasts the
            // Snapshot that keeps the GUI label fresh; the disk write rides
            // the flush tick).
            self.state_save.mark();
            return true;
        }
        false
    }

    /// Set/clear a terminal's tracked inner CLI, saving on change
    /// (capture-on-change is the power-loss guarantee for restore metadata).
    /// Broadcasts ONE Snapshot on change: hook-fed families (WSL/ssh) skip
    /// the tracker tick's coalesced broadcast, so without this the GUI —
    /// including the Layer-3 consent trigger, which watches for a claude
    /// inner_cli appearing on an ssh terminal — waited for an unrelated
    /// Snapshot (the stale-label class). A CLI opens/closes once per run;
    /// this can never storm.
    fn set_inner_cli(&self, id: Uuid, inner: Option<crate::state::InnerCli>) {
        let mut save = None;
        let changed = {
            let mut state = self.state.lock();
            let Some(t) = state.terminal_mut(id) else { return };
            if matches!(t.kind, TermKind::Claude { .. }) {
                return;
            }
            if t.inner_cli != inner {
                t.inner_cli = inner;
                save = Some(self.state_snapshot(&state));
                true
            } else {
                false
            }
        };
        self.write_state(save, "inner_cli set");
        if changed {
            self.broadcast_snapshot();
        }
    }

    /// F1 spec §2.3: a hook-fed exec classified as a nested shell — open a
    /// breadcrumb via `tracker::reopen_nested_chain`: the SAME opener
    /// re-witnessed (typically the F2 engine's own auto-typed step 1, or
    /// the user re-entering their chain) PRESERVES the recorded chain —
    /// deeper hops and the beacon-witnessed `cli_cwd` survive the cycle
    /// (nested-cli-resume, hypothesis-c fix; the old unconditional REPLACE
    /// re-recorded a bare chain every re-establish) — while a DIFFERENT
    /// opener still replaces it (the newest witnessed chain wins). Inserts
    /// the runtime episode marker that gates beacon acceptance and D2
    /// appends. Claude-kind terminals are skipped (their pin lifecycle owns
    /// them). `entered_cwd` is the outer shell's hook-tracked cwd at entry.
    fn open_nested_chain(&self, id: Uuid, cmd: &str, entered_cwd: &std::path::Path) {
        {
            let state = self.state.lock();
            let Some(t) = state.terminal(id) else { return };
            if matches!(t.kind, TermKind::Claude { .. }) {
                return;
            }
        }
        self.nested_open.lock().insert(id);
        // Every opener — typed by the user or replayed by the ladder —
        // starts unproven: nothing has been reached yet.
        self.nested_life.lock().insert(
            id,
            NestedLife {
                opened: Instant::now(),
                established: false,
            },
        );
        let mut save = None;
        let changed = {
            let mut state = self.state.lock();
            let Some(t) = state.terminal_mut(id) else { return };
            let prior = t.nested_chain.take();
            let chain = tracker::reopen_nested_chain(prior.clone(), cmd, entered_cwd, now_ms());
            let changed = prior.as_ref() != Some(&chain);
            t.nested_chain = Some(chain);
            if changed {
                save = Some(self.state_snapshot(&state));
            }
            changed
        };
        self.write_state(save, "nested chain open");
        if changed {
            self.broadcast_snapshot();
        }
        log::info!("terminal {id}: nested-shell episode opened ({})", cmd.trim());
        // nested-shell-hooks: the witnessed opener is the ONE trigger for
        // hook injection — user-typed or auto-typed by the F2 engine, the
        // same exec hook witnesses both.
        self.arm_nesthook(id, cmd);
    }

    /// F1 spec §2.4: a D2 synthetic submission landed while a nested episode
    /// is live — append it to the breadcrumb ONLY when it is itself a
    /// nested-shell spawn (`su - deploy`…): deeper hops extend the
    /// re-establish chain; cd's and plain inner commands are episode noise
    /// and are deliberately not recorded. Cap + consecutive-dedupe live in
    /// `tracker::append_nested_cmd`. Persisted per append (capture-on-change
    /// is the power-loss guarantee restore metadata lives by); a chain
    /// mutates a handful of times per episode, never storms.
    fn append_nested_chain(&self, id: Uuid, cmd: &str) {
        if !self.nested_open.lock().contains(&id) {
            return;
        }
        if !tracker::nested_shell_cmd(cmd) {
            return;
        }
        let mut save = None;
        let changed = {
            let mut state = self.state.lock();
            let Some(t) = state.terminal_mut(id) else { return };
            let Some(chain) = t.nested_chain.as_mut() else { return };
            if tracker::append_nested_cmd(&mut chain.cmds, cmd) {
                save = Some(self.state_snapshot(&state));
                true
            } else {
                false
            }
        };
        self.write_state(save, "nested chain append");
        if changed {
            self.broadcast_snapshot();
        }
    }


    /// nested-death reinstate — the decision half (the typing half is
    /// `arm_nested_reinstate`). Called on the outer `pre` that ends a nested
    /// episode, with that pre's exit status.
    ///
    /// Returns true when the breadcrumb was KEPT and a replay armed, which
    /// tells the caller to skip the ordinary retirement. Returns false for
    /// every ending we are not certain was a death — the conservative
    /// direction: Pulse would rather forget a session than resurrect one the
    /// user deliberately closed.
    ///
    /// Gates, in order:
    /// * an episode must actually be live and carry a chain;
    /// * `ShellCfg.auto_reestablish` — the one existing opt-out, honoured
    ///   here exactly as at launch;
    /// * `tracker::nested_end_verdict` must say `Died` (ssh status 255).
    ///
    /// cmd.exe terminals reach `Unknown` and stop here, permanently: its
    /// `PROMPT` hook cannot carry `%ERRORLEVEL%`, so no exit status exists to
    /// judge (`bootstrap::cmd_prompt_value`, D7). They still get the rest of
    /// this work — the episode is now classified at all (see
    /// `open_nested_chain_execless`), so the breadcrumb, the chain, and the
    /// launch-time re-establish apply to them for the first time.
    fn reinstate_nested_chain(&self, id: Uuid, pre_exit: Option<i64>) -> bool {
        if !self.nested_open.lock().contains(&id) {
            return false;
        }
        let (steps, opt_in) = {
            let state = self.state.lock();
            let Some(t) = state.terminal(id) else { return false };
            let Some(chain) = t.nested_chain.as_ref() else {
                return false;
            };
            (
                chain.cmds.clone(),
                t.shell_cfg.as_ref().is_none_or(|c| c.auto_reestablish),
            )
        };
        let life = self.nested_life.lock().remove(&id);
        // A ladder already climbing loosens the verdict for repeat failures
        // only — see `nested_end_verdict` on PowerShell's `$LASTEXITCODE`
        // repeat-collapse — and only while its latest replay has not proved
        // itself by staying up (`ladder_still_live`).
        let mut ladder_live = self.nested_retry.lock().contains_key(&id);
        if ladder_live
            && !reconnect::ladder_still_live(
                true,
                life.map_or(Duration::ZERO, |l| l.opened.elapsed()),
            )
        {
            self.nested_retry.lock().remove(&id);
            ladder_live = false;
            log::info!(
                "terminal {id}: nested replay ladder reset — the replayed session stayed up"
            );
        }
        let verdict =
            tracker::nested_end_verdict(steps.first().map(String::as_str), pre_exit, ladder_live);
        if verdict != tracker::NestedEnd::Died {
            log::debug!(
                "terminal {id}: nested episode ended ({verdict:?}, exit {pre_exit:?}) — retiring"
            );
            return false;
        }
        let tail = self.screen_tail(id, 8);
        match reconnect::nested_replay_call(
            life.is_some_and(|l| l.established),
            ladder_live,
            &tail,
        ) {
            reconnect::ReplayCall::Replay => {}
            reconnect::ReplayCall::NeverEstablished => {
                log::info!(
                    "terminal {id}: nested ssh ended (exit {pre_exit:?}) before its shell was ever \
                     reached — a failed connection, not a dropped link; not replaying"
                );
                return false;
            }
            reconnect::ReplayCall::AuthWall(wall) => {
                log::info!(
                    "terminal {id}: nested ssh was refused ({wall}) — not replaying; retrying \
                     would only repeat a failed login"
                );
                self.nested_retry.lock().remove(&id);
                return false;
            }
        }
        if !opt_in {
            log::info!(
                "terminal {id}: nested shell died, but auto re-establish is off for this terminal — retiring the breadcrumb"
            );
            return false;
        }
        // The nested world IS gone, even though we intend to rebuild it, so
        // everything that describes the live episode retires now — only the
        // breadcrumb is kept. This is not tidiness: an in-flight hook
        // injection left armed types its payload into the OUTER shell (a
        // stray visible line, and the field `clear_nested_chain` would
        // normally have dropped), and that line then becomes the last command
        // the outer shell ran — so the NEXT pre reports ITS exit status
        // instead of ssh's 255, and the ladder reads the second death as a
        // deliberate exit and gives up. Probe `nested_death_reinstate` caught
        // exactly that.
        self.nested_open.lock().remove(&id);
        self.remove_nesthook(id, None);
        {
            let mut state = self.state.lock();
            if let Some(t) = state.terminal_mut(id) {
                if t.inner_cli.as_ref().is_some_and(|c| c.nested) {
                    t.inner_cli = None;
                    let save = self.state_snapshot(&state);
                    drop(state);
                    self.write_state(Some(save), "nested cli cleared (link died)");
                }
            }
        }
        let attempt = {
            let mut map = self.nested_retry.lock();
            let n = map.entry(id).or_insert(0);
            let cur = *n;
            *n += 1;
            cur
        };
        // The ssh ladder's own table in MANUAL mode: 2s, 10s, 30s, then 30s
        // forever. "Keep trying until my server is back" is exactly the ask,
        // and the user can stop it the same way any supervision stops.
        let delay = reconnect::reconnect_backoff_after_for_nested(attempt);
        if self.arm_nested_reinstate(id, steps, attempt, delay) {
            return true;
        }
        self.nested_retry.lock().remove(&id);
        false
    }

    /// typed-ssh-nested, exec-less lane: open a nested episode from the
    /// SubmitCommand ledger for a family that has NO exec hook.
    ///
    /// `open_nested_chain` fires from `track_hook_exec` only — i.e. only when
    /// a shell's exec hook reports the command. cmd.exe has no exec hook at
    /// all (`bootstrap::cmd_prompt_value`: a `PROMPT` macro is the only
    /// per-prompt code cmd has, it cannot carry a payload, and block records
    /// come from the SubmitCommand ledger instead). So a crossing opener run
    /// in a cmd terminal opened no episode whatsoever: no breadcrumb, no hook
    /// injection, no cwd crossover, no recovery — which is exactly what the
    /// second user's data shows (four cmd terminals, long-lived `ssh …`
    /// inside each, every `nested_chain` null).
    ///
    /// The ledger carries the same fact the exec hook would have, so it is
    /// classified here with the same two predicates `track_hook_exec` uses.
    /// Deliberately gated to `ShellFamily::Cmd`: pwsh/WSL/ssh already open the
    /// episode from their real exec hook, and letting a second lane open it
    /// would double-arm the hook injection.
    fn open_nested_chain_execless(&self, id: Uuid, cmd: &str) {
        // A live episode's deeper hops belong to `append_nested_chain`.
        if self.nested_open.lock().contains(&id) {
            return;
        }
        if !(tracker::nested_shell_cmd(cmd) && tracker::crosses_to_posix(cmd)) {
            return;
        }
        let cwd = {
            let state = self.state.lock();
            let Some(t) = state.terminal(id) else { return };
            if !matches!(
                crate::state::shell_family(&t.kind, &t.program, &t.args),
                crate::state::ShellFamily::Cmd
            ) {
                return;
            }
            t.live_cwd.clone().unwrap_or_else(|| t.cwd.clone())
        };
        self.open_nested_chain(id, cmd, &cwd);
    }

    /// F1 spec §2.5 — the single retirement point: runtime marker, the
    /// breadcrumb chain, and a nested-tagged inner_cli (NEVER a non-nested
    /// one) all clear together. Change-gated: one state lock, one save, one
    /// Snapshot; a terminal with nothing nested pays a marker probe only.
    fn clear_nested_chain(&self, id: Uuid, why: &str) {
        let had_marker = self.nested_open.lock().remove(&id);
        // nested-death reinstate: retiring the breadcrumb ends any replay
        // ladder with it — there is nothing left to replay, and the next
        // death must start at the first rung.
        self.nested_retry.lock().remove(&id);
        self.nested_life.lock().remove(&id);
        // nested-shell-hooks: the nested world is gone, so its injection
        // bookkeeping is too (the tokens themselves were already retired by
        // `pop_nested_below` when the outer shell spoke).
        self.remove_nesthook(id, None);
        let mut save = None;
        let changed = {
            let mut state = self.state.lock();
            let Some(t) = state.terminal_mut(id) else { return };
            let mut changed = t.nested_chain.take().is_some();
            if t.inner_cli.as_ref().is_some_and(|c| c.nested) {
                t.inner_cli = None;
                changed = true;
            }
            if changed {
                save = Some(self.state_snapshot(&state));
            }
            changed
        };
        self.write_state(save, "nested chain clear");
        if changed {
            log::info!("terminal {id}: nested-shell breadcrumb retired ({why})");
            self.broadcast_snapshot();
        } else if had_marker {
            log::debug!("terminal {id}: nested episode marker cleared ({why})");
        }
    }

    /// Backwards-compatible claude entry point (Layer 1 WSL registry, the
    /// Claude-KIND registry re-pin). Thin wrapper over `apply_cli_session`.
    fn apply_claude_session(&self, id: Uuid, sid: Uuid, why: &str) -> bool {
        self.apply_cli_session(id, "claude", sid, why)
    }

    /// Attribution: fold a CLI SELF-REPORTED session id (claude Layer 1 WSL
    /// registry / Layer 2 hook report / Layer 3 tcbeacon; codex Layer 2 hook
    /// report / Layer 3 tcbeacon) into a terminal. For `adapter == "claude"`,
    /// Claude-KIND terminals re-target the pin. For any adapter, a Shell/Custom
    /// terminal with a tracked SAME-adapter inner_cli upgrades its resume token
    /// to Explicit (the CLI itself named the session). Anything else is a
    /// no-op — a report can never CREATE cli state, only refine it (the
    /// tracker establishes the inner_cli before the first prompt where the
    /// hook fires). Change-gated + persisted; returns whether anything changed
    /// (the caller broadcasts or coalesces).
    fn apply_cli_session(&self, id: Uuid, adapter: &str, sid: Uuid, why: &str) -> bool {
        // Freshness stamp FIRST (even for no-op applies): a registry read
        // that contradicts this report inside CLAUDE_REPORT_FRESH_MS is a
        // stale-file artifact and must not flap the pin (see
        // `claude_reports`). The WSL-registry caller stamps too — harmless:
        // no other witness ticks those terminals.
        self.claude_reports.lock().insert(id, (sid, now_ms()));
        let mut state = self.state.lock();
        let Some(t) = state.terminal_mut(id) else {
            return false;
        };
        match &t.kind {
            TermKind::Claude { session_id, extra_args } if adapter == "claude" => {
                if *session_id == sid {
                    return false;
                }
                log::info!(
                    "terminal {id}: claude session pin {session_id} -> {sid} ({why})"
                );
                t.kind = TermKind::Claude {
                    session_id: sid,
                    extra_args: extra_args.clone(),
                };
            }
            _ => {
                let Some(cli) = &t.inner_cli else { return false };
                if cli.adapter != adapter {
                    return false;
                }
                // F1 spec §3.5 (I3): a nested identity is owned by the
                // nested beacon lane — the ordinary refine path must never
                // touch it (an open CLI block + a nested identity cannot
                // even coexist honestly; refuse rather than launder).
                if cli.nested {
                    return false;
                }
                let sid_s = sid.to_string();
                if cli.resume_token.as_deref() == Some(sid_s.as_str())
                    && cli.confidence == CliConfidence::Explicit
                    // env-prefix-cli: an argv-provenance token that happens
                    // to equal the reported sid must still be UPGRADED to
                    // self-reported — the id is the same, the trust is not.
                    && cli.token_self_reported
                {
                    return false;
                }
                log::info!("terminal {id}: {adapter} inner-cli session -> {sid} ({why})");
                let mut cli = cli.clone();
                cli.resume_token = Some(sid_s);
                cli.confidence = CliConfidence::Explicit;
                // This fn's whole contract is "a CLI SELF-REPORTED session
                // id" (see the doc above) — every caller is a registry read,
                // a hook report or a tcbeacon.
                cli.token_self_reported = true;
                t.inner_cli = Some(cli);
            }
        }
        let save = self.state_snapshot(&state);
        drop(state);
        self.write_state(Some(save), "explicit inner_cli (report/beacon)");
        true
    }

    /// Attribution Layer 3: a `tcbeacon` OSC scanned out of this terminal's
    /// own output stream (the consent-installed remote hook script printing
    /// to /dev/tty). Advisory-trust — the beacon carries no rotating token,
    /// so it is believed only when (a) THIS spawn's bootstrap proved itself
    /// (hooks_live), (b) a daemon-witnessed block gate holds — an open
    /// same-adapter CLI block (cli_blocks + the adapter gate inside
    /// apply_cli_session), OR (F1) a nested-shell episode THIS daemon
    /// instance observed open (the runtime `nested_open` set, never the
    /// persisted breadcrumb: a beacon must not attach identity across a
    /// restart the episode did not survive) — and (c) the payload is
    /// uuid-shaped. Spoofing past those gates requires same-user code
    /// already running inside the session — the Warp-hooks trust stance,
    /// same as the block hooks. The nested lane is additionally quarantined:
    /// it never re-pins a Claude-kind terminal, never overwrites a
    /// non-nested inner_cli, is skipped by every auto-consuming leg
    /// (restore/probe/registry — spec I1/I3), and its only output surface is
    /// display text behind the `safe_resume_token` + single-quote choke
    /// points. Worst-case spoof = a decorated preface line — strictly less
    /// power than the exec-hook surface same-user code already has. `cwd` is
    /// the v2 beacon's hex-decoded claude cwd (None from legacy scripts).
    fn on_beacon(
        &self,
        id: Uuid,
        adapter: &str,
        event: &str,
        source: &str,
        sid: &str,
        cwd: Option<&str>,
    ) {
        let Ok(sid) = Uuid::parse_str(sid) else {
            log::debug!("terminal {id}: tcbeacon with a non-uuid session dropped");
            return;
        };
        if !self.blocks.lock().get(&id).is_some_and(|s| s.any_verified()) {
            log::debug!("terminal {id}: tcbeacon before hooks_live dropped");
            return;
        }
        // nested-shell-hooks: with the nested shell hooked, a CLI launched
        // INSIDE it opens a real cli_block — so "an open CLI block" no
        // longer implies the OUTER world. Route by the identity that block
        // actually established: a nested-tagged one keeps the nested lane
        // (which is the only lane allowed to write `cli_cwd` and to mint
        // from a beacon), everything else keeps the pre-nested behavior
        // byte-for-byte.
        let nested_identity = self
            .state
            .lock()
            .terminal(id)
            .and_then(|t| t.inner_cli.as_ref().map(|c| c.nested))
            .unwrap_or(false);
        if self.cli_blocks.lock().contains_key(&id)
            && !(nested_identity && self.nested_open.lock().contains(&id))
        {
            // Ordinary lane, byte-identical to pre-F1 (anti-hijack priority:
            // an open CLI block always outranks the nested lane). The
            // deliberate exclusion stands: this lane does NOT consume the v2
            // cwd field — the exec hook already witnessed the real cwd.
            if event != "SessionStart" {
                // claude's SessionEnd(clear|resume) is the transient half of
                // a switch — the paired SessionStart lands ~200ms later;
                // other ends mean the CLI is exiting and the block-close
                // lifecycle owns clearing inner_cli. codex has no
                // SessionEnd. Either way: observe, never mutate.
                log::debug!(
                    "terminal {id}: tcbeacon {adapter} {event} (source={source}) ignored"
                );
                return;
            }
            if self.apply_cli_session(id, adapter, sid, "tcbeacon") {
                log::info!("terminal {id}: tcbeacon {adapter} session {sid} (source={source})");
                self.broadcast_snapshot();
            }
            return;
        }
        if !self.nested_open.lock().contains(&id) {
            log::debug!("terminal {id}: tcbeacon without an open CLI block dropped");
            return;
        }
        // F1 nested lane.
        match event {
            "SessionStart" => self.apply_nested_cli_session(id, adapter, sid, source, cwd),
            // A non-transient SessionEnd means the nested CLI exited: the
            // identity retires, the breadcrumb chain stays (the shell hops
            // are still what a re-establish needs). clear|resume are the
            // transient half of an in-TUI switch — the paired SessionStart
            // lands ~200ms later.
            "SessionEnd" if source != "clear" && source != "resume" => {
                self.end_nested_cli_session(id, adapter)
            }
            _ => {
                log::debug!(
                    "terminal {id}: nested tcbeacon {adapter} {event} (source={source}) ignored"
                );
            }
        }
    }

    /// F1 spec §3.4: mint a NESTED-tagged inner_cli from a SessionStart
    /// beacon accepted during a live nested-shell episode. This is the one
    /// sanctioned exception to "a report can never CREATE cli state"
    /// (`apply_cli_session`): inside a nested shell no exec hook can ever
    /// establish the state first, and the beacon IS the CLI's self-report.
    /// Refusals (I3): Claude-kind terminals, an existing NON-nested
    /// inner_cli, an existing nested identity for a DIFFERENT adapter, and
    /// unknown adapters. cwd priority: beacon-witnessed → chain entered_cwd
    /// (`sudo su` preserves $PWD) → tracked outer cwd; a witnessed cwd also
    /// lands in `chain.cli_cwd` (the ONLY writer — never inferred).
    fn apply_nested_cli_session(
        &self,
        id: Uuid,
        adapter: &str,
        sid: Uuid,
        source: &str,
        beacon_cwd: Option<&str>,
    ) {
        if !tracker::known_adapter(adapter) {
            log::debug!("terminal {id}: nested tcbeacon for unknown adapter {adapter} dropped");
            return;
        }
        // Freshness stamp — same registry-flap suppression contract as
        // apply_cli_session (harmless for ssh; load-bearing for a WSL
        // terminal's \\wsl$ scan throttle).
        self.claude_reports.lock().insert(id, (sid, now_ms()));
        let mut save = None;
        let changed = {
            let mut state = self.state.lock();
            let Some(t) = state.terminal_mut(id) else { return };
            if matches!(t.kind, TermKind::Claude { .. }) {
                return; // never re-pin a Claude-kind terminal from here
            }
            match &t.inner_cli {
                Some(c) if !c.nested => {
                    log::debug!(
                        "terminal {id}: nested tcbeacon refused — a non-nested {} identity exists",
                        c.adapter
                    );
                    return;
                }
                Some(c) if c.adapter != adapter => {
                    log::debug!(
                        "terminal {id}: nested tcbeacon adapter {adapter} != tracked {}; dropped",
                        c.adapter
                    );
                    return;
                }
                _ => {}
            }
            let witnessed = beacon_cwd.map(std::path::PathBuf::from);
            if let (Some(chain), Some(w)) = (t.nested_chain.as_mut(), witnessed.as_ref()) {
                chain.cli_cwd = Some(w.clone());
            }
            let cwd = witnessed
                .or_else(|| t.nested_chain.as_ref().map(|c| c.entered_cwd.clone()))
                .or_else(|| t.live_cwd.clone())
                .unwrap_or_else(|| t.cwd.clone());
            let cli = crate::state::InnerCli {
                adapter: adapter.to_string(),
                resume_token: Some(sid.to_string()),
                confidence: CliConfidence::Explicit,
                cwd,
                nested: true,
                // env-prefix-cli: the tcbeacon IS the CLI's own report —
                // this is the provenance that lets a re-establish append
                // `--resume <sid>` to the user's replayed launch line.
                token_self_reported: true,
            };
            if t.inner_cli.as_ref() != Some(&cli) {
                t.inner_cli = Some(cli);
                save = Some(self.state_snapshot(&state));
                true
            } else {
                false
            }
        };
        self.write_state(save, "nested inner_cli (tcbeacon)");
        if changed {
            log::info!(
                "terminal {id}: tcbeacon {adapter} session {sid} tagged nested (source={source}) — attribution only, never auto-resumed"
            );
            self.broadcast_snapshot();
        }
    }

    /// F1 spec §3.4: a non-transient SessionEnd inside the nested episode —
    /// retire ONLY a nested same-adapter identity; the breadcrumb chain
    /// stays (re-establishing the shell hops is still worth a preface).
    fn end_nested_cli_session(&self, id: Uuid, adapter: &str) {
        let mut save = None;
        let changed = {
            let mut state = self.state.lock();
            let Some(t) = state.terminal_mut(id) else { return };
            if t.inner_cli
                .as_ref()
                .is_some_and(|c| c.nested && c.adapter == adapter)
            {
                t.inner_cli = None;
                save = Some(self.state_snapshot(&state));
                true
            } else {
                false
            }
        };
        self.write_state(save, "nested inner_cli end (tcbeacon)");
        if changed {
            log::info!("terminal {id}: nested {adapter} session ended (beacon)");
            self.broadcast_snapshot();
        }
    }

    /// Attribution Layer 1, WSL leg: refine an open claude inner_cli's
    /// token from the distro's own pid registry
    /// (`\\wsl$\<distro>\<home>\.claude\sessions`, liveness = /proc over
    /// the same mount, exactly-one-in-cwd or nothing). Runs on the tracker
    /// tick for hook-fed WslShell terminals, throttled to one UNC scan per
    /// 2s per terminal. 2.1.91-era registries are launch snapshots (they
    /// never follow /clear) — this leg fixes launch identity; the injected
    /// hooks are the live belt where they exist. Returns whether meta
    /// changed (the tick coalesces one Snapshot).
    fn refresh_wsl_claude(&self, id: Uuid) -> bool {
        // R3-3: a fresh hook self-report is strictly better evidence than a
        // registry scan — skip the UNC leg entirely while the belt is live.
        // A WORKING WSL claude (active tick every 300ms) otherwise pays
        // ~1800 redundant \\wsl$ scans/hour (read_dir + ~a dozen json/proc
        // probes over P9 each) with the sid not rotating. Hook-less
        // old-registry claudes never report, so they keep the full 2s
        // cadence; a /clear on a hooked claude is re-announced by the hook
        // itself in ~ms.
        {
            let reports = self.claude_reports.lock();
            if reports
                .get(&id)
                .is_some_and(|(_, ms)| now_ms().saturating_sub(*ms) < 60_000)
            {
                return false;
            }
        }
        {
            let mut next = self.wsl_reg_next.lock();
            let now = Instant::now();
            match next.get(&id) {
                Some(t) if *t > now => return false,
                _ => {
                    next.insert(id, now + Duration::from_secs(2));
                }
            }
        }
        let (distro, cwd) = {
            let state = self.state.lock();
            let Some(t) = state.terminal(id) else { return false };
            let crate::state::ShellFamily::WslShell { distro } =
                crate::state::shell_family(&t.kind, &t.program, &t.args)
            else {
                return false;
            };
            let Some(cli) = &t.inner_cli else { return false };
            if cli.adapter != "claude" {
                return false;
            }
            // F1 spec §3.5 (I3): a nested claude's registry lives under the
            // NESTED account's home — scanning the login home would at best
            // find nothing and at worst hijack a same-cwd login-user session
            // onto the nested identity. Skip entirely.
            if cli.nested {
                return false;
            }
            (distro, cli.cwd.to_string_lossy().into_owned())
        };
        let Some(home) = self.hook_homes.lock().get(&id).cloned() else {
            return false;
        };
        let Some(sid) = claude_registry::wsl_live_claude(distro.as_deref(), &home, &cwd)
        else {
            return false;
        };
        self.apply_claude_session(id, sid, "wsl registry")
    }

    /// Ids of terminals whose family is hook-fed (P6 §7.1 tracker routing:
    /// WslShell + Ssh): their cwd comes from the OSC 9;9 hook alone (the PEB
    /// of wsl.exe is meaningless; ssh's remote world has no PEB at all), the
    /// Toolhelp descendant walk is skipped (Linux/remote procs are
    /// invisible), and inner_cli is owned by the hook lifecycle.
    fn hook_fed_family_ids(&self) -> HashSet<Uuid> {
        // typed-ssh-nested: a LIVE crossing episode makes a pwsh/cmd
        // terminal hook-fed FOR AS LONG AS IT LASTS. Once `ssh <host>` /
        // `wsl` / `docker exec -it ... bash` is running, the local PEB still
        // says `C:\Users\...` while the remote hooks report `/home/...` —
        // and the Win32 tracker, ticking every second, would stamp the local
        // path back over the remote one (the field report's "the composer
        // still shows the LOCAL cwd"). The episode ending returns the
        // terminal to the Win32 tracker on the very next tick.
        let crossing = self.nested_open.lock().clone();
        self.state
            .lock()
            .terminals
            .iter()
            .filter(|t| {
                matches!(
                    crate::state::shell_family(&t.kind, &t.program, &t.args),
                    crate::state::ShellFamily::WslShell { .. }
                        | crate::state::ShellFamily::Ssh { .. }
                ) || (crossing.contains(&t.id)
                    && t.nested_chain.as_ref().is_some_and(|c| {
                        c.cmds.first().is_some_and(|o| tracker::crosses_to_posix(o))
                    }))
            })
            .map(|t| t.id)
            .collect()
    }

    /// P6 §7.2: an exec hook line from a hook-fed family (WslShell P6a, Ssh
    /// P6c), parsed against the same adapter registry the Win32 tracker uses.
    /// Explicit tokens (`claude --resume <uuid>`) come out exactly like the
    /// PEB path; bare launches degrade to Ambiguous (WSL upgrades via \\wsl$
    /// correlation in §7.3; ssh has no filesystem to correlate — Ambiguous is
    /// the honest ceiling, §3.4.3).
    fn track_hook_exec(
        &self,
        id: Uuid,
        epoch: u32,
        start_off: u64,
        cmd: &str,
        hook_cwd: Option<std::path::PathBuf>,
        scope: blocks::HookScope,
    ) {
        // typed-ssh-nested: read the episode marker BEFORE the state lock
        // (`hook_fed_family_ids` takes them in this order; one order, no
        // deadlock).
        let episode_live = self.nested_open.lock().contains(&id);
        let (cwd, is_ssh, program, args) = {
            let state = self.state.lock();
            let Some(t) = state.terminal(id) else { return };
            let family = crate::state::shell_family(&t.kind, &t.program, &t.args);
            let hook_fed = matches!(
                family,
                crate::state::ShellFamily::WslShell { .. }
                    | crate::state::ShellFamily::Ssh { .. }
            );
            // typed-ssh-nested: is a CROSSING episode (`ssh <host>`, `wsl`,
            // `docker exec -it … bash`) live in this terminal? While one is,
            // the shell speaking at a NESTED depth is a real POSIX shell,
            // whatever the terminal's own family is.
            let crossing = t.nested_chain.as_ref().is_some_and(|c| {
                c.cmds.first().is_some_and(|o| tracker::crosses_to_posix(o))
            });
            let cwd = hook_cwd
                .or_else(|| t.live_cwd.clone())
                .unwrap_or_else(|| t.cwd.clone());
            if !hook_fed {
                // pwsh/cmd keep the Win32 tracker for everything they run
                // LOCALLY. Two shapes escape that, and only two:
                if scope.is_outer() {
                    // (a) the terminal's own shell typing a CROSSING opener
                    // — not a local process to track but a doorway into a
                    // POSIX world the bash/zsh hook body fits exactly. (The
                    // field report: a hooked local PowerShell where
                    // `ssh 203.0.113.10` read as an ordinary long-running
                    // command forever.)
                    if tracker::nested_shell_cmd(cmd) && tracker::crosses_to_posix(cmd) {
                        drop(state);
                        self.open_nested_chain(id, cmd, &cwd);
                    }
                    return;
                }
                // (b) an exec inside that world, reported by the hooks the
                // injection put there. Everything below — CLI attribution,
                // `cli_cwd`, deeper hops — applies unchanged.
                if !(episode_live && crossing) {
                    return;
                }
            }
            (
                cwd,
                // The remote-probe/sidecar legs below ride the terminal's OWN
                // ssh transport, which a pwsh terminal does not have: only a
                // real Ssh FAMILY may arm them, never a crossing episode.
                matches!(family, crate::state::ShellFamily::Ssh { .. }),
                t.program.clone(),
                t.args.clone(),
            )
        };
        let Some(inner) = tracker::analyze_cmdline_with_cd(cmd, &cwd) else {
            // F1 spec §2.3: a nested-shell entry (`sudo su`, `su - x`, plain
            // `bash`…) is the one hook-fed exec whose EPISODE the hooks
            // cannot witness — open the breadcrumb instead of a CLI track
            // (the classifiers are disjoint: an adapter launch never
            // classifies nested). Inherits this fn's family gate, the
            // hook_cwd→live_cwd→meta.cwd resolution, and accept_token's
            // trust class. Any stale pre-restore chain was already retired
            // by the pre that rendered the prompt this was typed at.
            if tracker::nested_shell_cmd(cmd) {
                // nested-shell-hooks: a DEEPER hop witnessed by the nested
                // shell's own hooks (`su - deploy` typed inside `sudo su`)
                // EXTENDS the recorded chain — it must never replace it with
                // a bare one-link breadcrumb. Pre-nested-hooks this hop was
                // invisible to the hooks and only the composer's synthetic
                // lane could record it; now it arrives as a real exec.
                if scope.is_outer() {
                    self.open_nested_chain(id, cmd, &cwd);
                } else {
                    self.append_nested_chain(id, cmd);
                    self.arm_nesthook(id, cmd);
                }
            }
            return;
        };
        // R15 (B4, Astra 8): the resume sidecar's ownership is reserved AS
        // PART OF accepting the CLI block — before its key is installed, the
        // blocks sidecar is saved and the M0 leg is dispatched below. A
        // terminal deleted since its state was read above refuses it (and
        // takes no key): nothing is left that could recreate the sidecar
        // the deletion removed. R14 reserved at the dispatch, after the
        // save: a Delete finishing in between was undone.
        let m0_owner = is_ssh && scope.is_outer();
        if m0_owner && !remote_probe::reserve_sidecar_owner(id, (epoch, start_off)) {
            log::info!("terminal {id}: a CLI launch of a deleted terminal is not tracked");
            return;
        }
        self.cli_blocks.lock().insert(id, (epoch, start_off));
        #[cfg(test)]
        testpoint::hit_for("cli-accepted", id);
        // Ssh only (remote-resume): persist the blocks sidecar NOW for this
        // OPEN record (opens ordinarily persist on close). The remote-resume
        // sidecar-validity gate re-joins probes\<id>.json to THIS record
        // across a daemon restart (spec §10 "daemon restart between M0 and
        // M3") — and a CLI block is open at death by definition (the
        // hour-long-claude case). Without this, a graceful shutdown/power
        // loss dropped the open rec, the gate failed, and restores degraded
        // to the §5.2 fallback (probe ssh_cli_resume's staggered acceptance
        // pinned it). WSL has no probe sidecar, so it keeps close-time saves.
        if is_ssh {
            let snap = self.blocks.lock().get(&id).map(blocks::BlockStore::snapshot);
            if let Some(s) = snap {
                s.save(id);
            }
        }
        // M0 snapshot leg (remote-cli-resume-spec §4): a BARE launch of a
        // remote-correlatable adapter over ssh gets its store listed ONCE on
        // a worker thread and persisted as the probes\<id>.json sidecar —
        // the diff basis the restore-time correlate leg consumes. Explicit
        // launches carry their own token and are never probed here.
        // OUTER SCOPE ONLY. The probe lists the store of the account THIS
        // terminal's own ssh transport reaches — the outer login user. A CLI
        // launched inside an injected NESTED shell (`sudo su`, `su - deploy`)
        // belongs to a different account entirely, so probing on its exec
        // snapshots the wrong store. Restore-time correlation already
        // refuses nested identities, so this was wrong-account work rather
        // than a wrong restore; the initial probe now carries the same gate.
        if is_ssh && scope.is_outer() {
            remote_probe::spawn_snapshot_leg(self, id, &inner, program, args, (epoch, start_off));
        }
        // nested-shell-hooks: an exec witnessed by an INJECTED shell's own
        // hooks is a CLI running inside the nested world — tag the identity
        // `nested` (spec I1: it may only ever feed the nested re-establish
        // lane, never an outer auto-resume) and record the shell's own
        // hook-reported cwd as the breadcrumb's `cli_cwd`.
        //
        // That last line is what unblocks v0.1.13 in the field: `cli_cwd`
        // used to have exactly ONE writer, the remote v2 beacon, which
        // cannot report for a remote ROOT user whose ~/.claude has no
        // consent-installed hook script — so every live ssh terminal carried
        // `cli_cwd: null` and the auto-resume gate could never arm. The exec
        // hook is a strictly better witness than the beacon anyway: it is
        // the shell's own $PWD at the moment the CLI started, not a
        // self-report. Still never a GUESS — no exec, no cwd.
        if !scope.is_outer() {
            self.record_nested_cli(id, inner, cmd);
            return;
        }
        self.set_inner_cli(id, Some(inner));
    }

    /// nested-shell-hooks: fold an exec-witnessed inner CLI from inside an
    /// injected nested shell into the terminal — a nested-tagged identity
    /// plus the breadcrumb's `cli_cwd`. The resume token rides only when the
    /// argv NAMED one (`claude --resume <uuid>` — the re-established
    /// terminal's own resume step, and any resume the user typed): a bare
    /// `claude` stays token-less and Ambiguous, so the restore preface stays
    /// honest instead of guessing a session id.
    fn record_nested_cli(&self, id: Uuid, inner: crate::state::InnerCli, cmd: &str) {
        let mut cli = inner;
        cli.nested = true;
        let mut save = None;
        let changed = {
            let mut state = self.state.lock();
            let Some(t) = state.terminal_mut(id) else { return };
            if matches!(t.kind, TermKind::Claude { .. }) {
                return;
            }
            let mut changed = false;
            if let Some(chain) = t.nested_chain.as_mut() {
                if chain.cli_cwd.as_ref() != Some(&cli.cwd) {
                    chain.cli_cwd = Some(cli.cwd.clone());
                    changed = true;
                }
                // env-prefix-cli: the launch LINE itself, verbatim, is the
                // replay witness (`tracker::nested_resume_step`) — the
                // reconnect re-runs what the user ran (env prefix and flags
                // included) instead of composing a resume that would drop
                // both and name a session he may never have asked for.
                // Normalised + gated by `witnessed_launch_line`; a line it
                // refuses leaves the previous witness standing rather than
                // half-recording one (final-B: a SECRET-bearing line is
                // never stored and drops the old witness, `witness_launch`).
                changed |= tracker::witness_launch(chain, cmd);
            }
            // A beacon-refined Explicit token must not be clobbered by a
            // later re-witness of the SAME adapter that carries none (the
            // `keep_explicit` rule, applied to the nested lane).
            if let Some(cur) = &t.inner_cli {
                if cur.nested
                    && cur.adapter == cli.adapter
                    && cur.confidence == CliConfidence::Explicit
                    && cli.confidence != CliConfidence::Explicit
                {
                    cli.resume_token = cur.resume_token.clone();
                    cli.confidence = CliConfidence::Explicit;
                    // env-prefix-cli: the token's PROVENANCE travels with
                    // the token. Dropping it here would silently demote a
                    // beacon identity to argv trust on the next exec hook —
                    // and with it the appended resume this exec re-enables.
                    cli.token_self_reported = cur.token_self_reported;
                }
            }
            if t.inner_cli.as_ref() != Some(&cli) {
                t.inner_cli = Some(cli.clone());
                changed = true;
            }
            if changed {
                save = Some(self.state_snapshot(&state));
            }
            changed
        };
        self.write_state(save, "nested inner_cli (exec hook)");
        if changed {
            log::info!(
                "terminal {id}: nested {} attributed from the injected shell's exec hook (session {:?}, cwd {:?})",
                cli.adapter,
                cli.resume_token,
                cli.cwd
            );
            self.broadcast_snapshot();
        }
    }

    /// Create + launch a terminal, returning its id. Shared by the legacy
    /// C2D::CreateTerminal arm and the controller's CreateTerminal (which
    /// must reply Created{id} — the legacy arm can't return it).
    fn create_terminal_inner(self: &Arc<Self>, spec: crate::state::NewTerminal) -> Uuid {
        let id = self.record_terminal(spec);
        // Worker-routed only when a remote-persistence delivery is due (a
        // fresh ssh terminal to a host that has no holder yet); every other
        // create launches inline exactly as before.
        self.probe_aware_launch(id, None);
        id
    }

    /// `create_terminal_inner` with `prep(id)` run after the terminal is
    /// recorded and before its first launch (a recovered session's
    /// checkpoint must exist when the launch plans its attach). K2: a prep
    /// that fails leaves no terminal behind and launches nothing — the
    /// launch would otherwise plan without the record it needs (a NEW
    /// session beside the one being recovered).
    fn create_terminal_inner_with(
        self: &Arc<Self>,
        spec: crate::state::NewTerminal,
        prep: impl FnOnce(Uuid) -> Result<(), String>,
    ) -> Result<Uuid, String> {
        let id = self.record_terminal(spec);
        if let Err(e) = prep(id) {
            self.mutate(|s| s.terminals.retain(|t| t.id != id));
            return Err(e);
        }
        self.probe_aware_launch(id, None);
        Ok(id)
    }

    /// Record a new (not yet launched) terminal; its id.
    fn record_terminal(self: &Arc<Self>, spec: crate::state::NewTerminal) -> Uuid {
        let id = Uuid::new_v4();
        {
            let mut state = self.state.lock();
            let order = state.alloc_order();
            state.terminals.push(TerminalMeta {
                id,
                name: spec.name,
                folder: spec.folder,
                kind: spec.kind,
                program: spec.program,
                args: spec.args,
                cwd: spec.cwd,
                order,
                auto_restore: true,
                launched_once: spec.already_launched,
                status: TermStatus::Dead,
                last_cols: 0,
                last_rows: 0,
                live_cwd: None,
                inner_cli: None,
                hooked: false, // launch() sets the real verdict
                shell_cfg: spec.shell_cfg,
                color_tag: None,
                asleep: false,
                reconnecting: false,
                nested_chain: None,
            retry_attempt: 0,
            retry_next_s: 0,
            persist: None,
            stays_exited_ms: None,
            });
            let save = self.state_snapshot(&state);
            drop(state);
            if let Err(e) = save.write() {
                self.report_error(&format!("failed to save state: {e}"));
                self.state_save.mark();
            }
        }
        id
    }

    /// E2: the host's session list for one GUI client, after an optional
    /// action (end / adopt) — off the connection thread (ssh side lane; no
    /// lock is held across it).
    fn remote_list_for(self: &Arc<Self>, client: &Arc<ClientConn>, id: Uuid, act: Option<(bool, String, Option<String>)>) {
        let core = self.clone();
        let client = client.clone();
        let _ = std::thread::Builder::new().name(format!("remote-list-{id}")).spawn(move || {
            let mut error = String::new();
            match act {
                Some((true, session, inst)) => {
                    if let Err((_, msg)) = core.persist_remote_end(id, &session, inst.as_deref()) {
                        error = format!("could not end it: {msg}");
                    }
                }
                Some((false, session, _)) => {
                    if let Err((_, msg)) = core.persist_remote_adopt(id, &session) {
                        error = format!("could not attach it: {msg}");
                    }
                }
                None => {
                    // The user looked: the one-time orphan surface is done.
                    core.persist_status(id, |s| s.orphans = 0);
                }
            }
            let (host, sessions, incomplete) = match core.persist_remote_sessions(id) {
                Ok(l) => (l.host, l.list, l.incomplete),
                Err((_, msg)) => {
                    if error.is_empty() {
                        error = msg;
                    }
                    (String::new(), Vec::new(), String::new())
                }
            };
            if let Some(f) = frame_bytes(&D2C::RemoteSessions { id, host, sessions, error, incomplete }) {
                client.enqueue(&f);
            }
        });
    }

    /// The full deletion sequence, state-FIRST (journal-resurrection incident
    /// class: once the terminal is gone from state, journal() refuses to
    /// lazily re-create its file, so the killed process's reader thread —
    /// which keeps draining buffered ConPTY output for a while — can no
    /// longer resurrect the journal). Shared legacy/controller.
    fn delete_terminal_inner(&self, id: Uuid) {
        // R15 (Astra 2b): the terminal is marked CLOSING before any of its
        // input protection goes (the reattach hold with `persist_retire`,
        // the nested injection below): a producer that already captured its
        // writer — queued behind a blocked payload, say — writes nothing
        // once it gets it (R14 removed the injection first, and that input
        // went straight into a reader still parked in its reads).
        self.nesthook_mark_closing(id);
        // remote-persistence: a deleted terminal's held session ends too
        // (background side lane; queued when the host is unreachable).
        // Read BEFORE the state mutate below removes the meta.
        self.persist_end_remote(id, true);
        self.persist_retire(id);
        self.reconnects.lock().remove(&id);
        self.reestablish.lock().remove(&id);
        // (After the closing mark: whoever finds the entry gone finds it.)
        self.nesthooks.lock().remove(&id);
        #[cfg(test)]
        testpoint::hit_for("delete-unprotected", id);
        self.inband_on_teardown(id, None);
        self.mutate(|s| s.terminals.retain(|t| t.id != id));
        // R14 (CD-3): after the state mutate (no launch judges it present
        // from here on): no client is subscribed to it again.
        self.forget_terminal_subs(id);
        // F1: every parked waiter for this id (ALL kinds — Exit included)
        // fails "deleted" NOW. on_exit early-returns for a deleted id, so
        // nothing else can ever resolve them; without this sweep a
        // `pulse-ctl wait`/`run --wait` parks to its full timeout and then
        // lies "timeout". AFTER the state mutate, so a wait registering
        // behind us hits not_found — and the post-push `claim_back_if_deleted`
        // re-check covers a push that lands after this sweep.
        self.fail_all_waiters_for(id, "deleted", "the terminal was deleted");
        // Bound the removed Session so the kill AND the Session drop (ConPTY
        // close) run outside the sessions mutex.
        let removed = self.sessions.lock().remove(&id);
        if let Some(mut s) = removed {
            self.mark_expected_exit(id);
            let _ = s.killer.kill();
        }
        self.journals.lock().remove(&id);
        self.fast_exits.lock().remove(&id);
        self.size_want.lock().remove(&id);
        self.blocks.lock().remove(&id);
        self.hook_homes.lock().remove(&id);
        self.wsl_reg_next.lock().remove(&id);
        self.claude_reports.lock().remove(&id);
        // r2-M4: these two were missed — tiny entries, but forever.
        self.cli_blocks.lock().remove(&id);
        self.spawn_times.lock().remove(&id);
        self.nested_open.lock().remove(&id);
        // r2-06: the completion state too. Every hooked terminal has one
        // (its first prompt makes it), it is a terminal-io candidate, and
        // on_exit (which forgets it) returns early for a deleted terminal:
        // a deleted terminal kept its io lane, a thread waking 4×/s, for
        // the daemon's life. And the nested-episode maps, likewise for ever.
        self.comp_forget(id);
        self.nested_retry.lock().remove(&id);
        self.nested_life.lock().remove(&id);
        // R10: its lifecycle (unless an exit is still retiring — that
        // retirement ends its own record) and its ladder-publication order.
        life_forget(id);
        hook_witness_forget(id);
        reconnect::shown_forget(id);
        blocks::BlockStore::delete_sidecar(id);
        remote_probe::delete_sidecar(id);
        remote_hist::forget(id);
        bootstrap::delete_script(id);
        frame::remove(id);
        Journal::delete(id);
    }

    /// One block's output as clean text: journal range (fresh handle),
    /// ANSI/OSC-stripped, size-capped. Shared by the legacy C2D::BlockText
    /// arm, the controller's ReadBlockText, and RunDone assembly — one
    /// implementation, zero drift. Called with NO other lock held.
    fn block_text(&self, id: Uuid, rec: &crate::state::BlockRec) -> (String, bool) {
        let Ok(journal) = self.journal(id) else {
            return (String::new(), false);
        };
        let (raw, clipped) = {
            let j = journal.lock();
            // An open block extends to the stream head.
            let end = rec.end_off.unwrap_or_else(|| j.absolute_len());
            j.read_range(rec.start_off, end, BLOCK_TEXT_RAW_CAP)
        };
        // The range is pure command output: start_off is just after the exec
        // hook's OSC terminator (after the command echo + newline) and
        // end_off just after the closing pre hook, which the bootstrap emits
        // BEFORE any prompt text. The stripper removes SGR noise and the
        // hook OSCs themselves; byte-level stripping + one lossy decode keeps
        // multi-byte UTF-8 intact.
        let mut stripped = Vec::with_capacity(raw.len());
        let mut stripper = crate::strip::AnsiStripper::default();
        stripper.feed_bytes(&raw, &mut stripped);
        let mut text = String::from_utf8_lossy(&stripped).into_owned();
        let mut truncated = clipped || rec.truncated;
        if text.len() > BLOCK_TEXT_CAP {
            // Cut at a char boundary.
            let mut cut = BLOCK_TEXT_CAP;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            truncated = true;
        }
        (text, truncated)
    }

    fn handle_message(self: &Arc<Self>, client: &Arc<ClientConn>, msg: C2D) {
        #[cfg(test)]
        if let C2D::RenameTerminal { id, .. } = &msg {
            testpoint::panic_if_armed("handle-message", *id);
        }
        // Scoped controllers speak Ctl (and Ping) ONLY — the legacy verbs are
        // the GUI protocol and stay master-token territory. One guard, so no
        // legacy arm can ever forget it.
        if client.scope != SCOPE_FULL {
            match &msg {
                C2D::Ping | C2D::Ctl { .. } | C2D::HelloCtl { .. } => {}
                _ => {
                    log::warn!("scoped controller sent a non-Ctl frame; dropped");
                    return;
                }
            }
        }
        // R14 (CD-1, Astra 10a): a re-attach on `D2C::Reset { sub }` is an
        // `Attach` served only while `sub` is still the client's desired-
        // subscription generation (judged on arrival — before it resizes
        // anything — and again at the subscription itself).
        let (msg, reattach) = match msg {
            C2D::Reattach { id, cols, rows, sub } => (C2D::Attach { id, cols, rows }, Some(sub)),
            m => (m, None),
        };
        match msg {
            // Handshake frames are only valid as the FIRST frame (consumed
            // by handle_client); ignored here.
            // (A Reattach was turned into its Attach above.)
            C2D::Hello { .. } | C2D::Hello2 { .. } | C2D::Reattach { .. } => {}
            C2D::Ping => {
                if let Some(f) = frame_bytes(&D2C::Pong) {
                    client.enqueue(&f);
                }
            }

            C2D::CreateFolder { name } => {
                self.mutate(|s| {
                    let order = s.alloc_order();
                    s.folders.push(crate::state::Folder {
                        id: Uuid::new_v4(),
                        name,
                        collapsed: false,
                        order,
                        color_tag: None,
                    });
                });
            }
            C2D::RenameFolder { id, name } => {
                self.mutate(|s| {
                    if let Some(f) = s.folders.iter_mut().find(|f| f.id == id) {
                        f.name = name;
                    }
                });
            }
            C2D::DeleteFolder { id } => {
                self.mutate(|s| {
                    s.folders.retain(|f| f.id != id);
                    for t in s.terminals.iter_mut().filter(|t| t.folder == Some(id)) {
                        t.folder = None;
                    }
                });
            }
            C2D::SetFolderCollapsed { id, collapsed } => {
                self.mutate(|s| {
                    if let Some(f) = s.folders.iter_mut().find(|f| f.id == id) {
                        f.collapsed = collapsed;
                    }
                });
            }
            C2D::MoveFolder { id, delta } => {
                self.mutate(|s| {
                    s.folders.sort_by_key(|f| f.order);
                    if let Some(pos) = s.folders.iter().position(|f| f.id == id) {
                        let new_pos = (pos as i64 + delta as i64)
                            .clamp(0, s.folders.len() as i64 - 1) as usize;
                        let f = s.folders.remove(pos);
                        s.folders.insert(new_pos, f);
                        for (i, f) in s.folders.iter_mut().enumerate() {
                            f.order = i as i64;
                        }
                    }
                });
            }

            C2D::CreateTerminal { spec } => {
                self.create_terminal_inner(spec);
            }
            C2D::RenameTerminal { id, name } => {
                self.mutate(|s| {
                    if let Some(t) = s.terminal_mut(id) {
                        t.name = name;
                    }
                });
            }
            C2D::MoveTerminal { id, folder } => {
                self.mutate(|s| {
                    if let Some(t) = s.terminal_mut(id) {
                        t.folder = folder;
                    }
                });
            }
            C2D::ReorderTerminal { id, delta } => {
                self.mutate(|s| {
                    let folder = s.terminal(id).and_then(|t| t.folder);
                    let mut group: Vec<Uuid> = {
                        let mut g: Vec<&TerminalMeta> =
                            s.terminals.iter().filter(|t| t.folder == folder).collect();
                        g.sort_by_key(|t| t.order);
                        g.iter().map(|t| t.id).collect()
                    };
                    if let Some(pos) = group.iter().position(|&t| t == id) {
                        let new_pos =
                            (pos as i64 + delta as i64).clamp(0, group.len() as i64 - 1) as usize;
                        let t = group.remove(pos);
                        group.insert(new_pos, t);
                        for (i, tid) in group.iter().enumerate() {
                            // Re-pack orders within the group, keeping global uniqueness loose.
                            if let Some(term) = s.terminal_mut(*tid) {
                                term.order = i as i64;
                            }
                        }
                    }
                });
            }
            C2D::SetAutoRestore { id, auto } => {
                self.mutate(|s| {
                    if let Some(t) = s.terminal_mut(id) {
                        t.auto_restore = auto;
                    }
                });
            }
            C2D::SetColorTag { id, tag } => {
                self.mutate(|s| {
                    if let Some(t) = s.terminal_mut(id) {
                        t.color_tag = tag;
                    }
                });
            }
            C2D::SetFolderColor { id, tag } => {
                self.mutate(|s| {
                    if let Some(f) = s.folders.iter_mut().find(|f| f.id == id) {
                        f.color_tag = tag;
                    }
                });
            }
            C2D::DeleteTerminal { id } => {
                self.delete_terminal_inner(id);
            }
            C2D::RestartTerminal { id } => self.launch_from_conn(id),
            C2D::KillTerminal { id } => {
                self.cancel_reconnect(id);
                // remote-persistence: Kill means the session, not just this
                // connection to it.
                self.persist_end_remote(id, false);
                // Killer cloned under the sessions lock, TerminateProcess
                // outside it (the C2D::Input if-let-temporary class).
                if let Some(mut k) = self.kill_handle(id) {
                    #[cfg(test)]
                    testpoint::hit_for("kill-cloned", id);
                    let _ = k.kill();
                }
            }

            C2D::Attach { id, cols, rows } => {
                if let Some(sub) = reattach {
                    if !sub_current(client, id, sub) {
                        log::info!("terminal {id}: a stale re-attach (the client detached or attached again since its reset) — ignored");
                        return;
                    }
                }
                // Bring the session to the attacher's grid size FIRST (0 =
                // unknown, skip): serialization then happens at the client's
                // own height, so the relative cursor placement is exact — a
                // shorter client would otherwise clamp cursor-up moves at its
                // viewport top (the "floating cursor" bug) — and the resize
                // itself makes the shell repaint into the new geometry.
                if cols >= 2 && rows >= 2 {
                    self.do_resize(id, cols, rows);
                }
                // Grid for a dead-terminal reconstruction: the attacher's
                // size, else the terminal's last known size (launch()'s
                // fallback rules). Read from state BEFORE the journal lock —
                // state must never be taken under a journal lock.
                let (eff_cols, eff_rows) = if cols >= 2 && rows >= 2 {
                    (cols.clamp(2, 1000), rows.clamp(2, 1000))
                } else {
                    let state = self.state.lock();
                    state
                        .terminal(id)
                        .filter(|t| t.last_cols >= 2 && t.last_rows >= 2)
                        .map(|t| (t.last_cols.clamp(2, 1000), t.last_rows.clamp(2, 1000)))
                        .unwrap_or((session::DEFAULT_COLS, session::DEFAULT_ROWS))
                };
                // Live primary-screen sessions get a serialized grid
                // reconstruction (preface + mirror, seam-free). Dead
                // terminals get the same reconstruction from a scratch-parse
                // of their journal tail (perf-wave-3 — see serialize_dead;
                // a tail that ends inside the alt screen reconstructs the
                // restored PRIMARY grid since the render-bugs pass). LIVE
                // alt-screen gets a scratch-parsed reconstruction too:
                // primary underlay + the frozen alt frame, width-correct at
                // any attacher size (serialize_live_alt — the raw-tail
                // fallback this replaced was width-honest only at recorded
                // geometry: the restored-claude width-mismatch garble).
                let arcs = self.sessions.lock().get(&id).map(|s| {
                    (
                        s.term.clone(),
                        s.preface.clone(),
                        s.win32_input.clone(),
                        s.prompt.clone(),
                        s.last_output.clone(),
                    )
                });
                // D14 family verdict, read BEFORE the journal lock (state
                // must never be taken under a journal lock).
                let cmd_family = arcs.is_some() && self.is_cmd_family(id);
                // SLEEP freeze-frame: the asleep flag, read before the
                // journal lock for the same reason. Only a DEAD session can
                // present Asleep, so the live arm never pays the read.
                let asleep = arcs.is_none()
                    && self.state.lock().terminal(id).is_some_and(|t| t.asleep);
                // Restored-history hints (proto 7): inputs snapshotted under
                // the journal lock, computed AFTER it drops (the mapping
                // parse is milliseconds — too long for the lock), enqueued at
                // the very end of the attach sequence. The GUI re-bases the
                // rows by its own history growth, so Output frames slipping
                // in between are harmless.
                // (journal tail, tail base offset, replay bytes, block recs).
                type HintInputs = (Vec<u8>, u64, Vec<u8>, Vec<crate::state::BlockRec>);
                let mut hint_job: Option<HintInputs> = None;
                // R15 (CD-2, Astra lock audit): the serialization's perf line,
                // decided under the journal lock and EMITTED after it
                // (`attach_diag` — the logger writes a file synchronously;
                // R14 logged it, and the refusal below, under `Journal`,
                // stalling this terminal's ingest behind the log file).
                let mut ser_perf: Option<(usize, u128)> = None;
                if let Ok(journal) = self.journal(id) {
                    // pw1 LOCK SPLIT (live-alt arm only): serialize_live_alt
                    // scratch-parses the full 2MB tail — measured 19-24ms on
                    // an SGR-dense claude tail, ~6× the primary arm — and it
                    // used to run entirely under the journal lock, stalling
                    // the terminal's INGEST (which holds this lock across
                    // parse+append+fanout) for the whole parse on every
                    // attach to a live TUI: GUI boot/reconnect with claudes
                    // open. Split: hold 1 snapshots the tail + its end
                    // offset (sub-ms, page-cached read), the parse runs with
                    // NO lock held, and hold 2 (the `j` below) appends the
                    // raw journal delta [off0, absolute_len()) to the
                    // serialized bytes. Correctness: the serialization is a
                    // pure function of the tail (the live mirror is
                    // consulted only for the is_alt_screen routing), so
                    // "serialize at off0 + raw delta off0→off1" ≡ "serialize
                    // at off1" — the same argument that already justifies
                    // live Output frames after StreamPos; post-`do_resize`
                    // delta bytes are width-correct at the attacher's grid
                    // by construction, and a session that exits alt inside
                    // the window carries its own `?1049l` in the delta.
                    // `delta_from` loop-drains read_range's cap and refuses
                    // (None ⇒ full re-serialize under the lock, today's
                    // path) when a compaction between the holds cut the head
                    // past off0 — a truncated/gapped delta with a StreamPos
                    // at absolute_len must be impossible.
                    // r2-06: with the journal REVISION of hold 1: a splice
                    // between the holds (a held session's reattach) rewrites
                    // bytes before `off0` without moving the head past it,
                    // so `delta_from` cannot see it; a moved revision takes
                    // the full re-serialize instead of gluing post-splice
                    // bytes onto a pre-splice reconstruction.
                    let live_alt_pre: Option<(u64, u64, Vec<u8>)> = match &arcs {
                        Some((term, ..)) if serialize::is_alt_screen(&term.lock()) => {
                            let (tail, off0, rev0) = {
                                let j = journal.lock(); // hold 1
                                let tail = j.tail();
                                (tail, j.absolute_len(), j.revision())
                            };
                            let parse_t0 = perf::on().then(Instant::now);
                            let ser =
                                serialize::serialize_live_alt(&tail, eff_cols, eff_rows);
                            if let Some(t0) = parse_t0 {
                                log::info!(
                                    "[perf] attach live-alt parse id={id} tail={} us={} \
                                     (outside the journal lock)",
                                    tail.len(),
                                    t0.elapsed().as_micros()
                                );
                            }
                            #[cfg(test)]
                            testpoint::hit_for("attach-live-alt-parsed", id);
                            Some((off0, rev0, ser))
                        }
                        _ => None,
                    };
                    // R11 (Astra lock table): an asleep dead terminal's
                    // freeze-frame sidecar is read BEFORE the journal lock —
                    // it is not the journal's file (R10 read it under
                    // `Journal`, so this terminal's ingest and certifiers
                    // waited on an unrelated file). It is written only by
                    // a sleep, before its kill, so for a dead terminal it is
                    // settled by now.
                    let sleep_frame = if arcs.is_none() && asleep {
                        frame::read(id).filter(|f| f.alt)
                    } else {
                        None
                    };
                    // The journal lock spans snapshot + subscribe + Replay
                    // enqueue; ingest holds it across parse+fanout, so the
                    // serialized state and the live stream can neither miss
                    // nor double-apply a chunk. (For the live-alt arm this
                    // is hold 2 of the split above: delta read + subscribe +
                    // StreamPos share it while ingest is frozen.)
                    let j = journal.lock();
                    #[cfg(test)]
                    testpoint::hit_for("attach-journal-held", id);
                    let ser_t0 = perf::on().then(Instant::now);
                    // Raw-tail replays (the never-engaging dead-alt belt)
                    // get no hints: their bytes are not a grid
                    // serialization, so replay rows are not derivable
                    // (edge honesty — TUI frames carry no prompt rows).
                    let mut raw_tail_replay = false;
                    // Dead-arm tail, kept for the hint job below: the same
                    // lock hold means a re-read would return identical bytes
                    // — at 2MB apiece, a GUI boot attaching ~20 dead
                    // terminals paid the read twice each.
                    let mut dead_tail: Option<Vec<u8>> = None;
                    // SLEEP freeze-frame overlay engaged: the serialized
                    // scrollback underlay is topped with `?1049h` + the
                    // pre-kill frame — live-TUI semantics, so hints (whose
                    // rows point into the now-hidden primary grid) are
                    // skipped, exactly like the live alt-screen arm.
                    let mut frame_overlay = false;
                    let mut bytes = match &arcs {
                        Some((term, preface, _, _, _)) => {
                            if let Some((off0, rev0, mut ser)) = live_alt_pre {
                                // Live alt-screen: a raw journal tail is
                                // width-honest only at its recorded geometry —
                                // parsed into a client grid of a different
                                // width, 175-col rows wrap early and absolute
                                // CUPs land on the wrong rows (the restored-
                                // claude field garble). So the pre-parsed
                                // serialization (hold 1 + outside parse,
                                // above): primary underlay + `?1049h` + the
                                // frozen alt frame (capture_alt_frame —
                                // replayable at ANY client size, clip
                                // semantics; the live TUI's next repaint
                                // refreshes it). Same overlay shape as the
                                // sleep freeze-frame ⇒ hints skipped via
                                // frame_overlay. The reconstruction is a
                                // pure function of the journal, so it stays
                                // correct even if the session left the alt
                                // screen inside the split window (the delta
                                // carries the `?1049l`).
                                frame_overlay = true;
                                let delta = if j.revision() == rev0 { j.delta_from(off0) } else { None };
                                match delta {
                                    Some(delta) => {
                                        ser.extend_from_slice(&delta);
                                        ser
                                    }
                                    // Compaction cut the head past off0
                                    // between the holds (needs >REPLAY_MAX
                                    // appended in ~20ms — contract-level),
                                    // a splice rewrote it (r2-06), or a read
                                    // error: never emit a gapped stream —
                                    // redo the whole serialize under the
                                    // lock, today's exact path.
                                    None => serialize::serialize_live_alt(
                                        &j.tail(),
                                        eff_cols,
                                        eff_rows,
                                    ),
                                }
                            } else {
                                let t = term.lock();
                                if serialize::is_alt_screen(&t) {
                                    // Route raced (the session entered the
                                    // alt screen in the µs between the
                                    // split's probe and this lock): fall
                                    // back to the pre-split under-lock
                                    // serialize.
                                    drop(t);
                                    frame_overlay = true;
                                    serialize::serialize_live_alt(
                                        &j.tail(),
                                        eff_cols,
                                        eff_rows,
                                    )
                                } else {
                                    serialize::serialize_term(&t, Some(&preface.lock()))
                                }
                            }
                        }
                        None => {
                            let tail = j.tail();
                            match serialize::serialize_dead(&tail, eff_cols, eff_rows) {
                                Some(mut b) => {
                                    // Asleep + a valid frame sidecar: replay
                                    // the frozen alt frame over the underlay.
                                    // Missing/corrupt frame (frame::read
                                    // removes corrupt files) = exactly the
                                    // pre-freeze behavior.
                                    if let Some(f) = &sleep_frame {
                                        b.extend_from_slice(b"\x1b[?1049h");
                                        b.extend_from_slice(&f.bytes);
                                        frame_overlay = true;
                                    }
                                    dead_tail = Some(tail);
                                    b
                                }
                                None => {
                                    raw_tail_replay = true;
                                    tail
                                }
                            }
                        }
                    };
                    ser_perf = ser_t0.map(|t0| (bytes.len(), t0.elapsed().as_micros()));
                    // Re-assert win32-input-mode for the attaching client:
                    // private mode 9001 isn't tracked by the mirror Term, and
                    // the client's key encoder keys off seeing it.
                    if arcs
                        .as_ref()
                        .is_some_and(|(_, _, w, _, _)| w.load(Ordering::Relaxed))
                    {
                        bytes.extend_from_slice(b"\x1b[?9001h");
                    }
                    // Absolute stream offset where live Output resumes for
                    // this client. Ingest holds this same journal lock across
                    // append+fanout, so absolute_len here is exactly where
                    // the first post-Replay Output frame begins.
                    let stream_off = j.absolute_len();
                    // Hint inputs (proto 7): hooked sessions with a
                    // grid-serialized replay. The tail + base are snapshotted
                    // under this same lock so they are exactly the bytes the
                    // replay reflects — and BEFORE the publication boundary
                    // below (a file read never runs under `clients`); the
                    // block records they pair with are the ones the boundary
                    // publishes. The Replay frame is built from a BORROW of
                    // `bytes` (replay_frame), so the serialized grid MOVES
                    // into the hint job — no clone; and the dead arm's
                    // already-read tail is reused instead of re-read.
                    let rframe = replay_frame(id, &bytes);
                    let hint_tail = if !raw_tail_replay
                        && !frame_overlay
                        && self.blocks.lock().get(&id).is_some_and(|s| s.epoch > 0)
                    {
                        let tail = dead_tail.take().unwrap_or_else(|| j.tail());
                        let tail_base = j.absolute_len() - tail.len() as u64;
                        (!tail.is_empty()).then_some((tail, tail_base))
                    } else {
                        None
                    };
                    #[cfg(test)]
                    testpoint::hit_for("attach-sync", id);
                    // R14 (CD-2, Astra 10b): subscribe, read the block state
                    // and enqueue Replay → StreamPos → Blocks in ONE
                    // publication boundary (`subscribe_synced`), still under
                    // the journal lock (no live Output before them). R13
                    // read the block state here, subscribed later and
                    // enqueued the frame it had read: a close published in
                    // between (`resolve_pre_close` needs no journal lock)
                    // reached no one, and the new subscriber kept the old
                    // open record.
                    let frames: Vec<Arc<[u8]>> = rframe
                        .into_iter()
                        .chain(frame_bytes(&D2C::StreamPos { id, off: stream_off }))
                        .collect();
                    let Some(full) = self.subscribe_synced(client, id, reattach, &frames) else {
                        drop(j);
                        attach_diag(id, ser_perf, true);
                        return;
                    };
                    if let (Some((tail, tail_base)), Some((epoch, recs))) = (hint_tail, full) {
                        if epoch > 0 {
                            hint_job = Some((tail, tail_base, bytes, recs));
                        }
                    }
                    // Cold-attach prompt certification (task #15): enqueued
                    // AFTER Replay/StreamPos/Blocks so the GUI has the mirror
                    // reconstructed and the scanner enabled before it seeds.
                    // Computed in the POST-resize mirror, so line/col land in
                    // the just-serialized coordinate space (the client resized
                    // us first, then we serialized; the reconstructed cursor
                    // sits at exactly this cell). at_prompt = a 133;B fired
                    // with no command running; clean = the cursor hasn't moved
                    // off the prompt end since (empty input buffer). prompt_end
                    // carries the CLEAN column (not the typed cursor) so a
                    // dirty prompt's replayed cursor won't match it GUI-side
                    // and stays manual-arm. Skipped for alt-screen (raw tail
                    // replay, no meaningful prompt cell).
                    if let Some((term, _, _, prompt, last_output)) = &arcs {
                        let mark = *prompt.lock();
                        let open_none = self
                            .blocks
                            .lock()
                            .get(&id)
                            .map(|s| s.open.is_none())
                            .unwrap_or(false);
                        let t = term.lock();
                        let alt = serialize::is_alt_screen(&t);
                        let cur = t.grid().cursor.point;
                        let (cur_line, cur_col) = (cur.line.0, cur.column.0);
                        drop(t);
                        let at_prompt = !alt && mark.is_some() && open_none;
                        let (pe_col, mut clean) = match mark {
                            Some(col) => (col, at_prompt && col == cur_col),
                            None => (cur_col, false),
                        };
                        // D14 (P6b): cmd's prompt latch is weak — no exec
                        // hook ever clears it while a typed command runs, so
                        // a `clean` verdict additionally needs the session
                        // output-quiet ≥300ms (the cursor-col match above is
                        // already required). The GUI's own cursor_clean stays
                        // the cover gate either way; this keeps the certified
                        // bit honest for probes and cold arms.
                        if clean && cmd_family {
                            clean = now_ms()
                                .saturating_sub(last_output.load(Ordering::Relaxed))
                                >= CMD_QUIET_MS;
                        }
                        if let Some(f) = frame_bytes(&D2C::PromptState {
                            id,
                            at_prompt,
                            line: cur_line,
                            col: pe_col as u32,
                            clean,
                        }) {
                            client.enqueue(&f);
                        }
                    }
                    drop(j);
                }
                attach_diag(id, ser_perf, false);
                // Restored-history anchors (proto 7): computed on the hint
                // worker pool (r2 boot-perf 1 — ~25ms per hooked terminal,
                // previously serial on this one conn thread for the whole
                // boot attach cycle) and enqueued whenever ready. Output
                // frames may land first; the GUI re-bases hint rows by its
                // history growth since the Replay parse and re-verifies each
                // hint against its grid.
                if let Some((tail, tail_base, replay, recs)) = hint_job {
                    self.hints.submit(HintJob {
                        label: "attach",
                        id,
                        tail,
                        tail_base,
                        replay,
                        recs,
                        cols: eff_cols,
                        rows: eff_rows,
                        targets: vec![Arc::downgrade(client)],
                    });
                }
            }
            C2D::Detach { id } => {
                // R13 (CD-1): also out of any suspension holding it.
                detach_client(client, id);
            }
            C2D::Input { id, bytes } => {
                // The one input path (`write_user_input`): the user typing
                // takes the shell back from a chain re-establish (F2),
                // supersedes a completion query (flushing a payload the shell
                // is parked on ahead of these bytes), and is routed around a
                // hook injection — a submitted line keeps it waiting for the
                // shell's answer, half-typed bytes abandon it, and input that
                // arrives while the shell is parked in its `read`s is HELD
                // and written right after the payload. Pulse's own lines are
                // typed under the same per-terminal writer lock, so nothing
                // can interleave. The writer is cloned out of the sessions
                // map first (a full ConPTY input pipe blocks write_all
                // indefinitely; the global guard must never be held across
                // it).
                let _ = self.write_user_input(id, &bytes, "user input");
            }
            C2D::Resize { id, cols, rows } => self.do_resize(id, cols, rows),

            C2D::DebugDump => {
                // Probe support: write every live session's three size views
                // (headless Term, PTY, persisted state) to a file the probe
                // polls. File-based so the GUI's D2C match needs no new arm.
                let state_dims: HashMap<Uuid, (u16, u16)> = self
                    .state
                    .lock()
                    .terminals
                    .iter()
                    .map(|t| (t.id, (t.last_cols, t.last_rows)))
                    .collect();
                let mut entries = Vec::new();
                {
                    // Handles first; `sessions` released before any master
                    // or term lock (G11).
                    let handles: Vec<_> =
                        self.sessions.lock().iter().map(|(sid, s)| (*sid, s.term.clone(), s.master.clone())).collect();
                    for (sid, term, master) in &handles {
                        #[cfg(test)]
                        testpoint::hit_for("debug-master", *sid);
                        let (term_cols, term_rows) = {
                            use alacritty_terminal::grid::Dimensions;
                            let t = term.lock();
                            (t.columns() as u16, t.screen_lines() as u16)
                        };
                        let (pty_cols, pty_rows) = master
                            .lock()
                            .get_size()
                            .map(|sz| (sz.cols, sz.rows))
                            .unwrap_or((0, 0));
                        let (state_cols, state_rows) =
                            state_dims.get(sid).copied().unwrap_or((0, 0));
                        entries.push(crate::protocol::DebugTermInfo {
                            id: *sid,
                            term_cols,
                            term_rows,
                            pty_cols,
                            pty_rows,
                            state_cols,
                            state_rows,
                        });
                    }
                }
                // Atomic swap so the probe never reads a half-written file.
                let path = data_dir().join("debug_dump.json");
                let tmp = data_dir().join("debug_dump.json.tmp");
                if let Ok(data) = serde_json::to_vec_pretty(&entries) {
                    if std::fs::write(&tmp, data).is_ok() {
                        let _ = std::fs::rename(&tmp, &path);
                    }
                }
            }

            C2D::BlockText { id, start_off } => {
                // Leaf blocks lock: find the record; clone; drop the lock.
                let rec = self.blocks.lock().get(&id).and_then(|s| {
                    s.recs.iter().find(|r| r.start_off == start_off).cloned()
                });
                let Some(rec) = rec else {
                    log::debug!("BlockText: unknown block {start_off} for {id}");
                    return;
                };
                let (text, truncated) = self.block_text(id, &rec);
                if let Some(f) = frame_bytes(&D2C::BlockText {
                    id,
                    start_off,
                    text,
                    truncated,
                }) {
                    client.enqueue(&f); // requester only — a reply, not a broadcast
                }
            }

            C2D::Shutdown => {
                log::info!("shutdown requested");
                let sd_t0 = perf::on().then(Instant::now);
                // 100%-persistence contract: conhost renders text on an
                // ASYNCHRONOUS frame, so output the shell already produced
                // (e.g. the tail rows of an `ls` run moments before an
                // --install) can still be in the ConPTY pipe when the frame
                // arrives. Exiting immediately dropped those bytes on the
                // floor — the journal truncated mid-table and the restore
                // replayed the loss forever (field-confirmed 3×). Drain
                // until every session has been output-quiet before flushing.
                self.drain_output_tail(Duration::from_millis(2000));
                let drain_done = sd_t0.map(|t| t.elapsed().as_millis());
                self.flush_all();
                if let (Some(t0), Some(d)) = (sd_t0, drain_done) {
                    log::info!(
                        "[perf] shutdown drain_ms={d} flush_ms={}",
                        t0.elapsed().as_millis() as u64 - d as u64
                    );
                }
                // The LAST write before the process dies: a failure here
                // (disk full, AV lock) is invisible until the user reboots
                // into wrong terminals — log it, always (C1).
                let save = self.state_snapshot(&self.state.lock());
                if let Err(e) = save.write() {
                    // The last write before the process dies did not land.
                    log::error!("shutdown final save: {e}");
                }
                std::process::exit(0);
            }

            // P5 controller channel. HelloCtl is only valid as the first
            // frame (consumed by handle_client); ignore it here like Hello.
            C2D::HelloCtl { .. } => {}
            C2D::Ctl { req_id, req } => self.handle_ctl(client, req_id, req),

            // P6b §5.2: the submission ledger for exec-less shells (cmd).
            C2D::SubmitCommand { id, cmd, write } => {
                self.submit_command(client, id, cmd, write)
            }

            // SLEEP (proto 9): the GUI's post-confirm verbs. No busy gate
            // here — the GUI gate/confirm modal already ran (§7.1); the
            // shared core re-filters to presented-Running anyway. Worker
            // thread per S19: handle_client reads frames sequentially, and
            // a 2s inline drain would freeze typing in every other terminal
            // on this connection.
            C2D::SleepTerminal { id } => {
                let core = self.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("sleep-{}", &id.to_string()[..8]))
                    .spawn(move || {
                        let _ = catch_unwind(AssertUnwindSafe(move || {
                            core.sleep_terminals(&[id]);
                        }));
                    });
            }
            C2D::SleepFolder { folder } => {
                let core = self.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("sleep-f-{}", &folder.to_string()[..8]))
                    .spawn(move || {
                        let _ = catch_unwind(AssertUnwindSafe(move || {
                            let members = core.folder_sleep_members(folder);
                            core.sleep_terminals(&members);
                        }));
                    });
            }
            C2D::WakeFolder { folder } => {
                let members = self.folder_wake_members(folder);
                self.wake_staggered(members);
            }
            C2D::CancelReconnect { id } => {
                self.cancel_reconnect(id);
            }
            C2D::RetryReconnect { id } => {
                // Dead-relaunch fix b (proto 13) + ssh-reestablish F1:
                // user-initiated retry — same supervision, entered by
                // explicit consent instead of the hooks_were_live auto-gate,
                // UNLIMITED attempts (30s ceiling) until success or Cancel.
                // The typed refusal is for the ctl surface; a stale GUI
                // click's refusal is simply inert (idempotent by gate).
                let _ = self.manual_reconnect(id);
            }
            // remote-completion (proto 14): a composer Tab asking for a
            // directory listing only the remote shell can take. Answered from
            // the prefetch cache when possible, else by one bash-only query on
            // the hook channel — strictly a side channel (see `completion`).
            C2D::RequestCompletion { id, dir } => self.comp_request(client, id, &dir),

            C2D::SetAutoReconnect { id, on } => {
                self.mutate(|s| {
                    if let Some(t) = s.terminal_mut(id) {
                        t.shell_cfg.get_or_insert_with(Default::default).auto_reconnect = on;
                    }
                });
                if !on {
                    self.cancel_reconnect(id);
                }
            }
            C2D::SetRemotePersist { id, on } => {
                self.mutate(|s| {
                    if let Some(t) = s.terminal_mut(id) {
                        t.shell_cfg.get_or_insert_with(Default::default).remote_persist = on;
                    }
                });
            }
            C2D::PersistHostConsent { id, allow: _ } => {
                // A proto-15 answer names no question: refused (the GUI of
                // this build sends PersistHostAnswer).
                log::info!("terminal {id}: a persistence answer without its question's nonce (an older app) — refused");
            }
            C2D::RemoteSessions { id } => self.remote_list_for(client, id, None),
            C2D::RemoteEnd { id, session, inst } => self.remote_list_for(client, id, Some((true, session, inst))),
            C2D::RemoteAdopt { id, session } => self.remote_list_for(client, id, Some((false, session, None))),
            C2D::PersistHostAnswer { id, allow, host, nonce } => {
                if let Err((_, msg)) = self.persist_set_host_consent(id, allow, Some(&host), Some(nonce)) {
                    log::debug!("terminal {id}: persistence answer ignored ({msg})");
                }
            }
        }
    }

    /// P6b §5.2 `C2D::SubmitCommand`: record (and optionally write) a command
    /// for an exec-less shell. Single-line only — cmd executes each line at
    /// its own prompt, so one record for N lines would be a lie (Q2 keeps the
    /// multi-line ledger out of v1). The synthetic block opens at the
    /// PRE-WRITE journal head so everything the submission causes (echo +
    /// output) lands inside it; the next token-checked `pre` closes it via
    /// the existing on_pre path (exit None — honest, D7).
    fn submit_command(&self, client: &Arc<ClientConn>, id: Uuid, cmd: String, write: bool) {
        // F2: a composer submission is the user driving the shell — any
        // in-flight nested-chain re-establish stops.
        self.cancel_reestablish(id, "user input");
        // remote-completion: a submission supersedes any in-flight query and
        // closes the lane until the next prompt (see `comp_on_input`). The
        // hook injection is told at the WRITE below (`write_user_input`): a
        // refused submission types nothing, so it must not make the
        // injection wait for an answer that will never come.
        self.comp_on_input(id);
        if let Err(msg) = validate_submit_command(&cmd) {
            log::warn!("SubmitCommand for {id} refused: {msg}");
            if let Some(f) = frame_bytes(&D2C::Error {
                message: format!("SubmitCommand refused: {msg}"),
            }) {
                client.enqueue(&f); // requester only — a reply, not a broadcast
            }
            return;
        }
        let cmd = cmd.trim().to_string();
        if write {
            // Submission bytes exactly like P3/P5: the mirror decides
            // bracketed paste (cmd.exe never sets DECSET 2004 — bare + \r).
            let bracketed = self
                .sessions
                .lock()
                .get(&id)
                .map(|s| s.term.clone())
                .is_some_and(|t| {
                    t.lock()
                        .mode()
                        .contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE)
                });
            let bytes = control::submission_bytes(bracketed, &cmd);
            // at_off BEFORE the write (mirror purity: input is not output —
            // nothing is journaled here; the echo needs a conhost round trip
            // so everything this submission causes lands >= at_off).
            let at_off = match self.journal(id) {
                Ok(j) => j.lock().absolute_len(),
                Err(_) => {
                    log::debug!("SubmitCommand: unknown terminal {id}");
                    return;
                }
            };
            if !self.sessions.lock().contains_key(&id) {
                log::debug!("SubmitCommand: terminal {id} is not running");
                if let Some(f) = frame_bytes(&D2C::Error {
                    message: "SubmitCommand refused: terminal is not running".into(),
                }) {
                    client.enqueue(&f);
                }
                return;
            }
            // The one input path: a whole line (the hook injection keeps
            // waiting for the shell's answer to it, or holds it while the
            // shell is parked in the injection's reads).
            let _ = self.write_user_input(id, &bytes, "user input");
            self.open_synthetic(id, cmd, at_off);
        } else {
            // Record-only: the bytes already went via Input (a GUI-observed
            // raw Enter at a cmd prompt) — open at the current head.
            let at_off = match self.journal(id) {
                Ok(j) => j.lock().absolute_len(),
                Err(_) => return,
            };
            self.open_synthetic(id, cmd, at_off);
        }
    }

    /// Open a synthetic block record (P6b §5.2): the daemon-authored
    /// equivalent of an exec hook for shells that cannot emit one. Reuses
    /// `BlockStore::open_block` (a dangling predecessor closes at this
    /// offset, MAX_RECS eviction, last_cwd stamping) and the normal
    /// incremental Blocks notify + EV_BLOCKS events. The store must exist
    /// and have been hooked (launch() rotated an epoch) — an unhooked
    /// terminal has no prompt hooks to ever CLOSE the record, so opening one
    /// would lie forever.
    pub(crate) fn open_synthetic(&self, id: Uuid, cmd: String, at_off: u64) {
        // F1 §2.4: keep a copy for the breadcrumb append below — the store
        // takes ownership of the record's cmd.
        let chain_cmd = cmd.clone();
        let outcome = {
            let mut map = self.blocks.lock();
            let Some(store) = map.get_mut(&id) else {
                log::debug!("open_synthetic: no block store for {id}");
                return;
            };
            if store.epoch == 0 {
                log::debug!("open_synthetic: terminal {id} was never hooked; dropped");
                return;
            }
            // cmd's static pre carries no cwd payload; last_cwd is kept fresh
            // from the adjacent OSC 9;9 (on_block_event's fill). Fall back to
            // the session's OSC cwd if no pre has landed yet this spawn.
            // D2: SYNTHETIC open — the closing pre stamps exit None
            // regardless of payload (a nested episode's returning login-shell
            // pre carries the OUTER command's exit; misattribution guard).
            let changed = store.open_block_synthetic(cmd, at_off, now_ms());
            let recs: Vec<_> = changed
                .into_iter()
                .filter_map(|i| store.recs.get(i).cloned())
                .collect();
            recs
        };
        let recs = outcome;
        if !recs.is_empty() {
            let closed: Vec<crate::state::BlockRec> = recs
                .iter()
                .filter(|r| r.end_off.is_some())
                .cloned()
                .collect();
            self.notify_blocks(id, false, recs);
            self.resolve_block_close(id, &closed);
        }
        // F1 spec §2.4: a submission inside a LIVE nested episode extends
        // the breadcrumb when it is itself a nested-shell spawn (deeper
        // hop). Both-gated inside: runtime marker + classifier.
        self.append_nested_chain(id, &chain_cmd);
        // typed-ssh-nested, cmd lane: for a family with no exec hook this
        // ledger IS the witness, so a crossing opener submitted here opens
        // the episode that `track_hook_exec` would have opened elsewhere.
        self.open_nested_chain_execless(id, &chain_cmd);
    }

    /// D14 (P6b §5.3) — the exec-less at-prompt evidence for Cmd-family
    /// terminals: with no exec hook, the 133;B prompt latch is never cleared
    /// while a typed command runs (only the NEXT pre re-cycles it), so
    /// "prompt latched + no open block" is vacuous. The strongest honest
    /// daemon-side signal is: the mirror cursor sits exactly at the latched
    /// prompt-end column on its row, AND the session has been output-quiet
    /// ≥ 300ms. Residual risk (an interactive app idling with a prompt-shaped
    /// screen) is documented; `--force` exists.
    fn cmd_prompt_evidence(&self, id: Uuid) -> bool {
        let arcs = self
            .sessions
            .lock()
            .get(&id)
            .map(|s| (s.term.clone(), s.prompt.clone(), s.last_output.clone()));
        let Some((term, prompt, last_output)) = arcs else {
            return false;
        };
        let Some(col) = *prompt.lock() else {
            return false;
        };
        let cur_col = term.lock().grid().cursor.point.column.0;
        if cur_col != col {
            return false;
        }
        now_ms().saturating_sub(last_output.load(Ordering::Relaxed)) >= CMD_QUIET_MS
    }

    /// Whether `id`'s family is Cmd (P6b routing: the submission ledger and
    /// the D14 gate additions apply only there).
    fn is_cmd_family(&self, id: Uuid) -> bool {
        let state = self.state.lock();
        state.terminal(id).is_some_and(|t| {
            matches!(
                crate::state::shell_family(&t.kind, &t.program, &t.args),
                crate::state::ShellFamily::Cmd
            )
        })
    }

    /// Resize a terminal's PTY + headless Term + persisted last_* size.
    /// Clamped to sane bounds before anything touches the grid: alacritty's
    /// Grid neither validates nor caps (0 rows/cols underflows indices;
    /// 65535×65535 tries to allocate billions of cells inside the broker) and
    /// ConPTY coordinates are i16. No-op resizes are skipped (ConPTY treats
    /// every ResizePseudoConsole as real work). No snapshot broadcast —
    /// nothing user-visible changed. State is saved only on change so a
    /// repeated-size storm can't become an fsync storm.
    /// J15: bring terminal `id`'s PTY and mirror to the size `state` holds
    /// (spawned at `spawned`), with no global lock held across the ConPTY
    /// call. A Resize racing it applies its own size; this re-reads `state`
    /// after applying and repeats until they agree, so the newest size
    /// always wins.
    fn apply_state_size(&self, id: Uuid, spawned: (u16, u16)) {
        // K13: one pass, no retry cap. The size to apply is read UNDER the
        // session's master lock from the desired-size mirror (written with
        // state): a Resize that lands meanwhile either finished before this
        // takes the lock (its size is what is read here) or runs after it
        // (and applies the newest size itself). A stale size never wins.
        let handles = self.sessions.lock().get(&id).map(|s| (s.master.clone(), s.term.clone()));
        let Some((master, term)) = handles else { return };
        #[cfg(test)]
        testpoint::hit_for("catch-up-read", id);
        let master = master.lock();
        let Some((c, r)) = self.size_want.lock().get(&id).copied().filter(|(c, r)| *c >= 2 && *r >= 2) else { return };
        if (c, r) == spawned {
            return;
        }
        let was = {
            use alacritty_terminal::grid::Dimensions;
            let t = term.lock();
            (t.columns(), t.screen_lines())
        };
        if was != (c as usize, r as usize) {
            #[cfg(test)]
            testpoint::hit_for("catch-up-resize", id);
            // r3-10: the stream records its own geometry change (see
            // `stamp_geometry`), BEFORE conhost can repaint at the new size.
            self.stamp_geometry(id, was, (c, r));
            // Conhost-parity grow, mirror FIRST — see do_resize.
            serialize::resize_conhost(&mut term.lock(), c as usize, r as usize);
            #[cfg(test)]
            testpoint::hit_for("pty-resize", id);
            let _ = master.resize(portable_pty::PtySize { rows: r, cols: c, pixel_width: 0, pixel_height: 0 });
            log::info!("[resize] {id} {c}x{r} (post-spawn catch-up)");
        }
    }

    /// r3-10, the PTY-resize repaint bug: record a PTY geometry change IN
    /// THE STREAM — journal + fanout, never the mirror (which `do_resize`
    /// resizes itself) — as two XTWINOPS window-size reports: the size the
    /// bytes so far were written at, then the size from here on.
    ///
    /// Every journal re-parse (the attach hint mapping that re-mints history
    /// covers and exit chips, the dead/restore reconstruction, the restore
    /// preface) follows the stream's own reports (`scratch_segments`) and
    /// assumed "conhost stamps every resize repaint". It does not: the
    /// inbox ConPTY repaints after `ResizePseudoConsole` WITHOUT a report
    /// (sandbox journal, 2026-12-08: a 109x40 and a 205x74 repaint, neither
    /// stamped). Parsed at the old size, the repaint's `CSI H` + N rows lands
    /// on the wrong rows — rows duplicate in the reconstruction and every
    /// block checkpoint drifts past verification, so the next attach (a GUI
    /// restart, a second window, a restore) came back with NO covers, NO
    /// exit chips and NO gutter. The daemon is the one party that knows the
    /// true geometry at every byte, so it writes it down.
    ///
    /// Clients parse the reports as no-ops (CSI 8 t is unhandled by the VT
    /// parser) and count them in their stream position, so block offsets
    /// stay identical on both sides. Called with the session's `master`
    /// held and NOTHING else; the journal lock (order 6, after `master`) is
    /// released again before the caller's blocking ConPTY call.
    fn stamp_geometry(&self, id: Uuid, was: (usize, usize), to: (u16, u16)) {
        self.emit_output(id, &serialize::geometry_stamp(was, to));
    }

    fn do_resize(&self, id: Uuid, cols: u16, rows: u16) {
        let cols = cols.clamp(2, 1000);
        let rows = rows.clamp(2, 1000);
        let perf_t0 = perf::on().then(Instant::now);
        let mut save_us = 0u64;
        let save = {
            let mut state = self.state.lock();
            match state.terminal_mut(id) {
                Some(t) if (t.last_cols, t.last_rows) != (cols, rows) => {
                    t.last_cols = cols;
                    t.last_rows = rows;
                    // K13: the desired grid's mirror, written with it.
                    self.size_want.lock().insert(id, (cols, rows));
                    Some(self.state_snapshot(&state))
                }
                _ => None,
            }
        };
        if save.is_some() {
            let t0 = perf_t0.map(|_| Instant::now());
            self.write_state(save, "last_cols/rows");
            save_us = t0.map(|t| t.elapsed().as_micros() as u64).unwrap_or(0);
        }
        // Clone the per-session handles out and resize OUTSIDE the global
        // sessions mutex: ResizePseudoConsole is a synchronous cross-process
        // call into conhost, and the mirror reflow walks up to 2000
        // scrollback lines — neither belongs inside a lock every C2D::Input
        // contends. The per-session master mutex (held across check+apply)
        // serializes concurrent resizes of the same terminal, so the
        // unchanged-check/apply pairing stays atomic per terminal.
        let handles = self
            .sessions
            .lock()
            .get(&id)
            .map(|s| (s.master.clone(), s.term.clone()));
        #[cfg(test)]
        testpoint::hit_for("resize-apply", id);
        if let Some((master, term)) = handles {
            let master = master.lock();
            // K13: the NEWEST desired size, read at the per-session
            // boundary — a resize overtaken by a newer one applies that.
            let (cols, rows) = self.size_want.lock().get(&id).copied().unwrap_or((cols, rows));
            let was = {
                use alacritty_terminal::grid::Dimensions;
                let t = term.lock();
                (t.columns(), t.screen_lines())
            };
            if was != (cols as usize, rows as usize) {
                // r3-10: the stream records its own geometry change BEFORE
                // the ConPTY call, so conhost's repaint at the new size can
                // never precede it in the journal (`stamp_geometry`).
                self.stamp_geometry(id, was, (cols, rows));
                // Conhost-parity grow (serialize::resize_conhost): a raw
                // alacritty rows-grow PULLS scrollback rows onto the screen —
                // conhost never does, and its post-resize repaint then erases
                // the pulled rows from the mirror screen while they are gone
                // from mirror history too (content silently destroyed from
                // every future attach serialization).
                // r3-10 (Neon 10 #2): the mirror is resized BEFORE the PTY.
                // Conhost repaints at the new size as soon as
                // ResizePseudoConsole lands, and the reader thread may ingest
                // that repaint before this thread gets back here: parsed into
                // a still-old mirror, a taller repaint's row feeds scrolled
                // real rows into history (doubles in every later attach). The
                // term lock is released before the blocking ConPTY call.
                let t0 = perf_t0.map(|_| Instant::now());
                serialize::resize_conhost(&mut term.lock(), cols as usize, rows as usize);
                let mirror_us = t0.map(|t| t.elapsed().as_micros() as u64).unwrap_or(0);
                #[cfg(test)]
                testpoint::hit_for("pty-resize", id);
                let t0 = perf_t0.map(|_| Instant::now());
                let _ = master.resize(portable_pty::PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                });
                let pty_us = t0.map(|t| t.elapsed().as_micros() as u64).unwrap_or(0);
                // One line per applied PTY resize so a storm is countable.
                if let Some(all) = perf_t0 {
                    log::info!(
                        "[resize] {id} {cols}x{rows} save_us={save_us} pty_us={pty_us} \
                         mirror_us={mirror_us} total_us={} boot_ms={}",
                        all.elapsed().as_micros(),
                        perf::boot_ms()
                    );
                } else {
                    log::info!("[resize] {id} {cols}x{rows}");
                }
            }
        }
    }

    /// The flush tick's coalesced state.json save, when one is due at `now`
    /// (a relabel-class change, or L: a save that failed and is retried).
    fn pump_state_save(&self, now: Instant) {
        if self.state_save.take_due_at(now) {
            let save = self.state_snapshot(&self.state.lock());
            self.write_state(Some(save), "coalesced relabel (cwd/track)");
        }
    }

    fn mutate(&self, f: impl FnOnce(&mut SharedState)) {
        let save = {
            let mut state = self.state.lock();
            f(&mut state);
            self.state_snapshot(&state)
        };
        if let Err(e) = save.write() {
            self.report_error(&format!("failed to save state: {e}"));
            self.state_save.mark();
        }
        self.broadcast_snapshot();
    }

    /// K7 TEST ONLY: which thread finalized a deferred exit (terminal ->
    /// thread name).
    #[cfg(test)]
    pub(super) fn test_finalized_on(id: Uuid) -> Option<String> {
        TEST_FINALIZED_ON.lock().get(&id).cloned()
    }

    /// K7: finalize an exit that was reported before its spawn was
    /// published — on its own short-lived thread: `on_exit` waits on the
    /// drain and decides the reconnect ladder, neither of which belongs on
    /// a launching (possibly GUI connection) thread.
    pub(super) fn finalize_exit_async(self: &Arc<Self>, id: Uuid, gen: u64, code: Option<u32>) {
        let core = self.clone();
        let spawned = std::thread::Builder::new().name(format!("exit-final-{id}")).spawn(move || {
            #[cfg(test)]
            TEST_FINALIZED_ON.lock().insert(id, std::thread::current().name().unwrap_or_default().to_string());
            core.on_exit(id, gen, code);
            #[cfg(test)]
            testpoint::hit_for("exit-finalized", id);
        });
        if spawned.is_err() {
            // M2: no thread to be had — never finalized on this (launching)
            // thread either: queued for the flush tick, which retries the
            // thread (`pump_exit_finals`).
            log::warn!("terminal {id}: no thread to finalize its exit now — queued");
            EXIT_FINALS.lock().push((id, gen, code));
        }
    }

    /// The shared 250ms flush tick's work: journal fsyncs and checkpoint
    /// certification, wait timeouts, the reconnect ladder, exit finalizers
    /// and the coalesced state save. R11 (Astra lock table): NOTHING here
    /// types into a terminal — every pump that may wait on a terminal's
    /// writer runs on `io_tick` (its own thread), so one stalled terminal
    /// can never delay another's fsync, timer or ladder.
    pub(super) fn flush_tick(self: &Arc<Self>) {
        // P5 wait timeouts ride this existing tick (inv. 5: no new polling
        // loop); zero cost while no waiter exists. 250ms granularity on
        // timeouts is documented.
        if self.waiter_count.load(Ordering::Relaxed) > 0 {
            self.expire_waiters(now_ms());
        }
        // SSH auto-reconnect backoff engine (no-op while the map is empty —
        // one lock probe per tick). Its launches always run on a worker.
        self.pump_reconnects();
        self.pump_exit_finals();
        // R12 (Astra lock table, shared workers): the journals — whose
        // certification may write a checkpoint file — come AFTER the
        // timers, the ladder and the exit finalizers, so a slow disk delays
        // only the fsyncs behind it this tick, never a timeout or a ladder
        // rung.
        let journals: Vec<_> = self.journals.lock().iter().map(|(id, j)| (*id, j.clone())).collect();
        for (jid, j) in journals {
            // The fsync itself runs OUTSIDE the journal lock (dup'd handle):
            // an echo chunk arriving during a slow fsync (saturated disk
            // queue) must not wait it out. Appends racing the sync re-mark
            // dirty; the journal only appends, so a handle taken now covers
            // every byte appended up to this point — exposure unchanged.
            // remote-persistence: the checkpoint may only name a mark the
            // disk now holds (power-cut safety), and a watermark taken
            // before a splice/compaction rewrote the file says nothing about
            // the bytes after it — one transaction (`certify_journal`). The
            // held shells' state is read BEFORE the journal is touched
            // (global lock order: the journal never holds blocks/completion),
            // and the checkpoint file is written after every lock is gone.
            self.flush_journal(jid, &j);
        }
        // pw5-F3: coalesced state.json save for relabel-class changes
        // (live_cwd folds, tracker verdicts), off the ingest/tracker
        // threads. K8: serialized under the state mutex (ordered with every
        // other save by its sequence), written after it is released. Idle
        // cost: one lock probe.
        self.pump_state_save(Instant::now());
        perf::dump_if_active();
    }

    /// R11: the terminal-io tick — the pumps that may TYPE into a terminal
    /// (and so wait on its `Session.writer`): the F2 chain re-establish, the
    /// nested-hook injections, the completion query lane, and the held
    /// sessions' timers (a window's release types held input). Its own
    /// thread (`pump-io`), never the shared flush tick. R12 (CD-5): run in
    /// an `IoScope` — the dispatcher's shared upkeep, or one terminal's
    /// steps on its lane (`io_dispatch`); unscoped (every step) only where a
    /// test drives it directly.
    pub(super) fn io_tick(self: &Arc<Self>) {
        #[cfg(test)]
        {
            let ids: Vec<Uuid> = self.sessions.lock().keys().copied().collect();
            for id in ids.into_iter().filter(|id| io_mine(*id)) {
                testpoint::hit_for("io-tick", id);
            }
        }
        // F2 nested-chain re-establish step gating (a no-op fast path: one
        // lock probe while the map is empty).
        self.pump_reestablish();
        self.pump_nesthook();
        self.pump_completion();
        self.pump_persist();
    }

    /// R12 (CD-5): the terminals with terminal-io work the pumps may do —
    /// every id an io pump's per-terminal step would visit (a chain
    /// re-establish, a hook injection, a completion lane, a held runtime,
    /// an in-band upload). One map at a time, each lock released before the
    /// next.
    fn io_candidates(&self) -> Vec<Uuid> {
        let mut ids: HashSet<Uuid> = HashSet::new();
        ids.extend(self.reestablish.lock().keys().copied());
        ids.extend(self.nesthooks.lock().keys().copied());
        // r2-06 follow-up: only terminals with completion work (see
        // `CompState::needs_io`) — not every hooked pwsh/cmd tab.
        ids.extend(self.completion.lock().iter().filter(|(_, s)| s.needs_io()).map(|(id, _)| *id));
        ids.extend(self.persist.lock().keys().copied());
        let owned = self.test_upload_scope();
        ids.extend(persist::upload_ids().into_iter().filter(|u| owned.as_ref().is_none_or(|o| o.contains(u))));
        let mut ids: Vec<Uuid> = ids.into_iter().collect();
        ids.sort_unstable();
        ids
    }

    /// R12 (CD-5, Opus A low, Astra lock table): one terminal-io tick,
    /// DISPATCHED PER TERMINAL. The pumps' shared upkeep (expiry of
    /// promotion records, the pending-kill queue, the quiescence map's
    /// pruning) runs here, on the dispatching thread; each terminal's own
    /// steps run on that terminal's lane (`IoLanes`) — so a step parked on
    /// one terminal's writer (a PTY whose input buffer is full, a pipe-lane
    /// child not reading its stdin) delays that terminal only. A lane still
    /// busy with its previous tick is skipped (never two ticks of one
    /// terminal at once). R11 ran the four pumps one after another over
    /// every terminal on one thread: one blocked writer stopped every other
    /// terminal's injections, completion, held-input releases and upload
    /// and hold timers. R15 (CD-5, Astra lock audit): a lane that cannot be
    /// started is tried again on a later tick, its steps waiting meanwhile —
    /// never run inline on this shared thread (R12 did: one blocked writer
    /// there delayed every other terminal again).
    ///
    /// Locks: none held while dispatching; each candidate map is read in
    /// its own hold. What a lane's pumps hold while they block is theirs
    /// (that terminal's `Session.writer`, per the Core order).
    pub(super) fn io_dispatch(self: &Arc<Self>, lanes: &mut IoLanes) {
        in_io_scope(IoScope::Shared, || self.io_tick());
        let ids = self.io_candidates();
        // A lane whose terminal has no io work left ends (its sender
        // dropped) — never while it is still working (a stuck lane keeps
        // its place, so a returning terminal never gets a second one).
        lanes.lanes.retain(|id, lane| ids.binary_search(id).is_ok() || lane.busy.load(Ordering::SeqCst));
        lanes.refused.retain(|id| ids.binary_search(id).is_ok());
        for id in ids {
            let lane = match lanes.lanes.entry(id) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => match IoLane::start(self, id) {
                    Some(lane) => {
                        lanes.refused.remove(&id);
                        v.insert(lane)
                    }
                    None => {
                        // R15 (CD-5, Astra lock audit): its steps wait for a
                        // lane — the entry stays vacant, so the next tick
                        // (250 ms) tries again. Never inline here: R12 ran
                        // the terminal's tick on this shared dispatcher, so
                        // a step parked on its writer (a full ConPTY input
                        // buffer) stopped every other terminal's io.
                        if lanes.refused.insert(id) {
                            log::warn!("terminal {id}: its terminal-io lane could not start — retried on the next tick");
                        }
                        continue;
                    }
                },
            };
            if lane.busy.swap(true, Ordering::SeqCst) {
                #[cfg(test)]
                testpoint::hit_for("io-lane-busy", id);
                continue;
            }
            if lane.tx.try_send(()).is_err() {
                // Its thread is gone (it cannot be: its loop catches every
                // tick's panic) — never leave it marked busy for good.
                lane.busy.store(false, Ordering::SeqCst);
                lanes.lanes.remove(&id);
            }
        }
    }

    /// R12 (CD-5): start the `pump-io` dispatcher (a 250ms tick of
    /// `io_dispatch`). When its thread cannot start, `on_flush` is set: the
    /// flush tick then dispatches (`flush_io_duty`) — R11 only logged it,
    /// and held windows, injections, completion and the chain re-establish
    /// never advanced (held input sat until an exit).
    pub(super) fn start_io_pump(self: &Arc<Self>, on_flush: &AtomicBool) {
        let io_core = self.clone();
        #[cfg(test)]
        let refused = TEST_IO_PUMP_REFUSED.with(|r| r.get());
        #[cfg(not(test))]
        let refused = false;
        let spawned = if refused {
            Err(std::io::Error::other("TEST: no thread for pump-io"))
        } else {
            std::thread::Builder::new().name("pump-io".into()).spawn(move || {
                let mut lanes = IoLanes::default();
                loop {
                    std::thread::sleep(Duration::from_millis(250));
                    let tick = catch_unwind(AssertUnwindSafe(|| io_core.io_dispatch(&mut lanes)));
                    if let Err(e) = tick {
                        log::error!("terminal-io dispatch panicked: {}", session::panic_payload(&e));
                    }
                }
            })
        };
        if let Err(e) = spawned {
            log::error!("the terminal-io pump could not start: {e} — its dispatch rides the flush tick");
            on_flush.store(true, Ordering::SeqCst);
        }
    }

    /// R12 (CD-5): the flush thread's terminal-io duty — the dispatch, when
    /// `pump-io` could not start (`start_io_pump`). The dispatch itself
    /// never waits on a writer (each terminal's steps run on its lane).
    pub(super) fn flush_io_duty(self: &Arc<Self>, on_flush: &AtomicBool, lanes: &mut IoLanes) {
        if on_flush.load(Ordering::SeqCst) {
            let tick = catch_unwind(AssertUnwindSafe(|| self.io_dispatch(lanes)));
            if let Err(e) = tick {
                log::error!("terminal-io dispatch panicked: {}", session::panic_payload(&e));
            }
        }
    }

    /// M2: finalize exits a launch could not hand a thread to (see
    /// `finalize_exit_async`) — retried on each flush tick, never inline.
    pub(super) fn pump_exit_finals(self: &Arc<Self>) {
        let queued = std::mem::take(&mut *EXIT_FINALS.lock());
        for (id, gen, code) in queued {
            let core = self.clone();
            if std::thread::Builder::new().name(format!("exit-final-{id}")).spawn(move || core.on_exit(id, gen, code)).is_err() {
                EXIT_FINALS.lock().push((id, gen, code));
            }
        }
    }

    /// Record a fast (< 3s) exit for a terminal; returns the running count.
    pub fn note_fast_exit(&self, id: Uuid, fast: bool) {
        // r2-06: a deliberate end (kill, sleep, delete: stamped before the
        // signal) says nothing about the command. Counted, killing or
        // sleeping a terminal twice within 3s of its start made its next
        // launch announce "exited immediately 2× — check the command".
        if self.expected_exits.lock().contains(&id) {
            return;
        }
        let mut map = self.fast_exits.lock();
        if fast {
            *map.entry(id).or_insert(0) += 1;
        } else {
            map.remove(&id);
        }
    }

    /// Log + broadcast an error to clients, throttled so a persistent failure
    /// (e.g. a full disk) cannot spam the wire.
    pub fn report_error(&self, msg: &str) {
        log::error!("{msg}");
        if self.error_toast_due(now_ms()) {
            self.broadcast(&D2C::Error {
                message: msg.to_string(),
            });
        }
    }

    /// r2-06: at most one error toast per 30s window, the window starting at
    /// the last toast SHOWN. The stamp used to move at every error, shown or
    /// throttled: an error recurring every few seconds (disk full at each
    /// flush tick) pushed the window forward for ever, so after the first
    /// toast no error, that one or any other, was ever shown again.
    fn error_toast_due(&self, now: u64) -> bool {
        let mut last = self.last_error_ms.load(Ordering::Relaxed);
        loop {
            if last != 0 && now.saturating_sub(last) < 30_000 {
                return false;
            }
            match self.last_error_ms.compare_exchange_weak(last, now, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return true,
                Err(seen) => last = seen,
            }
        }
    }

    /// R10 (R9-2): a restore/restart that could not be admitted — the
    /// previous spawn's exit was still being retired at the bound. Said to
    /// every GUI, unthrottled (it answers one user action; `report_error`'s
    /// throttle could swallow it).
    fn report_launch_refused(&self, id: Uuid) {
        let name = self.state.lock().terminal(id).map(|t| t.name.clone());
        let Some(name) = name else { return };
        let message = format!("\"{name}\" was not restarted: its previous process is still being cleaned up — try again in a moment");
        log::warn!("terminal {id}: {message}");
        self.broadcast(&D2C::Error { message });
    }

    /// Planned shutdown (Shutdown, WM_ENDSESSION): every journal durable,
    /// and every held session's checkpoint certified with it — its shells'
    /// current identity included. No map lock is held across a sync.
    fn flush_all(&self) {
        let all: Vec<(Uuid, Arc<Mutex<Journal>>)> = self.journals.lock().iter().map(|(i, j)| (*i, j.clone())).collect();
        for (id, j) in all {
            self.persist_sync_held(id);
            let _ = self.certify_and_checkpoint(id, &j, true);
        }
    }

    /// Wait (bounded) for in-flight PTY output to reach the journals before a
    /// planned exit. `Session.last_output` is stamped by the reader thread on
    /// every read, so "every session quiet for ≥ IDLE_MS" means nothing is
    /// mid-burst: conhost's async text frames arrive on a 16–33ms cadence and
    /// the bootstrap hook sleeps are 15ms, so 300ms of true silence proves the
    /// pipe is empty. A flooding session hits `cap` — the process must still
    /// exit; that tail is beyond any shutdown's reach.
    fn drain_output_tail(&self, cap: Duration) {
        self.drain_targets(None, cap);
    }

    /// The shutdown drain predicate, scoped to a target set (SLEEP §3):
    /// poll every 25ms until each targeted session has in_flight == 0 AND
    /// has been output-quiet ≥300ms, bounded by `cap`. `only: None` = every
    /// session (the Shutdown/shutdown_flush call, byte-identical behavior).
    /// A folder sleep shares ONE window: sleeping 15 idle terminals costs
    /// one ~300ms-quiet check pass, not 15 (DO-NOT 5).
    fn drain_targets(&self, only: Option<&HashSet<Uuid>>, cap: Duration) {
        const IDLE_MS: u64 = 300;
        let start = Instant::now();
        loop {
            let now = now_ms();
            let busy = self.sessions.lock().iter().any(|(id, s)| {
                only.is_none_or(|set| set.contains(id))
                    // Read-but-not-journaled bytes make a session busy
                    // regardless of stamp age (L-7: the stamp lands AFTER
                    // the journal append, and `in_flight` covers the
                    // read→channel→append window, so quiet really means
                    // "the last read bytes are journaled").
                    && (s.in_flight.load(Ordering::Relaxed) > 0
                        || now.saturating_sub(s.last_output.load(Ordering::Relaxed)) < IDLE_MS)
            });
            if !busy {
                return;
            }
            if start.elapsed() >= cap {
                log::warn!("output drain hit its {cap:?} cap with output still flowing");
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// SLEEP §3 — the shared sleep core (single terminal AND folder bulk):
    /// flag → fail non-Exit waiters "asleep" → shared drain → kill. The
    /// exit-watcher → on_exit path then does ALL bookkeeping unchanged
    /// (Dead status, journal sync, dangling-block close exit=None, sidecar
    /// save, Exit-waiter resolution, EV_EXIT, D2C::Exited, Snapshot) —
    /// sleep's identity lives entirely in the pre-set flag (DO-NOT 3).
    ///
    /// Ordering is load-bearing: the flag mutate (ONE save + ONE Snapshot)
    /// lands BEFORE the kill, so a daemon death anywhere in between reloads
    /// as (Dead, asleep=true) = Asleep — the intended outcome (§2.1).
    /// Mirror purity: nothing here touches the mirror Term, the PTY, or the
    /// journal (DO-NOT 7); the wake-time seam is launch()'s existing code.
    ///
    /// Callers: C2D handlers run this on a `sleep-…` worker thread (S19 —
    /// a 2s inline drain would freeze every other terminal on the client's
    /// connection); the Ctl handler runs it inline on its own conn thread
    /// and replies Done after the kill is issued.
    pub(crate) fn sleep_terminals(&self, ids: &[Uuid]) {
        // 1. Filter to presented-Running (status Running, not already
        //    flagged) with a live session — a spawn in flight is refused by
        //    the callers; racing ones just miss the kill below, harmless.
        let targets: Vec<Uuid> = {
            let state = self.state.lock();
            ids.iter()
                .copied()
                .filter(|id| {
                    state
                        .terminal(*id)
                        .is_some_and(|t| t.status == TermStatus::Running && !t.asleep)
                })
                .collect()
        };
        // r2-F8: the same spawn-in-flight guard the single-terminal ctl path
        // has — a member whose session hasn't landed in the sessions map yet
        // would be flagged asleep but never killed: presented "sleeping"
        // forever with a live, un-killed shell (input refused, wake refused).
        // Skip + log, matching the busy-skip pattern.
        // r2-06: each target's spawn generation, read in the same hold. The
        // freeze and the kill below act on THAT spawn only: across the up
        // to 2s drain the shell can exit on its own and a wake start its
        // successor under the same id, which a lookup by id alone froze,
        // muted and killed.
        let mut gens: HashMap<Uuid, u64> = HashMap::new();
        let targets: Vec<Uuid> = {
            let sessions = self.sessions.lock();
            targets
                .into_iter()
                .filter(|id| {
                    let live = sessions.get(id).map(|s| s.gen);
                    if live.is_none() {
                        log::info!("sleep: skipping {id} — session not up yet (spawn in flight)");
                    }
                    gens.extend(live.map(|g| (*id, g)));
                    live.is_some()
                })
                .collect()
        };
        let same_spawn = |id: &Uuid, s: &Session| gens.get(id) == Some(&s.gen);
        if targets.is_empty() {
            return;
        }
        log::info!("sleep: {} terminal(s) {targets:?}", targets.len());
        // 2. Persist intent FIRST (one save, one Snapshot — capture-on-change).
        self.mutate(|s| {
            for id in &targets {
                if let Some(t) = s.terminal_mut(*id) {
                    t.asleep = true;
                }
            }
        });
        // 3. Waiters learn the cause before the mechanism (S11).
        for id in &targets {
            self.fail_waiters_for(
                *id,
                "asleep",
                "the terminal was put to sleep; the condition can only resolve after an explicit wake",
            );
        }
        // 4. One SHARED drain window for the whole set — the journal keeps
        //    every byte conhost already produced (restore_fidelity class,
        //    DO-NOT 1). Idle terminals return in ~one 25ms tick.
        let set: HashSet<Uuid> = targets.iter().copied().collect();
        self.drain_targets(Some(&set), Duration::from_millis(2000));
        #[cfg(test)]
        for id in &targets {
            testpoint::hit_for("sleep-drained", *id);
        }
        // 4.5 FREEZE-FRAME capture + fanout mute (sleep-freeze). The kill is
        //     not a freeze: claude's graceful exit handler runs on the ConPTY
        //     console-close and WIPES the alt screen into the journal before
        //     EOF (`?1049l` + resume hint + full-screen erase — verified
        //     byte-for-byte), so the post-drain/pre-kill mirror is the ONLY
        //     witness of the frame the user was looking at. Alt-screen
        //     targets get their grid serialized to journals/<id>.frame
        //     (atomic, crc-guarded, 2MB-capped — pure decoration over the
        //     journal: any failure logs and the sleep proceeds unchanged).
        //     Then the session's live fanout is MUTED: the teardown bytes
        //     (the wipe + conhost's mode-reset trailer) still hit the journal
        //     (mirror purity, DO-NOT 1/7) but no longer repaint attached
        //     GUIs — their last live frame IS the freeze-frame, and the
        //     Exited re-attach serves the same frame from disk. All on this
        //     sleep worker thread: zero cost anywhere while awake; folder
        //     sleeps pay ms-class serial captures before the one kill pass.
        {
            use alacritty_terminal::grid::Dimensions;
            let arcs: Vec<_> = {
                let sessions = self.sessions.lock();
                targets
                    .iter()
                    .filter_map(|id| {
                        sessions
                            .get(id)
                            .filter(|s| same_spawn(id, s))
                            .map(|s| (*id, s.term.clone(), s.mute_fanout.clone()))
                    })
                    .collect()
            };
            for (id, term, mute) in arcs {
                let captured = {
                    let t = term.lock();
                    serialize::is_alt_screen(&t).then(|| {
                        (
                            t.columns() as u16,
                            t.screen_lines() as u16,
                            serialize::capture_alt_frame(&t),
                        )
                    })
                };
                mute.store(true, Ordering::Relaxed);
                match captured {
                    Some((cols, rows, bytes)) => match frame::write(id, cols, rows, true, &bytes) {
                        Ok(()) => log::info!(
                            "sleep: froze alt frame for {id} ({} bytes at {cols}x{rows})",
                            bytes.len()
                        ),
                        Err(e) => log::warn!(
                            "sleep: freeze-frame capture failed for {id}: {e} (journal restore unaffected)"
                        ),
                    },
                    // Primary-screen sessions: the journal reconstruction is
                    // already faithful (v1 scope) — just make sure no stale
                    // frame from an earlier alt-screen sleep can shadow it.
                    None => frame::remove(id),
                }
            }
        }
        // 5. Kill. Session drop closes the ConPTY → conhost dies →
        //    attached clients terminate (measured: whole tree gone <2.5s;
        //    no explicit tree sweep — DO-NOT 8). A session that died on its
        //    own in between simply isn't in the map.
        // R11 (Astra lock table): the killers are SNAPSHOTTED under
        // `sessions` — each bound to its own spawn's process (a handle,
        // never a pid), its deliberate-end stamp set while that spawn is
        // still in the map (so that spawn's exit, which removes it later,
        // consumes it) — and signalled with no lock held. R10 called every
        // target's `kill()` (TerminateProcess, cross-process) inside the
        // global `sessions` hold, stalling every terminal's lookup behind a
        // folder's worth of syscalls.
        // A successor spawn (the target exited on its own during the drain
        // and was woken again) is the user's NEW session: never killed here.
        let mut superseded: HashSet<Uuid> = HashSet::new();
        let killers: Vec<(Uuid, Box<dyn portable_pty::ChildKiller + Send + Sync>)> = {
            let sessions = self.sessions.lock();
            targets
                .iter()
                .filter_map(|id| match sessions.get(id) {
                    Some(s) if same_spawn(id, s) => {
                        self.mark_expected_exit(*id);
                        Some((*id, s.killer.clone_killer()))
                    }
                    Some(_) => {
                        superseded.insert(*id);
                        None
                    }
                    None => None,
                })
                .collect()
        };
        for id in &superseded {
            log::info!("sleep: {id} was woken again during the drain — its new session is left running");
        }
        for (_id, mut k) in killers {
            #[cfg(test)]
            testpoint::hit_for("sleep-kill", _id);
            let _ = k.kill();
        }
        // Sleep is the stronger intent: stop any reconnect supervision (of
        // the slept spawn, not of a successor's).
        for id in targets.iter().filter(|id| !superseded.contains(id)) {
            self.cancel_reconnect(*id);
        }
    }

    /// SLEEP S7: the busy evidence a controller sleep is gated on (and the
    /// modal copy names): an OPEN block (command/TUI running), else output
    /// within SLEEP_QUIET_MS. Quiet alt-screen does NOT gate — the idle
    /// claude REPL is the headline target (DO-NOT 9).
    ///
    /// Sleep-freeze refinement (the "`tc run claude` always gates busy"
    /// friction bug): an open block whose session sits QUIET on the ALT
    /// SCREEN is the spec's own pass row ("quiet alt-screen TUI: dies exactly
    /// as a reboot would") — the block is open precisely BECAUSE the TUI was
    /// launched as a command (typed at a hooked prompt or via `tc run`), and
    /// gating on the launch spelling contradicted S7's headline case. A
    /// streaming TUI still gates (output within the quiet window); a
    /// primary-screen command (build, `ping -t`) still gates on its block.
    pub(crate) fn sleep_busy_evidence(&self, id: Uuid) -> Option<String> {
        let open_cmd = {
            let map = self.blocks.lock();
            map.get(&id)
                .and_then(|s| s.open.and_then(|i| s.recs.get(i)))
                .map(|r| r.cmd.clone())
        };
        if let Some(cmd) = open_cmd {
            // Same nesting as DebugDump: term is a leaf under sessions.
            let alt_quiet = self.sessions.lock().get(&id).is_some_and(|s| {
                now_ms().saturating_sub(s.last_output.load(Ordering::Relaxed)) >= SLEEP_QUIET_MS
                    && serialize::is_alt_screen(&s.term.lock())
            });
            if !alt_quiet {
                return Some(format!("{cmd} is running"));
            }
        }
        let quiet_ms = self
            .sessions
            .lock()
            .get(&id)
            .map(|s| now_ms().saturating_sub(s.last_output.load(Ordering::Relaxed)));
        match quiet_ms {
            Some(q) if q < SLEEP_QUIET_MS => Some("output is flowing".into()),
            _ => None,
        }
    }

    /// SLEEP S17: wake a set of asleep terminals through launch(), on the
    /// boot-restore lane structure but with the tighter interactive
    /// WAKE_STAGGER (r2 boot-perf 4b). launch() itself clears the asleep
    /// flag and is concurrency-safe for distinct ids (per-id LaunchGuard).
    pub(crate) fn wake_staggered(self: &Arc<Self>, ids: Vec<Uuid>) {
        let n = ids.len();
        if n == 0 {
            return;
        }
        log::info!("wake: {n} terminal(s) {ids:?}");
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(ids)));
        for _ in 0..RESTORE_LANES.min(n) {
            let core = self.clone();
            let queue = queue.clone();
            std::thread::spawn(move || loop {
                let Some(id) = queue.lock().pop_front() else {
                    break;
                };
                let t0 = Instant::now();
                // r2 boot-perf 3: same lane-stall fix as boot-restore —
                // a probe-due ssh member must not freeze its wake lane
                // for a 10-25s sftp leg. Catch per MEMBER (and log) so a
                // panic costs one wake, not the lane's queue remainder.
                let r = catch_unwind(AssertUnwindSafe(|| {
                    core.probe_aware_launch(id, None);
                }));
                if let Err(e) = r {
                    log::error!("wake lane panicked on {id}: {}", session::panic_payload(&e));
                }
                // 4b: interactive pacing, launch time credited.
                std::thread::sleep(WAKE_STAGGER.saturating_sub(t0.elapsed()));
            });
        }
    }

    /// Presented-Running members of a folder — the folder-sleep target set.
    fn folder_sleep_members(&self, folder: Uuid) -> Vec<Uuid> {
        self.state
            .lock()
            .terminals
            .iter()
            .filter(|t| {
                t.folder == Some(folder) && t.status == TermStatus::Running && !t.asleep
            })
            .map(|t| t.id)
            .collect()
    }

    /// Presented-Asleep members of a folder — the folder-wake target set
    /// (S16: dead non-asleep members are untouched; wake resurrects exactly
    /// what sleep suspended).
    fn folder_wake_members(&self, folder: Uuid) -> Vec<Uuid> {
        self.state
            .lock()
            .terminals
            .iter()
            .filter(|t| t.folder == Some(folder) && t.status == TermStatus::Dead && t.asleep)
            .map(|t| t.id)
            .collect()
    }

    /// Clean-shutdown top-up: a final tracker pass, then durably flush journals
    /// and state. Called from the WM_ENDSESSION handler on logoff/shutdown.
    fn shutdown_flush(&self) {
        let snaps: Vec<(Uuid, u32, Option<std::path::PathBuf>)> = {
            let sessions = self.sessions.lock();
            sessions
                .iter()
                .filter_map(|(id, s)| s.root_pid.map(|p| (*id, p, s.osc_cwd.lock().clone())))
                .collect()
        };
        let hook_fed = self.hook_fed_family_ids();
        // Lazy for the same reason as the tracker tick: hook-fed sessions
        // never consume the table, and WM_ENDSESSION's budget is ~5s.
        let mut table: Option<Vec<(u32, u32, String)>> = None;
        for (id, root, osc) in snaps {
            if hook_fed.contains(&id) {
                self.apply_posix_cwd(id, osc);
            } else {
                let table = table.get_or_insert_with(procinfo::snapshot_processes);
                let sample = tracker::analyze(table, root, osc);
                self.apply_track_sample(id, sample);
            }
        }
        // Same in-flight-output drain as C2D::Shutdown, on a tighter cap —
        // WM_ENDSESSION's whole budget is ~5s and the tracker pass above
        // already spent some of it.
        self.drain_output_tail(Duration::from_millis(1000));
        self.flush_all();
        // Final write before Windows kills us — log a failure (C1). r3-09:
        // a shell the session end killed before the service heard of it is
        // not an exit the user made (`SESSION_END_GRACE_MS`).
        let save = {
            let mut state = self.state.lock();
            forget_recent_ends(&mut state, now_ms());
            self.state_snapshot(&state)
        };
        if let Err(e) = save.write() {
            log::error!("WM_ENDSESSION final save: {e}");
        }
    }
}

use std::sync::atomic::AtomicU64;

/// TEST ONLY: terminals launched as if held (see `launch`).
#[cfg(test)]
pub(super) static TEST_FAKE_HELD: Mutex<std::collections::BTreeSet<Uuid>> = Mutex::new(std::collections::BTreeSet::new());

/// M2: exits waiting for a finalizer thread (see `Core::pump_exit_finals`).
static EXIT_FINALS: Mutex<Vec<(Uuid, u64, Option<u32>)>> = Mutex::new(Vec::new());

#[cfg(test)]
static TEST_FINALIZED_ON: Mutex<std::collections::BTreeMap<Uuid, String>> = Mutex::new(std::collections::BTreeMap::new());

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn handle_client(core: Arc<Core>, stream: TcpStream, token: &str) {
    let mut reader = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    // First frame must be a valid Hello/Hello2 (GUI, FULL rights) or
    // HelloCtl (controller: master token ⇒ FULL, scoped token ⇒ its bits).
    // r2-06: within HELLO_WAIT. Every real client sends it at once; a
    // connection that never does (a port scanner, a wedged half-started
    // client) held a thread and a socket for the daemon's life.
    // r2-06: every refusal SHUTS the socket down rather than only dropping
    // our handles: a duplicate of an accepted socket can be inherited by a
    // child the daemon spawns at that moment (ConPTY shells start all the
    // time), and while any handle lives the peer sees no close at all.
    let refuse = |s: &TcpStream| {
        let _ = s.shutdown(Shutdown::Both);
    };
    if reader.set_read_timeout(Some(HELLO_WAIT)).is_err() {
        return refuse(&stream);
    }
    let hello = read_frame::<_, C2D>(&mut reader);
    if reader.set_read_timeout(None).is_err() {
        return refuse(&stream);
    }
    let (scope, self_session, proto, scoped_token) = match hello {
        Ok(C2D::Hello { token: t }) if t == token => (SCOPE_FULL, None, 0, None),
        Ok(C2D::Hello2 { token: t, proto }) if t == token => (SCOPE_FULL, None, proto, None),
        Ok(C2D::HelloCtl {
            token: t,
            self_session,
        }) => {
            if t == token {
                (SCOPE_FULL, self_session, 0, None)
            } else {
                let found = core
                    .ctl_tokens
                    .lock()
                    .tokens
                    .iter()
                    .find(|k| k.token == t)
                    .map(|k| k.scope);
                match found {
                    Some(s) => (s, self_session, 0, Some(t)),
                    None => {
                        log::warn!("controller rejected: bad token");
                        return refuse(&stream);
                    }
                }
            }
        }
        _ => {
            log::warn!("client rejected: bad hello");
            return refuse(&stream);
        }
    };
    // G10: a GUI of an OLDER protocol cannot decode this daemon's Snapshot
    // (its layout grew). Refuse it at once with an honest message, in the
    // one frame every generation decodes, instead of letting it fail on
    // the first Snapshot that carries a persistence status.
    // (A legacy Hello names no protocol — pre-12 GUIs, and the probes'
    // deliberate compat connection: it cannot be judged here.)
    if scope == SCOPE_FULL && self_session.is_none() && proto != 0 {
        if let Err(msg) = crate::protocol::gui_proto_verdict(proto) {
            log::warn!("client rejected: {msg}");
            let mut w = stream;
            if let Some(f) = frame_bytes(&D2C::Error { message: msg }) {
                let _ = w.write_all(&f);
            }
            // The close follows the Error frame (see `refuse`).
            let _ = w.shutdown(Shutdown::Write);
            return;
        }
    }

    let (tx, rx) = sync_channel::<Arc<[u8]>>(CLIENT_QUEUE_DEPTH);
    let client = Arc::new(ClientConn {
        tx,
        attached: Mutex::new(HashSet::new()),
        alive: AtomicBool::new(true),
        scope,
        self_session,
        proto,
        sock: stream.try_clone().ok(),
        token: scoped_token,
    });

    // One dedicated writer owns the socket write half. Producers only enqueue,
    // so a client that stops reading blocks nothing but its own writer thread.
    //
    // Frames already sitting in the queue are coalesced into one write_all:
    // PTY reads arrive in line-sized pieces (~275B average under a flood —
    // measured), so per-frame syscalls were ~194k per 50MB and dominated the
    // daemon's flood CPU (~1.8s/50MB). try_recv never waits: a lone frame
    // (typing echo) still goes out immediately, zero added latency; only an
    // already-formed backlog batches. Byte stream is identical either way.
    let mut wstream = stream;
    let _ = std::thread::Builder::new()
        .name("client-writer".into())
        .spawn(move || {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                const BATCH_CAP: usize = 1024 * 1024;
                let mut batch: Vec<u8> = Vec::new();
                while let Ok(frame) = rx.recv() {
                    let buf: &[u8] = match rx.try_recv() {
                        // Common case (idle/typing): nothing queued behind it —
                        // write the frame directly, no copy.
                        Err(_) => &frame,
                        Ok(second) => {
                            batch.clear();
                            batch.extend_from_slice(&frame);
                            batch.extend_from_slice(&second);
                            while batch.len() < BATCH_CAP {
                                match rx.try_recv() {
                                    Ok(f) => batch.extend_from_slice(&f),
                                    Err(_) => break,
                                }
                            }
                            &batch
                        }
                    };
                    if perf::time(&perf::SOCK_NS, || wstream.write_all(buf)).is_err() {
                        break;
                    }
                }
            }));
            let _ = wstream.shutdown(Shutdown::Both);
        });

    #[cfg(test)]
    if let Some(k) = client.token.as_deref().and_then(|t| Uuid::parse_str(t).ok()) {
        testpoint::hit_for("ctl-handshake-judged", k);
    }
    core.clients.lock().push(client.clone());
    // r2-06: however this connection ends (the peer closes, the daemon drops
    // it, or a request handler PANICS), it is retired and its socket closed.
    // The cleanup used to sit after the read loop, so a panicking handler
    // (caught by the accept loop's catch_unwind) skipped it: the client
    // stayed listed and alive, its writer kept the socket open and kept
    // streaming Output and Snapshots to it, but nothing read its requests
    // again. The GUI looked connected and every keystroke went nowhere,
    // for good (fresh frames kept its silence check happy).
    let _end = ClientEnd { core: &core, client: &client };
    // A token revoked between the handshake's lookup and the listing just
    // above was missed by the revoke's sweep of `clients`: judge it again.
    if !core.ctl_token_current(&client) {
        log::info!("controller dropped: its token was revoked while it connected");
        return;
    }
    {
        // The connect-time snapshot rides the same ordering lock as
        // broadcast_snapshot (r2-F10): without it, a concurrent broadcast
        // could enqueue a NEWER state to this just-listed client before this
        // clone lands, and the wholesale apply would transiently regress
        // terminal metas GUI-side.
        let _order = core.snapshot_order.lock();
        if let Some(f) = frame_bytes(&D2C::Snapshot {
            state: core.state.lock().clone(),
        }) {
            client.enqueue(&f);
        }
    }
    log::info!("client connected");

    while let Ok(msg) = read_frame::<_, C2D>(&mut reader) {
        // r2-06: a client the daemon dropped (fell behind, token revoked)
        // is not served again, whatever it still sends.
        if !client.alive.load(Ordering::Relaxed) {
            break;
        }
        core.handle_message(&client, msg);
    }
}

/// r2-06: the end of one client connection (`handle_client`), run on EVERY
/// exit path, a panicking request handler's unwind included.
struct ClientEnd<'a> {
    core: &'a Core,
    client: &'a Arc<ClientConn>,
}

impl Drop for ClientEnd<'_> {
    fn drop(&mut self) {
        // Closes the socket too: the peer learns now (after a handler panic,
        // nothing else would ever close it: the writer holds it open).
        self.client.drop_conn();
        // P5: a gone controller must pin no waiters/subscriptions.
        self.core.purge_client(self.client);
        forget_client_subs(self.client);
        // Prune so the last Arc<ClientConn> drops with handle_client's frame;
        // that drops the SyncSender and unblocks the writer thread's recv().
        self.core.clients.lock().retain(|c| c.alive.load(Ordering::Relaxed));
        log::info!("client disconnected");
    }
}

/// Best effort: start the daemon at login so terminals restore after reboot
/// without waiting for the GUI. Prefer the installed copy if one exists.
fn install_autostart() {
    // An isolated daemon (TC_DATA_DIR set) must never touch the machine's
    // real autostart: installed_exe_path() resolves inside the override dir,
    // won't exist, and the current_exe fallback would repoint the Run key at
    // a build-tree binary.
    if crate::state::data_dir_overridden() {
        return;
    }
    let exe = crate::installed_exe_path()
        .filter(|p| p.exists())
        .or_else(|| std::env::current_exe().ok());
    let Some(exe) = exe else { return };
    // C3 honesty: if this write fails, the daemon never starts at boot and
    // terminals never auto-restore — at least say why in the log.
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    match hkcu.create_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run") {
        Ok((key, _)) => {
            if let Err(e) = key.set_value(
                "Pulse",
                &format!("\"{}\" --daemon", exe.display()),
            ) {
                log::warn!("autostart Run-key write failed (no boot auto-restore): {e}");
            }
        }
        Err(e) => log::warn!("autostart Run-key open failed (no boot auto-restore): {e}"),
    }
}

/// The release daemon is a `windows` subsystem process with no console, so
/// SetConsoleCtrlHandler never fires. A hidden window is the only way to get
/// a clean-shutdown notification (WM_ENDSESSION) to top up state.
static SHUTDOWN_CORE: std::sync::OnceLock<Arc<Core>> = std::sync::OnceLock::new();

fn spawn_shutdown_window(core: Arc<Core>) {
    let _ = SHUTDOWN_CORE.set(core);
    std::thread::spawn(|| {
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe { run_shutdown_window() }));
    });
}

/// r2-06: the window that hears the session end. It must be a TOP-LEVEL
/// window: WM_QUERYENDSESSION / WM_ENDSESSION go to top-level windows only,
/// and a message-only window (`HWND_MESSAGE` parent, what this was) "is not
/// enumerated and does not receive broadcast messages", so the logoff /
/// reboot top-up never ran. Never shown: no WS_VISIBLE, and a tool window
/// (no taskbar button, no Alt+Tab entry) even if something showed it.
unsafe fn create_shutdown_window() -> Option<windows::Win32::Foundation::HWND> {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::HINSTANCE;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, WINDOW_STYLE, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    let hinstance: HINSTANCE = match GetModuleHandleW(None) {
        Ok(m) => HINSTANCE(m.0),
        Err(_) => return None,
    };
    let class_name: PCWSTR = w!("TerminalControlShutdown");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(shutdown_wndproc),
        hInstance: hinstance,
        lpszClassName: class_name,
        ..Default::default()
    };
    RegisterClassW(&wc);

    CreateWindowExW(
        WS_EX_TOOLWINDOW,
        class_name,
        w!("tc-shutdown"),
        WINDOW_STYLE(WS_POPUP.0),
        0,
        0,
        0,
        0,
        None,
        None,
        Some(hinstance),
        None,
    )
    .ok()
}

unsafe fn run_shutdown_window() {
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, TranslateMessage, MSG};

    if create_shutdown_window().is_none() {
        log::warn!("shutdown window: not created (no logoff/reboot top-up)");
        return;
    }

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}


unsafe extern "system" fn shutdown_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::core::w;
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
    use windows::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_ENDSESSION, WM_QUERYENDSESSION};

    match msg {
        WM_QUERYENDSESSION => {
            // r3-09: from here, exits are the session end's doing.
            SESSION_ENDING.store(true, Ordering::SeqCst);
            let _ = ShutdownBlockReasonCreate(hwnd, w!("Flushing terminal journals"));
            LRESULT(1) // TRUE: allow shutdown
        }
        WM_ENDSESSION => {
            // r3-09: a vetoed end (wParam FALSE) lets exits count again.
            SESSION_ENDING.store(flushes_at_session_end(msg, wparam.0), Ordering::SeqCst);
            if flushes_at_session_end(msg, wparam.0) {
                if let Some(core) = SHUTDOWN_CORE.get() {
                    core.shutdown_flush();
                }
            }
            let _ = ShutdownBlockReasonDestroy(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// r2-06: the ONE session-end flush: at WM_ENDSESSION, and only when the
/// session really ends (wParam TRUE). It ran at WM_QUERYENDSESSION AND
/// again at WM_ENDSESSION (two drains and two tracker passes inside
/// Windows' ~5s budget), and also when another app vetoed the shutdown
/// (WM_ENDSESSION with wParam FALSE). A forced shutdown skips the query, so
/// the end is the one message that always comes.
fn flushes_at_session_end(msg: u32, wparam: usize) -> bool {
    msg == windows::Win32::UI::WindowsAndMessaging::WM_ENDSESSION && wparam != 0
}

/// Boot orphan-reap predicate (R3-2, extracted for unit pinning — R4-T2): a
/// per-terminal artifact file is an orphan when its name's LEADING
/// dot-component parses as a uuid that is NOT in the live terminal set.
/// `split('.').next()`, not `file_stem()`: `<uuid>.blocks.json` needs the
/// FIRST component. Names whose first component is not a uuid (daemon.log,
/// readme.txt) are never orphans — unknown formats are left alone.
///
/// remote-persistence: a typed ssh session's checkpoint is keyed by its own
/// session id (`<sid>.remote.json`, never a terminal id). It belongs to the
/// tab named in its `owner` field and lives exactly as long as that tab —
/// reaping it while the tab lives would lose the secret of a held session
/// at every daemon start. `owner_of` reads that field.
fn is_orphan_artifact(name: &str, live: &HashSet<Uuid>, owner_of: impl Fn(&str) -> Option<Uuid>) -> bool {
    let stray = name
        .split('.')
        .next()
        .and_then(|stem| Uuid::parse_str(stem).ok())
        .is_some_and(|id| !live.contains(&id));
    if stray && name.ends_with(".remote.json") {
        return !owner_of(name).is_some_and(|o| live.contains(&o));
    }
    stray
}

pub fn run() -> anyhow::Result<()> {
    perf::mark_t0();
    std::fs::create_dir_all(data_dir())?;

    // Immunize against launchers that seeded the ignore-Ctrl+C disposition
    // (CREATE_NEW_PROCESS_GROUP / SetConsoleCtrlHandler(NULL, TRUE) — MSYS
    // bash and some schedulers do this): ConPTY children inherit our
    // ConsoleFlags, and with bit 0 set every native command in every terminal
    // silently ignores Ctrl+C. Same bug class as the spawn_daemon lore in
    // gui/ipc.rs, entered via the LAUNCHER's inherited flag instead of our
    // own creation flags. The daemon is DETACHED with no console, so it never
    // relies on being Ctrl+C-ignorant for its own lifetime.
    unsafe {
        use windows::Win32::System::Console::SetConsoleCtrlHandler;
        let _ = SetConsoleCtrlHandler(None, false);
    }

    // Single instance FIRST: hold an exclusive lock file for the daemon's
    // lifetime. The lock must be claimed before log rotation — a LOSING
    // start that rotated first would rename the LIVE daemon's log out from
    // under its open handle (Windows renames of open-shared files succeed),
    // sending the live daemon's lines to .log.old and defeating the cap.
    let lock_path = data_dir().join("daemon.lock");
    let _lock = {
        use std::os::windows::fs::OpenOptionsExt;
        match OpenOptions::new()
            .write(true)
            .create(true)
            // Never truncate: the file's CONTENT is irrelevant (the exclusive
            // share_mode is the lock); truncating on open would be a write to
            // a file another daemon may hold.
            .truncate(false)
            .share_mode(0) // exclusive: second daemon fails to open
            .open(&lock_path)
        {
            Ok(f) => f,
            Err(_) => {
                // Loser: append-only logger (NO rotation) so this one line
                // still lands without touching the winner's log file.
                if let Ok(f) = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(daemon_log_path())
                {
                    let _ = simplelog::WriteLogger::init(
                        simplelog::LevelFilter::Info,
                        simplelog::Config::default(),
                        f,
                    );
                }
                log::info!("daemon already running; exiting");
                return Ok(());
            }
        }
    };

    // Startup log rotation (R3-1): the log otherwise grows forever (a 24/7
    // year of steady-state lines reaches tens of MB; a flapping reconnect can
    // do worse). Rename-replace keeps exactly one prior generation. Winner
    // only (see the lock claim above), and still before WriteLogger::init,
    // so probes' byte-offset reads within a run are unaffected.
    crate::state::rotate_log_at_startup(&daemon_log_path());
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(daemon_log_path())?;
    let _ = simplelog::WriteLogger::init(
        // Diagnosis builds (TC_DATA_DIR sandboxes only) can raise verbosity.
        if std::env::var("TC_LOG_DEBUG").is_ok() && crate::state::data_dir_overridden() {
            simplelog::LevelFilter::Debug
        } else {
            simplelog::LevelFilter::Info
        },
        simplelog::Config::default(),
        log_file,
    );

    log::info!("daemon starting (pid {})", std::process::id());
    // The daemon is the typing/ingest path for every terminal; never let
    // Windows demote it to background QoS (see procinfo::set_high_qos).
    if !procinfo::set_high_qos(std::process::id()) {
        log::warn!("power-throttling opt-out failed; daemon may be E-core scheduled under load");
    }
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let info = DaemonInfo {
        port,
        token: token.clone(),
        pid: std::process::id(),
        // 17 = REMOTE HISTORY (r2-04): D2C::ShellHistory appended (the
        //      composer's Up arrow scoped to the shell in front, with that
        //      shell's own history tail);
        // 16 = REMOTE PERSISTENCE R3: C2D::PersistHostAnswer appended (the
        //      answer carries its question's nonce; the proto-15
        //      PersistHostConsent stays decodable and is refused) +
        //      PersistStatus.ask_nonce / .retry appended (Snapshot wire
        //      layout changed);
        // 15 = REMOTE PERSISTENCE: C2D::SetRemotePersist +
        //      PersistHostConsent appended; TerminalMeta.persist appended
        //      after retry_next_s (Snapshot wire layout changed);
        // 14 = (main) the remote-completion generation;
        // 13 = MANUAL SSH RETRY: C2D::RetryReconnect appended (dead-lane
        //      `Retry ▸` — user-initiated bounded reconnect supervision,
        //      no hooks_were_live gate; dead-relaunch fix b);
        // 12 = WIDTH-MISMATCH GARBLE FIX: C2D::Hello2 appended (client
        //      generation in the handshake); the restore resync suppresses
        //      its blind-size Replay push for proto ≥ 12 clients, which
        //      re-attach themselves on D2C::Reset so ConPTY is resized to
        //      the CLIENT's grid before the replay is serialized; live
        //      alt-screen replays are serialized (scratch-parse + frozen
        //      alt frame) instead of raw journal tails;
        // 11 = CLAUDE SESSION ATTRIBUTION: CtlRequest::ReportCliSession
        //      appended (the `tc __claude-hook` self-report, Layer 2);
        // 10 = SSH AUTO-RECONNECT: C2D::CancelReconnect appended +
        //      TerminalMeta.reconnecting appended after asleep (Snapshot
        //      wire layout changed) + ShellCfg.auto_reconnect (serde-default);
        // 9 = SLEEP: C2D::SleepTerminal/SleepFolder/WakeFolder + CtlRequest
        //     Sleep/Wake/SleepFolder/WakeFolder appended; TerminalMeta.asleep
        //     appended after color_tag (Snapshot wire layout changed);
        // 8 = C2D::SetColorTag/SetFolderColor + color_tag appended to
        //     TerminalMeta and Folder (Snapshot wire layout changed), task #22;
        // 7 = D2C::ReplayAnchors (restored-history hints);
        // 6 = C2D::SubmitCommand (cmd submission ledger, P6b);
        // 5 = TerminalMeta.hooked appended (Snapshot wire layout changed);
        // 4 = Controller API (HelloCtl/Ctl), P5; 3 = PromptState.
        proto: crate::protocol::PROTO,
    };
    // R13-E: published atomically (tmp, flush, rename): never torn.
    crate::gui::daemon_gate::publish_record(&daemon_info_path(), &info)?;
    install_autostart();
    if perf::on() {
        // Clients can connect from here (daemon.json is on disk and the
        // listener is bound); restores proceed in the background.
        log::info!("[perf] boot serving boot_ms={}", perf::boot_ms());
    }

    let (mut loaded_state, state_healthy) = SharedState::load();
    // Final-B: no secret-bearing replay line survives in state.json.
    tracker::scrub_secret_launch_lines(&mut loaded_state);
    // Sandbox verification only (an isolated TC_DATA_DIR): seed runtime
    // persistence statuses (`test-seed-status.json`: id -> PersistStatus)
    // so the GUI's states can be screenshot-checked. Never in a user's
    // install (`probe_flag` honours isolated data dirs only).
    if persist::probe_flag("test-seed-status.json") {
        let seeds: HashMap<Uuid, crate::state::PersistStatus> = std::fs::read(crate::state::data_dir().join("test-seed-status.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        for t in &mut loaded_state.terminals {
            if let Some(st) = seeds.get(&t.id) {
                t.persist = Some(st.clone());
            }
        }
    }
    let core = Arc::new(Core {
        state: Mutex::new(loaded_state),
        state_file: crate::state::state_path(),
        sessions: Mutex::new(HashMap::new()),
        journals: Mutex::new(HashMap::new()),
        clients: Mutex::new(Vec::new()),
        blocks: Mutex::new(HashMap::new()),
        fast_exits: Mutex::new(HashMap::new()),
        size_want: Mutex::new(HashMap::new()),
        launching: Mutex::new(HashSet::new()),
        cli_blocks: Mutex::new(HashMap::new()),
        nested_open: Mutex::new(HashSet::new()),
        last_error_ms: AtomicU64::new(0),
        waiters: Mutex::new(Vec::new()),
        waiter_count: AtomicUsize::new(0),
        subs: Mutex::new(Vec::new()),
        sub_count: AtomicUsize::new(0),
        ctl_tokens: Mutex::new(ctl_tokens::load()),
        spawn_times: Mutex::new(HashMap::new()),
        expected_exits: Mutex::new(HashSet::new()),
        reconnects: Mutex::new(HashMap::new()),
        reestablish: Mutex::new(HashMap::new()),
        nested_retry: Mutex::new(HashMap::new()),
        nested_life: Mutex::new(HashMap::new()),
        nesthooks: Mutex::new(HashMap::new()),
        persist: Mutex::new(HashMap::new()),
        completion: Mutex::new(HashMap::new()),
        comp_quiet: Mutex::new(HashMap::new()),
        probe_rt: Arc::new(remote_probe::Runtime::new()),
        probing: Mutex::new(HashSet::new()),
        hook_homes: Mutex::new(HashMap::new()),
        wsl_reg_next: Mutex::new(HashMap::new()),
        claude_reports: Mutex::new(HashMap::new()),
        snapshot_order: Mutex::new(()),
        hints: HintPool::new(),
        state_save: StateSaveDebounce::default(),
    });

    // Reap per-terminal artifacts whose terminal no longer exists. Older
    // builds' delete path raced the dying session's reader thread, which
    // re-created the journal after deletion; and a crash inside
    // delete_terminal_inner (correct but not atomic) can strand any of the
    // five artifacts. R3-2 widened this from `*.log` only to every
    // uuid-named file in the three per-terminal dirs — field evidence:
    // leaked `<uuid>.blocks.json` sidecars, and a crash mid-compaction can
    // leave a 4MB `.log.tmp` corpse. The predicate lives in
    // `is_orphan_artifact` (unit-pinned). GATED on a HEALTHY state load
    // (R4-F1): against a defaulted/empty state — corrupt state.json,
    // transient read error, fresh install — every artifact would classify as
    // orphaned and the reap would irreversibly delete all journals, block
    // sidecars, and probe stores. Skipping a boot is free; the reap runs
    // again on the next healthy boot.
    // L: crash-leftover temp copies of the private stores (the secrets file,
    // checkpoints) never outlive the crash that left them.
    let swept = privfile::sweep_leftover_temps(&[crate::state::data_dir(), crate::state::journals_dir()]);
    if swept > 0 {
        log::info!("removed {swept} leftover temporary store file(s) of an earlier run");
    }
    let swept = blocks::BlockStore::sweep_save_temps();
    if swept > 0 {
        log::info!("removed {swept} leftover block sidecar temp file(s) of an earlier run");
    }
    if state_healthy {
        let ids: HashSet<Uuid> = core.state.lock().terminals.iter().map(|t| t.id).collect();
        let mut reaped = 0u32;
        for dir in [
            crate::state::journals_dir(),
            crate::state::data_probes_dir(),
            bootstrap::bootstrap_dir(),
        ] {
            let Ok(rd) = std::fs::read_dir(dir) else { continue };
            for entry in rd.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let owner_of = |_: &str| persist::remote_file_owner(&path);
                let orphan = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|name| is_orphan_artifact(name, &ids, owner_of));
                if orphan && std::fs::remove_file(&path).is_ok() {
                    reaped += 1;
                }
            }
        }
        if reaped > 0 {
            log::info!("reaped {reaped} orphan per-terminal file(s)");
        }
    } else {
        log::warn!("state.json did not load healthy; skipping orphan artifact reap this boot");
    }

    // Clean-shutdown top-up on logoff/reboot (no console → message window).
    spawn_shutdown_window(core.clone());

    // R12 (CD-5): whether the terminal-io dispatch must ride the flush tick
    // (`pump-io` could not start; set below).
    let io_on_flush = Arc::new(AtomicBool::new(false));
    // Power-loss-grade journal flush: a fast tick fsyncs each dirty journal as
    // soon as its output burst ends (idle >=500ms), capped at 2s for sustained
    // output. Idle terminals therefore lose ~0 on a power cut.
    {
        let flush_core = core.clone();
        // R12 (CD-5, Opus A low N2): set when `pump-io` cannot start — the
        // terminal-io dispatch then rides this tick (R11 only logged it:
        // held windows, injections, completion and the chain re-establish
        // never advanced, held input sat until an exit).
        let flush_io = io_on_flush.clone();
        let mut flush_lanes = IoLanes::default();
        // remote-persistence Phase 4: wake / network-change witnesses for
        // "reconnect now" (see reconnect::reconnect_now).
        let mut prev_wall = 0u64;
        let mut prev_route: Option<std::net::IpAddr> = None;
        let mut route_known = false;
        let mut route_checked = Instant::now();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            let wall = now_ms();
            if reconnect::woke_from_gap(prev_wall, wall) {
                flush_core.reconnect_now("the PC woke up");
            }
            prev_wall = wall;
            if route_checked.elapsed() >= Duration::from_secs(5) {
                route_checked = Instant::now();
                // Only while something waits to reconnect: idle cost zero.
                if flush_core.reconnects.lock().is_empty() {
                    route_known = false;
                } else {
                    let route = reconnect::route_local_ip();
                    if route_known && reconnect::network_changed(prev_route, route) {
                        flush_core.reconnect_now("the network changed");
                    }
                    prev_route = route;
                    route_known = true;
                }
            }
            // Catch per ITERATION and log: a whole-loop catch_unwind would
            // let one panic silently end journal fsyncs (voiding the <=600ms
            // power-loss window), wait-timeout expiry, and the reconnect
            // pump for the daemon's lifetime, with zero diagnostic.
            let tick = catch_unwind(AssertUnwindSafe(|| flush_core.flush_tick()));
            if let Err(e) = tick {
                log::error!("flush tick panicked: {}", session::panic_payload(&e));
            }
            flush_core.flush_io_duty(&flush_io, &mut flush_lanes);
        });
    }
    // R11 (Astra lock table): the pumps that may TYPE into a terminal -- and
    // so wait on that terminal's writer (a PTY whose input buffer is full, a
    // pipe-lane child not reading its stdin) -- ride their own tick
    // (`io_tick`). One stalled terminal then delays only those pumps, never
    // the shared flush tick's journal fsyncs, wait timeouts, reconnect
    // ladder or exit finalizers (R10 ran them inline on it).
    core.start_io_pump(&io_on_flush);

    // Session tracker: every 300ms, read each running Shell/Custom terminal's
    // live cwd (OSC report or PEB) and any hand-run CLI, persisting on change so
    // a restart resumes both. catch_unwind-wrapped like the other workers.
    //
    // Activity-gated: a pass costs ~15ms (Toolhelp process-table walk — this
    // dominated a 20-idle-session daemon at ~47ms/s CPU), and a session that
    // produced no output can't have moved its cwd interactively (cd/CLI launch
    // always repaints the prompt). Ticks where every session has been quiet
    // since the previous pass are skipped, with a forced full pass every 3s so
    // even a pathological SILENT process-tree change (a child spawned by a
    // long-running command that hasn't printed yet) is captured within 3s —
    // the power-loss capture window for output-driven changes stays ≤600ms.
    //
    // DIAL (R3-4, deliberate default): this 3s force period is essentially
    // 100% of the daemon's measured idle CPU (~6ms/s ≈ 0.6% of one core with
    // 20 idle terminals). Widening it to 10s cuts idle burn ~3× at the cost
    // of silent-change capture latency 3s→10s; 0.6% is already fine for a
    // 24/7 daemon, so the capture latency wins.
    {
        let track_core = core.clone();
        std::thread::spawn(move || {
            let mut last_full = Instant::now();
            let mut prev_pass_ms = now_ms();
            loop {
                std::thread::sleep(Duration::from_millis(300));
                // Per-iteration catch (see the flush tick): a tracker panic
                // must not silently freeze cwd/inner-CLI attribution — and
                // therefore restores — for the daemon's lifetime.
                let tick = catch_unwind(AssertUnwindSafe(|| {
                    let force = last_full.elapsed() >= Duration::from_secs(3);
                    // Slack covers the stamp/tick race at the window edge.
                    let cutoff = prev_pass_ms.saturating_sub(50);
                    let snaps: Vec<(Uuid, u32, Option<std::path::PathBuf>)> = {
                        let sessions = track_core.sessions.lock();
                        sessions
                            .iter()
                            .filter(|(_, s)| {
                                force || s.last_output.load(Ordering::Relaxed) >= cutoff
                            })
                            .filter_map(|(id, s)| {
                                s.root_pid.map(|p| (*id, p, s.osc_cwd.lock().clone()))
                            })
                            .collect()
                    };
                    prev_pass_ms = now_ms();
                    if force {
                        last_full = Instant::now();
                    }
                    if snaps.is_empty() {
                        return;
                    }
                    let mut meta_changed = false;
                    perf::time(&perf::TRACK_NS, || {
                        // P6 §7.1: WslShell/Ssh sessions are hook-fed — cwd
                        // from the scanned OSC 9;9 only, no Toolhelp/PEB
                        // walk, and inner_cli untouched (the hook lifecycle
                        // owns it — the Win32 verdict would clear it every
                        // tick).
                        let hook_fed = track_core.hook_fed_family_ids();
                        // One process-table snapshot for the whole tick keeps
                        // idle CPU low — built LAZILY: hook-fed (WSL/ssh)
                        // sessions never consume it, so an all-hook-fed tick
                        // skips the ~15ms Toolhelp walk entirely.
                        let mut table: Option<Vec<(u32, u32, String)>> = None;
                        for (id, root, osc) in snaps {
                            if hook_fed.contains(&id) {
                                meta_changed |= track_core.apply_posix_cwd(id, osc);
                                // Attribution Layer 1, WSL: refine an open
                                // claude block's token from the distro's own
                                // pid registry (self-gates on family +
                                // inner_cli; throttled inside).
                                meta_changed |= track_core.refresh_wsl_claude(id);
                            } else {
                                let table =
                                    table.get_or_insert_with(procinfo::snapshot_processes);
                                let sample = tracker::analyze(table, root, osc);
                                meta_changed |= track_core.apply_track_sample(id, sample);
                            }
                        }
                    });
                    if meta_changed {
                        // Coalesced: ONE Snapshot per tick when any label-
                        // visible metadata moved (the stale-lane-cwd bug:
                        // apply_track_sample saved without broadcasting, so
                        // the GUI label waited for an unrelated Snapshot).
                        track_core.broadcast_snapshot();
                    }
                }));
                if let Err(e) = tick {
                    log::error!("tracker tick panicked: {}", session::panic_payload(&e));
                }
            }
        });
    }

    // Auto-restore: relaunch terminals marked auto_restore, in a few parallel
    // lanes with a per-lane stagger. Serial + 300ms measured 7.1s for 20
    // sessions (perf-wave-3) with the stagger 85% of it — the launch work
    // itself is ~50ms/session. Lanes keep boot fast while still pacing
    // process creation so 20 shell/Claude inits don't hit a login-time
    // machine as one spike (launch() is already concurrency-safe for
    // distinct ids: the GUI and controller clients launch in parallel today;
    // per-id coalescing is `Core::launching`).
    {
        let ids: Vec<Uuid> = {
            let state = core.state.lock();
            state
                .terminals
                .iter()
                // SLEEP S4: asleep terminals are skipped — asleep-across-
                // reboots falls out of this one line (should_boot_restore
                // is the pure, unit-pinned form).
                .filter(|t| should_boot_restore(t))
                .map(|t| t.id)
                .collect()
        };
        let n = ids.len();
        if perf::on() && n > 0 {
            log::info!("[perf] boot restore begin n={n} boot_ms={}", perf::boot_ms());
        }
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(ids)));
        let remaining = Arc::new(AtomicUsize::new(n));
        for _ in 0..RESTORE_LANES.min(n.max(1)) {
            let restore_core = core.clone();
            let queue = queue.clone();
            let remaining = remaining.clone();
            std::thread::spawn(move || loop {
                let Some(id) = queue.lock().pop_front() else {
                    break;
                };
                let t0 = Instant::now();
                // r2 boot-perf 3: a probe-due ssh terminal runs its
                // remote CLI-resume probe INLINE in launch() — an sftp
                // with ConnectTimeout=10 + a 25s watchdog, against a
                // network that at PC boot typically isn't up yet. One
                // such terminal used to stall its whole restore lane
                // (four of them = ALL lanes); probe_aware_launch moves
                // the probe leg to its worker and the lane proceeds.
                // The probed terminal loses stagger pacing — it is
                // waiting on the network anyway. Catch per MEMBER (and
                // log) so a panic costs one restore, not the lane's
                // queue remainder.
                let r = catch_unwind(AssertUnwindSafe(|| {
                    restore_core.probe_aware_launch(id, None);
                }));
                if let Err(e) = r {
                    log::error!(
                        "boot-restore lane panicked on {id}: {}",
                        session::panic_payload(&e)
                    );
                }
                if perf::on() {
                    log::info!(
                        "[perf] boot launch id={id} launch_ms={} boot_ms={}",
                        t0.elapsed().as_millis(),
                        perf::boot_ms()
                    );
                }
                if remaining.fetch_sub(1, Ordering::Relaxed) == 1 && perf::on() {
                    log::info!("[perf] boot restore done n={n} boot_ms={}", perf::boot_ms());
                }
                // r2 boot-perf 4a: credit the launch's own duration
                // (~100ms over 2MB tails) against the stagger — the wave
                // period becomes a flat RESTORE_STAGGER instead of
                // launch+RESTORE_STAGGER, ~25% off boot-restore.
                // RESTORE_LANES stays the login-storm dial.
                std::thread::sleep(RESTORE_STAGGER.saturating_sub(t0.elapsed()));
            });
        }
    }

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                // TCP keepalive so a hard-killed client eventually errors the
                // writer thread instead of leaking it forever.
                let sock = socket2::SockRef::from(&stream);
                let _ = sock.set_keepalive(true);
                let _ = sock.set_tcp_keepalive(
                    &socket2::TcpKeepalive::new().with_time(Duration::from_secs(15)),
                );
                let core = core.clone();
                let token = token.clone();
                std::thread::spawn(move || {
                    let _ = catch_unwind(AssertUnwindSafe(move || {
                        handle_client(core, stream, &token)
                    }));
                });
            }
            Err(e) => log::error!("accept failed: {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod state_save_debounce_tests {
    use super::*;

    /// pw5-F3 save cadence: N rapid relabel folds coalesce into exactly one
    /// save per STATE_SAVE_COALESCE window, the deadline anchors at the
    /// FIRST unsaved change (later marks never extend the power-loss
    /// staleness bound), and the coalescer goes clean after a flush until
    /// the next mark. Identity saves are unaffected by construction — they
    /// save inline (snapshot under the lock, written after it) at their sites and never touch this
    /// struct (the daemon-restart durability window for pins / inner_cli /
    /// nested chains / create is byte-identical to before).
    #[test]
    fn state_save_debounce_cadence() {
        let d = StateSaveDebounce::default();
        let t0 = Instant::now();

        // Idle: never due.
        assert!(!d.take_due_at(t0));
        assert!(!d.take_due_at(t0 + Duration::from_secs(60)));

        // A storm of folds inside the window: not due yet…
        d.mark_at(t0);
        d.mark_at(t0 + Duration::from_millis(300));
        d.mark_at(t0 + Duration::from_millis(900));
        d.mark_at(t0 + Duration::from_millis(1990));
        assert!(!d.take_due_at(t0 + Duration::from_millis(1999)));
        // …due exactly once at the window measured from the FIRST mark,
        // even though the last mark was 10ms ago (trailing marks must not
        // starve the write under constant churn).
        assert!(d.take_due_at(t0 + STATE_SAVE_COALESCE));
        // …and consumed: clean until the next mark.
        assert!(!d.take_due_at(t0 + Duration::from_secs(60)));

        // Next episode restarts the window from its own first mark.
        let t1 = t0 + Duration::from_secs(120);
        d.mark_at(t1);
        assert!(!d.take_due_at(t1 + Duration::from_millis(500)));
        assert!(d.take_due_at(t1 + STATE_SAVE_COALESCE));
    }
}

#[cfg(test)]
mod sync_tests {
    use super::*;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::{self, test::TermSize};

    struct NullListener;
    impl alacritty_terminal::event::EventListener for NullListener {
        fn send_event(&self, _: alacritty_terminal::event::Event) {}
    }

    fn new_term() -> Term<NullListener> {
        Term::new(term::Config::default(), &TermSize::new(20, 4), NullListener)
    }

    fn row_text(term: &Term<NullListener>, line: i32) -> String {
        let row = &term.grid()[Line(line)];
        (0..20).map(|c| row[Column(c)].c).collect::<String>().trim_end().to_string()
    }

    #[test]
    fn daemon_parser_applies_sync_blocks_immediately() {
        // BSU + text with NO terminating ESU: the mirror must apply it right
        // away — it answers DSR queries and is serialized on Attach, so it
        // can never sit on deferred bytes.
        let mut term = new_term();
        let mut parser = ImmediateProcessor::new();
        parser.advance(&mut term, b"\x1b[?2026hHELLO");
        assert_eq!(row_text(&term, 0), "HELLO");
    }

    /// SLEEP S4: the boot auto-restore filter skips asleep terminals — the
    /// whole asleep-across-reboots story is this one predicate. Both
    /// polarities pinned (probe sleep_roundtrip pins them live).
    #[test]
    fn boot_restore_skips_asleep() {
        let mut t = TerminalMeta {
            id: Uuid::new_v4(),
            name: "t".into(),
            folder: None,
            kind: TermKind::Shell,
            program: "powershell.exe".into(),
            args: vec![],
            cwd: "C:\\".into(),
            order: 0,
            auto_restore: true,
            launched_once: true,
            status: TermStatus::Dead,
            last_cols: 0,
            last_rows: 0,
            live_cwd: None,
            inner_cli: None,
            hooked: false,
            shell_cfg: None,
            color_tag: None,
            asleep: false,
            reconnecting: false,
            nested_chain: None,
            retry_attempt: 0,
            retry_next_s: 0,
            persist: None,
            stays_exited_ms: None,
        };
        assert!(should_boot_restore(&t), "awake auto_restore terminal restores");
        t.asleep = true;
        assert!(!should_boot_restore(&t), "asleep wins over auto_restore (inv. 6)");
        t.asleep = false;
        t.launched_once = false;
        assert!(!should_boot_restore(&t), "never-launched terminals never restore");
        t.launched_once = true;
        t.auto_restore = false;
        assert!(!should_boot_restore(&t));
    }

    /// U7 (P6b §12): the SubmitCommand validation table — multi-line (both
    /// separators) and empty/whitespace are refused; a plain line passes.
    /// The synthetic open/close lifecycle itself is BlockStore territory
    /// (open_block + on_pre, pinned in blocks.rs); the no-PTY-write side of
    /// write:false is pinned end-to-end by probe cmd_hooks (journal head
    /// unmoved).
    #[test]
    fn submit_command_validation_table() {
        assert!(validate_submit_command("echo hi").is_ok());
        assert!(validate_submit_command("  dir /b  ").is_ok());
        assert!(validate_submit_command("echo a\necho b").is_err());
        assert!(validate_submit_command("echo a\recho b").is_err());
        assert!(validate_submit_command("").is_err());
        assert!(validate_submit_command("   ").is_err());
        // The refusal names the family rule (the GUI hint shows the same).
        assert!(validate_submit_command("a\nb")
            .unwrap_err()
            .contains("one line at a time"));
    }

    /// U7 companion: a synthetic block (opened by SubmitCommand — no exec
    /// hook involved) closes on the next pre + 133;A anchor EXACTLY like a
    /// hook-opened one, carrying the pre's honest exit — which for cmd's
    /// static PROMPT pre is None, with the cwd substituted from the adjacent
    /// 9;9 (the empty-cwd fill path stamps last_cwd BEFORE on_pre runs).
    #[test]
    fn synthetic_block_closes_on_pre_with_exit_none() {
        let mut st = blocks::BlockStore::load(Uuid::new_v4()); // no sidecar
        st.rotate("0123456789abcdef".into());
        // The cwd fill (on_block_event's Pre arm) runs before on_pre.
        st.last_cwd = Some(std::path::PathBuf::from("C:\\Users"));
        let changed = st.open_block("echo CMD_OK".into(), 100, 1_000);
        assert_eq!(changed, vec![0]);
        assert_eq!(st.recs[0].cwd.as_deref(), Some(std::path::Path::new("C:\\Users")));
        assert!(st.recs[0].end_off.is_none());
        // cmd's static pre: e=null, n=0, empty cwd payload. D*: the pre ARMS
        // the close; cmd's PROMPT renders 133;A right behind it in the same
        // burst, and the anchor lands the close there.
        assert_eq!(st.on_pre(None, 0, String::new(), 250, 1_400), None);
        let closed = st.on_prompt_start(260, 1_400);
        assert_eq!(closed, Some(0));
        let r = &st.recs[0];
        assert_eq!(r.exit, None, "cmd never reports exit codes (D7)");
        assert_eq!(r.end_off, Some(260));
        assert_eq!(r.ended_ms, Some(1_400));
        assert_eq!(
            st.last_cwd.as_deref(),
            Some(std::path::Path::new("C:\\Users")),
            "an empty pre cwd payload must not clobber the 9;9-filled cwd"
        );
    }

    /// MEDIUM-2 launch guard: a second launch for the SAME id while one is in
    /// flight must coalesce (try_begin fails); an unrelated id is unaffected;
    /// the claim releases on drop (incl. early returns) so the id is
    /// launchable again afterwards.
    #[test]
    fn launch_guard_coalesces_same_id_and_releases_on_drop() {
        let set: Mutex<HashSet<Uuid>> = Mutex::new(HashSet::new());
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let g1 = LaunchGuard::try_begin(&set, a).expect("first claim wins");
        assert!(
            LaunchGuard::try_begin(&set, a).is_none(),
            "concurrent launch of the same id must coalesce"
        );
        let g2 = LaunchGuard::try_begin(&set, b).expect("other ids unaffected");
        drop(g2);
        drop(g1);
        assert!(
            LaunchGuard::try_begin(&set, a).is_some(),
            "claim must release on drop"
        );
    }

    /// The hand-rolled frames must be BIT-FOR-BIT what the derived serde
    /// path produced forever — clients (including old GUIs) decode them
    /// with the derived Deserialize. Covers empty, tiny, binary-with-escapes,
    /// and a >64KiB payload, for BOTH borrowed-payload variants.
    #[test]
    fn byte_frames_match_derived_encoding() {
        let id = Uuid::new_v4();
        let big: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        for payload in [&b""[..], b"x", b"hello \x1b[31m wor\xffld\x00", &big] {
            let derived = frame_bytes(&D2C::Output {
                id,
                bytes: payload.to_vec(),
            })
            .expect("derived frame");
            let manual = output_frame(id, payload).expect("manual frame");
            assert_eq!(&*derived, &*manual, "Output payload len {}", payload.len());
            let derived = frame_bytes(&D2C::Replay {
                id,
                bytes: payload.to_vec(),
            })
            .expect("derived frame");
            let manual = replay_frame(id, payload).expect("manual frame");
            assert_eq!(&*derived, &*manual, "Replay payload len {}", payload.len());
        }
    }

    /// R4-T3: the HintPool overflow contract (r3-latency 5) — a full queue
    /// DROPS the job, it neither runs inline on the submitting (conn) thread
    /// nor panics. Worker-less pool so nothing drains the queue.
    #[test]
    fn hint_pool_overflow_drops_never_inline() {
        let pool = HintPool::with_shape(2, 0);
        let job = |label| HintJob {
            label,
            id: Uuid::new_v4(),
            tail: Vec::new(),
            tail_base: 0,
            replay: Vec::new(),
            recs: Vec::new(),
            cols: 80,
            rows: 24,
            targets: Vec::new(),
        };
        assert_eq!(pool.submit(job("a")), HintSubmit::Queued);
        assert_eq!(pool.submit(job("b")), HintSubmit::Queued);
        assert_eq!(
            pool.submit(job("overflow")),
            HintSubmit::DroppedFull,
            "beyond the cap the job must be dropped, never computed inline"
        );
        // The pool holds the receiver, so Disconnected (the inline fallback)
        // is unreachable while it lives.
        assert_eq!(pool.submit(job("still-full")), HintSubmit::DroppedFull);
    }

    /// R4-T2: the boot reap's deletion predicate. The failure mode of a
    /// regression here is "deletes live journals/sidecars", so every shape is
    /// pinned: orphan uuid files (all three artifact extensions) ⇒ true; the
    /// same names with a LIVE id ⇒ false; non-uuid stems ⇒ false (unknown
    /// formats untouched); and the file_stem() trap (`x.blocks.json` must
    /// classify by its FIRST dot-component).
    #[test]
    fn orphan_artifact_predicate() {
        let live_id = Uuid::new_v4();
        let dead_id = Uuid::new_v4();
        let live: HashSet<Uuid> = [live_id].into_iter().collect();
        let no_owner = |_: &str| None;
        for ext in ["log", "blocks.json", "log.tmp", "probe.json", "frame", "frame.tmp"] {
            assert!(
                is_orphan_artifact(&format!("{dead_id}.{ext}"), &live, no_owner),
                "unknown-uuid .{ext} is an orphan"
            );
            assert!(
                !is_orphan_artifact(&format!("{live_id}.{ext}"), &live, no_owner),
                "live-uuid .{ext} must NEVER be reaped"
            );
        }
        // Bare uuid (no extension): still classified by the leading component.
        assert!(is_orphan_artifact(&dead_id.to_string(), &live, no_owner));
        assert!(!is_orphan_artifact(&live_id.to_string(), &live, no_owner));
        // Non-uuid stems are never orphans — unknown formats are left alone.
        for name in ["daemon.log", "daemon.log.old", "readme.txt", "state.json", "", ".hidden"] {
            assert!(!is_orphan_artifact(name, &live, no_owner), "{name:?} must not be reaped");
        }
        // Empty live set (the F1 disaster shape — now also gated at the call
        // site on a healthy state load): predicate itself still classifies
        // uuid files as orphans, which is why the health gate must exist.
        let none: HashSet<Uuid> = HashSet::new();
        assert!(is_orphan_artifact(&format!("{live_id}.log"), &none, no_owner));
        // remote-persistence (round 2, A1): a typed session's checkpoint is
        // named by its SESSION id — it lives as long as its owning tab.
        let sid = Uuid::new_v4();
        let owned_by = |o: Uuid| move |_: &str| Some(o);
        assert!(!is_orphan_artifact(&format!("{sid}.remote.json"), &live, owned_by(live_id)), "a live tab's typed checkpoint was reaped");
        assert!(is_orphan_artifact(&format!("{sid}.remote.json"), &live, owned_by(dead_id)), "a deleted tab's typed checkpoint stays");
        assert!(is_orphan_artifact(&format!("{sid}.remote.json"), &live, no_owner), "an unreadable checkpoint is an orphan");
        assert!(is_orphan_artifact(&format!("{sid}.blocks.json"), &live, owned_by(live_id)), "owner exemption is for checkpoints only");
    }

    #[test]
    fn default_parser_defers_sync_blocks_until_esu() {
        // The GUI-side (default) processor holds the same bytes until ESU —
        // that is the flicker-free present; TermBackend::pump_sync enforces
        // the 150ms cap for blocks that never see their ESU.
        let mut term = new_term();
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b[?2026hHELLO");
        assert_eq!(row_text(&term, 0), "");
        parser.advance(&mut term, b"\x1b[?2026l");
        assert_eq!(row_text(&term, 0), "HELLO");
    }
}
