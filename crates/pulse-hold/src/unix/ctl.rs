//! The side-lane commands Pulse runs over `ssh -o BatchMode=yes … pulse-hold
//! <cmd>`, plus the internal `__hold` entry and the harness tools.

use std::io::{BufRead, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pulse_hold::wire::{self, C2H, H2C};
use pulse_hold::PROTO;

use super::attach::{detach_stdio, read_secret_fd};
use super::holder::{self, HoldArgs};
use super::sys;

/// A session's sidecar (`<id>.json`), as the holder wrote it.
#[derive(Debug, Default, Clone, serde::Deserialize)]
#[serde(default)]
pub struct Sidecar {
    pub pid: i64,
    pub proto: u32,
    pub build: String,
    pub boot: String,
    pub inst: String,
}

pub fn sidecar(run: &Path, id: &str) -> Option<Sidecar> {
    sidecar_read(run, id).ok().flatten()
}

/// K10: a session's sidecar, telling "there is none" (Ok(None)) apart from
/// "it could not be read" (Err: permissions, resources, a torn write) —
/// the latter is never taken for a default (proto 0: a "skew"), nor for
/// absence.
pub fn sidecar_read(run: &Path, id: &str) -> Result<Option<Sidecar>, String> {
    match std::fs::read_to_string(run.join(format!("{id}.json"))) {
        Ok(meta) => serde_json::from_str(&meta).map(Some).map_err(|e| format!("its sidecar could not be parsed: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("its sidecar could not be read: {e}")),
    }
}

/// The sidecar describes a holder that is running NOW: same boot, and its
/// socket accepts. (A pid alone proves nothing: after a reboot, or once
/// the holder is gone, that pid can belong to any process of ours.)
pub fn sidecar_live(run: &Path, id: &str, sc: &Sidecar) -> bool {
    liveness(run, id, sc) == Liveness::Live
}

/// J11: what a session's liveness check PROVED.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    /// Its socket accepts (same boot).
    Live,
    /// Provably gone: another boot's sidecar, no socket, or nobody listening.
    Stale,
    /// Not known: the check itself failed (permissions, resources, a
    /// timeout) — never to be taken for "gone".
    Unknown(String),
}

/// The verdict of one connect attempt (pure): only "no such socket" and
/// "nobody listening" prove a session gone.
pub fn connect_verdict(r: &std::io::Result<()>) -> Liveness {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    match r {
        Ok(()) => Liveness::Live,
        Err(e) if matches!(e.kind(), NotFound | ConnectionRefused) => Liveness::Stale,
        Err(e) => Liveness::Unknown(e.to_string()),
    }
}

/// R15 (A10, Opus B R14-2): how long a liveness check waits for a
/// session's socket to take the connection — a holder that is alive but
/// wedged (its backlog full) makes a unix `connect` WAIT — before the check
/// says Unknown (never "gone").
pub(super) const PROBE_WAIT: Duration = Duration::from_secs(2);

/// The verdict of one bounded connect to session `id`'s socket in `run`.
pub fn sock_verdict(run: &Path, id: &str) -> Liveness {
    path_verdict(&run.join(format!("{id}.sock")))
}

/// The verdict of one bounded connect to the socket at `path`.
pub fn path_verdict(path: &Path) -> Liveness {
    connect_verdict(&super::attach::connect_bounded(path, PROBE_WAIT).map(|_| ()))
}

pub fn liveness(run: &Path, id: &str, sc: &Sidecar) -> Liveness {
    // R15 (A2, Astra 3): the SOCKET first. The run directory outlives a
    // boot: a holder started in this boot under the id of an old-boot
    // sidecar answers on its socket before its own sidecar replaces the old
    // one — R14 read the old boot id first and declared that live session
    // stale (gc then unlinked its socket). A socket that answers is live,
    // whatever the sidecar says; one that provably does not is gone.
    match sock_verdict(run, id) {
        Liveness::Unknown(why) => {
            // M6: "another boot" only when BOTH boot ids are known and
            // differ — a boot id that could not be read here proves
            // nothing. An unanswerable socket of another boot is gone.
            match sys::boot_id() {
                Some(now) if !sc.boot.is_empty() && sc.boot != now => Liveness::Stale,
                _ => Liveness::Unknown(why),
            }
        }
        v => v,
    }
}

/// J11: one `ls` scan of the runtime directory: the session ids found, and
/// why the enumeration is NOT complete (empty = complete). An unreadable
/// directory or entry is never "no sessions".
pub fn scan_ids(run: &Path) -> (Vec<String>, Vec<String>) {
    let mut ids = Vec::new();
    let mut incomplete = Vec::new();
    match std::fs::read_dir(run) {
        Ok(rd) => {
            for e in rd {
                match e {
                    Ok(e) => {
                        let n = e.file_name().to_string_lossy().into_owned();
                        // (L) a session is found through its socket too: a
                        // socket whose sidecar is missing is never invisible.
                        // R16 (A1, Neon 1 F1 / Astra 2a): and through its
                        // creation reservation: a holder being created
                        // (forked, not yet bound) has ONLY `<id>.lock` —
                        // R15 listed nothing for it, a COMPLETE empty
                        // listing, and Pulse settled its End as absent with
                        // no kill (see `ls_at`'s lock-only arm).
                        if let Some(id) = n
                            .strip_suffix(".json")
                            .or_else(|| n.strip_suffix(".sock"))
                            .or_else(|| n.strip_suffix(".lock"))
                            .filter(|id| sys::valid_id(id))
                        {
                            ids.push(id.to_string());
                        }
                    }
                    Err(err) => incomplete.push(format!("an entry could not be read: {err}")),
                }
            }
        }
        Err(err) => incomplete.push(format!("the runtime directory could not be read: {err}")),
    }
    ids.sort();
    ids.dedup();
    (ids, incomplete)
}

/// A session run by ANOTHER build (protocol or binary): the socket wire is
/// only ever spoken between identical builds, so ask that build.
fn skewed(sc: &Sidecar) -> bool {
    sc.proto != PROTO || (!sc.build.is_empty() && sc.build != sys::self_sha())
}

/// Re-run this very command with the session's own build (verified by hash
/// under `~/.pulse/rt`). Returns only when that is impossible.
fn reexec_build(sc: &Sidecar) -> Option<String> {
    if std::env::var_os("PULSE_HOLD_REEXEC").is_some() {
        return Some("already re-executed".into());
    }
    let Some(bin) = sys::verified_build(&sc.build) else {
        return Some(format!("build {} is not installed", sys::build_label(&sc.build)));
    };
    std::env::set_var("PULSE_HOLD_REEXEC", "1");
    // R10: the build that was INVOKED is marked used before it hands over
    // (its hold ends with the exec — the descriptor is close-on-exec).
    let _use = sys::hold_build();
    let exe = sys::cstr(&bin.to_string_lossy());
    let all: Vec<std::ffi::CString> = std::env::args().map(|a| sys::cstr(&a)).collect();
    let mut p: Vec<*const libc::c_char> = all.iter().map(|a| a.as_ptr()).collect();
    p.push(std::ptr::null());
    unsafe { libc::execv(exe.as_ptr(), p.as_ptr()) };
    Some(format!("re-exec failed ({})", sys::errno()))
}

pub(super) fn ctl(run: &Path, id: &str, msg: &C2H) -> Result<H2C, String> {
    let sock = run.join(format!("{id}.sock"));
    let mut s = super::attach::connect_bounded(&sock, PROBE_WAIT).map_err(|e| format!("no session {id}: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    wire::write_frame(&mut s, msg).map_err(|e| e.to_string())?;
    wire::read_frame::<H2C>(&mut s).map_err(|e| e.to_string())
}

/// Every session in the run dir, one JSON object per line. A sidecar whose
/// holder is dead is reported `stale` and garbage-collected.
pub fn cmd_ls() -> i32 {
    let run = match sys::run_dir() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("pulse-hold: {e}");
            return 4;
        }
    };
    ls_at(&run, &mut std::io::stdout().lock());
    0
}

/// The listing of run dir `run` (one JSON object per line).
pub(super) fn ls_at(run: &Path, out: &mut impl Write) {
    let run = run.to_path_buf();
    // J11: an enumeration that failed (or a liveness that could not be
    // checked) is reported as such — a final `incomplete` record — never as
    // absence: the reader must not prune anything on an incomplete listing.
    let (ids, mut incomplete) = scan_ids(&run);
    for id in ids {
        if listed_lock_only(&run, &id, out, &mut incomplete) {
            continue;
        }
        let sc = match sidecar_read(&run, &id) {
            Ok(Some(sc)) => sc,
            Ok(None) => {
                // M6: no sidecar (only a socket, or it vanished since the
                // scan): never a default (proto 0) session. Only a socket
                // proven dead is stale; anything else is unknown.
                match sock_verdict(&run, &id) {
                    Liveness::Stale => {
                        listed_stale(&run, &id, out, &mut incomplete);
                        continue;
                    }
                    // A holder binds its socket, then writes its sidecar: a
                    // session being created is seen here for a moment. It
                    // gets that moment (bounded); a sidecar that does not
                    // come is unknown — never a default session.
                    Liveness::Live => match await_sidecar(&run, &id) {
                        Some(sc) => sc,
                        None => {
                            let _ = writeln!(out, "{}", serde_json::json!({ "id": id, "unknown": true }));
                            incomplete.push(format!("{id}: a socket without a sidecar"));
                            continue;
                        }
                    },
                    Liveness::Unknown(why) => {
                        let _ = writeln!(out, "{}", serde_json::json!({ "id": id, "unknown": true }));
                        incomplete.push(format!("{id}: {why}"));
                        continue;
                    }
                }
            }
            Err(why) => {
                // K10: an unreadable sidecar is an unknown session, never
                // a default one (proto 0 would read as a skew).
                let _ = writeln!(out, "{}", serde_json::json!({ "id": id, "unknown": true }));
                incomplete.push(format!("{id}: {why}"));
                continue;
            }
        };
        match liveness(&run, &id, &sc) {
            Liveness::Live => {}
            Liveness::Stale => {
                listed_stale(&run, &id, out, &mut incomplete);
                continue;
            }
            Liveness::Unknown(why) => {
                let _ = writeln!(out, "{}", serde_json::json!({ "id": id, "unknown": true }));
                incomplete.push(format!("{id}: {why}"));
                continue;
            }
        }
        if skewed(&sc) {
            // Alive, but another build: report what the sidecar knows
            // rather than a protocol error mistaken for "stale".
            let _ = writeln!(
                out,
                "{}",
                serde_json::json!({ "id": id, "holder": sc.pid, "proto": sc.proto, "build": sc.build, "inst": sc.inst, "skew": true })
            );
            continue;
        }
        match ctl(&run, &id, &C2H::Ls) {
            Ok(H2C::Reply(r)) => {
                let _ = writeln!(out, "{r}");
            }
            _ => {
                // M6: alive, but what runs in it is not known — listed (its
                // id is never pruned) AND the listing is not complete.
                let _ = writeln!(out, "{}", serde_json::json!({ "id": id, "unreachable": true }));
                incomplete.push(format!("{id}: its holder did not answer"));
            }
        }
    }
    if !incomplete.is_empty() {
        let _ = writeln!(out, "{}", serde_json::json!({ "incomplete": incomplete.join("; ") }));
    }
}

/// Is `name` in `run` provably absent (`lstat` says no such file)? Any other
/// outcome — present, or the check failed — is not a proven absence.
fn absent(run: &Path, name: &str) -> bool {
    matches!(std::fs::symlink_metadata(run.join(name)), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// R16 (A1, Neon 1 F1 / Astra 2a): an id found through its creation
/// reservation ALONE (`<id>.lock`, no sidecar, no socket) — `ls_at`'s
/// decision for it; true when decided here (listed, or swept and omitted),
/// false when the id has more than its lock (the ordinary listing decides).
///  - the reservation is HELD (a creator, or a holder it started that has
///    neither bound nor published yet) or cannot be checked: the id is listed
///    `unknown` and the listing is incomplete — a holder may be starting
///    under it; never an absence a reader could settle an End on;
///  - the reservation is free (taken here, without waiting) and, under it,
///    there is still neither sidecar nor socket: a creation that ended before
///    its holder bound (it failed, or was refused) left its lock behind —
///    nothing runs under the id: the lock is swept (unlinked while held, as
///    every lock is) and the id omitted.
fn listed_lock_only(run: &Path, id: &str, out: &mut impl Write, incomplete: &mut Vec<String>) -> bool {
    let lock_only = |run: &Path| absent(run, &format!("{id}.json")) && absent(run, &format!("{id}.sock"));
    if !lock_only(run) {
        return false;
    }
    match super::attach::reserve_creation(run, id, Duration::ZERO) {
        Ok(fd) => {
            let swept = lock_only(run);
            if swept {
                let _ = std::fs::remove_file(run.join(format!("{id}.lock")));
            }
            // SAFETY: our reservation's descriptor (released as it closes).
            unsafe { libc::close(fd) };
            // Published meanwhile (a holder bound, published and released
            // between the scan and the reservation): the ordinary listing.
            swept
        }
        Err(super::attach::Reserve::Busy) => {
            let _ = writeln!(out, "{}", serde_json::json!({ "id": id, "unknown": true }));
            incomplete.push(format!("{id}: a holder may be starting under this id"));
            true
        }
        Err(super::attach::Reserve::Failed(e)) => {
            let _ = writeln!(out, "{}", serde_json::json!({ "id": id, "unknown": true }));
            incomplete.push(format!("{id}: its creation reservation could not be checked ({e})"));
            true
        }
    }
}

/// The sidecar of a session whose socket ANSWERS but whose sidecar was not
/// there yet (its holder writes it right after binding): re-read for up to
/// a second. None: it did not come (or could not be read).
fn await_sidecar(run: &Path, id: &str) -> Option<Sidecar> {
    for _ in 0..40 {
        #[cfg(test)]
        TEST_AWAIT_SIDECAR.with(|h| {
            if let Some(f) = h.borrow_mut().take() {
                f();
            }
        });
        if let Ok(Some(sc)) = sidecar_read(run, id) {
            return Some(sc);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    None
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: run once when `await_sidecar` first waits (a holder
    /// finishing its start-up at exactly that point).
    static TEST_AWAIT_SIDECAR: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

pub fn cmd_kill(id: &str, inst: Option<&str>) -> i32 {
    if !sys::valid_id(id) {
        eprintln!("pulse-hold kill: bad id");
        return 2;
    }
    if inst.is_some_and(|i| !valid_inst(i)) {
        println!("error {id}: bad --inst");
        return 3;
    }
    let run = match sys::run_dir() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("pulse-hold: {e}");
            return 4;
        }
    };
    let (line, code) = kill_at(&run, id, inst);
    println!("{line}");
    code
}

/// A holder instance as the holder reports it (`engine.inst()`): hex.
pub fn valid_inst(i: &str) -> bool {
    (1..=64).contains(&i.len()) && i.bytes().all(|b| b.is_ascii_hexdigit())
}

/// R14 (A5, Astra 5; the contract agreed with r14-b): the exit status of a
/// kill whose expected instance (`--inst`) is NOT the one running under the
/// id — nothing was ended; the answer is `replaced <id> <running inst>`.
pub const KILL_REPLACED_RC: i32 = 5;

/// R15 (A2, Astra 3 / Neon 2 R14-1): how long a kill waits for a creation
/// reservation another party holds (a creator's check, a holder publishing
/// itself, gc) before it answers UNCERTAIN.
pub(super) const KILL_RESERVE_WAIT: Duration = Duration::from_secs(2);

/// The kill of session `id` in run dir `run`: the line(s) it answers and
/// the exit code. R14 (A5): with `expect` (`--inst`), only while the
/// session runs THAT holder instance — checked by the holder itself, in the
/// step that ends it (and first against the sidecar, before handing over to
/// another build that may not know the check). Answers:
///  - `ended <id> <inst>` then `killed <id>` (0): acknowledged; `<inst>` is
///    the instance the holder actually ended;
///  - `replaced <id> <inst>` (`KILL_REPLACED_RC`): another instance runs
///    under the id — it was NOT ended;
///  - `absent <id>` (0): nothing runs under the id (proven);
///  - `unsupported <id> <inst> (…)` (`KILL_UNSUPPORTED_RC`, R15): the
///    session runs another build that does not advertise the instance check
///    (`QUALIFIED_KILL_CAP`) — nothing was handed over, nothing ended;
///  - `error <id>: …` (3) — R15: also while another party holds the id's
///    creation reservation (a holder may be starting): UNCERTAIN.
///
/// R15 (A2, Astra 3): "absent" is decided UNDER the creation reservation
/// (`attach::reserve_creation`): with it held, no holder can be starting
/// under the id, so a proven-dead check (and the collection that goes with
/// it) means what it says. R14 answered `absent` from a missing socket while
/// a reserved holder was still about to bind — End succeeded, then the
/// session came up.
pub(super) fn kill_at(run: &Path, id: &str, expect: Option<&str>) -> (String, i32) {
    // Pulse counts a kill done only on one of two positive answers on
    // stdout: "killed <id>" (the holder acknowledged) or "absent <id>" (no
    // holder for it exists — verified, not assumed). Anything else exits
    // non-zero and the kill stays queued.
    // K10: "absent" only on PROOF (no socket, nobody listening, another
    // boot, the holder's process gone) — a check that failed is an error.
    let lock = match super::attach::reserve_creation(run, id, KILL_RESERVE_WAIT) {
        Ok(fd) => fd,
        Err(super::attach::Reserve::Busy) => {
            return (format!("error {id}: a holder may be starting under this id (its creation is in progress) — nothing ended, not known absent"), 3)
        }
        Err(super::attach::Reserve::Failed(e)) => return (format!("error {id}: its creation reservation could not be checked ({e})"), 3),
    };
    let decided = kill_verdict(run, id);
    // SAFETY: our reservation's descriptor (released as it closes) — before
    // anything is handed to a holder (its own end cleans up under it).
    unsafe { libc::close(lock) };
    let sc = match decided {
        Ok(sc) => sc,
        Err(answer) => return answer,
    };
    if skewed(&sc) {
        // R14 (A5): a build this one hands over to may not know the
        // instance check: what its sidecar says is checked first.
        if expect.is_some_and(|w| !sc.inst.is_empty() && w != sc.inst) {
            return (format!("replaced {id} {}", sc.inst), KILL_REPLACED_RC);
        }
        // R15 (A5, Astra 5): an instance-qualified kill is handed only to a
        // build that ADVERTISES the check (`version` … `caps kill-inst`): an
        // older one may ignore `--inst` and end whatever runs.
        if expect.is_some() {
            if let Err(why) = build_has_cap(&sc.build, QUALIFIED_KILL_CAP) {
                return (format!("unsupported {id} {} ({why})", sc.inst), KILL_UNSUPPORTED_RC);
            }
        }
        let why = reexec_build(&sc).unwrap_or_default();
        return (format!("error {id}: the session runs another build ({why})"), 3);
    }
    kill_answer(id, ctl(run, id, &C2H::Kill { expect: expect.map(str::to_string) }))
}

/// `kill_at`'s decision under the creation reservation: the live session's
/// sidecar (Ok), or the final answer (Err) — `absent` (its files collected
/// here, still under the reservation) or an error.
fn kill_verdict(run: &Path, id: &str) -> Result<Sidecar, (String, i32)> {
    let sc = match sidecar_read(run, id) {
        Ok(Some(sc)) => sc,
        Ok(None) => {
            return Err(match sock_verdict(run, id) {
                Liveness::Stale => {
                    collect_dead_held(run, id);
                    (format!("absent {id}"), 0)
                }
                Liveness::Live => (format!("error {id}: a socket without a sidecar"), 3),
                Liveness::Unknown(why) => (format!("error {id}: its socket could not be checked ({why})"), 3),
            });
        }
        Err(why) => return Err((format!("error {id}: {why}"), 3)),
    };
    match liveness(run, id, &sc) {
        Liveness::Live => Ok(sc),
        Liveness::Stale => {
            collect_dead_held(run, id);
            Err((format!("absent {id}"), 0))
        }
        Liveness::Unknown(why) => {
            if sys::proven_gone(sc.pid) {
                // Its holder process is PROVEN gone (ESRCH, this boot): the
                // session is. (Its files stay until a check can prove the
                // socket dead.) M6: EPERM, or no usable pid, proves nothing.
                return Err((format!("absent {id}"), 0));
            }
            Err((format!("error {id}: holder {} not proven gone and not answering ({why})", sc.pid), 3))
        }
    }
}

/// R15 (A5, Astra 5): the word in `pulse-hold version`'s `caps` list that
/// says this build's holder checks `kill --inst` itself (R14's `expect`).
/// A build without it is never handed an instance-qualified kill. Pulse
/// (r15-b) checks the same word before it sends one.
pub const QUALIFIED_KILL_CAP: &str = "kill-inst";

/// R15 (A5): the exit status of a qualified kill this build would have to
/// hand to another build that does not advertise `QUALIFIED_KILL_CAP`:
/// nothing was handed over, nothing ended (`unsupported <id> <inst> (…)`).
pub const KILL_UNSUPPORTED_RC: i32 = 7;

/// R15 (A5): does the installed build `sha` advertise `cap` in its
/// `version` line? Run (bounded) and read — Err says why not.
fn build_has_cap(sha: &str, cap: &str) -> Result<(), String> {
    if build_caps(sha)?.iter().any(|c| c == cap) {
        Ok(())
    } else {
        Err(format!("build {} does not advertise {cap}", sys::build_label(sha)))
    }
}

/// The capability words the installed build `sha` advertises (its
/// `version` line, run bounded) — Err says why they could not be read.
pub(super) fn build_caps(sha: &str) -> Result<Vec<String>, String> {
    let Some(bin) = sys::verified_build(sha) else {
        return Err(format!("build {} is not installed", sys::build_label(sha)));
    };
    let out = run_bounded(&bin, &["version"], Duration::from_secs(5))?;
    Ok(version_caps(&out).map(str::to_string).collect())
}

/// (pure) The capability words of a `version` line (the words after `caps`).
pub fn version_caps(line: &str) -> impl Iterator<Item = &str> {
    line.lines().next().unwrap_or("").split_whitespace().skip_while(|w| *w != "caps").skip(1)
}

/// Run `bin args` with no input, its stdout read — killed (its own child,
/// by its pid) after `limit`.
fn run_bounded(bin: &Path, args: &[&str], limit: Duration) -> Result<String, String> {
    use std::io::Read;
    let mut child = std::process::Command::new(bin)
        .args(args)
        .env_remove("PULSE_HOLD_REEXEC")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("it could not be run ({e})"))?;
    let mut out = String::new();
    // (A `version` line is far below a pipe's capacity: read after the exit.)
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if t0.elapsed() < limit => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("its `version` did not answer".into());
            }
        }
    }
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_string(&mut out);
    }
    Ok(out)
}

/// (pure) What the holder's answer to a kill proves (see `kill_at`).
pub(super) fn kill_answer(id: &str, r: Result<H2C, String>) -> (String, i32) {
    match r {
        Ok(H2C::Reply(r)) => match r.strip_prefix("ok ").filter(|i| valid_inst(i)) {
            Some(inst) => (format!("ended {id} {inst}\nkilled {id}"), 0),
            None => (format!("error {id}: unexpected reply {r:?}"), 3),
        },
        Ok(H2C::Refused(r)) => match r.strip_prefix("inst ").filter(|i| valid_inst(i)) {
            Some(inst) => (format!("replaced {id} {inst}"), KILL_REPLACED_RC),
            None => (format!("error {id}: refused ({r})"), 3),
        },
        Ok(other) => (format!("error {id}: {other:?}"), 3),
        Err(e) => (format!("error {id}: {e}"), 3),
    }
}

/// The holder's screen (secret on stdin as one hex line — harness/debug).
pub fn cmd_screen(id: &str) -> i32 {
    if !sys::valid_id(id) {
        eprintln!("pulse-hold screen: bad id");
        return 2;
    }
    let run = match sys::run_dir() {
        Ok(r) => r,
        Err(_) => return 4,
    };
    // Only a holder running NOW is followed to its build (a stale sidecar
    // names nothing worth executing).
    if let Some(sc) = sidecar(&run, id).filter(|sc| skewed(sc) && sidecar_live(&run, id, sc)) {
        let why = reexec_build(&sc).unwrap_or_default();
        eprintln!("pulse-hold screen: the session runs another build ({why})");
        return 3;
    }
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    let secret = pulse_hold::unhex(line.trim()).unwrap_or_default();
    match ctl(&run, id, &C2H::Screen { secret }) {
        Ok(H2C::Reply(r)) => {
            print!("{r}");
            0
        }
        Ok(H2C::Refused(r)) => {
            eprintln!("refused: {r}");
            1
        }
        _ => 3,
    }
}

fn gc_session_if_dead(run: &Path, id: &str) {
    let _ = settle_dead(run, id);
}

/// R15 (A2): what `settle_dead` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Settle {
    /// Proven dead under the reservation: its files are collected.
    Gone,
    /// Not proven dead (live, or the check failed): nothing removed.
    Kept,
    /// Another party holds the creation reservation — a holder may be
    /// starting under the id: nothing is known, nothing removed.
    Busy,
}

