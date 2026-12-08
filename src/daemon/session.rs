//! A live PTY session owned by the daemon.
//!
//! The daemon runs a headless VT parser per session and is the single
//! authoritative responder to terminal queries (DSR, DA, OSC color, size).
//! Without this, a shell spawned while no GUI is attached — e.g. during boot
//! auto-restore — stalls waiting for a cursor-position report.

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{self, test::TermSize, Term};
use alacritty_terminal::vte::ansi::Rgb;
use parking_lot::Mutex;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use crate::palette;
use crate::state::{path_namespace, shell_family, PathNamespace, ShellFamily, TerminalMeta};

/// Redefines the PowerShell `prompt` so each render emits OSC 9;9;<location>.
/// PowerShell does not update its process cwd on Set-Location, so this is the
/// only way to observe its live location. Single-quoted only (no inner `"`),
/// so it survives command-line quoting; wraps the existing prompt, no $PROFILE.
///
/// FALLBACK only: normal pwsh spawns dot-source the per-terminal bootstrap
/// file instead (which emits this same OSC 9;9 plus the block hooks); this
/// inline wrapper keeps cwd tracking alive if the bootstrap file could not be
/// written (disk error).
const PS_PROMPT_WRAPPER: &str = "$o=$function:prompt; function prompt { $p=$ExecutionContext.SessionState.Path.CurrentLocation.Path; [Console]::Write(([char]27+']9;9;'+$p+[char]7)); if($o){& $o}else{'PS '+$p+'> '} }";

/// r2-08 (integrated): the longest a pre-armed block close waits for its
/// 133;A anchor while output keeps arriving (see the ingest loop).
const PRE_CLOSE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

/// Has a close armed at `since` waited past `PRE_CLOSE_DEADLINE`?
fn pre_close_overdue(since: Instant, now: Instant) -> bool {
    now.saturating_duration_since(since) >= PRE_CLOSE_DEADLINE
}

/// Dot-source statement for the bootstrap script, single-quoted with embedded
/// quotes doubled (same escaping as the Set-Location below).
///
/// r2-08 (integrated): the script's TEXT is read and dot-sourced as a script
/// block, never as a script FILE. Windows' default execution policy
/// (Restricted, on every machine nobody changed) refuses `. '<file>.ps1'`
/// with a PSSecurityException — a fresh pwsh tab then showed a red error and
/// had no hooks at all (no blocks, no composer arming, no cwd). Execution
/// policy governs script files only; a script block built from text runs
/// under any policy, so nothing about the user's policy is touched or needs
/// to be. The file is read as UTF-8 (the generator writes UTF-8), on 5.1 too.
fn dot_source(script: &Path) -> String {
    format!(
        ". ([ScriptBlock]::Create([IO.File]::ReadAllText('{}')))",
        script.to_string_lossy().replace('\'', "''")
    )
}

/// PowerShell args for a restore-spawn: the bootstrap dot-source (block
/// hooks plus OSC 9;9 cwd; falls back to the inline prompt wrapper when no bootstrap
/// file exists), then an optional `Set-Location`, then an optional trailing
/// command (e.g. `claude --resume …`), all as one `-Command` so they run in
/// the interactive session (-NoExit).
pub fn powershell_restore_command(
    bootstrap: Option<&Path>,
    set_location: Option<&Path>,
    trailing: Option<&str>,
) -> Vec<String> {
    let mut script = match bootstrap {
        Some(p) => dot_source(p),
        None => PS_PROMPT_WRAPPER.to_string(),
    };
    if let Some(cwd) = set_location {
        // Single-quote LiteralPath; escape embedded single quotes by doubling.
        let esc = cwd.to_string_lossy().replace('\'', "''");
        script.push_str(&format!("; Set-Location -LiteralPath '{esc}'"));
    }
    if let Some(cmd) = trailing {
        script.push_str("; ");
        script.push_str(cmd);
    }
    vec!["-NoExit".into(), "-Command".into(), script]
}

use super::{Core, ImmediateProcessor};

pub struct Session {
    pub writer: Arc<Mutex<Box<dyn Write + Send>>>,
    /// Arc so resize sites clone it out and call ResizePseudoConsole OUTSIDE
    /// the global sessions mutex (a busy/wedged conhost must never stall the
    /// whole fleet's input). The per-session mutex serializes concurrent
    /// resizes of THIS terminal — the correct granularity.
    pub master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    pub killer: Box<dyn ChildKiller + Send + Sync>,
    /// Monotonic spawn generation: `on_exit` is keyed by (id, gen) so a stale
    /// exit/panic from a PREVIOUS process can never tear down a successor
    /// session that reused the terminal id (see Core::launching's doc for the
    /// double-launch flavor of the same hazard).
    pub gen: u64,
    /// Mirror of conhost's world — contains EXACTLY what the PTY has emitted
    /// this session and nothing else, so its coordinates (which answer the
    /// shell's DSR queries) can never diverge from conhost's, including
    /// across resizes. Older sessions' content lives in `preface`.
    pub term: Arc<FairMutex<Term<EventProxy>>>,
    /// Pre-rendered older-session content, prepended at attach time.
    pub preface: Arc<Mutex<super::serialize::Preface>>,
    /// pid of the root shell process (conhost is outside this tree), for
    /// PEB-based process-tree tracking.
    pub root_pid: Option<u32>,
    /// Freshest cwd reported by an OSC 7 / 9;9 sequence, if the shell emits one.
    pub osc_cwd: Arc<Mutex<Option<PathBuf>>>,
    /// Latest win32-input-mode (DECSET 9001) state conhost requested. vte
    /// ignores private mode 9001, so a raw scan in the reader thread tracks
    /// it; attach replays re-assert it so late-attaching clients encode keys
    /// as win32 key events (see `crate::win32_input`).
    pub win32_input: Arc<AtomicBool>,
    /// Cold-attach prompt certification (task #15): `Some(col)` while the
    /// mirror sits at a clean interactive prompt end (a scanned OSC 133;B with
    /// no command running since), holding the cursor column where the shell's
    /// prompt text ended; `None` otherwise (command running, or between a
    /// closing `pre` and the next prompt's 133;B). The reader thread maintains
    /// it from the same hook scan that feeds blocks; Attach reads it (with the
    /// block store's open state and the post-resize mirror cursor) to tell the
    /// GUI where to arm its composer on app open.
    pub prompt: Arc<Mutex<Option<usize>>>,
    /// Wall-clock ms of the last PTY output chunk (now_ms domain). Written by
    /// the reader thread AFTER the chunk is ingested/journaled (one Relaxed
    /// store per read), read by the controller's List for idle_ms/activity
    /// (P5) and the Shutdown drain.
    pub last_output: Arc<AtomicU64>,
    /// Bytes read from the PTY that are not yet journaled: incremented by the
    /// reader thread the moment a read() returns, decremented by the ingest
    /// thread only after the batch is parsed+journaled+fanned out (L-7). The
    /// Shutdown drain treats >0 as busy regardless of stamp age, so "quiet"
    /// proves the last bytes are journaled — not merely read, and not sitting
    /// in the reader→ingest channel. Happens-before for the journaled bytes
    /// rides the journal mutex that flush_all also takes.
    pub in_flight: Arc<AtomicU64>,
    /// SLEEP freeze-frame: set by `sleep_terminals` between the frame capture
    /// and the kill. The reader keeps JOURNALING every byte (mirror purity —
    /// the teardown wipe is real conhost output), but live fanout stops, so
    /// attached clients keep the frozen frame on screen instead of parsing
    /// the dying TUI's graceful-exit wipe (claude's `?1049l` + erase) and the
    /// ConPTY mode-reset trailer. Dies with the Session; a wake's successor
    /// session starts un-muted. One relaxed load per ingest batch — nothing
    /// on the awake path.
    pub mute_fanout: Arc<AtomicBool>,
    /// The spawn's ingest thread waits on this until launch() has published
    /// the session (and committed what it staged for it: the journal seam,
    /// the block-store rotation, a held spawn's fresh-shell effects) —
    /// holder verbs must never run against a session that is not in the map
    /// yet. R12 (CD-1): a reconnect attempt's spawn waits too (R11 gated
    /// held spawns only): publication may give it up while its terminal
    /// lives (a revoked reservation), and it then never journals, parses or
    /// hooks a byte into the terminal it was never published to. None for
    /// every other spawn (ingested from the start: its staged world was
    /// committed before it spawned).
    pub publish_gate: Option<Gate>,
    /// Opened once launch() published this session (or gave it up): the
    /// exit watcher reports nothing before — an exit can never be finalized
    /// against a session that is not in the map yet.
    pub exit_gate: Gate,
}

/// How a session's output pipeline ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainState {
    Pending,
    Drained,
    Failed,
}

pub type Drain = Arc<(Mutex<DrainState>, parking_lot::Condvar)>;

pub fn new_drain() -> Drain {
    Arc::new((Mutex::new(DrainState::Pending), parking_lot::Condvar::new()))
}

/// Settle the drain: `ok` = everything was ingested. A failure already
/// recorded (the reader died) stays a failure.
pub fn drain_settle(d: &Drain, ok: bool) {
    let mut s = d.0.lock();
    if *s != DrainState::Failed {
        *s = if ok { DrainState::Drained } else { DrainState::Failed };
    }
    d.1.notify_all();
}

/// The pipeline broke (its final output may never arrive).
pub fn drain_fail(d: &Drain) {
    *d.0.lock() = DrainState::Failed;
    d.1.notify_all();
}

/// How long an exit waits for its pipeline to drain (short under test, so
/// a test can enforce the timeout premise without a 10 s wait).
pub fn drain_max() -> std::time::Duration {
    if cfg!(test) {
        std::time::Duration::from_millis(300)
    } else {
        std::time::Duration::from_secs(10)
    }
}

/// G4: every spawn generation's exit is FINALIZED exactly once. Its drain
/// is registered here when it spawns — outside the session map, so a
/// second exit report (the reader's or the ingest's panic path, the
/// waiter) can never find "no session" and take that for drained.
static EXITS: Mutex<Option<std::collections::HashMap<uuid::Uuid, (u64, Drain)>>> = Mutex::new(None);

/// A spawn generation exists: its exit will be finalized once.
pub fn register_exit(id: uuid::Uuid, gen: u64, drain: Drain) {
    EXITS.lock().get_or_insert_with(Default::default).insert(id, (gen, drain));
}

/// Claim the finalization of generation `gen`'s exit: its drain for the
/// FIRST caller; None for every later caller (already finalized) and for
/// a generation a newer spawn superseded.
pub fn claim_exit(id: uuid::Uuid, gen: u64) -> Option<Drain> {
    let mut g = EXITS.lock();
    let map = g.get_or_insert_with(Default::default);
    if map.get(&id).is_some_and(|(g, _)| *g == gen) {
        map.remove(&id).map(|(_, d)| d)
    } else {
        None
    }
}

/// TEST ONLY: generation `gen`'s registered drain (still unfinalized).
#[cfg(test)]
pub fn exit_drain(id: uuid::Uuid) -> Option<Drain> {
    EXITS.lock().as_ref().and_then(|m| m.get(&id).map(|(_, d)| d.clone()))
}