/// A session's collection, under its creation reservation. A creator
/// holds `<id>.lock` from before its holder exists until the holder's
/// socket answers AND (R15) its sidecar is published: a session being
/// started is never swept from under it. R14 (A2): the same checked,
/// path-verified reservation a creator takes (`attach::reserve_creation`),
/// without waiting: held by a starter (or a holder not yet published), the
/// session is left alone (`Busy`).
pub(super) fn settle_dead(run: &Path, id: &str) -> Settle {
    let Ok(lock) = super::attach::reserve_creation(run, id, Duration::ZERO) else { return Settle::Busy };
    let r = if collect_dead_held(run, id) { Settle::Gone } else { Settle::Kept };
    // SAFETY: our reservation's descriptor (released as it closes).
    unsafe { libc::close(lock) };
    r
}

/// `settle_dead` by a caller that holds the reservation: collect the
/// session's files when it is PROVEN dead; true when it was.
fn collect_dead_held(run: &Path, id: &str) -> bool {
    // Dead = PROVEN dead (K10): no socket, nobody listening, or (R15: only
    // when the socket cannot be checked) another boot's sidecar — this
    // machine's run dir only (another machine's sessions live in their own
    // directory). A check that failed (permissions, resources) or an
    // unreadable sidecar removes nothing.
    match sidecar_read(run, id) {
        Ok(sc) if liveness(run, id, sc.as_ref().unwrap_or(&Sidecar::default())) == Liveness::Stale => {
            holder::cleanup_held(run, id);
            let _ = std::fs::remove_file(run.join(format!("{id}.log")));
            let _ = std::fs::remove_file(run.join(format!("{id}.log.1")));
            true
        }
        _ => false,
    }
}

/// R15 (A2): an `ls` entry whose check said stale: listed `stale` only
/// when it is proven so under the creation reservation (and collected);
/// while a holder may be starting under the id it is `unknown` and the
/// listing incomplete — never an absence a reader could prune on.
fn listed_stale(run: &Path, id: &str, out: &mut impl Write, incomplete: &mut Vec<String>) {
    match settle_dead(run, id) {
        Settle::Gone => {
            let _ = writeln!(out, "{}", serde_json::json!({ "id": id, "stale": true }));
        }
        Settle::Busy => {
            let _ = writeln!(out, "{}", serde_json::json!({ "id": id, "unknown": true }));
            incomplete.push(format!("{id}: a holder may be starting under this id"));
        }
        Settle::Kept => {
            let _ = writeln!(out, "{}", serde_json::json!({ "id": id, "unknown": true }));
            incomplete.push(format!("{id}: it came up (or could not be checked) while it was listed"));
        }
    }
}

/// An upload's temporary file: the side lane's and the in-band uploader's
/// `mktemp "$d/.up.XXXXXX"`, and the older `*.tmp*` form.
fn is_upload_temp(name: &str) -> bool {
    name.starts_with(".up.") || name.contains(".tmp")
}

/// Younger than the upload window (10 minutes), or of unknown age.
fn young(md: &std::fs::Metadata) -> bool {
    md.modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age < Duration::from_secs(600))
}