/// Wait (bounded) for the drain to settle; `Pending` = it did not in time.
pub fn wait_drain(d: &Drain, max: std::time::Duration) -> DrainState {
    let deadline = Instant::now() + max;
    let mut s = d.0.lock();
    while *s == DrainState::Pending {
        if d.1.wait_until(&mut s, deadline).timed_out() {
            break;
        }
    }
    *s
}

/// J8: a spawn's publication, explicit — never inferred from a timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publication {
    /// launch() has not decided yet.
    Pending,
    /// The session is in the map (and, for a held spawn, its staged effects
    /// are in place).
    Published,
    /// launch() gave the spawn up (the terminal was deleted mid-spawn, the
    /// launch failed or unwound): nothing will be published.
    Cancelled,
}

/// A spawn's publication state, and an exit reported while it was still
/// pending (finalized by whoever resolves the state — never dropped, never
/// finalized early).
pub struct GateState {
    pub_: Publication,
    deferred: Option<Option<u32>>,
}

/// TEST ONLY: terminals whose next reader thread panics at once (a panic
/// before the spawn is published).
#[cfg(test)]
pub static TEST_READER_PANIC: Mutex<Option<std::collections::HashSet<uuid::Uuid>>> = Mutex::new(None);

/// TEST ONLY: terminals whose next HELD spawn connects the pipe lane to a
/// local `(program, args)` — built from the runtime's holder token (the
/// one its HELLO carries) — instead of ssh.
#[cfg(test)]
pub type TestPipe = Box<dyn FnOnce(&str) -> (String, Vec<String>) + Send>;
#[cfg(test)]
pub static TEST_PIPE: Mutex<Option<std::collections::HashMap<uuid::Uuid, TestPipe>>> = Mutex::new(None);

/// TEST ONLY (R15 CD-4, Astra integration): the test suite never reaches a
/// network — at EVERY process boundary a terminal can spawn through: the
/// tty lane's ConPTY child (`spawn_with`) and the pipe lane's `ssh -T`
/// child (`pipelane::connect`), beside the side lanes R14 guarded. One
/// policy and one counter: `ssh_transport::test_no_network` (R15
/// integration folded CD's copy into it).
#[cfg(test)]
pub(crate) use crate::ssh_transport::test_no_network;

/// A publication signal (see `Session::publish_gate` / `exit_gate`).
pub type Gate = Arc<(Mutex<GateState>, parking_lot::Condvar)>;

pub fn new_gate() -> Gate {
    Arc::new((Mutex::new(GateState { pub_: Publication::Pending, deferred: None }), parking_lot::Condvar::new()))
}

/// Resolve `g` (first resolution wins). Returns an exit reported while it
/// was pending — the resolver finalizes it.
pub fn resolve_gate(g: &Gate, to: Publication) -> Option<Option<u32>> {
    let mut s = g.0.lock();
    if s.pub_ != Publication::Pending {
        return None;
    }
    s.pub_ = to;
    g.1.notify_all();
    s.deferred.take()
}

/// TEST ONLY: `g`'s publication state now.
#[cfg(test)]
pub fn gate_state(g: &Gate) -> Publication {
    g.0.lock().pub_
}

/// K7: has an exit already been reported while `g` was pending?
pub fn gate_deferred(g: &Gate) -> bool {
    g.0.lock().deferred.is_some()
}

/// Wait until `g` is resolved (no timeout: every launch path resolves it —
/// `SpawnGuard` inside `spawn`, then `GateGuard` in launch, cancel on any
/// early return, failure or unwind).
pub fn wait_gate(g: &Gate) -> Publication {
    let mut s = g.0.lock();
    while s.pub_ == Publication::Pending {
        g.1.wait(&mut s);
    }
    s.pub_
}

/// An exit of generation `gen` was observed (the waiter, the reader's or
/// the ingest's panic path). Finalized NOW when the spawn is resolved;
/// while publication is pending it is recorded and finalized by the
/// resolver (`launch`) — a reporter never finalizes an exit before the
/// session is published, and never waits for it either.
pub fn report_exit(g: &Gate, core: &Core, id: uuid::Uuid, gen: u64, code: Option<u32>) {
    {
        let mut s = g.0.lock();
        if s.pub_ == Publication::Pending {
            if s.deferred.is_none() {
                s.deferred = Some(code);
            }
            log::info!("terminal {id}: exit of gen {gen} reported before the spawn was published — finalized at publication");
            drop(s);
            #[cfg(test)]
            super::testpoint::hit_for("exit-deferred", id);
            return;
        }
    }
    #[cfg(test)]
    super::testpoint::hit_gen("exit-reported", id, gen);
    core.on_exit(id, gen, code);
}

/// Cancels its gates on drop unless they were resolved (an early return or
/// an unwind in launch() can never leave a reporter or the ingest waiting
/// forever), finalizing any exit reported meanwhile.
///
/// K7: EVERY gate is resolved first — the held ingest is released (it
/// drains without acting on a cancelled spawn) — and only then is the exit
/// finalized, once, and never on the launching thread (`on_exit` waits on
/// the drain, and the launching thread may be a GUI connection's).
pub struct GateGuard {
    pub core: Arc<Core>,
    pub id: uuid::Uuid,
    pub gen: u64,
    pub gates: Vec<Gate>,
}

impl Drop for GateGuard {
    fn drop(&mut self) {
        let mut code = None;
        for g in &self.gates {
            if let Some(c) = resolve_gate(g, Publication::Cancelled) {
                code.get_or_insert(c);
            }
        }
        if let Some(code) = code {
            self.core.finalize_exit_async(self.id, self.gen, code);
        }
    }
}

/// K7: cancellation ownership INSIDE `spawn`, from the moment a child
/// exists and before any worker starts: a spawn that fails part-way (a
/// worker thread that cannot start, a handle that cannot be duplicated)
/// kills its child, resolves every gate it created (Cancelled: a started
/// ingest drains and ends) and withdraws its exit registration. Disarmed
/// only when the complete `Session` is handed to launch (whose
/// `GateGuard` owns the gates from there).
struct SpawnGuard {
    id: uuid::Uuid,
    gen: u64,
    gates: Vec<Gate>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    armed: bool,
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(k) = self.killer.as_mut() {
            // (portable-pty's Windows `kill` reports success as an error.)
            let _ = k.kill();
        }
        // Never published: nothing of it is ever finalized. M2: its exit is
        // CLAIMED first — a started worker that reports (a reader or ingest
        // panic) right after the gates resolve finds it claimed, and
        // `on_exit` finalizes nothing (R7 resolved first: a racing report
        // ran full exit teardown for a spawn that never existed).
        #[cfg(test)]
        TEST_GUARD_GEN.lock().get_or_insert_with(Default::default).insert(self.id, self.gen);
        let _ = claim_exit(self.id, self.gen);
        #[cfg(test)]
        super::testpoint::hit_for("spawn-guard-between", self.id);
        for g in &self.gates {
            resolve_gate(g, Publication::Cancelled);
        }
        log::info!("terminal {}: spawn of gen {} failed part-way — its child stopped, its workers released", self.id, self.gen);
    }
}

/// TEST ONLY: the generation a `SpawnGuard` gave up (terminal -> gen).
#[cfg(test)]
pub static TEST_GUARD_GEN: Mutex<Option<std::collections::HashMap<uuid::Uuid, u64>>> = Mutex::new(None);

/// TEST ONLY: terminal -> the worker whose start fails ("pty-read",
/// "pty-ingest", "pty-wait"), once.
#[cfg(test)]
pub static TEST_FAIL_WORKER: Mutex<Option<std::collections::HashMap<uuid::Uuid, &'static str>>> = Mutex::new(None);

#[cfg(test)]
fn test_worker_fails(id: uuid::Uuid, which: &str) -> std::io::Result<()> {
    // (One lock hold: read and consume under it — never re-taken inside.)
    let mut g = TEST_FAIL_WORKER.lock();
    let hit = g.as_ref().and_then(|m| m.get(&id)).is_some_and(|w| *w == which);
    if hit {
        g.as_mut().map(|m| m.remove(&id));
        return Err(std::io::Error::other(format!("test: {which} cannot start")));
    }
    Ok(())
}

/// Claude-Code SESSION-LINEAGE markers that must never reach a spawned
/// terminal's environment (see the scrub in `spawn()`): the exact-name set
/// plus the whole `CLAUDE_CODE_*` prefix. Everything else is kept —
/// deliberately NOT scrubbed: `ANTHROPIC_*` (user-level API config),
/// `CLAUDE_CONFIG_DIR` (a user-set global changes claude's home on purpose),
/// `AI_AGENT` (origin uncertain; harmless to persistence).
pub(crate) fn is_claude_session_var(name: &str) -> bool {
    name.eq_ignore_ascii_case("CLAUDECODE")
        || name.eq_ignore_ascii_case("CLAUDE_EFFORT")
        || name.to_ascii_uppercase().starts_with("CLAUDE_CODE_")
}

/// Synthesize the spawned ssh argv (P6c §3.4.1): user flags verbatim, then
/// our additions — `-t` (only when a remote command rides along; ssh would
/// otherwise suppress the tty), the ServerAlive keepalive pair (AFTER user
/// args: ssh takes the FIRST occurrence of an option, so a user-supplied
/// ServerAlive* wins automatically, Q7) — then the destination, then the
/// one-shot remote command. The classifier guarantees the destination is the
/// LAST user arg (anything after it would be a remote command we didn't
/// synthesize ⇒ family Other, never hooked).
pub(crate) fn synth_ssh_args(user_args: &[String], remote_cmd: Option<&str>) -> Vec<String> {
    let Some((host, flags)) = user_args.split_last() else {
        return Vec::new(); // unreachable for family Ssh (a destination exists)
    };
    let mut out: Vec<String> = flags.to_vec();
    if remote_cmd.is_some() {
        out.push("-t".into());
    }
    // 30s×4 = a link survives ≤2min of silence (Wi-Fi blips, brief PC
    // sleeps) WITH its remote state intact; softened from 15×3=45s once
    // auto-reconnect existed to catch real deaths (field evidence: two
    // hooked sessions killed at the same second across a PC sleep). A
    // user-supplied ServerAlive* still wins (first occurrence).
    out.extend([
        "-o".into(),
        "ServerAliveInterval=30".into(),
        "-o".into(),
        "ServerAliveCountMax=4".into(),
    ]);
    out.push(host.clone());
    if let Some(rc) = remote_cmd {
        out.push(rc.to_string());
    }
    out
}

/// Synthesize the wsl.exe argv tail (P6a §3.1.1): `--cd <cwd>`, then
/// `--exec /bin/sh -c <guard>`. `--cd` accepts Windows paths, leading-/
/// POSIX paths, AND `~` — all resolved by wsl.exe itself (fresh explicit
/// dirs pass the Windows path, restores the tracked POSIX live_cwd, and
/// v0.1.1 default rows pass `~` = the distro user's LINUX home).
///
/// An EMPTY/whitespace cwd emits `--cd ~` (v0.1.1): the old no-flag path
/// did NOT "start in the distro home" — wsl.exe inherits the parent's
/// Windows CWD, and portable-pty defaults the child's lpCurrentDirectory to
/// %USERPROFILE% when no cwd is set (cmdbuilder.rs `cwd.or(home)`), so a
/// flag-less spawn landed in /mnt/c/Users/<u> on every distro. (`--cd ""`
/// remains Wsl/E_INVALIDARG — the 2026-07-04 regression — which is why the
/// empty case must never pass the raw string.) `rc_mnt` is the
/// /mnt-translated rcfile path, already vetted single-quote-free by the
/// caller and single-quoted inside the guard ($-expansion-proof); None
/// degrades to plain `exec bash -i` (hookless, never broken).
pub(crate) fn synth_wsl_args(cwd: &Path, rc_mnt: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let cwd_str = cwd.to_string_lossy();
    out.push("--cd".into());
    if cwd_str.trim().is_empty() {
        out.push("~".into());
    } else {
        out.push(cwd_str.into_owned());
    }
    out.push("--exec".into());
    out.push("/bin/sh".into());
    out.push("-c".into());
    out.push(match rc_mnt {
        Some(rc) => format!(
            "if [ -r '{rc}' ]; then exec bash --rcfile '{rc}' -i; else exec bash -i; fi"
        ),
        None => "exec bash -i".into(),
    });
    out
}

/// Source of `Session.gen`: process-global so generations are unique across
/// every terminal id (only per-id monotonicity is needed; global is simpler).
static SPAWN_GEN: AtomicU64 = AtomicU64::new(1);

pub const DEFAULT_COLS: u16 = 160;
pub const DEFAULT_ROWS: u16 = 42;
const NOMINAL_CELL_W: u16 = 8;
const NOMINAL_CELL_H: u16 = 16;

pub struct EventProxy(mpsc::Sender<Event>);

impl EventProxy {
    pub fn new(tx: mpsc::Sender<Event>) -> Self {
        Self(tx)
    }
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        let _ = self.0.send(event);
    }
}

/// Resolve a bare program name the way the shell would, honoring PATHEXT.
/// Returns (program, prefix_args): .cmd/.bat scripts must run under cmd.exe.
fn resolve_program(program: &str) -> (String, Vec<String>) {
    let p = Path::new(program);
    let has_path = p.components().count() > 1;
    let candidates: Vec<PathBuf> = if has_path || p.extension().is_some() {
        vec![PathBuf::from(program)]
    } else {
        let mut found = Vec::new();
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                for ext in ["exe", "com", "cmd", "bat"] {
                    let cand = dir.join(format!("{program}.{ext}"));
                    if cand.is_file() {
                        found.push(cand);
                    }
                }
                if !found.is_empty() {
                    break;
                }
            }
        }
        found
    };

    let resolved = candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from(program));
    let ext = resolved
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "cmd" || ext == "bat" {
        (
            "cmd.exe".to_string(),
            vec!["/c".to_string(), resolved.to_string_lossy().to_string()],
        )
    } else {
        (resolved.to_string_lossy().to_string(), Vec::new())
    }
}

/// Spawn the terminal's process on a fresh ConPTY, wire up the reader thread
/// (parse + respond + journal + broadcast) and the exit-watcher thread.
///
/// `preface` carries older sessions' pre-rendered content for attach-time
/// reconstruction. It is deliberately NOT fed into the mirror Term: the
/// mirror must contain exactly what conhost has seen, or their coordinate
/// systems diverge on resize (alacritty would pull preface rows from
/// scrollback that conhost never had) and the shell's DSR-guided drawing
/// lands rows away from the prompt.
#[cfg(test)]
pub fn spawn(
    core: Arc<Core>,
    meta: &TerminalMeta,
    cols: u16,
    rows: u16,
    preface: super::serialize::Preface,
    bootstrap: Option<&Path>,
    held: Option<&super::bootstrap::HeldSpawn>,
) -> anyhow::Result<Session> {
    spawn_with(core, meta, cols, rows, preface, SpawnIo { bootstrap, held, held_mode: super::bootstrap::HeldMode::Create, gate_ingest: held.is_some() })
}

/// R16 integration (A10 x B3): a held spawn's two remote commands — the tty
/// lane's and the (opt-in) pipe lane's — both in the plan's `mode`: a
/// known, settled session is reached attach-only on either lane.
pub(super) fn held_commands(rc: &[u8], h: &super::bootstrap::HeldSpawn, mode: super::bootstrap::HeldMode) -> (String, String) {
    (super::bootstrap::ssh_remote_command_held_as(rc, h, mode), super::bootstrap::ssh_pipe_command_held_as(rc, h, mode))
}

/// What a spawn is wired to: its bootstrap file, its holder (a held spawn),
/// and whether its ingest waits for publication (`Session::publish_gate`;
/// always for a held spawn).
pub struct SpawnIo<'a> {
    pub bootstrap: Option<&'a Path>,
    pub held: Option<&'a super::bootstrap::HeldSpawn>,
    /// R16 integration (A10 x B3, Astra 4): how the held command reaches
    /// its session — `AttachOnly` for a known, settled session id (the plan
    /// expects a reattach: the command can create nothing; an absence it
    /// proves is said, and a creation is a separate, separately authorized
    /// launch), `Create` otherwise.
    pub held_mode: super::bootstrap::HeldMode,
    pub gate_ingest: bool,
}