/// The builds (12-hex dir names under `~/.pulse/rt`) any session's sidecar
/// names — on EVERY machine sharing this home. A live holder's binary is
/// never collected; a sidecar of another machine is trusted as live (its
/// socket cannot be checked from here). Recorded by the holder itself: a
/// non-dumpable holder's `/proc/<pid>/exe` is unreadable to its own user.
/// K10: an error when a sidecar could not be read — then no build is known
/// unused, and none is collected. R10 (Opus B R9-4): the error SAYS why
/// (`pulse-hold gc` prints it), so a home whose collection is held back by
/// an unattributable session can be diagnosed.
pub(super) fn live_builds(run_root: &Path) -> Result<Vec<String>, String> {
    // M6: ANY failure to enumerate (the root, a machine directory, an entry)
    // means some live build may be unknown, and nothing is collected.
    let shown = |d: &Path| d.file_name().map(|n| format!("run/{}", n.to_string_lossy())).unwrap_or_else(|| d.display().to_string());
    let mut v = Vec::new();
    let rd = std::fs::read_dir(run_root).map_err(|e| format!("the run directory could not be read ({e})"))?;
    for e in rd {
        let d = e.map_err(|e| format!("an entry of the run directory could not be read ({e})"))?.path();
        match std::fs::metadata(&d) {
            Ok(md) if md.is_dir() => {}
            Ok(_) => continue,
            // A dangling link names no directory; any other failure
            // (permissions, a loop, resources) hides what it holds.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{} could not be checked ({e})", shown(&d))),
        }
        let mut names: Vec<String> = Vec::new();
        for e in std::fs::read_dir(&d).map_err(|e| format!("{} could not be read ({e})", shown(&d)))? {
            names.push(e.map_err(|e| format!("an entry of {} could not be read ({e})", shown(&d)))?.file_name().to_string_lossy().into_owned());
        }
        for n in &names {
            if let Some(id) = n.strip_suffix(".json") {
                // N10: a session whose build cannot be named (no build
                // recorded — its holder could not hash itself — or an
                // unusable one) may run ANY build: nothing is known unused.
                let sc = match sidecar_read(&d, id) {
                    Ok(Some(sc)) => sc,
                    Ok(None) => return Err(format!("{}/{id}: its sidecar vanished during the scan", shown(&d))),
                    Err(why) => return Err(format!("an unattributable session in {}: {id} ({why})", shown(&d))),
                };
                match sys::build_dir_name(&sc.build) {
                    Some(b) => v.push(b.to_string()),
                    None => {
                        return Err(format!(
                            "an unattributable session in {}: {id} names no build identity ({:?})",
                            shown(&d),
                            sys::build_label(&sc.build)
                        ))
                    }
                }
            } else if let Some(id) = n.strip_suffix(".sock") {
                // N10: a socket without a sidecar (a holder that has not
                // written it yet, or lost it) names no build: unknown.
                if !names.iter().any(|m| m.strip_suffix(".json") == Some(id)) {
                    return Err(format!("an unattributable session in {}: {id} has a socket and no sidecar", shown(&d)));
                }
            }
        }
    }
    Ok(v)
}

/// N10: a build whose binary ran an attach within this window is kept —
/// whichever Pulse install uses it, however many builds share the home
/// (R8 kept only the newest "other" build: a third build's gc deleted one
/// another install still attached with).
pub(super) const RECENT_USE: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 3600);