/// `spawn`, with its ingest gated as `io` says (R12 CD-1: a reconnect
/// attempt's is, like a held spawn's).
pub fn spawn_with(
    core: Arc<Core>,
    meta: &TerminalMeta,
    cols: u16,
    rows: u16,
    preface: super::serialize::Preface,
    io: SpawnIo<'_>,
) -> anyhow::Result<Session> {
    let SpawnIo { bootstrap, held, held_mode, gate_ingest } = io;
    let gate_ingest = gate_ingest || held.is_some();
    let id = meta.id;
    let size = PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    };
    // remote-persistence Phase 5: the pipe lane's command, when this held
    // spawn may try it (tried below, before any ConPTY exists).
    let mut pipe_try: Option<Vec<String>> = None;

    let (program, args) = meta.launch_command();
    let (mut resolved, mut full_args) = resolve_program(&program);
    // (`/c wrapper.cmd` for a .cmd/.bat program: every lane keeps it.)
    let prefix_len = full_args.len();
    full_args.extend(args);

    // Per-family hook injection (argv/env/file only — never typed into the
    // PTY, never fed to the mirror: P6 inv. 1). Classified from the ORIGINAL
    // meta shape (the synthesized tails below are per-spawn, never persisted).
    let family = shell_family(&meta.kind, &meta.program, &meta.args);
    match &family {
        // Plain PowerShell: dot-source the per-spawn bootstrap file (block
        // hooks + the OSC 9;9 cwd report). Falls back to the inline prompt
        // wrapper (cwd only, no blocks) if the bootstrap file could not be
        // generated.
        ShellFamily::Pwsh => {
            full_args.push("-NoExit".into());
            full_args.push("-Command".into());
            full_args.push(match bootstrap {
                Some(p) => dot_source(p),
                None => PS_PROMPT_WRAPPER.into(),
            });
        }
        // WSL (P6a §3.1.1): explicit bash inside the distro, hooked via the
        // per-spawn rcfile reached over the /mnt automount. The argv tail is
        // synthesized by `synth_wsl_args` (golden-tested — see its doc for
        // the --cd/empty-cwd/guard contract); this arm only vets the rc path:
        // a Windows path can legally contain a single quote, in which case we
        // degrade with a log line rather than mis-quote the guard.
        ShellFamily::WslShell { .. } => {
            let rc_mnt = match bootstrap.map(super::bootstrap::wsl_mnt_path) {
                Some(Some(rc)) if rc.contains('\'') => {
                    log::warn!(
                        "terminal {id}: bootstrap path contains a single quote; spawning hookless"
                    );
                    None
                }
                Some(Some(rc)) => Some(rc),
                Some(None) => {
                    log::warn!(
                        "terminal {id}: bootstrap path not drive-letter-translatable to /mnt; spawning hookless"
                    );
                    None
                }
                None => None,
            };
            if meta.cwd.to_string_lossy().trim().is_empty() {
                log::info!(
                    "terminal {id}: empty cwd — wsl spawn starts in the Linux home (--cd ~)"
                );
            }
            full_args.extend(synth_wsl_args(&meta.cwd, rc_mnt.as_deref()));
        }
        // ssh (P6c §3.4.1): the hooks ride a one-shot remote bootstrap in the
        // ssh command line — mktemp + base64-decoded rc + `exec bash
        // --rcfile`, POSIX-quoted so ANY remote login shell survives it, and
        // self-healing to plain bash/sh when the pieces are missing (D9). No
        // persistent remote mutation, ever. User args come FIRST, our
        // ServerAlive keepalives after (ssh first-occurrence-wins ⇒ user
        // overrides are automatic, D13/Q7); `-t` forces the interactive tty a
        // remote command would otherwise suppress. remote_hooks:false (or an
        // unreadable rcfile) degrades to plain `ssh <args> <host>` — still
        // keepalive-guarded so link death turns Dead within ~45s.
        ShellFamily::Ssh { host } => {
            let rc_bytes: Option<Vec<u8>> = bootstrap.and_then(|p| match std::fs::read(p) {
                Ok(rc) if !rc.is_empty() => Some(rc),
                _ => {
                    log::warn!("terminal {id}: ssh bootstrap rc unreadable; spawning hookless");
                    None
                }
            });
            if rc_bytes.is_some()
                && std::env::var("TC_SSH_VIA_WSL").is_ok_and(|v| v == *host)
                && crate::state::data_dir_overridden()
            {
                // Probe-only WSL transport stand-in (§12 P6): for the ONE
                // host named by TC_SSH_VIA_WSL (never a blanket hijack — the
                // probe's full `ssh 127.0.0.1` variant must ride the real
                // link), execute the EXACT remote bootstrap body through a
                // real ConPTY in the default WSL distro, bypassing only the
                // ssh transport — proves mktemp/base64/exec-bash/rc/
                // self-delete end-to-end. Gated on TC_DATA_DIR isolation so
                // an installed daemon can never take this path.
                log::info!("terminal {id}: TC_SSH_VIA_WSL transport stand-in active");
                resolved = "wsl.exe".into();
                full_args = vec![
                    "--exec".into(),
                    "/bin/sh".into(),
                    "-c".into(),
                    super::bootstrap::ssh_bootstrap_body(rc_bytes.as_deref().unwrap()),
                ];
            } else {
                // remote-persistence: a held spawn's remote command first
                // tries the session holder (reattach or create), then falls
                // through to exactly today's body.
                let remote = rc_bytes.as_deref().map(|rc| match held {
                    Some(h) => held_commands(rc, h, held_mode).0,
                    None => super::bootstrap::ssh_remote_command(rc),
                });
                if let (Some(rc), Some(h)) = (rc_bytes.as_deref(), held) {
                    if core.pipe_lane_due(meta) {
                        let body = held_commands(rc, h, held_mode).1;
                        if !body.is_empty() {
                            let (prefix, user) = full_args.split_at(prefix_len.min(full_args.len()));
                            pipe_try = Some(super::persist::pipe_args(prefix, user, &core.pipe_lane_command(body)));
                        }
                    }
                }
                full_args = synth_ssh_args(&full_args, remote.as_deref());
            }
        }
        // Cmd rides an env var (below); Other is the pre-P6 path.
        _ => {}
    }

    // cmd.exe (P6b §3.3): the hooks ride the PROMPT environment variable —
    // per-process, macro-expanded at every render, never typed into the PTY
    // and never a machine-global mutation (AutoRun is forbidden, DO-NOT #1).
    // launch() wrote the generated value into the bootstrap file (token
    // rotates per spawn); a missing/unreadable file degrades to a hookless
    // working cmd rather than a broken one.
    let cmd_prompt_env: Option<String> = if matches!(family, ShellFamily::Cmd) {
        match bootstrap.map(std::fs::read_to_string) {
            Some(Ok(v)) if !v.trim().is_empty() => Some(v.trim().to_string()),
            Some(_) => {
                log::warn!("terminal {id}: cmd PROMPT bootstrap unreadable; spawning hookless");
                None
            }
            None => None,
        }
    } else {
        None
    };

    let mut cmd = CommandBuilder::new(&resolved);
    // ENV LINEAGE SCRUB (the "sleeping claude never resumes" root cause,
    // field-proven 2026-07-04): the daemon is frequently (re)started by
    // `--install` from a shell INSIDE a Claude Code session (every agent-run
    // install), so its environment carries Claude-Code session markers —
    // and Claude Code treats a process with CLAUDE_CODE_CHILD_SESSION (or
    // sibling markers) in its environment as a CHILD session and SKIPS
    // transcript persistence entirely: no ~/.claude/projects/<munged>/
    // <session-id>.jsonl is ever written, `claude --resume <id>` says "No
    // conversation found", and launch_command's jsonl-exists check can only
    // ever pick the fresh `--session-id` branch. Boot daemons (HKCU Run
    // key) had a clean env — which is why resume USED to work. Every
    // terminal must behave as if launched from a normal shell, whatever
    // spawned the daemon.
    for (name, _) in std::env::vars() {
        if is_claude_session_var(&name) {
            cmd.env_remove(&name);
        }
    }
    if let Some(v) = &cmd_prompt_env {
        cmd.env("PROMPT", v);
    }
    // WSLENV relays TC_SESSION_ID into the distro (and back out through
    // interop), so a tc.exe invoked from inside the WSL shell still
    // self-identifies for the recursion guard.
    if matches!(family, ShellFamily::WslShell { .. }) {
        let wslenv = match std::env::var("WSLENV") {
            Ok(v) if !v.is_empty() => format!("{v}:TC_SESSION_ID"),
            _ => "TC_SESSION_ID".to_string(),
        };
        cmd.env("WSLENV", wslenv);
    }
    // Recursion guard (P5): the whole ConPTY tree — shell, claude, any `tc`
    // an agent runs inside it — can identify its own host terminal. `tc`
    // forwards it as HelloCtl.self_session; the daemon then refuses
    // input/kill/restart/delete against that id unless forced.
    cmd.env("TC_SESSION_ID", id.to_string());
    cmd.args(&full_args);
    // Posix-namespace cwds (WSL rides `--cd` above; ssh cds remotely inside
    // the rc) never touch the Windows process cwd — `.is_dir()` on a "/tmp"
    // PathBuf resolves drive-relative on Windows (DO-NOT #4).
    if matches!(path_namespace(&family), PathNamespace::Win) && meta.cwd.is_dir() {
        cmd.cwd(&meta.cwd);
    }

    // Phase 5: the pipe lane first (worker-routed launches only — the
    // handshake waits on the network); any failure is the tty lane, now.
    let piped = pipe_try.and_then(|args| core.pipe_lane_connect(id, &resolved, &args, held, size));
    // TEST ONLY: a held spawn over a real pipe-lane connection to a local
    // process (no ssh, no host) — the HELLO carries the runtime's holder
    // token as production's does; everything after the handshake is the
    // production lane.
    #[cfg(test)]
    let piped = piped.or_else(|| {
        let make = TEST_PIPE.lock().as_mut()?.remove(&id)?;
        held?;
        let htok = super::persist::test_htok(&core, id);
        let (program, args) = make(&htok);
        let hello = pulse_hold::wire::pipe::PipeHello { htok, ..Default::default() };
        super::pipelane::connect(&program, &args, &hello, size, super::pipelane::HANDSHAKE).ok()
    });
    let (master, mut child): (Box<dyn portable_pty::MasterPty + Send>, Box<dyn portable_pty::Child + Send + Sync>) =
        match piped {
            Some(pc) => (pc.master, pc.child),
            None => {
                // R15 (CD-4): the tty lane's spawn point (`cmd`: `resolved`
                // with `full_args`; `program` names a .cmd/.bat wrapper's
                // script).
                #[cfg(test)]
                test_no_network(&[resolved.as_str(), program.as_str()], &full_args)?;
                let pair = portable_pty::native_pty_system().openpty(size)?;
                let child = pair.slave.spawn_command(cmd)?;
                drop(pair.slave);
                (pair.master, child)
            }
        };

    let root_pid = child.process_id();
    // The session's terminal infrastructure runs at High QoS: under a
    // background daemon the whole ConPTY pipeline (shell + conhost) is
    // background-QoS, and any foreground load (a game) parks it on E-cores —
    // conhost is the pipeline's throughput ceiling, so output crawls. A
    // foreground terminal's children get normal scheduling for free; ours
    // need the explicit opt-out. QoS is not inherited: whatever the user
    // launches from the shell keeps default OS policy. The conhost for this
    // pseudoconsole is a direct child of the daemon with no exposed pid, so
    // sweep all conhost children (idempotent; they all belong to sessions).
    if let Some(pid) = root_pid {
        super::procinfo::set_high_qos(pid);
    }
    let daemon_pid = std::process::id();
    for (pid, ppid, exe) in super::procinfo::snapshot_processes() {
        if ppid == daemon_pid && exe.eq_ignore_ascii_case("conhost.exe") {
            super::procinfo::set_high_qos(pid);
        }
    }
    let killer = child.clone_killer();
    let gen = SPAWN_GEN.fetch_add(1, Ordering::Relaxed);
    // K7: from here every failure path stops the child and releases what
    // was started (see `SpawnGuard`).
    let mut spawn_guard = SpawnGuard { id, gen, gates: Vec::new(), killer: Some(child.clone_killer()), armed: true };
    let mut reader = master.try_clone_reader()?;
    let writer: Arc<Mutex<Box<dyn Write + Send>>> =
        Arc::new(Mutex::new(master.take_writer()?));
    let osc_cwd: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let reader_osc = osc_cwd.clone();
    // Per-session path namespace for the OSC cwd scanner: WSL shells report
    // POSIX paths, which are stored verbatim (P6 §4).
    let ns = path_namespace(&family);
    let win32_input = Arc::new(AtomicBool::new(false));
    let reader_win32 = win32_input.clone();
    let prompt: Arc<Mutex<Option<usize>>> = Arc::new(Mutex::new(None));
    let reader_prompt = prompt.clone();
    let last_output = Arc::new(AtomicU64::new(super::now_ms()));
    let ingest_last_output = last_output.clone();
    let in_flight = Arc::new(AtomicU64::new(0));
    let reader_in_flight = in_flight.clone();
    let ingest_in_flight = in_flight.clone();
    // R15 (B2, Opus A L2): this spawn's ingest watermark (cumulative read /
    // processed counts) — what a delayed held-input release waits for
    // (`nesthook::IngestMarks`), owned by the reader and ingest threads.
    let reader_marks = super::nesthook::ingest_marks(id, gen);
    let ingest_marks = reader_marks.clone();
    let mute_fanout = Arc::new(AtomicBool::new(false));
    let ingest_mute = mute_fanout.clone();
    let spawned_at = Instant::now();

    let (event_tx, event_rx) = mpsc::channel();
    let term = Arc::new(FairMutex::new(Term::new(
        term::Config {
            // The daemon Term is the source of truth for attach-time
            // serialization, so it keeps real scrollback (bounded: memory is
            // ~cols × 2000 cells per session).
            scrolling_history: 2000,
            ..term::Config::default()
        },
        &TermSize::new(cols as usize, rows as usize),
        EventProxy(event_tx),
    )));

    // Reader → ingest pipeline. The PTY delivers output in line-sized pieces
    // (~275B average under a flood — measured), and paying the full
    // parse+journal+fanout+socket path per piece is what flood CPU was made
    // of (~194k frame builds + write syscalls per 50MB). The pipeline is
    // producer-limited — every stage keeps up with conhost — so no queue ever
    // forms on its own and coalescing must be DELIBERATE: the ingest thread
    // rate-gates exactly like the GUI's RepaintGate. A quiet stream (typing
    // echo, prompt paints) is processed the instant it lands — the leading
    // edge never waits, so felt latency is one channel hop (~µs). Only a
    // stream already proven to be flooding (≥32KiB processed inside the
    // current 50ms window) accumulates, with one 8ms sleep per batch; the
    // trailing edge always drains on the very next recv.
    let (chunk_tx, chunk_rx) = mpsc::sync_channel::<Vec<u8>>(1024);

    // Reader: PTY → channel. Deliberately lean — its per-piece cost is the
    // one thing that cannot be amortized (reads happen at conhost's write
    // granularity no matter what).
    // J8: the exit gate exists before any thread that can report an exit.
    let exit_gate: Gate = new_gate();
    spawn_guard.gates.push(exit_gate.clone());
    let reader_exit_gate = exit_gate.clone();
    #[cfg(test)]
    let reader_test_panic = TEST_READER_PANIC.lock().as_mut().is_some_and(|s| s.remove(&id));
    let reader_panic_core = core.clone();
    // How this generation's output pipeline ended (see `on_exit`).
    let drained = new_drain();
    let reader_drained = drained.clone();
    register_exit(id, gen, drained.clone());
    #[cfg(test)]
    test_worker_fails(id, "pty-read")?;
    std::thread::Builder::new()
        .name(format!("pty-read-{id}"))
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                #[cfg(test)]
                assert!(!reader_test_panic, "TEST: the reader panics before the spawn is published");
                let mut buf = vec![0u8; 16 * 1024]; // conhost never delivers >4.3KB/read; 16KiB keeps a wide margin
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            // In-flight marker FIRST (L-7): from here until
                            // the ingest thread's post-journal decrement, the
                            // Shutdown drain must treat this session as busy
                            // even if either thread stalls >300ms — bytes in
                            // this channel are read but NOT yet journaled.
                            reader_in_flight.fetch_add(n as u64, Ordering::Relaxed);
                            reader_marks.note_read(n as u64);
                            if chunk_tx.send(buf[..n].to_vec()).is_err() {
                                break; // ingest thread died; its handler surfaced it
                            }
                        }
                    }
                }
                // chunk_tx drops here (normal EOF and panic paths alike): the
                // ingest thread drains what remains in the channel, then exits.
            }));
            // A panic here would otherwise silently freeze the terminal;
            // surface it as an exit so the GUI shows Dead and restore works.
            if let Err(e) = result {
                log::error!("pty-read-{id} panicked: {:?}", panic_payload(&e));
                // The pipeline is broken (its final output may never come):
                // say so, and let the ingest drain what it has — the sender
                // goes NOW, not after on_exit (which waits on that drain).
                drain_fail(&reader_drained);
                drop(chunk_tx);
                report_exit(&reader_exit_gate, &reader_panic_core, id, gen, None);
            }
        })?;

    // Ingest: channel → parser (query responses) + journal + clients.
    let ingest_core = core.clone();
    let ingest_term = term.clone();
    let ingest_writer = writer.clone();
    let panic_core = core.clone();
    // R12 (CD-1): a held spawn and a reconnect attempt (`gate_ingest`) are
    // ingested only once launch() publishes them (see
    // `Session::publish_gate`).
    let publish_gate: Option<Gate> = gate_ingest.then(new_gate);
    spawn_guard.gates.extend(publish_gate.clone());
    let ingest_gate = publish_gate.clone();
    let ingest_exit_gate = exit_gate.clone();
    // Raised once THIS generation's ingest thread has consumed everything
    // the reader delivered (reader EOF, channel drained) — or died. on_exit
    // classifies an exit only after it (the drain barrier).
    let ingest_drained = drained.clone();
    #[cfg(test)]
    test_worker_fails(id, "pty-ingest")?;
    std::thread::Builder::new()
        .name(format!("pty-ingest-{id}"))
        .spawn(move || {
            // J8: holder verbs act only on a PUBLISHED session. K7: a
            // CANCELLED spawn's output is drained to its end (its drain
            // barrier, its in-flight count) and nothing is decided on it —
            // no journal, no parser, no hooks, no holder verbs. R10: only a
            // spawn GIVEN UP is cancelled (its terminal deleted, its spawn
            // failed part-way, its launch unwound, R12: its reconnect
            // reservation revoked); a child that merely exited before
            // publication is published (`launch`), so what it wrote — a
            // pipe-lane `hexit`, say — is ingested before its exit is
            // classified. R12 (CD-1): a reconnect attempt's spawn waits here
            // too, so its launch's staged journal seam precedes its first
            // byte and a revoked attempt leaves no byte behind.
            if let Some(g) = &ingest_gate {
                if wait_gate(g) == Publication::Cancelled {
                    // The ONE thing still answered: ConPTY's startup cursor
                    // query (PSEUDOCONSOLE_INHERIT_CURSOR) — unanswered, the
                    // console never lets its client run or end, and this
                    // drain would never see the end of the output. (R16,
                    // B2: the ONE write exempt from the closing contract —
                    // `respond_to_queries` asks `nesthook::closing`, this
                    // does not: a deleted terminal's cancelled spawn must
                    // still drain.)
                    let mut tail: Vec<u8> = Vec::new();
                    while let Ok(chunk) = chunk_rx.recv() {
                        ingest_in_flight.fetch_sub(chunk.len() as u64, Ordering::Release);
                        ingest_marks.note_done(chunk.len() as u64);
                        tail.extend_from_slice(&chunk);
                        if tail.windows(4).any(|w| w == b"\x1b[6n") {
                            let mut w = ingest_writer.lock();
                            let _ = w.write_all(b"\x1b[1;1R");
                            let _ = w.flush();
                            tail.clear();
                        } else if tail.len() > 3 {
                            tail.drain(..tail.len() - 3);
                        }
                    }
                    drain_settle(&ingest_drained, true);
                    #[cfg(test)]
                    super::testpoint::hit_for("ingest-cancelled", id);
                    return;
                }
            }
            let result = catch_unwind(AssertUnwindSafe(|| {
                let mut parser = ImmediateProcessor::new();
                let mut osc = OscScanner::new(ns);
                let mut win32_scan = crate::win32_input::ModeScanner::new();
                let mut block_scan = super::blocks::BlockScanner::new();
                // r3-01: the remote history report's payload never reaches
                // the mirror, the journal or a client (see `HistRedactor`).
                let mut hist_redact = super::remote_hist::HistRedactor::default();
                // r2-03 wiring: OSC 7501 capability probe (claude's program
                // status). Answered only when asked, in stream order.
                let mut status_scan = super::program_status::Scanner::new();
                // Rate gate: never wait below GATE bytes per WINDOW (typing
                // stays immediate); during a proven flood accumulate ACCUM
                // per batch. BATCH_CAP bounds memory and journal-lock holds.
                const GATE: usize = 32 * 1024;
                const BATCH_CAP: usize = 256 * 1024;
                const WINDOW: std::time::Duration = std::time::Duration::from_millis(50);
                const ACCUM: std::time::Duration = std::time::Duration::from_millis(8);
                fn drain(batch: &mut Vec<u8>, rx: &mpsc::Receiver<Vec<u8>>) {
                    while batch.len() < BATCH_CAP {
                        match rx.try_recv() {
                            Ok(c) => batch.extend_from_slice(&c),
                            Err(_) => break,
                        }
                    }
                }
                let mut batch: Vec<u8> = Vec::with_capacity(BATCH_CAP);
                let mut win_start = Instant::now();
                let mut win_bytes: usize = 0;
                // Boot-timeline marker (perf-wave-3): the first hooked prompt
                // is "this session is interactive again" — the restore metric.
                let mut first_prompt_pending = super::perf::on();
                // D* (perf-wave-3): the pwsh bootstrap dropped its 15ms
                // pre-hook drain sleep — a pre now ARMS the block close and
                // end_off waits for the 133;A anchor that rides the text
                // frame behind it. CONTRACT: while a close is armed, park
                // with this timeout instead of indefinitely; if the stream
                // stays quiet this long with no 133;A, the marker is lost
                // (prompt clobbered, hooks stripped) and the close flushes
                // at the pre position — byte-identical to the sleep-era
                // end_off. Quiescence-based (every arriving chunk restarts
                // the window), so a flood between pre and 133;A can never
                // misfire it. 40ms mirrors the GUI's PROMPT_END_QUIESCE for
                // the same ConPTY OSC-vs-text reorder (term_backend.rs): the
                // reordered text frame lands well inside it on slow rigs.
                const PRE_CLOSE_QUIESCE: std::time::Duration =
                    std::time::Duration::from_millis(40);
                // r2-08 (integrated): ...and when the stream NEVER goes quiet
                // (a background job printing behind a prompt whose 133;A was
                // lost), the close still lands once it has been armed for
                // `PRE_CLOSE_DEADLINE` — the command ended at its pre; only
                // the finer anchor is given up. Without it the block stayed
                // open and the terminal read busy for as long as the output.
                let mut armed_since: Option<Instant> = None;
                loop {
                    let armed = ingest_core.block_pre_close_armed(id);
                    if !armed {
                        armed_since = None;
                    }
                    let first = if armed {
                        let since = *armed_since.get_or_insert_with(Instant::now);
                        match chunk_rx.recv_timeout(PRE_CLOSE_QUIESCE) {
                            Ok(c) => {
                                if pre_close_overdue(since, Instant::now()) {
                                    ingest_core.flush_block_pre_close(id);
                                    armed_since = None;
                                }
                                c
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                ingest_core.flush_block_pre_close(id);
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match chunk_rx.recv() {
                            Ok(c) => c,
                            Err(_) => break,
                        }
                    };
                    #[cfg(test)]
                    if first.windows(10).any(|w| w == b"Permission") {
                        super::testpoint::hit_for("ingest-rejection", id);
                    }
                    batch.clear();
                    batch.extend_from_slice(&first);
                    drain(&mut batch, &chunk_rx);
                    let now = Instant::now();
                    if now.duration_since(win_start) >= WINDOW {
                        win_start = now;
                        win_bytes = 0;
                    }
                    if win_bytes >= GATE && batch.len() < BATCH_CAP {
                        // Mid-flood: sleep one beat so the batch fills. A
                        // plain sleep (not recv_timeout) keeps the reader's
                        // sends wakeup-free — nobody is parked on the channel.
                        std::thread::sleep(ACCUM);
                        drain(&mut batch, &chunk_rx);
                    }
                    win_bytes += batch.len();
                    // vte drops OSC 7 / 9;9, so scan the raw bytes for a cwd
                    // report before/besides the parser. Fed BEFORE the block
                    // scan below (P6b): cmd's PROMPT renders the tokenless
                    // 9;9 immediately before the token-bearing `pre` in the
                    // same output burst, and on_block_event substitutes the
                    // pre's empty cwd payload from Session.osc_cwd — the
                    // scanner must have seen this batch's 9;9 by then.
                    // r2-03 wiring: replies for any OSC 7501 probe in this
                    // batch; written ahead of the parser's own (DA1) replies
                    // below, which is the order the asker requires.
                    let status_replies =
                        super::program_status::replies_for(&mut status_scan, &batch);
                    super::perf::time(&super::perf::SCAN_NS, || {
                        osc.feed(&batch, &reader_osc);
                        // vte also ignores private mode 9001 — track
                        // conhost's win32-input-mode request the same way.
                        if let Some(on) = win32_scan.feed(&batch) {
                            reader_win32.store(on, Ordering::Relaxed);
                        }
                    });
                    // Parse + journal + fanout happen atomically under the
                    // journal lock (Core::ingest), so an Attach serialization
                    // can never observe a chunk in the Term that hasn't been
                    // fanned out yet (which the client would then receive
                    // twice). ≤64KiB slices keep any single journal-lock hold
                    // (the Attach serialization point) bounded and each Output
                    // frame within the granularity clients already assume.
                    for chunk in batch.chunks_mut(64 * 1024) {
                        let events = super::perf::time(&super::perf::SCAN_NS, || block_scan.feed(chunk));
                        // r3-01: scanned from the original bytes, ingested
                        // redacted (same length: every offset holds).
                        super::perf::time(&super::perf::SCAN_NS, || hist_redact.redact(chunk));
                        let chunk: &[u8] = chunk;
                        // remote-persistence: a holder verb is handled with
                        // the mirror parsed EXACTLY up to it — a splice there
                        // hands everything the mirror held before it to the
                        // preface. So the chunk is ingested in segments that
                        // end just past each holder verb; every other event
                        // is handled, as before, once its whole segment is in
                        // the mirror. (Without holder verbs: one segment, the
                        // whole chunk — exactly as before.)
                        let ends = segment_ends(&events, chunk.len());
                        // Bytes of `chunk` ingested, and `base` + i = the
                        // absolute journal offset of chunk[i] in the segment
                        // ingested last (ingest returns each segment's offset
                        // pre-append, so a splice or a daemon-authored append
                        // between segments is accounted for).
                        let mut done = 0usize;
                        let mut base: i64 = 0;
                        let mut ingest_to = |to: usize, done: &mut usize, base: &mut i64| {
                            if to > *done {
                                let off = ingest_core.ingest(
                                    id,
                                    &ingest_term,
                                    &mut parser,
                                    &chunk[*done..to],
                                    ingest_mute.load(Ordering::Relaxed),
                                );
                                *base = off as i64 - *done as i64;
                                *done = to;
                            }
                        };
                        // Handled AFTER their segment's ingest returns — the
                        // journal lock is released; the blocks lock is a
                        // leaf. Benign race: an Attach between ingest and
                        // on_block_event sees the store a moment stale —
                        // harmless, block frames are idempotent upserts.
                        for ev in events {
                            let seg_end = ends.iter().copied().find(|&e| e >= ev.offset_in_chunk).unwrap_or(chunk.len());
                            ingest_to(seg_end, &mut done, &mut base);
                            let ev_abs = (base + ev.offset_in_chunk as i64).max(0) as u64;
                            if matches!(ev.verb, super::blocks::HookVerb::Holder { .. }) {
                                // remote-persistence: the stream's screen mode
                                // AT this verb (a checkpoint taken inside a
                                // TUI must splice out of it). The mirror has
                                // parsed exactly up to here — for every tab,
                                // including a pwsh/cmd one whose typed ssh was
                                // promoted long after it spawned.
                                let at = super::persist::HolderAt {
                                    abs: ev_abs,
                                    alt: super::serialize::is_alt_screen(&ingest_term.lock()),
                                };
                                // (A splice's shift is picked up by the next
                                // segment's ingest offset.)
                                let _shift = ingest_core.on_holder_event(id, gen, at, &ev);
                                continue;
                            }
                            // Cold-attach prompt certification: the chunk is
                            // already parsed into the mirror, so at a 133;B
                            // (which the bootstrap's 15ms drain lands alone)
                            // the mirror cursor sits exactly at the prompt
                            // end. Latch its column; a running command (Exec)
                            // or a closing prompt (Pre, before the next
                            // 133;B) clears it — at_prompt stays false
                            // through the render gap, never a false clean.
                            // on_block_event still owns blocks.
                            match ev.verb {
                                super::blocks::HookVerb::PromptEnd => {
                                    let col = ingest_term
                                        .lock()
                                        .grid()
                                        .cursor
                                        .point
                                        .column
                                        .0;
                                    *reader_prompt.lock() = Some(col);
                                    if first_prompt_pending {
                                        first_prompt_pending = false;
                                        log::info!(
                                            "[perf] first_prompt id={id} boot_ms={}",
                                            super::perf::boot_ms()
                                        );
                                    }
                                }
                                super::blocks::HookVerb::Exec { .. }
                                | super::blocks::HookVerb::Pre { .. } => {
                                    *reader_prompt.lock() = None;
                                }
                                // A beacon fires mid-TUI, never at a prompt —
                                // the latch is untouched (like Init). D*
                                // 133;A only anchors the deferred block
                                // close (on_block_event below); the prompt
                                // latch is 133;B's alone.
                                // remote-completion: a `comp` is emitted
                                // from INSIDE the prompt hook (prefetch) or by
                                // a query that disarmed the exec latch first —
                                // either way the prompt-end latch is none of
                                // its business, like Init.
                                super::blocks::HookVerb::Init { .. }
                                | super::blocks::HookVerb::Beacon { .. }
                                | super::blocks::HookVerb::PromptStart
                                | super::blocks::HookVerb::Comp { .. }
                                | super::blocks::HookVerb::Holder { .. }
                                | super::blocks::HookVerb::Hist { .. } => {}
                            }
                            ingest_core.on_block_event_of(id, Some(gen), ev_abs, ev);
                        }
                        ingest_to(chunk.len(), &mut done, &mut base);
                    }
                    // Freshness stamp for the controller's idle_ms and the
                    // Shutdown drain — stamped AFTER ingest, and the in-flight
                    // counter released only now, so "quiet" proves the bytes
                    // are journaled, not merely read (L-7).
                    ingest_last_output.store(super::now_ms(), Ordering::Relaxed);
                    // R15 (B2): Release — the batch's effects (blocks,
                    // the nested world) happen-before a reader of either
                    // count that sees it; the watermark advances after them.
                    ingest_in_flight.fetch_sub(batch.len() as u64, Ordering::Release);
                    ingest_marks.note_done(batch.len() as u64);
                    #[cfg(test)]
                    super::testpoint::hit_for("ingest-batch-done", id);
                    super::perf::time(&super::perf::RESPOND_NS, || {
                        // r2-03 wiring: `_with` = the 7501 replies first.
                        respond_to_queries_with(
                            id,
                            &status_replies,
                            &event_rx,
                            &ingest_term,
                            &ingest_writer,
                        );
                    });
                }
            }));
            // Everything this generation produced is ingested (or the thread
            // died): release on_exit's drain barrier — BEFORE the panic path
            // below calls on_exit from this very thread.
            // Probe hook (isolated data dir only): a pipeline that does not
            // drain in time, deterministically.
            if super::persist::probe_flag("test-stall-drain") {
                std::thread::sleep(drain_max() + std::time::Duration::from_secs(2));
            }
            drain_settle(&ingest_drained, result.is_ok());
            // A panic here would otherwise silently freeze the terminal; surface
            // it as an exit so the GUI shows Dead and restore is possible.
            if let Err(e) = result {
                log::error!("pty-ingest-{id} panicked: {:?}", panic_payload(&e));
                report_exit(&ingest_exit_gate, &panic_core, id, gen, None);
            }
        })?;

    // Exit watcher: mark dead, notify clients — finalized only once the
    // spawn is resolved (J8: an exit reported before that is finalized by
    // the resolver).
    let waiter_gate = exit_gate.clone();
    let exit_core = core;
    #[cfg(test)]
    test_worker_fails(id, "pty-wait")?;
    std::thread::Builder::new()
        .name(format!("pty-wait-{id}"))
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                let code = child.wait().ok().map(|s| s.exit_code());
                let fast = spawned_at.elapsed().as_secs() < 3;
                exit_core.note_fast_exit(id, fast);
                report_exit(&waiter_gate, &exit_core, id, gen, code);
            }));
            if let Err(e) = result {
                log::error!("pty-wait-{id} panicked: {:?}", panic_payload(&e));
                report_exit(&waiter_gate, &exit_core, id, gen, None);
            }
        })?;

    log::info!(
        "spawned terminal {id}: {resolved} {full_args:?} in {:?}",
        meta.cwd
    );
    // Complete: launch's `GateGuard` owns the gates from here.
    spawn_guard.armed = false;
    Ok(Session {
        writer,
        master: Arc::new(Mutex::new(master)),
        killer,
        gen,
        term,
        preface: Arc::new(Mutex::new(preface)),
        root_pid,
        osc_cwd,
        win32_input,
        prompt,
        last_output,
        in_flight,
        mute_fanout,
        publish_gate,
        exit_gate,
    })
}

/// Answer the terminal queries the parser raised (DSR/CPR, DA, colours,
/// sizes) with ONE write under the PTY writer.
///
/// R16 (B2, Astra 1c, Neon 1 F4): the closing contract — a terminal being
/// deleted (`nesthook::closing`, marked first thing in the deletion) gets no
/// reply: asked AFTER the writer is taken, like every producer that writes
/// to its PTY (a reply queued behind a blocked write must not land in a
/// reader still parked in its reads once the deletion has begun). The ONE
/// write exempt is the cancelled drain's startup cursor answer in the
/// ingest (`PSEUDOCONSOLE_INHERIT_CURSOR`): that spawn was given up, and
/// unanswered its console never lets the drain end.
// r2-03 wiring: production calls `respond_to_queries_with`; this empty-prefix
// form remains for the existing tests that pin the reply contract.
#[cfg(test)]
pub(super) fn respond_to_queries(
    id: uuid::Uuid,
    events: &mpsc::Receiver<Event>,
    term: &Arc<FairMutex<Term<EventProxy>>>,
    writer: &Arc<Mutex<Box<dyn Write + Send>>>,
) {
    respond_to_queries_with(id, &[], events, term, writer);
}

/// r2-03 wiring: `respond_to_queries` with `pre` — replies the raw-byte
/// scanners produced for this batch (OSC 7501, `program_status`) — leading
/// the parser's own, in the SAME single write. Leading is the stream order:
/// claude asks 7501 before the DA1 it uses as its barrier, and a 7501 reply
/// landing after the DA1 answer reads as "unsupported". Empty `pre` is
/// byte-identical to the old behaviour.
pub(super) fn respond_to_queries_with(
    id: uuid::Uuid,
    pre: &[u8],
    events: &mpsc::Receiver<Event>,
    term: &Arc<FairMutex<Term<EventProxy>>>,
    writer: &Arc<Mutex<Box<dyn Write + Send>>>,
) {
    let mut reply = pre.to_vec();
    while let Ok(event) = events.try_recv() {
        match event {
            Event::PtyWrite(s) => reply.extend_from_slice(s.as_bytes()),
            Event::ColorRequest(index, fmt) => {
                let (r, g, b) = palette::query_rgb(index);
                reply.extend_from_slice(fmt(Rgb { r, g, b }).as_bytes());
            }
            Event::TextAreaSizeRequest(fmt) => {
                use alacritty_terminal::grid::Dimensions;
                let (cols, lines) = {
                    let term = term.lock();
                    (term.columns() as u16, term.screen_lines() as u16)
                };
                reply.extend_from_slice(
                    fmt(WindowSize {
                        num_cols: cols,
                        num_lines: lines,
                        cell_width: NOMINAL_CELL_W,
                        cell_height: NOMINAL_CELL_H,
                    })
                    .as_bytes(),
                );
            }
            _ => {}
        }
    }
    if !reply.is_empty() {
        let mut w = writer.lock();
        if super::nesthook::closing(id) {
            return;
        }
        let _ = w.write_all(&reply);
        let _ = w.flush();
    }
}