/// Was `bin` used within `RECENT_USE`? R10 (Neon 2 N9-5): a FUTURE mtime is
/// recent — another machine sharing this home (NFS), its clock ahead, has
/// just marked it (R9 read "in the future" as "not recent"). A binary that
/// is not there was not used; one that cannot be checked counts as used.
pub(super) fn recently_used(bin: &Path) -> bool {
    match std::fs::metadata(bin).and_then(|m| m.modified()) {
        Ok(t) => match t.elapsed() {
            Ok(age) => age < RECENT_USE,
            Err(_) => true,
        },
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Upload temps in build directory `p`: one younger than the upload window
/// is an upload in flight (its directory is never collected out from under
/// the uploader: true); an older one is an interrupted upload's leftover,
/// removed here.
fn upload_in_flight(p: &Path) -> bool {
    let mut busy = false;
    if let Ok(rd) = std::fs::read_dir(p) {
        for f in rd.flatten() {
            let fname = f.file_name().to_string_lossy().into_owned();
            let Ok(fmd) = std::fs::symlink_metadata(f.path()) else { continue };
            if !is_upload_temp(&fname) || fmd.uid() != sys::euid() {
                continue;
            }
            if young(&fmd) {
                busy = true;
            } else {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
    busy
}

/// What one collection did, and why it kept what it kept (`pulse-hold gc`
/// prints it; R10, Opus B R9-4: "removed 0" alone could not tell "nothing
/// was old" from "collection was held back").
#[derive(Debug, Default)]
pub(super) struct GcReport {
    /// The build directories removed.
    pub removed: Vec<String>,
    /// The build directories kept, each with its reason.
    pub kept: Vec<(String, String)>,
    /// Why no build was collected at all (sessions were still swept).
    pub no_builds: Option<String>,
}

/// Remove stale sockets/sidecars, then content-addressed binaries that are
/// neither this one, nor the executable of a live holder, nor in use, nor
/// recently used, nor the most recent other version (kept for the previous
/// Pulse). Never follows a symlink and never touches anything outside
/// `~/.pulse/rt`.
pub fn cmd_gc() -> i32 {
    match gc() {
        Some(r) => {
            println!("gc: removed {} old version(s)", r.removed.len());
            for name in &r.removed {
                println!("gc: collected {name}");
            }
            for (name, why) in &r.kept {
                println!("gc: kept {name}: {why}");
            }
            if let Some(why) = &r.no_builds {
                println!("gc: no build collected: {why}");
            }
            0
        }
        None => 4,
    }
}

/// The collection itself (silent: every attach runs it in the background).
pub(super) fn gc() -> Option<GcReport> {
    let (Ok(root), Ok(run), Ok(rt)) = (sys::run_root(), sys::run_dir(), sys::rt_dir()) else { return None };
    Some(gc_at(&root, &run, &rt, std::env::current_exe().ok()))
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: called at the named points of a build collection with the
    /// build directory: "selected" (chosen for collection, nothing locked or
    /// re-read yet) and "validated" (locked and re-read, nothing removed).
    pub(super) static TEST_GC_POINT: std::cell::RefCell<Option<GcHook>> = std::cell::RefCell::new(None);
}

/// TEST ONLY: a hook at a named point of a build collection.
#[cfg(test)]
pub(super) type GcHook = Box<dyn FnMut(&str, &Path)>;

#[cfg(test)]
fn gc_point(what: &str, p: &Path) {
    // Taken out while it runs: a hook may run a collection itself.
    if let Some(mut f) = TEST_GC_POINT.with(|h| h.borrow_mut().take()) {
        f(what, p);
        TEST_GC_POINT.with(|h| {
            h.borrow_mut().get_or_insert(f);
        });
    }
}

/// The collection, over explicit directories and this executable's path
/// (`me`; None — it cannot be told which build is this one — collects no
/// build).
pub(super) fn gc_at(root: &Path, run: &Path, rt: &Path, me: Option<PathBuf>) -> GcReport {
    let mut report = GcReport::default();
    if let Ok(rd) = std::fs::read_dir(run) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            // R16 (A1): a creation reservation left alone (`<id>.lock`, its
            // creation ended before a holder bound) is collected too — under
            // that reservation, never while a creator holds it.
            let id = n
                .strip_suffix(".json")
                .or_else(|| n.strip_suffix(".sock"))
                .or_else(|| n.strip_suffix(".lock"))
                .or_else(|| n.strip_suffix(".log"))
                .or_else(|| n.strip_suffix(".log.1"));
            if let Some(id) = id.filter(|id| sys::valid_id(id)) {
                gc_session_if_dead(run, id);
            }
        }
    }
    let Some(me) = me else {
        report.no_builds = Some("this executable's own path could not be read (no build is known to be this one)".into());
        return report;
    };
    // R11 (A4, Neon 1 R10-3): "this build" is judged on PHYSICAL paths —
    // `current_exe()` is canonical (`/proc/self/exe`), the build root comes
    // from `$HOME` when no `PULSE_HOME` is set, and a symlinked home made
    // R10 judge its own build "not mine".
    let (me, rt) = match (std::fs::canonicalize(&me), std::fs::canonicalize(rt)) {
        (Ok(me), Ok(rt)) => (me, rt),
        (Err(e), _) | (_, Err(e)) => {
            report.no_builds = Some(format!("this executable's or the build root's physical path could not be resolved ({e})"));
            return report;
        }
    };
    let live = match live_builds(root) {
        Ok(v) => v,
        Err(why) => {
            report.no_builds = Some(why);
            return report;
        }
    };
    // (dir mtime, dir, name, the directory's identity as judged)
    let mut others: Vec<(u64, PathBuf, String, (u64, u64))> = Vec::new();
    let mut recent_other = false;
    if let Ok(rd) = std::fs::read_dir(&rt) {
        for e in rd.flatten() {
            let p = e.path();
            let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
            if !md.is_dir() || md.uid() != sys::euid() {
                continue;
            }
            let bin = p.join("pulse-hold");
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            // R11 (A1): a binary an earlier collection had to leave set
            // aside goes back first — whether or not this build is judged.
            if let Some(why) = recover_build(&p, &bin) {
                report.kept.push((name, why));
                continue;
            }
            let busy = upload_in_flight(&p);
            let mine = me.starts_with(&p);
            let recent = !mine && recently_used(&bin);
            recent_other |= recent;
            let why = if mine {
                Some("this build")
            } else if live.contains(&name) {
                Some("a session runs it")
            } else if recent {
                Some("used within 30 days")
            } else if busy {
                Some("an upload is in flight")
            } else if young(&md) {
                // A directory made in the last few minutes may be an upload
                // in its mkdir → mktemp window: not yet.
                Some("made in the last minutes (an upload may be setting it up)")
            } else {
                None
            };
            if let Some(why) = why {
                report.kept.push((name, why.into()));
                continue;
            }
            let mtime = std::fs::metadata(&bin).map(|m| m.mtime() as u64).unwrap_or(0);
            others.push((mtime, p, name, (md.dev(), md.ino())));
        }
    }
    others.sort();
    // Keep the newest "other" version: the previous Pulse may still attach
    // (N10: unless a recently used other build is kept already — that is
    // the one an install still attaches with).
    if !recent_other {
        if let Some((_, _, name, _)) = others.pop() {
            report.kept.push((name, "the newest other build (kept for the previous Pulse)".into()));
        }
    }
    // R11 (A1, Astra 9): no binary is published while builds are collected
    // — the uploaders' `pulse-hold publish` holds this lock shared across
    // its rename into place (`cmd_publish`); the collection holds it
    // exclusive across every removal, or collects nothing.
    let _publishing = if others.is_empty() {
        None
    } else {
        match sys::publish_lock(&rt, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(l) => Some(l),
            Err(e) => {
                let why = if e.kind() == std::io::ErrorKind::WouldBlock {
                    "an upload is publishing a build".to_string()
                } else {
                    format!("the publish lock could not be taken ({e})")
                };
                report.kept.extend(others.into_iter().map(|(_, _, name, _)| (name, why.clone())));
                return report;
            }
        }
    };
    #[cfg(test)]
    if !others.is_empty() {
        gc_point("publish-locked", &rt);
    }
    for (_, p, name, judged) in others {
        #[cfg(test)]
        gc_point("selected", &p);
        match collect_build(root, &p, &name, judged) {
            Ok(()) => report.removed.push(name),
            Err(why) => report.kept.push((name, why)),
        }
    }
    report
}

/// R10 (Astra 9): remove ONE build chosen for collection — only under its
/// exclusive `sys::BUILD_LOCK`, and only after everything the choice rested
/// on was read again under it: the directory is still the one judged (ours,
/// the same inode), no session names it (the sidecars enumerated afresh),
/// no upload is in flight, and it was not used since. A process that runs
/// the build holds the lock shared from before it marks the build used
/// until it exits (`sys::hold_build`): the build is skipped while any does,
/// and one starting meanwhile waits until this collection is over and then
/// finds the build gone. The binary leaves its name before it is judged a
/// last time: an upload that renamed a fresh binary into place after the
/// checks is never the one deleted.
fn collect_build(root: &Path, p: &Path, name: &str, judged: (u64, u64)) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let lockp = p.join(sys::BUILD_LOCK);
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lockp)
        .map_err(|e| format!("its lock could not be opened ({e})"))?;
    // SAFETY: a valid descriptor this function owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("in use (a process running it holds it)".into());
    }
    // The lock is this directory's own (not one a concurrent collection
    // removed with the build), and the directory is the one judged.
    let same_lock = match (lock.metadata(), std::fs::symlink_metadata(&lockp)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    };
    if !same_lock {
        return Err("collected or replaced meanwhile".into());
    }
    match std::fs::symlink_metadata(p) {
        Ok(md) if md.is_dir() && md.uid() == sys::euid() && (md.dev(), md.ino()) == judged => {}
        _ => return Err("its directory changed since the scan".into()),
    }
    match live_builds(root) {
        Ok(v) if v.iter().any(|b| b == name) => return Err("a session runs it (published since the scan)".into()),
        Ok(_) => {}
        Err(why) => return Err(why),
    }
    if upload_in_flight(p) {
        return Err("an upload is in flight".into());
    }
    let bin = p.join("pulse-hold");
    if let Some(why) = recover_set_aside(p, &bin) {
        return Err(why);
    }
    if recently_used(&bin) {
        return Err("used since the scan".into());
    }
    #[cfg(test)]
    gc_point("validated", p);
    // Out of its name first, then judged once more as THAT inode.
    let doomed = p.join(format!("{GC_ASIDE}{}", std::process::id()));
    match std::fs::rename(&bin, &doomed) {
        Ok(()) => {
            #[cfg(test)]
            gc_point("aside", p);
            if recently_used(&doomed) {
                // A fresh binary took the name between the checks and the
                // rename (an upload's `mv` that took no publish lock — an
                // older Pulse's): it goes back, unless a newer one has taken
                // the name since — never clobbered. R11 (A1, Astra 9): and
                // when it cannot go back, it STAYS (set aside, recovered by
                // the next collection) — R10 unlinked it whatever the link
                // did, the only copy of a binary judged fresh.
                return Err(match put_back(&doomed, &bin) {
                    Ok(()) => "replaced by an upload during the collection".into(),
                    Err(e) => format!("replaced by an upload during the collection; it could not be put back ({e}) and stays as {}", doomed.display()),
                });
            }
            let _ = std::fs::remove_file(&doomed);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("its binary could not be removed ({e})")),
    }
    let _ = std::fs::remove_file(&lockp);
    let gone = std::fs::remove_dir(p).map_err(|e| {
        if bin.exists() {
            "a new binary was installed during the collection".to_string()
        } else {
            format!("its binary was removed; the directory stays ({e})")
        }
    });
    #[cfg(test)]
    gc_point("removed", p);
    // Released only now that the build is gone.
    drop(lock);
    gone
}

/// How long `publish` waits for a running collection (bounded local
/// filesystem work under the lock) before it gives up.
pub(super) const PUBLISH_WAIT: Duration = Duration::from_secs(30);

/// `pulse-hold publish <build dir>` — R11 (A1, Astra 9): what an upload
/// runs, as the freshly uploaded and self-checked binary itself, instead of
/// `mv`: it renames ITSELF (an upload temp in that build directory) into
/// place under the shared `sys::PUBLISH_LOCK`, so a collection (which holds
/// it exclusive) never interleaves with a publication. Exit 0, or 9 and a
/// `FAIL publish: <why>` line.
pub fn cmd_publish(args: &[String]) -> i32 {
    let Some(dir) = args.first() else {
        eprintln!("usage: pulse-hold publish <build dir>");
        return 2;
    };
    let r = match (std::env::current_exe(), sys::rt_dir()) {
        (Ok(exe), Ok(rt)) => publish_at(&exe, Path::new(dir), &rt, PUBLISH_WAIT),
        (Err(e), _) | (_, Err(e)) => Err(e.to_string()),
    };
    match r {
        Ok(()) => 0,
        Err(why) => {
            println!("FAIL publish: {why}");
            9
        }
    }
}

/// `publish` for the executable `exe` into build directory `dir` under the
/// build root `rt`, waiting at most `wait` for a collection.
pub(super) fn publish_at(exe: &Path, dir: &Path, rt: &Path, wait: Duration) -> Result<(), String> {
    let canon = |p: &Path| std::fs::canonicalize(p).map_err(|e| format!("{} could not be resolved ({e})", p.display()));
    let (exe, dir, rt) = (canon(exe)?, canon(dir)?, canon(rt)?);
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let dname = name(&dir);
    if !name(&exe).starts_with(".up.") || exe.parent() != Some(dir.as_path()) {
        return Err(format!("{} is not an upload in {}", exe.display(), dir.display()));
    }
    if dir.parent() != Some(rt.as_path()) || dname.len() != 12 || !dname.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{} is not a build directory of {}", dir.display(), rt.display()));
    }
    let t0 = Instant::now();
    let _lock = loop {
        match sys::publish_lock(&rt, libc::LOCK_SH | libc::LOCK_NB) {
            Ok(l) => break l,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && t0.elapsed() < wait => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Err("a collection held the build root too long".into()),
            Err(e) => return Err(format!("the publish lock could not be taken ({e})")),
        }
    };
    let bin = dir.join("pulse-hold");
    std::fs::rename(&exe, &bin).map_err(|e| format!("the rename into place failed ({e})"))?;
    sys::mark_used_at(&bin);
    Ok(())
}

/// The name a collection gives a build's binary while it judges it a last
/// time (`<GC_ASIDE><pid>` in the build directory).
const GC_ASIDE: &str = ".gc.";