/// Raw-byte scanner for OSC cwd reports that vte 0.15 drops (OSC 7 and 9;9).
/// Carries a partial sequence across reads, capped so a malformed stream can't
/// grow it unbounded.
/// Where the ingest splits one chunk so an event is handled with the
/// mirror parsed EXACTLY up to it: just past each holder verb (a splice
/// there hands the mirror's content to the preface) and, r2-06, just past
/// each prompt end (133;B): its handler latches the mirror's cursor column
/// as the prompt-end column. Without its own boundary the latch read the
/// cursor at the END of the chunk, so type-ahead echoed in the same read
/// (or anything else drawn after the prompt) moved the certified prompt
/// end: a dirty prompt could certify clean at the wrong column. Ascending
/// (events come in stream order); the chunk's end closes the list.
fn segment_ends(events: &[super::blocks::BlockEvent], len: usize) -> Vec<usize> {
    events
        .iter()
        .filter(|e| {
            matches!(
                e.verb,
                super::blocks::HookVerb::Holder { .. } | super::blocks::HookVerb::PromptEnd
            )
        })
        .map(|e| e.offset_in_chunk.clamp(1, len))
        .chain(std::iter::once(len))
        .collect()
}

struct OscScanner {
    body: Vec<u8>,
    in_osc: bool,
    pending_esc: bool,
    /// r2-06: inside an OSC, a chunk ended on ESC — the first half of an ST
    /// (`ESC \`) whose `\` is the next chunk's first byte. cmd's own hook
    /// prompt ends its OSC 9;9 with ST, and a PTY read can end anywhere: the
    /// split used to ABORT the sequence, so that prompt's cwd was lost.
    pending_st: bool,
    /// Which world this session's reported paths live in (P6 §4).
    ns: PathNamespace,
}

impl OscScanner {
    fn new(ns: PathNamespace) -> Self {
        Self {
            body: Vec::new(),
            in_osc: false,
            pending_esc: false,
            pending_st: false,
            ns,
        }
    }

    fn feed(&mut self, data: &[u8], out: &Arc<Mutex<Option<PathBuf>>>) {
        let mut i = 0;
        while i < data.len() {
            let b = data[i];
            if !self.in_osc {
                if self.pending_esc {
                    self.pending_esc = false;
                    if b == b']' {
                        self.in_osc = true;
                        self.body.clear();
                        i += 1;
                        continue;
                    }
                } else if b != 0x1b {
                    // Ground state: SIMD-skip to the next ESC (same gate as
                    // BlockScanner/ModeScanner — plain text pays no DFA step).
                    match memchr::memchr(0x1b, &data[i..]) {
                        Some(off) => {
                            i += off;
                            continue;
                        }
                        None => break,
                    }
                }
                if b == 0x1b {
                    // ESC ] opens an OSC; handle ESC at a chunk boundary too.
                    if i + 1 < data.len() {
                        if data[i + 1] == b']' {
                            self.in_osc = true;
                            self.body.clear();
                            i += 2;
                            continue;
                        }
                    } else {
                        self.pending_esc = true;
                    }
                }
                i += 1;
            } else if self.pending_st {
                // The ESC that ended the previous chunk: `\` completes the
                // ST; anything else aborts the sequence and is looked at
                // again from ground state (exactly the in-chunk behavior).
                self.pending_st = false;
                if b == b'\\' {
                    self.finish(out);
                    i += 1;
                } else {
                    // Aborted; that ESC may open the next sequence
                    // (`ESC ]`): ground state sees it as a pending ESC.
                    self.in_osc = false;
                    self.body.clear();
                    self.pending_esc = true;
                }
            } else {
                match b {
                    0x07 => {
                        self.finish(out);
                        i += 1;
                    }
                    0x1b => {
                        // ST is ESC '\'; anything else aborts the sequence.
                        if i + 1 < data.len() && data[i + 1] == b'\\' {
                            self.finish(out);
                            i += 2;
                        } else if i + 1 == data.len() {
                            // Split ST: decided by the next chunk.
                            self.pending_st = true;
                            i += 1;
                        } else {
                            // r2-06: aborted, and the ESC is looked at again
                            // from ground state: an unterminated report
                            // followed by `ESC ]` no longer swallows the
                            // next report too.
                            self.in_osc = false;
                            self.body.clear();
                        }
                    }
                    _ => {
                        if self.body.len() < 4096 {
                            self.body.push(b);
                        } else {
                            self.in_osc = false;
                            self.body.clear();
                        }
                        i += 1;
                    }
                }
            }
        }
    }

    fn finish(&mut self, out: &Arc<Mutex<Option<PathBuf>>>) {
        if let Some(path) = parse_osc_cwd(&self.body, self.ns) {
            *out.lock() = Some(path);
        }
        self.in_osc = false;
        self.body.clear();
    }
}

/// Parse an OSC body (bytes after `ESC ]`) into a cwd: `9;9;<path>` or
/// `7;file://<host>/<url-encoded path>` (the latter Win-namespace only — the
/// bash bootstrap reports cwd via 9;9). Namespace decides normalization: a
/// POSIX path must NEVER route through `normalize_win_path` (it would strip
/// "/" to nothing).
fn parse_osc_cwd(body: &[u8], ns: PathNamespace) -> Option<PathBuf> {
    let s = String::from_utf8_lossy(body);
    if let Some(rest) = s.strip_prefix("9;9;") {
        // r2-06: ConEmu's documented form QUOTES the path (`9;9;"C:\x"`),
        // and so do Windows Terminal's own shell-integration snippets and
        // the prompt themes built on them; WT strips the quotes. Kept, they
        // made the tracked cwd `"C:\x"`: shown with its quotes, not a
        // directory (a restore fell back to the launch dir), and in the
        // POSIX namespace refused outright. The user's prompt renders
        // AFTER Pulse's own unquoted report, so the quoted one won.
        let t = rest.trim();
        let rest = t
            .strip_prefix('"')
            .and_then(|r| r.strip_suffix('"'))
            .unwrap_or(t);
        return match ns {
            PathNamespace::Win => normalize_win_path(rest),
            PathNamespace::Posix => normalize_posix_path(rest),
        };
    }
    if ns == PathNamespace::Win {
        if let Some(rest) = s.strip_prefix("7;") {
            let after_scheme = rest.strip_prefix("file://").unwrap_or(rest);
            // Skip the host component (up to the first '/').
            let path_part = match after_scheme.find('/') {
                Some(idx) => &after_scheme[idx + 1..],
                None => after_scheme,
            };
            return normalize_win_path(&url_decode(path_part));
        }
    }
    None
}

/// POSIX namespace normalization (P6 §4): trim trailing '/' EXCEPT preserve
/// bare "/", reject empty/relative, keep verbatim otherwise. The PathBuf is
/// an opaque byte container here — displayed, compared, and fed back to
/// `wsl --cd` losslessly; nothing may call `.is_dir()` on it.
pub(crate) fn normalize_posix_path(p: &str) -> Option<PathBuf> {
    let t = p.trim();
    if !t.starts_with('/') {
        return None;
    }
    let trimmed = t.trim_end_matches('/');
    let s = if trimmed.is_empty() { "/" } else { trimmed };
    Some(PathBuf::from(s))
}

/// Trim trailing separators WITHOUT producing a bare drive letter: "C:" is
/// drive-RELATIVE on Windows (it resolves to that drive's current directory —
/// i.e. wherever the daemon happens to sit), so a drive root must keep its
/// backslash. This bit as a real bug: a shell at C:\ reported OSC cwd "C:\",
/// the trim stored "C:", and the restore spawned in the daemon's own cwd.
/// pub(crate): the PEB cwd reader (procinfo::read_process_cwd) must route
/// through the SAME normalization or it reintroduces the exact trap for
/// non-hooked shells that never emit OSC 9;9.
pub(crate) fn normalize_win_path(p: &str) -> Option<PathBuf> {
    let t = p.trim().trim_end_matches(['\\', '/']);
    if t.is_empty() {
        return None;
    }
    let s = if t.len() == 2 && t.as_bytes()[1] == b':' {
        format!("{t}\\")
    } else {
        t.to_string()
    };
    Some(PathBuf::from(s))
}

/// Minimal percent-decoding for OSC 7 file URLs.
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}