/// R11 (A1): put a binary set aside (`aside`) back under its name `bin` —
/// never over a binary that took the name meanwhile (then the set-aside
/// copy, the same content-addressed build, is dropped). On any other
/// failure NOTHING is unlinked: the error is returned and `aside` stays.
fn put_back(aside: &Path, bin: &Path) -> std::io::Result<()> {
    use std::io::ErrorKind::AlreadyExists;
    let linked = {
        #[cfg(test)]
        let fault = TEST_PUT_BACK_FAULT.with(|f| f.borrow().map(|(l, _)| l));
        #[cfg(not(test))]
        let fault: Option<i32> = None;
        match fault {
            Some(e) => Err(std::io::Error::from_raw_os_error(e)),
            None => std::fs::hard_link(aside, bin),
        }
    };
    match linked {
        Ok(()) => {}
        Err(e) if e.kind() == AlreadyExists => {}
        // A filesystem without hard links (or out of quota for one): move
        // the inode itself back — atomically, and never over a newer one.
        Err(_) => {
            #[cfg(test)]
            let fault = TEST_PUT_BACK_FAULT.with(|f| f.borrow().and_then(|(_, r)| r));
            #[cfg(not(test))]
            let fault: Option<i32> = None;
            return match fault.map_or_else(|| rename_noreplace(aside, bin), |e| Err(std::io::Error::from_raw_os_error(e))) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == AlreadyExists => std::fs::remove_file(aside),
                Err(e) => Err(e),
            };
        }
    }
    std::fs::remove_file(aside)
}

/// `rename(from, to)` that fails with `AlreadyExists` instead of replacing
/// `to` (Linux `renameat2(RENAME_NOREPLACE)`).
fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    let (a, b) = (sys::cstr(&from.to_string_lossy()), sys::cstr(&to.to_string_lossy()));
    // SAFETY: two NUL-terminated paths, both relative to nothing (absolute
    // or cwd); renameat2 reads them only.
    let r = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_NOREPLACE) };
    if r == 0 {
        Ok(())
    } else {
        Err(sys::errno())
    }
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: `put_back`'s link fails with this errno, and its
    /// no-replace rename too when the second is Some.
    pub(super) static TEST_PUT_BACK_FAULT: std::cell::RefCell<Option<(i32, Option<i32>)>> = const { std::cell::RefCell::new(None) };
}

/// `recover_set_aside` for build directory `p`, under its build lock
/// EXCLUSIVE (non-blocking: a build in use, or being collected, is left for
/// a later collection) — only when something is set aside at all.
fn recover_build(p: &Path, bin: &Path) -> Option<String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let any = std::fs::read_dir(p).ok()?.flatten().any(|e| e.file_name().to_string_lossy().starts_with(GC_ASIDE));
    if !any {
        return None;
    }
    let lockp = p.join(sys::BUILD_LOCK);
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lockp)
        .ok()?;
    // SAFETY: a valid descriptor this function owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return None;
    }
    let same_lock = matches!((lock.metadata(), std::fs::symlink_metadata(&lockp)), (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino());
    same_lock.then(|| recover_set_aside(p, bin)).flatten()
}

/// R11 (A1): a binary an earlier collection had to leave set aside (its
/// `put_back` failed) goes back under its name — or, a binary of the same
/// build there again, away. Called under the build's exclusive lock (no
/// collection of this build is running). Some(why) when one was found.
fn recover_set_aside(p: &Path, bin: &Path) -> Option<String> {
    let aside = std::fs::read_dir(p).ok()?.flatten().find_map(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        let md = std::fs::symlink_metadata(e.path()).ok()?;
        (n.starts_with(GC_ASIDE) && md.is_file() && md.uid() == sys::euid()).then(|| e.path())
    })?;
    if std::fs::symlink_metadata(bin).is_ok() {
        let _ = std::fs::remove_file(&aside);
        return None;
    }
    Some(match put_back(&aside, bin) {
        Ok(()) => "its binary, set aside by an earlier collection, was put back".into(),
        Err(e) => format!("its binary is set aside as {} and could not be put back ({e})", aside.display()),
    })
}

/// Verify this executable against an expected sha256 and that `~/.pulse` is
/// usable (exists or can be created 0700, ours, not group/other accessible).
/// Running at all proves the home is not `noexec` and the arch is right.
pub fn cmd_self_check(expect: &str) -> i32 {
    let me = sys::self_sha();
    if me.is_empty() || !me.eq_ignore_ascii_case(expect) {
        println!("FAIL sha {me}");
        return 1;
    }
    if let Err(e) = sys::run_dir().and_then(|_| sys::rt_dir()) {
        println!("FAIL dir {e}");
        return 1;
    }
    println!("ok {} {}", std::env::consts::ARCH, &me[..12]);
    0
}

pub fn cmd_version() -> i32 {
    println!("{}", version_line());
    0
}

/// `pulse-hold version`: `pulse-hold <version> proto <P> build <sha12> caps
/// <word>…`. R15 (A5): the `caps` list names what this build's holder does
/// that an older one may not — `QUALIFIED_KILL_CAP` (its holder checks
/// `kill --inst` itself). Words are only ever added; a reader looks for
/// the word after `caps`.
pub fn version_line() -> String {
    let sha = sys::self_sha();
    // R16 (A4): `attach-only` — an attach without `--create` never runs its
    // command (what a skewed attach of a newer build requires before it
    // hands this build an existing session's attach).
    format!(
        "pulse-hold {} proto {PROTO} build {} caps {QUALIFIED_KILL_CAP} {}",
        env!("CARGO_PKG_VERSION"),
        &sha[..sha.len().min(12)],
        super::attach::ATTACH_ONLY_CAP
    )
}

pub fn cmd_render(args: &[String]) -> i32 {
    let (Some(path), Some(c), Some(r)) = (args.first(), args.get(1), args.get(2)) else {
        eprintln!("usage: render <file> <cols> <rows> [--screen]");
        return 2;
    };
    let Ok(bytes) = std::fs::read(path) else { return 1 };
    let (all, screen) = pulse_hold::engine::render(&bytes, c.parse().unwrap_or(80), r.parse().unwrap_or(24));
    if args.iter().any(|a| a == "--screen") {
        print!("{screen}");
    } else {
        for l in all {
            println!("{l}");
        }
    }
    0
}

/// `__hold`: the systemd-scope entry (a holder started through
/// `systemd-run --user --scope` re-enters here).
pub fn cmd_hold(args: &[String]) -> i32 {
    let mut id = String::new();
    let (mut cols, mut rows) = (80u16, 24u16);
    let mut reap_days = 14;
    let mut ring_mb = 48;
    let mut persist = String::new();
    let mut fd = -1;
    let mut status_fd = -1;
    let mut lock_fd = -1;
    let mut cmd = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let v = args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--id" => id = v,
            "--size" => {
                if let Some((c, r)) = v.split_once('x') {
                    cols = c.parse().unwrap_or(80);
                    rows = r.parse().unwrap_or(24);
                }
            }
            "--reap-days" => reap_days = v.parse().unwrap_or(14),
            "--ring-mb" => ring_mb = v.parse().unwrap_or(48),
            "--persist" => persist = v,
            "--secret-fd" => fd = v.parse().unwrap_or(-1),
            // R13 (A2): the status pipe its starter waits on (see
            // `holder::STATUS_*`); kept open across the detach.
            "--status-fd" => status_fd = v.parse().unwrap_or(-1),
            // R14 (A2): the creation reservation it holds until its socket
            // is bound (see `attach::reserve_creation`); kept open too.
            "--lock-fd" => lock_fd = v.parse().unwrap_or(-1),
            "--" => {
                cmd = args[i + 1..].to_vec();
                break;
            }
            _ => {
                i += 1;
                continue;
            }
        }
        i += 2;
    }
    if !sys::valid_id(&id) || fd < 0 {
        return 2;
    }
    let secret = read_secret_fd(fd);
    let status_fd = if status_fd > 2 { status_fd } else { -1 };
    let lock_fd = if lock_fd > 2 && lock_fd != status_fd { lock_fd } else { -1 };
    detach_stdio(&[status_fd, lock_fd]);
    holder::holder_main(HoldArgs {
        id,
        cols,
        rows,
        cmd,
        secret,
        reap_days,
        ring_mb,
        persist,
        status_fd,
        run: None,
        lock_fd,
    })
}

pub fn cmd_logind() -> i32 {
    let v = super::logind::verdict();
    println!("{}", serde_json::json!({ "persist": v.verdict, "scope": v.use_scope }));
    0
}

#[cfg(test)]
mod listing_tests {
    use super::*;

    /// J11: only "no such socket" and "nobody listening" prove a session
    /// gone; any other failure of the check is unknown, never stale.
    #[test]
    fn only_a_proven_absence_is_stale() {
        use std::io::{Error, ErrorKind};
        assert_eq!(connect_verdict(&Ok(())), Liveness::Live);
        assert_eq!(connect_verdict(&Err(Error::from(ErrorKind::NotFound))), Liveness::Stale);
        assert_eq!(connect_verdict(&Err(Error::from(ErrorKind::ConnectionRefused))), Liveness::Stale);
        for k in [ErrorKind::PermissionDenied, ErrorKind::TimedOut, ErrorKind::WouldBlock, ErrorKind::Other] {
            assert!(matches!(connect_verdict(&Err(Error::from(k))), Liveness::Unknown(_)), "{k:?} is not proof of absence");
        }
    }