/// Best-effort extraction of a panic message for logging.
pub(crate) fn panic_payload(e: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = e.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = e.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

#[cfg(test)]
mod path_tests {
    use super::normalize_win_path;
    use std::path::Path;

    /// The env-lineage scrub set (Bug 1 root cause): session markers go,
    /// user-level configuration stays. A daemon (re)started from inside a
    /// Claude Code session must not make every spawned claude think it is a
    /// child session (child sessions skip transcript persistence ⇒ nothing
    /// to --resume, ever).
    #[test]
    fn claude_session_env_scrub_set() {
        use super::is_claude_session_var;
        for name in [
            "CLAUDECODE",
            "CLAUDE_CODE_CHILD_SESSION",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_SSE_PORT",
            "CLAUDE_CODE_EXECPATH",
            "CLAUDE_EFFORT",
            "claude_code_child_session", // env names are case-insensitive on Windows
        ] {
            assert!(is_claude_session_var(name), "{name} must be scrubbed");
        }
        for name in [
            "ANTHROPIC_API_KEY",
            "CLAUDE_CONFIG_DIR",
            "AI_AGENT",
            "PATH",
            "TC_SESSION_ID",
        ] {
            assert!(!is_claude_session_var(name), "{name} must be kept");
        }
    }

    /// U4 (ssh half): the EXACT spawned argv — user args first (ssh
    /// first-occurrence-wins keeps user overrides winning), `-t` only with a
    /// remote command, keepalives always, destination then remote command
    /// last.
    #[test]
    fn ssh_argv_golden() {
        use super::synth_ssh_args;
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        assert_eq!(
            synth_ssh_args(&s(&["alice@devbox"]), Some("sh -c 'X'")),
            s(&[
                "-t",
                "-o",
                "ServerAliveInterval=30",
                "-o",
                "ServerAliveCountMax=4",
                "alice@devbox",
                "sh -c 'X'",
            ])
        );
        // User flags (their own keepalive included) stay FIRST; ours append.
        assert_eq!(
            synth_ssh_args(
                &s(&["-p", "2222", "-o", "ServerAliveInterval=60", "devbox"]),
                None
            ),
            s(&[
                "-p",
                "2222",
                "-o",
                "ServerAliveInterval=60",
                "-o",
                "ServerAliveInterval=30",
                "-o",
                "ServerAliveCountMax=4",
                "devbox",
            ])
        );
        assert_eq!(synth_ssh_args(&[], Some("x")), Vec::<String>::new());
    }

    /// The EXACT synthesized wsl.exe argv tail (P6a §3.1.1 + the 2026-07-04
    /// `--cd ""` regression + the v0.1.1 Linux-home default): fresh create
    /// with a Windows cwd, restore with a tracked POSIX cwd, `~` and
    /// empty/whitespace cwds ⇒ `--cd ~` (the old no-flag path landed in
    /// /mnt/c/%USERPROFILE% via the parent-CWD/portable-pty default — there
    /// was NO path to the Linux home; `--cd ""` remains Wsl/E_INVALIDARG so
    /// the raw empty string must never ride), and the hookless degrade.
    #[test]
    fn wsl_argv_golden() {
        use super::synth_wsl_args;
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        let rc = "/mnt/c/Users/alice/AppData/Local/Pulse/bootstrap/x.bashrc";
        let guard = format!(
            "if [ -r '{rc}' ]; then exec bash --rcfile '{rc}' -i; else exec bash -i; fi"
        );
        // Fresh create with an explicit dir: the Windows dir rides --cd
        // verbatim ("open this Windows project in WSL" is a feature).
        assert_eq!(
            synth_wsl_args(Path::new("C:\\Users\\alice"), Some(rc)),
            s(&["--cd", "C:\\Users\\alice", "--exec", "/bin/sh", "-c", &guard])
        );
        // Restore: the tracked POSIX live_cwd rides --cd verbatim.
        assert_eq!(
            synth_wsl_args(Path::new("/tmp"), Some(rc)),
            s(&["--cd", "/tmp", "--exec", "/bin/sh", "-c", &guard])
        );
        // The launcher's default WSL rows: `~` rides verbatim — wsl.exe
        // resolves it to the distro default user's Linux home.
        assert_eq!(
            synth_wsl_args(Path::new("~"), Some(rc)),
            s(&["--cd", "~", "--exec", "/bin/sh", "-c", &guard])
        );
        // Empty (and whitespace) cwd: --cd ~ (defense in depth for raw-API
        // creates; never the raw empty string, never flag-less).
        assert_eq!(
            synth_wsl_args(Path::new(""), Some(rc)),
            s(&["--cd", "~", "--exec", "/bin/sh", "-c", &guard])
        );
        assert_eq!(
            synth_wsl_args(Path::new("  "), Some(rc)),
            s(&["--cd", "~", "--exec", "/bin/sh", "-c", &guard])
        );
        // Untranslatable/quoted/missing rcfile: degraded-hookless bash,
        // never a broken spawn.
        assert_eq!(
            synth_wsl_args(Path::new("C:\\Users\\alice"), None),
            s(&["--cd", "C:\\Users\\alice", "--exec", "/bin/sh", "-c", "exec bash -i"])
        );
        assert_eq!(
            synth_wsl_args(Path::new(""), None),
            s(&["--cd", "~", "--exec", "/bin/sh", "-c", "exec bash -i"])
        );
    }

    /// Restore-with-CLI-resume golden: the exact -NoExit/-Command composition
    /// (bootstrap dot-source, Set-Location with single-quote doubling, then
    /// the trailing resume command in the SAME interactive session).
    #[test]
    fn powershell_restore_golden() {
        use super::powershell_restore_command;
        let args = powershell_restore_command(
            Some(Path::new("C:\\tc\\bootstrap\\a.ps1")),
            Some(Path::new("C:\\Users\\o'brien\\proj")),
            Some("claude --resume 1234"),
        );
        assert_eq!(
            args,
            vec![
                "-NoExit".to_string(),
                "-Command".into(),
                ". ([ScriptBlock]::Create([IO.File]::ReadAllText('C:\\tc\\bootstrap\\a.ps1'))); Set-Location -LiteralPath 'C:\\Users\\o''brien\\proj'; claude --resume 1234"
                    .into(),
            ]
        );
        // No cwd / no trailing: just the dot-source, still -NoExit.
        let args = powershell_restore_command(Some(Path::new("C:\\b.ps1")), None, None);
        assert_eq!(
            args,
            vec![
                "-NoExit".to_string(),
                "-Command".into(),
                ". ([ScriptBlock]::Create([IO.File]::ReadAllText('C:\\b.ps1')))".into()
            ]
        );
    }

    /// r2-08 (integrated): a pre-armed close waiting for its 133;A has an
    /// absolute limit, so output that never goes quiet cannot hold the block
    /// open (the quiescence timeout alone restarts with every chunk).
    #[test]
    fn a_pre_armed_close_has_a_deadline() {
        let t = std::time::Instant::now();
        assert!(!super::pre_close_overdue(t, t));
        assert!(!super::pre_close_overdue(t, t + super::PRE_CLOSE_DEADLINE / 2));
        assert!(super::pre_close_overdue(t, t + super::PRE_CLOSE_DEADLINE));
        assert!(!super::pre_close_overdue(t + super::PRE_CLOSE_DEADLINE, t), "a clock step back never fires it");
    }

    /// r2-08 HIGH (integrated): the hooks load under Windows' DEFAULT
    /// execution policy. Runs the real `dot_source` statement against a real
    /// generated bootstrap in a real `powershell.exe -ExecutionPolicy
    /// Restricted` (a process-scope flag for this one child; no machine or
    /// user policy is read or changed) and requires the bootstrap's `init`
    /// and, from the installed prompt, a `pre`. Control: in the same
    /// Restricted process the old `. '<file>'` form loads nothing — when the
    /// child really is Restricted (a Group Policy can override the flag; then
    /// the control is skipped, the main assertion still holds).
    #[test]
    fn hooks_load_under_the_restricted_execution_policy() {
        let dir = std::env::temp_dir().join(format!("pulse-dotsrc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // A quote in the path exercises the escaping too.
        let script = dir.join("o'brien.ps1");
        std::fs::write(&script, crate::daemon::bootstrap::tests_render_script("0123456789abcdef")).unwrap();
        let run = |cmd: String| {
            let out = crate::hidden_command("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Restricted", "-Command"])
                .arg(cmd)
                .output()
                .expect("powershell.exe runs");
            (
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            )
        };
        let probe = "if ((Get-ExecutionPolicy) -eq 'Restricted') { [Console]::Write('<R>') }; ";
        let (new_out, new_err) = run(format!("{probe}{}; $null = prompt", super::dot_source(&script)));
        let (old_out, old_err) = run(format!(
            "{probe}. '{}'; $null = prompt",
            script.to_string_lossy().replace('\'', "''")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let init = "\x1b]7717;0123456789abcdef;init;";
        let pre = "\x1b]7717;0123456789abcdef;pre;";
        assert!(
            new_out.contains(init) && new_out.contains(pre),
            "the bootstrap must load and install its prompt: {new_out:?} {new_err:?}"
        );
        assert!(!new_err.contains("PSSecurityException"), "{new_err}");
        if old_out.starts_with("<R>") {
            assert!(
                !old_out.contains(init),
                "control: a Restricted process refuses the file form: {old_out:?} {old_err:?}"
            );
        }
    }

    /// The drive-root trap, now guarded for BOTH producers (OSC 9;9 and the
    /// PEB reader): a root must keep its backslash, never become "C:".
    #[test]
    fn drive_root_keeps_backslash() {
        assert_eq!(normalize_win_path("C:\\").as_deref(), Some(Path::new("C:\\")));
        assert_eq!(normalize_win_path("d:/").as_deref(), Some(Path::new("d:\\")));
        // PEB strings arrive NUL-padded; callers strip NULs first — a bare
        // "C:" after that still gets its root backslash restored.
        assert_eq!(normalize_win_path("C:").as_deref(), Some(Path::new("C:\\")));
    }

    #[test]
    fn normal_paths_trim_trailing_separators_only() {
        assert_eq!(
            normalize_win_path("C:\\Users\\alice\\").as_deref(),
            Some(Path::new("C:\\Users\\alice"))
        );
        assert_eq!(normalize_win_path("  ").as_deref(), None);
        assert_eq!(normalize_win_path("").as_deref(), None);
    }

    /// U3: the POSIX branch — "/" survives, trailing slashes trim, empty and
    /// relative reject; and the namespace routing keeps the Win regression
    /// suite untouched (drive-root trap can't fire on a posix session).
    #[test]
    fn posix_namespace_normalization() {
        use super::{normalize_posix_path, parse_osc_cwd};
        use crate::state::PathNamespace;
        assert_eq!(normalize_posix_path("/").as_deref(), Some(Path::new("/")));
        assert_eq!(
            normalize_posix_path("/home/z/").as_deref(),
            Some(Path::new("/home/z"))
        );
        assert_eq!(
            normalize_posix_path("/mnt/c/A B").as_deref(),
            Some(Path::new("/mnt/c/A B"))
        );
        assert_eq!(normalize_posix_path(""), None);
        assert_eq!(normalize_posix_path("  "), None);
        assert_eq!(normalize_posix_path("relative/x"), None);
        // 9;9 routes by namespace; posix ignores OSC 7 (bash reports via 9;9).
        assert_eq!(
            parse_osc_cwd(b"9;9;/tmp/", PathNamespace::Posix).as_deref(),
            Some(Path::new("/tmp"))
        );
        assert_eq!(
            parse_osc_cwd(b"9;9;C:\\", PathNamespace::Win).as_deref(),
            Some(Path::new("C:\\"))
        );
        assert_eq!(parse_osc_cwd(b"7;file://host/x", PathNamespace::Posix), None);
    }

    /// r2-06: ConEmu's documented OSC 9;9 quotes the path, and Windows
    /// Terminal's shell-integration snippets emit it that way (WT strips the
    /// quotes): the tracked cwd is the path, never `"C:\x"` with its quotes
    /// (a non-directory, so a restore fell back to the launch dir), and a
    /// quoted POSIX path is not refused. Unquoted reports are unchanged.
    #[test]
    fn quoted_osc_9_9_paths_lose_their_quotes() {
        use super::parse_osc_cwd;
        use crate::state::PathNamespace;
        assert_eq!(
            parse_osc_cwd(b"9;9;\"C:\\Users\\alice\\proj\"", PathNamespace::Win).as_deref(),
            Some(Path::new("C:\\Users\\alice\\proj"))
        );
        assert_eq!(
            parse_osc_cwd(b"9;9;\"C:\\\"", PathNamespace::Win).as_deref(),
            Some(Path::new("C:\\")),
            "a quoted drive root keeps its root backslash"
        );
        assert_eq!(
            parse_osc_cwd(b"9;9;\"/home/alice\"", PathNamespace::Posix).as_deref(),
            Some(Path::new("/home/alice"))
        );
        assert_eq!(
            parse_osc_cwd(b"9;9;C:\\Users\\alice", PathNamespace::Win).as_deref(),
            Some(Path::new("C:\\Users\\alice"))
        );
    }

    /// r2-06: the ingest splits a chunk just past each prompt end (133;B)
    /// as well as each holder verb, so the prompt-end latch reads the
    /// cursor AT the prompt end, not after type-ahead echoed in the same
    /// read. Without either, one segment: the whole chunk.
    #[test]
    fn a_chunk_splits_just_past_each_prompt_end() {
        let mut sc = crate::daemon::blocks::BlockScanner::new();
        let prompt: &[u8] = b"\x1b]133;A\x07PS C:\\> \x1b]133;B\x07";
        let chunk = [prompt, b"git status"].concat();
        let events = sc.feed(&chunk);
        assert_eq!(super::segment_ends(&events, chunk.len()), vec![prompt.len(), chunk.len()]);
        let plain: &[u8] = b"just output\r\n";
        let events = sc.feed(plain);
        assert_eq!(super::segment_ends(&events, plain.len()), vec![plain.len()]);
    }

    fn scan(chunks: &[&[u8]], ns: crate::state::PathNamespace) -> Option<std::path::PathBuf> {
        let out = std::sync::Arc::new(parking_lot::Mutex::new(None));
        let mut sc = super::OscScanner::new(ns);
        for c in chunks {
            sc.feed(c, &out);
        }
        let got = out.lock().clone();
        got
    }

    /// r2-06: an OSC 9;9 ended by ST (`ESC \` — cmd's own hook prompt ends
    /// it that way) whose ESC is the LAST byte of a PTY read: the `\` opens
    /// the next read. The split used to abort the sequence, losing that
    /// prompt's cwd (and the synthetic block's cwd fill with it). Every
    /// split point of the sequence yields the cwd.
    #[test]
    fn an_st_split_across_reads_still_reports_the_cwd() {
        use crate::state::PathNamespace;
        let seq: &[u8] = b"x\x1b]9;9;C:\\work\\proj\x1b\\\x1b]7717;tok;pre;7b7d\x1b\\$ ";
        for cut in 0..=seq.len() {
            let (a, b) = seq.split_at(cut);
            assert_eq!(
                scan(&[a, b], PathNamespace::Win).as_deref(),
                Some(Path::new("C:\\work\\proj")),
                "split at byte {cut}"
            );
        }
        // Byte by byte, too.
        let bytes: Vec<&[u8]> = seq.chunks(1).collect();
        assert_eq!(scan(&bytes, PathNamespace::Win).as_deref(), Some(Path::new("C:\\work\\proj")));
        // A split ESC that is NOT an ST still aborts, exactly as within one
        // read: the aborted body is never reported, and the byte after it is
        // judged from ground state (a later report still lands).
        for tail in [&b"x\x07"[..], b"]9;9;C:\\x\x07", b"x\x1b]9;9;C:\\later\x07"] {
            let whole = [&b"\x1b]9;9;C:\\bad\x1b"[..], tail].concat();
            assert_eq!(
                scan(&[b"\x1b]9;9;C:\\bad\x1b", tail], PathNamespace::Win),
                scan(&[&whole], PathNamespace::Win),
                "tail {tail:?}"
            );
        }
        assert_eq!(scan(&[b"\x1b]9;9;C:\\bad\x1b", b"x\x07"], PathNamespace::Win), None);
        // An unterminated report followed by `ESC ]`: the ESC that aborts
        // it opens the next one (it used to be swallowed with the abort,
        // losing the next report too), within one read and across two.
        let back_to_back: &[u8] = b"\x1b]9;9;C:\\bad\x1b]9;9;C:\\good\x07";
        for cut in 0..=back_to_back.len() {
            let (a, b) = back_to_back.split_at(cut);
            assert_eq!(
                scan(&[a, b], PathNamespace::Win).as_deref(),
                Some(Path::new("C:\\good")),
                "back to back, split at byte {cut}"
            );
        }
        assert_eq!(
            scan(&[b"\x1b]9;9;C:\\bad\x1b", b"x\x1b]9;9;C:\\later\x07"], PathNamespace::Win).as_deref(),
            Some(Path::new("C:\\later"))
        );
    }
}