    /// K10: gc removes a session's files only when it is PROVEN dead. A
    /// socket whose check fails (here: a symlink loop, ELOOP — a failure
    /// root cannot bypass, unlike a mode) and an unreadable sidecar (here:
    /// a directory, EISDIR) keep everything; a socket path with nobody
    /// behind it (control) is collected.
    #[test]
    fn gc_never_collects_a_session_it_could_not_check() {
        let d = std::env::temp_dir().join(format!("pulse-gc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // 1. the socket check fails (ELOOP).
        let a = "a0000000-0000-0000-0000-00000000000a";
        std::fs::write(d.join(format!("{a}.json")), b"{}").unwrap();
        std::os::unix::fs::symlink(format!("{a}.sock"), d.join(format!("{a}.sock"))).unwrap();
        assert!(matches!(liveness(&d, a, &Sidecar::default()), Liveness::Unknown(_)), "premise: the check fails, not absent");
        gc_session_if_dead(&d, a);
        assert!(d.join(format!("{a}.json")).exists(), "an unchecked session's sidecar stays");
        // 2. the sidecar cannot be read (EISDIR); no socket at all.
        let b = "b0000000-0000-0000-0000-00000000000b";
        std::fs::create_dir_all(d.join(format!("{b}.json"))).unwrap();
        std::fs::write(d.join(format!("{b}.log")), b"log").unwrap();
        assert!(sidecar_read(&d, b).is_err(), "premise: the sidecar is unreadable");
        gc_session_if_dead(&d, b);
        assert!(d.join(format!("{b}.log")).exists(), "a session with an unreadable sidecar keeps its files");
        // 3. control: a sidecar and nobody listening — collected.
        let c = "c0000000-0000-0000-0000-00000000000c";
        std::fs::write(d.join(format!("{c}.json")), b"{}").unwrap();
        std::fs::write(d.join(format!("{c}.log")), b"log").unwrap();
        gc_session_if_dead(&d, c);
        assert!(!d.join(format!("{c}.json")).exists() && !d.join(format!("{c}.log")).exists(), "a provably dead session is collected");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// K10: an unreadable sidecar is an error, a missing one is "none" — never
    /// a default (proto 0) session.
    #[test]
    fn an_unreadable_sidecar_is_not_a_default_one() {
        let d = std::env::temp_dir().join(format!("pulse-sc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let id = "d0000000-0000-0000-0000-00000000000d";
        assert_eq!(sidecar_read(&d, id).map(|s| s.is_none()), Ok(true), "missing: none");
        std::fs::create_dir_all(d.join(format!("{id}.json"))).unwrap();
        assert!(sidecar_read(&d, id).is_err(), "unreadable: an error");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pulse-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A listener on `<id>.sock` that accepts and hangs up at once (a
    /// holder that does not answer), until the returned handle is dropped.
    fn hang_up_listener(d: &Path, id: &str) -> std::os::unix::net::UnixListener {
        let l = std::os::unix::net::UnixListener::bind(d.join(format!("{id}.sock"))).unwrap();
        let l2 = l.try_clone().unwrap();
        std::thread::spawn(move || {
            for c in l2.incoming() {
                drop(c);
            }
        });
        l
    }

    /// M6 (reproduced by Opus B): a boot id that could not be read HERE is
    /// not "another boot" — the socket decides. A live session whose sidecar
    /// recorded a real boot keeps its files, and kill never says "absent".
    /// Premise: a KNOWN other boot is stale when its socket cannot answer
    /// (R15: a socket that answers is live). Control: unreadable boot, no
    /// socket — proven dead, collected.
    #[test]
    fn an_unreadable_boot_id_is_not_another_boot() {
        let _quiet = super::super::test_quiet::fd_quiet();
        assert_eq!(sys::boot_id_from(Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))), None);
        assert_eq!(sys::boot_id_from(Ok(String::new())), None, "an empty read is unknown, not a boot");
        assert_eq!(sys::boot_id_from(Ok(" b1\n".into())).as_deref(), Some("b1"));
        let d = tmp("boot");
        let id = "e0000000-0000-0000-0000-00000000000e";
        std::fs::write(d.join(format!("{id}.json")), format!(r#"{{"boot":"an-earlier-boot","pid":1,"proto":{PROTO}}}"#)).unwrap();
        let l = hang_up_listener(&d, id);
        let sc = sidecar_read(&d, id).unwrap().unwrap();
        sys::TEST_BOOT.with(|t| *t.borrow_mut() = Some(Some("this-boot".into())));
        // R15 (A2, Astra 3): the socket first — one that answers is live,
        // whatever boot its sidecar names (R14: stale, and gc unlinked it).
        assert_eq!(liveness(&d, id, &sc), Liveness::Live, "a live socket outvotes an old boot's sidecar");
        // Premise: a KNOWN other boot settles a socket that cannot be
        // checked (here ELOOP) — stale.
        let o = "e0000000-0000-0000-0000-0000000000ef";
        std::fs::write(d.join(format!("{o}.json")), format!(r#"{{"boot":"an-earlier-boot","pid":1,"proto":{PROTO}}}"#)).unwrap();
        std::os::unix::fs::symlink(format!("{o}.sock"), d.join(format!("{o}.sock"))).unwrap();
        assert_eq!(liveness(&d, o, &sidecar_read(&d, o).unwrap().unwrap()), Liveness::Stale, "premise: a KNOWN other boot, its socket unanswerable, is stale");
        sys::TEST_BOOT.with(|t| *t.borrow_mut() = Some(None));
        assert!(matches!(liveness(&d, o, &sidecar_read(&d, o).unwrap().unwrap()), Liveness::Unknown(_)), "an unreadable boot id: unknown");
        assert_eq!(liveness(&d, id, &sc), Liveness::Live, "an unreadable boot id: the socket decides");
        gc_session_if_dead(&d, id);
        assert!(d.join(format!("{id}.json")).exists() && d.join(format!("{id}.sock")).exists(), "gc keeps a live session's files");
        let (line, code) = kill_at(&d, id, None);
        assert!(!line.starts_with("absent") && code != 0, "kill never says absent for a live session: {line}");
        // (The accept thread keeps the listener open: remove its socket.)
        drop(l);
        std::fs::remove_file(d.join(format!("{id}.sock"))).unwrap();
        assert_eq!(liveness(&d, id, &sc), Liveness::Stale, "control: no socket is proof");
        gc_session_if_dead(&d, id);
        assert!(!d.join(format!("{id}.json")).exists(), "control: a provably dead session is collected");
        sys::TEST_BOOT.with(|t| *t.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// M6 (found by the harness, S30): a session being CREATED — its socket
    /// bound, its sidecar written a moment later — is listed as what it is
    /// once its sidecar comes (here: written exactly when `ls` first waits
    /// for it): live and answering, the listing complete. Not "unknown".
    #[test]
    fn a_session_being_created_is_listed_once_its_sidecar_comes() {
        let d = tmp("lsnew");
        let id = "d0000000-0000-0000-0000-0000000000dd";
        let l = std::os::unix::net::UnixListener::bind(d.join(format!("{id}.sock"))).unwrap();
        // The holder: answers `Ls` with its own record.
        let reply = format!(r#"{{"id":"{id}","attached":false}}"#);
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                if wire::read_frame::<C2H>(&mut c).is_ok() {
                    let _ = wire::write_frame(&mut c, &H2C::Reply(reply.clone()));
                }
            }
        });
        let side = d.join(format!("{id}.json"));
        let body = format!(r#"{{"pid":1,"proto":{PROTO}}}"#);
        TEST_AWAIT_SIDECAR.with(|h| *h.borrow_mut() = Some(Box::new(move || std::fs::write(&side, body).unwrap())));
        let mut out = Vec::new();
        ls_at(&d, &mut out);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains(r#""attached":false"#) && !out.contains("unknown"), "listed live, by its holder: {out}");
        assert!(!out.contains("incomplete"), "the listing is complete: {out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A build directory `rt/name` with a binary last used `days` ago (its
    /// directory itself old enough to be judged).
    fn build_dir(rt: &Path, name: &str, days: u64) -> PathBuf {
        let d = rt.join(name);
        std::fs::create_dir_all(&d).unwrap();
        let bin = d.join("pulse-hold");
        std::fs::write(&bin, b"bin").unwrap();
        let age = |p: &Path, secs: u64| {
            let t = libc::timespec { tv_sec: (sys::now_s() - secs) as _, tv_nsec: 0 };
            let c = sys::cstr(&p.to_string_lossy());
            unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [t, t].as_ptr(), 0) };
        };
        age(&bin, days * 86_400);
        age(&d, 3600);
        bin
    }

    /// N10: build gc never collects a build that could be live. A session
    /// the gc cannot attribute to a build — a socket whose holder has not
    /// written its sidecar, or a sidecar with no usable build (its holder
    /// could not hash itself) — means NO build is known unused: nothing is
    /// collected. Control: every session attributed — the newest other build
    /// is kept, the older one collected.
    #[test]
    fn gc_never_collects_a_build_behind_an_unidentified_session() {
        for case in ["socket only", "unusable build", "control"] {
            let base = tmp(&format!("gcb-{}", case.replace(' ', "")));
            let (root, rt) = (base.join("run"), base.join("rt"));
            let run = root.join("m1");
            std::fs::create_dir_all(&run).unwrap();
            let me = build_dir(&rt, "aaaaaaaaaaaa", 0);
            let newer = build_dir(&rt, "bbbbbbbbbbbb", 100);
            let older = build_dir(&rt, "cccccccccccc", 200);
            let id = "e0000000-0000-0000-0000-0000000000e1";
            let _l = (case != "control").then(|| hang_up_listener(&run, id));
            if case == "unusable build" {
                std::fs::write(run.join(format!("{id}.json")), format!(r#"{{"pid":1,"proto":{PROTO},"build":""}}"#)).unwrap();
            }
            let n = gc_at(&root, &run, &rt, Some(me.clone())).removed.len();
            assert!(me.exists() && newer.exists(), "{case}: this build and the newest other are kept");
            if case == "control" {
                assert_eq!(n, 1, "control: the older build is collected");
                assert!(!older.exists());
            } else {
                assert_eq!(n, 0, "{case}: nothing is collected");
                assert!(older.exists(), "{case}: a build that could be live stays");
            }
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    /// N10: a build used by an attach within its window is kept, whatever
    /// "newest other" says (R8 kept one other build: with three or more
    /// builds in a home, one install's gc deleted a build another install
    /// still attached with). And with no way to tell which build is this
    /// one, nothing is collected.
    #[test]
    fn gc_keeps_every_recently_used_build() {
        let base = tmp("gcr");
        let (root, rt) = (base.join("run"), base.join("rt"));
        let run = root.join("m1");
        std::fs::create_dir_all(&run).unwrap();
        let me = build_dir(&rt, "aaaaaaaaaaaa", 0);
        let used_yesterday = build_dir(&rt, "bbbbbbbbbbbb", 1);
        let used_last_week = build_dir(&rt, "cccccccccccc", 7);
        let unused = build_dir(&rt, "dddddddddddd", 200);
        assert_eq!(gc_at(&root, &run, &rt, None).removed.len(), 0, "no known self: nothing collected");
        assert!(unused.exists());
        assert_eq!(gc_at(&root, &run, &rt, Some(me.clone())).removed.len(), 1);
        assert!(me.exists() && used_yesterday.exists() && used_last_week.exists(), "every recently used build is kept");
        assert!(!unused.exists(), "an unused old build is collected");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The pid of a child that exited and was reaped (so `kill` gives
    /// ESRCH), made WITHOUT copying this process's descriptor table: the
    /// child is cloned with CLONE_FILES (it shares the table) and exits at
    /// once. R11 (integration): a `Command` spawn here copied the whole
    /// table into the child until its exec, so for that instant a
    /// CONCURRENT test's `flock` or listener outlived its own close —
    /// `an_unreadable_boot_id_is_not_another_boot` then found its session
    /// lock still held (gc skipped: "control: a provably dead session is
    /// collected") and `ls_never_lists_an_unknown_as_complete` found a
    /// dropped listener still accepting. Measured on full-binary runs:
    /// 4/400 and 5/400 failing with the spawn, 0/400 with this test skipped.
    fn reaped_pid() -> i64 {
        // SAFETY: a fork-like clone (no CLONE_VM: the child runs on a copy
        // of this stack) whose child only calls `_exit` — async-signal-safe.
        let pid = unsafe { libc::syscall(libc::SYS_clone, (libc::CLONE_FILES | libc::SIGCHLD) as libc::c_long, 0, 0, 0, 0) };
        if pid == 0 {
            unsafe { libc::_exit(0) };
        }
        assert!(pid > 0, "clone: {}", std::io::Error::last_os_error());
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) }, pid as libc::pid_t, "the child is reaped");
        pid as i64
    }

    /// M6: "absent" on an unanswerable session needs PROOF its holder is
    /// gone: ESRCH. EPERM (a live process of another user) and a pid of 0
    /// (a default sidecar) prove nothing. Control: a reaped child's pid.
    #[test]
    fn kill_says_absent_only_when_its_holder_is_proven_gone() {
        assert!(!sys::gone_from(-1, libc::EPERM), "EPERM is a live process");
        assert!(sys::gone_from(-1, libc::ESRCH));
        assert!(!sys::gone_from(0, 0));
        assert!(!sys::proven_gone(0) && !sys::proven_gone(-1), "no usable pid proves nothing");
        assert!(!sys::proven_gone(std::process::id() as i64), "a live process is not gone");
        let reaped = reaped_pid();
        assert!(sys::proven_gone(reaped), "premise: a reaped child is gone");
        let d = tmp("kill");
        let id = "f0000000-0000-0000-0000-00000000000f";
        // The socket check fails (ELOOP): Unknown — the pid alone decides.
        std::os::unix::fs::symlink(format!("{id}.sock"), d.join(format!("{id}.sock"))).unwrap();
        for (pid, absent) in [(0i64, false), (std::process::id() as i64, false), (reaped, true)] {
            std::fs::write(d.join(format!("{id}.json")), format!(r#"{{"pid":{pid},"proto":{PROTO}}}"#)).unwrap();
            let (line, code) = kill_at(&d, id, None);
            assert_eq!(line.starts_with("absent"), absent, "pid {pid}: {line}");
            assert_eq!(code == 0, absent);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// M6 (reproduced by Opus B): a machine directory that cannot be read
    /// may hold a live holder's sidecar — no build is known unused then
    /// (None: gc collects nothing). Here the failure is a symlink loop
    /// (ELOOP: one root cannot bypass, unlike a mode). Control: every
    /// directory readable — the live build is known.
    #[test]
    fn an_unreadable_machine_dir_keeps_every_build() {
        let r = tmp("builds");
        let m1 = r.join("m1");
        std::fs::create_dir_all(&m1).unwrap();
        std::fs::write(m1.join("a0000000-0000-0000-0000-0000000000a1.json"), r#"{"build":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#).unwrap();
        std::os::unix::fs::symlink("dangling-target", r.join("gone")).unwrap();
        assert_eq!(live_builds(&r), Ok(vec!["0123456789ab".to_string()]), "control: readable, a dangling link skipped");
        std::os::unix::fs::symlink("m2", r.join("m2")).unwrap();
        assert!(live_builds(&r).is_err(), "an unreadable machine dir: nothing is known unused");
        assert!(live_builds(&r.join("m1").join("a0000000-0000-0000-0000-0000000000a1.json")).is_err(), "an unreadable root");
        let _ = std::fs::remove_dir_all(&r);
    }

    /// M6 + L: `ls` never lists an unknown as complete. A socket without a
    /// sidecar is found (L) and unknown — never a default (proto 0) session;
    /// a live session whose holder does not answer stays listed AND makes
    /// the listing incomplete. Control: a dead socket alone — stale, the
    /// listing complete.
    #[test]
    fn ls_never_lists_an_unknown_as_complete() {
        let _quiet = super::super::test_quiet::fd_quiet();
        let d = tmp("lsx");
        let (a, b, c) = (
            "a0000000-0000-0000-0000-0000000000aa",
            "b0000000-0000-0000-0000-0000000000bb",
            "c0000000-0000-0000-0000-0000000000cc",
        );
        drop(std::os::unix::net::UnixListener::bind(d.join(format!("{b}.sock"))).unwrap());
        let listing = |d: &Path| {
            let mut out = Vec::new();
            ls_at(d, &mut out);
            String::from_utf8(out).unwrap()
        };
        let ctl0 = listing(&d);
        assert!(ctl0.contains(&format!(r#""id":"{b}""#)) && ctl0.contains(r#""stale":true"#), "control: a dead socket is stale: {ctl0}");
        assert!(!ctl0.contains("incomplete"), "control: complete: {ctl0}");
        let _la = hang_up_listener(&d, a);
        let _lc = hang_up_listener(&d, c);
        std::fs::write(d.join(format!("{c}.json")), format!(r#"{{"pid":1,"proto":{PROTO}}}"#)).unwrap();
        let out = listing(&d);
        let last: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
        let why = last["incomplete"].as_str().unwrap_or_else(|| panic!("the listing must end incomplete: {out}"));
        assert!(why.contains(a), "a socket without a sidecar makes it incomplete: {why}");
        assert!(why.contains(c), "an unanswering holder makes it incomplete: {why}");
        assert!(out.contains(&format!(r#""id":"{a}""#)) && !out.contains(r#""proto":0"#), "found through its socket, never a default session: {out}");
        assert!(out.contains(r#""unreachable":true"#), "the unanswering session stays listed: {out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// J11: a runtime directory that cannot be read is an incomplete
    /// enumeration — never an empty list.
    #[test]
    fn an_unreadable_runtime_dir_is_incomplete_not_empty() {
        let d = std::env::temp_dir().join(format!("pulse-ls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a0000000-0000-0000-0000-000000000001.json"), b"{}").unwrap();
        let (ids, inc) = scan_ids(&d);
        assert_eq!((ids.len(), inc.len()), (1, 0), "premise: a readable dir lists completely");
        // Not a directory at all (what a read_dir error looks like to us,
        // whoever runs the test — root reads a mode-000 dir).
        let f = d.join("not-a-dir");
        std::fs::write(&f, b"x").unwrap();
        let (ids, inc) = scan_ids(&f);
        assert!(ids.is_empty() && !inc.is_empty(), "an unreadable runtime dir is incomplete: {inc:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

