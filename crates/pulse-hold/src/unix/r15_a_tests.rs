//! Review round 15, section A (holder side).
//!
//! A1 (query retirement) is pinned in `holder.rs` (`r15_query_tests`: the
//! holder's private state, driven through its production input and Phase-4
//! paths) and `replies.rs` (the classification).
//!
//! A2 (Neon 2 R14-1, Neon 1 F3, Astra 3): the creation reservation against
//! every lifecycle caller — End before bind, gc before the sidecar is
//! published, an ENDING holder against the creator replacing it.
//! A3 (Astra 4): the scope relay dying before its holder's first word.
//! A4 (Astra 6, live leg): a refused bridge to an existing holder.
//! A5 (Astra 5): a qualified kill is never handed to a build that does not
//! advertise the check.
//! A6 (Neon 1 F4): a build root that does not resolve under a symlinked home.
//! A10 (Opus B R14-2): a wedged (stopped) holder's handshake is bounded.
//!
//! Barriers, not sleeps: a paused holder writes its pid before it stops;
//! a contested reservation is witnessed (`attach::TEST_RESERVATION_BUSY`,
//! in the contender's own process: a file it writes); a holder's log line
//! witnesses what it did. The only waits are bounded condition polls.

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pulse_hold::verbs;
use pulse_hold::wire::{self, AttachReq, C2H, H2C};

use super::attach::{self, attach_tty, AttachArgs, AuthWaits, SpawnError, NO_SHELL_RC};
use super::sys::{self, OwnBuild};
use super::{ctl, holder, logind};

const ID: &str = "c1500000-0000-0000-0000-00000000000a";
const NONCE: &str = "2a3b4c5d";
const NO_SUCH_CMD: &str = "/nonexistent/r15-a-fallback-must-not-run";
const LONG: Duration = Duration::from_secs(60);
const SECRET: [u8; 32] = [0x5a; 32];
/// A shell that stays until the session is ended.
const STAY: [&str; 3] = ["/bin/sh", "-c", "exec sleep 600"];

fn pipe() -> (File, File) {
    let mut p = [0i32; 2];
    // SAFETY: two fds for a fresh pipe.
    assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
    // SAFETY: both fds are fresh and owned from here on.
    unsafe { (File::from_raw_fd(p[0]), File::from_raw_fd(p[1])) }
}

fn args(cmd: &[&str], create: bool) -> AttachArgs {
    AttachArgs {
        id: ID.into(),
        create,
        since: None,
        size: Some((80, 24)),
        reap_days: 14,
        ring_mb: 8,
        pipe: false,
        cmd: cmd.iter().map(|s| s.to_string()).collect(),
        build_unheld: None,
        bin: None,
    }
}

fn until(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A process this test started: never outlives the test.
struct Reap(i32);
impl Drop for Reap {
    fn drop(&mut self) {
        if self.0 > 0 {
            // SAFETY: a process this test started (its pid from its own file
            // or sidecar).
            unsafe {
                libc::kill(self.0, libc::SIGCONT);
                libc::kill(self.0, libc::SIGKILL);
            }
        }
    }
}

/// Run this test's body in a child test process of its own (one test
/// thread, nothing else running at its forks), with `env` added. In the
/// child (`R15A_CHILD` = `name`) it returns true: run the body.
fn in_child(name: &str, env: &[(&str, String)]) -> bool {
    if std::env::var("R15A_CHILD").as_deref() == Ok(name) {
        return true;
    }
    let full = format!("unix::r15_a_tests::{name}");
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args([full.as_str(), "--exact", "--test-threads=1", "--nocapture"]).env("R15A_CHILD", name).stdin(std::process::Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = super::test_quiet::spawning(|| c.spawn()).unwrap();
    let t0 = Instant::now();
    let st = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if t0.elapsed() > Duration::from_secs(150) {
            let _ = child.kill();
            panic!("{name}: the child test timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(st.success(), "{name}: the child test failed ({st})");
    false
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("r15a-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

fn script(p: &Path, body: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// At holder point `point` (in the holder process that inherits it), write
/// its pid to `file` and stop until SIGCONT.
fn pause_at(point: &'static str, file: PathBuf) {
    holder::TEST_HOLDER_POINT.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |what: &str| {
            if what == point {
                let _ = std::fs::write(&file, std::process::id().to_string());
                // SAFETY: stops this (holder) process until SIGCONT.
                unsafe { libc::raise(libc::SIGSTOP) };
            }
        }))
    });
}

fn no_hook() {
    holder::TEST_HOLDER_POINT.with(|h| *h.borrow_mut() = None);
    attach::TEST_RESERVATION_BUSY.with(|h| *h.borrow_mut() = None);
}

/// The pid a paused process wrote to `file`.
fn paused_pid(file: &Path) -> i32 {
    until(&format!("the paused pid in {}", file.display()), Duration::from_secs(30), || std::fs::read_to_string(file).is_ok_and(|s| !s.trim().is_empty()));
    std::fs::read_to_string(file).unwrap().trim().parse().unwrap()
}

/// A witness that the next `reserve_creation` IN THIS THREAD (or in a
/// process forked from it) found the reservation held: it writes `file`.
fn witness_busy_into(file: PathBuf) {
    attach::TEST_RESERVATION_BUSY.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || {
            let _ = std::fs::write(&file, "busy");
        }))
    });
}

fn live(run: &Path) -> bool {
    UnixStream::connect(run.join(format!("{ID}.sock"))).is_ok()
}

fn log_of(run: &Path) -> String {
    std::fs::read_to_string(run.join(format!("{ID}.log"))).unwrap_or_default()
}

/// The session's sidecar, raw (`child` is not in `ctl::Sidecar`).
fn sidecar_json(run: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(run.join(format!("{ID}.json"))).ok()?).ok()
}

/// A holder this test started on the double-fork route: (holder pid, its
/// instance, its shell's pid).
fn start_holder(run: &Path) -> (i32, String, i32) {
    let r = attach::spawn_holder(run, &args(&STAY, true), 80, 24, SECRET, LONG);
    assert!(matches!(r, Ok(true)), "premise: the holder came up: {r:?}");
    until("its sidecar", Duration::from_secs(30), || sidecar_json(run).is_some());
    let sc = sidecar_json(run).unwrap();
    (sc["pid"].as_i64().unwrap() as i32, sc["inst"].as_str().unwrap().to_string(), sc["child"].as_i64().unwrap() as i32)
}

fn credential(secret: &[u8; 32]) -> Vec<u8> {
    let mut l = verbs::secret_line(secret, "cafe").trim_end_matches('\r').as_bytes().to_vec();
    l.extend_from_slice(verbs::SECRET_INERT_TRAILER);
    l
}

/// One attach (tty lane) with `secret`'s credential typed: its exit code.
fn attach_with(run: &Path, a: &AttachArgs, secret: &[u8; 32], handshake: Duration) -> i32 {
    let (rd, mut wr) = pipe();
    wr.write_all(&credential(secret)).unwrap();
    let mut out = Vec::new();
    let waits = AuthWaits { ask: LONG, ack: LONG, trailer: LONG, spawn: LONG, handshake };
    let code = attach_tty(a, Ok(run.to_path_buf()), rd.as_raw_fd(), &mut out, NONCE, waits);
    drop(wr);
    code
}

// ---------------------------------------------------------------- A2

/// Astra 3: End before bind. A creator's holder is paused after forking its
/// shell, before binding — it holds the creation reservation. End (`kill
/// --inst`, and an unqualified kill) reaches the reservation (witnessed)
/// and answers UNCERTAIN — never `absent`; `ls` lists the id `unknown`, the
/// listing incomplete. R14 said `absent` (no socket, no sidecar) and the
/// session came up right after. Continued, it does.
#[test]
fn end_before_bind_is_uncertain() {
    const NAME: &str = "end_before_bind_is_uncertain";
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into())]) {
        return;
    }
    let run = scratch("endbind");
    let pidf = run.join("held.pid");
    pause_at("forked", pidf.clone());
    let first = attach::spawn_holder(&run, &args(&STAY, true), 80, 24, SECRET, Duration::from_millis(1500));
    no_hook();
    let pid = paused_pid(&pidf);
    let _reap = Reap(pid);
    assert!(matches!(first, Err(SpawnError::Uncertain(_))), "premise: the creation is under way: {first:?}");
    assert!(!run.join(format!("{ID}.sock")).exists(), "premise: not bound yet");
    for expect in [Some("0123456789ab"), None] {
        let witness = run.join("kill-busy");
        let _ = std::fs::remove_file(&witness);
        witness_busy_into(witness.clone());
        let (line, code) = ctl::kill_at(&run, ID, expect);
        no_hook();
        assert!(witness.exists(), "witness: the kill reached the reservation while the creator held it");
        assert!(!line.starts_with("absent") && code != 0, "End before bind is uncertain, never absent: {line} ({code})");
    }
    let mut ls = Vec::new();
    ctl::ls_at(&run, &mut ls);
    let ls = String::from_utf8(ls).unwrap();
    assert!(!ls.contains("\"stale\""), "never listed stale while it is being created: {ls}");
    // R16 (A1, Neon 1 F1 / Astra 2a): and LISTED — `unknown`, the listing
    // incomplete. R15's assertion above held on an EMPTY listing (the id had
    // only its lock), which Pulse read as a complete absence.
    assert!(ls.contains(&format!("{{\"id\":\"{ID}\",\"unknown\":true}}")), "the id being created is listed unknown: {ls:?}");
    assert!(ls.lines().any(|l| l.starts_with("{\"incomplete\":") && l.contains(ID)), "and the listing says it is incomplete: {ls:?}");
    // SAFETY: the paused holder this test started.
    unsafe { libc::kill(pid, libc::SIGCONT) };
    until("the continued holder's sidecar", Duration::from_secs(30), || sidecar_json(&run).is_some_and(|s| s["pid"].as_i64() == Some(pid as i64)));
    assert!(live(&run), "the session the End would have called absent is up");
    let inst = sidecar_json(&run).unwrap()["inst"].as_str().unwrap().to_string();
    assert_eq!(ctl::kill_at(&run, ID, Some(&inst)).1, 0);
    let _ = std::fs::remove_dir_all(&run);
}

/// Astra 3 / Neon 2 R14-1 (7): gc before the sidecar is published. An
/// earlier instance's leftovers are there (a sidecar of ANOTHER BOOT, its
/// agent link); the new holder has bound its socket and is paused before
/// publishing its sidecar. gc reaches the reservation (witnessed: the
/// holder still holds it — R15 publishes BEFORE releasing) and removes
/// nothing; the live socket is never judged by the old boot's sidecar. A
/// kill meanwhile is uncertain. Continued: the sidecar names the new holder.
#[test]
fn gc_before_sidecar_publication_removes_nothing() {
    const NAME: &str = "gc_before_sidecar_publication_removes_nothing";
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into())]) {
        return;
    }
    let run = scratch("gcpub");
    let old = serde_json::json!({ "pid": 1, "proto": pulse_hold::PROTO, "inst": "0ld0ld0ld0ld", "build": sys::self_sha(), "boot": "an-earlier-boot" });
    std::fs::write(run.join(format!("{ID}.json")), old.to_string()).unwrap();
    std::os::unix::fs::symlink("/nonexistent/old-agent", run.join(format!("{ID}.agent"))).unwrap();
    let pidf = run.join("held.pid");
    pause_at("publish", pidf.clone());
    let first = attach::spawn_holder(&run, &args(&STAY, true), 80, 24, SECRET, Duration::from_millis(1500));
    no_hook();
    let pid = paused_pid(&pidf);
    let _reap = Reap(pid);
    assert!(matches!(first, Err(SpawnError::Uncertain(_))), "premise: {first:?}");
    let sock = run.join(format!("{ID}.sock"));
    assert!(live(&run), "premise: the new holder's socket is bound (and answers)");
    let ino = |p: &Path| std::fs::symlink_metadata(p).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).ok();
    let bound = ino(&sock);
    let witness = run.join("gc-busy");
    witness_busy_into(witness.clone());
    assert_eq!(ctl::settle_dead(&run, ID), ctl::Settle::Busy);
    no_hook();
    assert!(witness.exists(), "witness: gc reached the reservation — still the new holder's, unpublished");
    assert_eq!(ino(&sock), bound, "gc removed nothing: the new socket stays");
    let (line, code) = ctl::kill_at(&run, ID, None);
    assert!(!line.starts_with("absent") && code != 0, "a kill meanwhile is uncertain: {line}");
    // SAFETY: the paused holder this test started.
    unsafe { libc::kill(pid, libc::SIGCONT) };
    until("the new holder's sidecar", Duration::from_secs(30), || sidecar_json(&run).is_some_and(|s| s["pid"].as_i64() == Some(pid as i64)));
    // The liveness of a session whose sidecar is of another boot is its
    // socket's (R15): the old sidecar never made the live one "stale".
    assert_eq!(ino(&sock), bound, "the session's socket is the one it bound");
    let inst = sidecar_json(&run).unwrap()["inst"].as_str().unwrap().to_string();
    assert_eq!(ctl::kill_at(&run, ID, Some(&inst)).1, 0);
    let _ = std::fs::remove_dir_all(&run);
}

/// Astra 3: the boot verdict. A sidecar of ANOTHER boot beside a socket
/// that ANSWERS (a holder of this boot, its own sidecar not there yet): the
/// session is live — gc keeps its socket, kill never says absent. R14 read
/// the boot first: stale, unlinked. Control: no socket at all — stale.
#[test]
fn an_old_boot_sidecar_never_outvotes_a_live_socket() {
    let _quiet = super::test_quiet::fd_quiet();
    let run = scratch("oldboot");
    let old = serde_json::json!({ "pid": 1, "proto": pulse_hold::PROTO, "inst": "0ld0ld0ld0ld", "boot": "an-earlier-boot" });
    std::fs::write(run.join(format!("{ID}.json")), old.to_string()).unwrap();
    let l = std::os::unix::net::UnixListener::bind(run.join(format!("{ID}.sock"))).unwrap();
    let sc = ctl::sidecar(&run, ID).unwrap();
    sys::TEST_BOOT.with(|t| *t.borrow_mut() = Some(Some("this-boot".into())));
    assert_eq!(ctl::liveness(&run, ID, &sc), ctl::Liveness::Live, "a socket that answers is live, whatever boot the sidecar names");
    assert_eq!(ctl::settle_dead(&run, ID), ctl::Settle::Kept);
    assert!(run.join(format!("{ID}.sock")).exists(), "gc kept the live socket");
    drop(l);
    std::fs::remove_file(run.join(format!("{ID}.sock"))).unwrap();
    assert_eq!(ctl::liveness(&run, ID, &sc), ctl::Liveness::Stale, "control: no socket");
    sys::TEST_BOOT.with(|t| *t.borrow_mut() = None);
    let _ = std::fs::remove_dir_all(&run);
}

/// Neon 2 R14-1 / Neon 1 F3 / Astra 3: an ENDING holder against the
/// creator replacing it. Holder A's shell ends; A closes its socket and is
/// paused before its cleanup.
///  1. Creator B replaces the (now provably stale) session and is paused
///     after binding, before publishing — holding the reservation. A's
///     cleanup finds it busy (witnessed, in A) and removes NOTHING; B comes
///     up whole. R14 unlinked `sock`, `json`, `agent` on a busy
///     reservation: B's live socket.
///  2. B is fully up (its sidecar, its agent link) when A's cleanup runs:
///     the reservation is free, B's socket answers and the sidecar names B
///     — A removes nothing of B's (A's log says so). R14 removed them all.
///
/// Without A's socket closed first, B is never created (A still answered).
#[test]
fn an_ending_holder_never_removes_its_successors_files() {
    const NAME: &str = "an_ending_holder_never_removes_its_successors_files";
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into())]) {
        return;
    }
    let ino = |p: &Path| std::fs::symlink_metadata(p).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).ok();
    // ---- 1: B holds the reservation (bound, unpublished).
    let run = scratch("succ1");
    let a_pidf = run.join("a.pid");
    let a_busy = run.join("a-busy");
    pause_at("cleanup", a_pidf.clone());
    witness_busy_into(a_busy.clone());
    let (a_pid, _a_inst, a_child) = start_holder(&run);
    no_hook();
    let _reap_a = Reap(a_pid);
    // SAFETY: the shell of the holder this test started: it ends.
    unsafe { libc::kill(a_child, libc::SIGKILL) };
    assert_eq!(paused_pid(&a_pidf), a_pid, "A paused before its cleanup");
    assert!(!live(&run), "A's socket is closed before its cleanup");
    let b_pidf = run.join("b.pid");
    pause_at("publish", b_pidf.clone());
    let b = attach::spawn_holder(&run, &args(&STAY, true), 80, 24, SECRET, Duration::from_millis(1500));
    no_hook();
    let b_pid = paused_pid(&b_pidf);
    let _reap_b = Reap(b_pid);
    assert!(matches!(b, Err(SpawnError::Uncertain(_))), "premise: B is being created: {b:?}");
    let b_sock = ino(&run.join(format!("{ID}.sock")));
    assert!(b_sock.is_some() && live(&run), "premise: B bound the id's socket");
    // SAFETY: the paused holder A: its cleanup runs now, and it ends.
    unsafe { libc::kill(a_pid, libc::SIGCONT) };
    until("A's end", Duration::from_secs(30), || sys::proven_gone(a_pid as i64));
    assert!(a_busy.exists(), "witness: A's cleanup met B's reservation");
    assert!(log_of(&run).contains("cleanup: another party holds the creation reservation"), "{}", log_of(&run));
    assert_eq!(ino(&run.join(format!("{ID}.sock"))), b_sock, "B's socket survives A's end");
    // SAFETY: the paused holder B.
    unsafe { libc::kill(b_pid, libc::SIGCONT) };
    until("B's sidecar", Duration::from_secs(30), || sidecar_json(&run).is_some_and(|s| s["pid"].as_i64() == Some(b_pid as i64)));
    assert!(live(&run));
    let b_inst = sidecar_json(&run).unwrap()["inst"].as_str().unwrap().to_string();
    assert_eq!(ctl::kill_at(&run, ID, Some(&b_inst)).1, 0);
    let _ = std::fs::remove_dir_all(&run);

    // ---- 2: B fully up, with its agent link, when A's cleanup runs.
    let run = scratch("succ2");
    let a_pidf = run.join("a.pid");
    pause_at("cleanup", a_pidf.clone());
    let (a_pid, _a_inst, a_child) = start_holder(&run);
    no_hook();
    let _reap_a = Reap(a_pid);
    // SAFETY: as above.
    unsafe { libc::kill(a_child, libc::SIGKILL) };
    assert_eq!(paused_pid(&a_pidf), a_pid);
    let b = attach::spawn_holder(&run, &args(&STAY, true), 80, 24, SECRET, LONG);
    assert!(matches!(b, Ok(true)), "B is created (A's socket was closed, provably stale): {b:?}");
    until("B's sidecar", Duration::from_secs(30), || sidecar_json(&run).is_some_and(|s| s["pid"].as_i64() != Some(a_pid as i64)));
    let sc = sidecar_json(&run).unwrap();
    let (b_pid, b_inst) = (sc["pid"].as_i64().unwrap() as i32, sc["inst"].as_str().unwrap().to_string());
    let _reap_b = Reap(b_pid);
    // A client attaches to B with an agent: B's agent link.
    let mut c = UnixStream::connect(run.join(format!("{ID}.sock"))).unwrap();
    let req = AttachReq { proto: pulse_hold::PROTO, cols: 80, rows: 24, since: None, htok: "beef".into(), secret: SECRET.to_vec(), agent_sock: Some("/tmp/r15a-agent.sock".into()), peer: String::new(), pipe: false };
    wire::write_frame(&mut c, &C2H::Attach(req)).unwrap();
    assert!(matches!(wire::read_frame::<H2C>(&mut c), Ok(H2C::Output(_))), "attached to B");
    let agent = run.join(format!("{ID}.agent"));
    until("B's agent link", Duration::from_secs(30), || std::fs::read_link(&agent).is_ok());
    let (b_sock, b_json) = (ino(&run.join(format!("{ID}.sock"))), ino(&run.join(format!("{ID}.json"))));
    // SAFETY: the paused holder A.
    unsafe { libc::kill(a_pid, libc::SIGCONT) };
    until("A's end", Duration::from_secs(30), || sys::proven_gone(a_pid as i64));
    assert!(log_of(&run).contains("cleanup: the session's files are another holder's"), "witness: A's cleanup ran: {}", log_of(&run));
    assert_eq!(ino(&run.join(format!("{ID}.sock"))), b_sock, "B's socket survives");
    assert_eq!(ino(&run.join(format!("{ID}.json"))), b_json, "B's sidecar survives");
    assert_eq!(std::fs::read_link(&agent).ok(), Some(PathBuf::from("/tmp/r15a-agent.sock")), "B's agent link survives");
    assert!(live(&run));
    drop(c);
    assert_eq!(ctl::kill_at(&run, ID, Some(&b_inst)).1, 0);
    let _ = std::fs::remove_dir_all(&run);
}

// ---------------------------------------------------------------- A3

/// The scope rig (as R14's): `bin/systemd-run` records its argv and execs
/// the holder argv after `--`; `build/pulse-hold` re-enters this test binary
/// as `__hold` (`scope_hold_entry_r15`).
fn scope_rig(tag: &str) -> PathBuf {
    let d = scratch(tag);
    script(
        &d.join("bin/systemd-run"),
        "#!/bin/sh\necho \"$*\" >> \"$R15A_DIR/systemd-run.argv\"\nwhile [ $# -gt 0 ]; do a=$1; shift; [ \"$a\" = -- ] && break; done\nexec \"$@\"\n",
    );
    script(
        &d.join("build/pulse-hold"),
        "#!/bin/sh\n[ \"$1\" = __hold ] || exit 99\nshift\nR15A_HOLD_ARGS=$(printf '%s\\037' \"$@\")\nexport R15A_HOLD_ARGS\nR15A_CHILD=scope_hold_entry_r15\nexport R15A_CHILD\nexec \"$R15A_TESTBIN\" unix::r15_a_tests::scope_hold_entry_r15 --exact --test-threads=1 --nocapture\n",
    );
    std::fs::create_dir_all(d.join("home")).unwrap();
    d
}

/// The `__hold` a scoped holder runs here. With `R15A_KILL_RELAY`, at its
/// first point ("begin": its secret read, no word said) it KILLS its parent
/// — the scope relay — then records its pid and stops.
#[test]
fn scope_hold_entry_r15() {
    if std::env::var("R15A_CHILD").as_deref() != Ok("scope_hold_entry_r15") {
        return;
    }
    let all = std::env::var("R15A_HOLD_ARGS").unwrap_or_default();
    let mut args: Vec<String> = all.split('\x1f').map(str::to_string).collect();
    if args.last().is_some_and(|a| a.is_empty()) {
        args.pop();
    }
    if std::env::var_os("R15A_KILL_RELAY").is_some() {
        let pidf = PathBuf::from(std::env::var("R15A_DIR").unwrap()).join("held.pid");
        holder::TEST_HOLDER_POINT.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |what: &str| {
                if what == "begin" {
                    // SAFETY: the relay that started this holder (its
                    // parent: systemd-run's stand-in exec'd into it).
                    unsafe { libc::kill(libc::getppid(), libc::SIGKILL) };
                    let _ = std::fs::write(&pidf, std::process::id().to_string());
                    // SAFETY: stops this (holder) process until SIGCONT.
                    unsafe { libc::raise(libc::SIGSTOP) };
                }
            }))
        });
    }
    std::process::exit(ctl::cmd_hold(&args));
}

/// Astra 4: the scope relay dies (here: killed by the scoped holder itself,
/// at its first point — before any word) while that holder lives on,
/// paused. The attach's status pipe closes with no word: on the scope route
/// that is UNCERTAIN (no fallback beside a holder that may start the
/// shell). R14: `NotStarted`, and the attach ran the fallback shell. The
/// holder, continued, does start the session.
#[test]
fn a_dead_scope_relay_is_not_proof_of_silence() {
    const NAME: &str = "a_dead_scope_relay_is_not_proof_of_silence";
    if std::env::var("R15A_CHILD").as_deref() != Ok(NAME) {
        let d = scope_rig("relay");
        let env = vec![
            ("PATH", format!("{}:{}", d.join("bin").display(), std::env::var("PATH").unwrap_or_default())),
            ("PULSE_HOME", d.join("home").display().to_string()),
            ("R15A_DIR", d.display().to_string()),
            ("R15A_TESTBIN", std::env::current_exe().unwrap().display().to_string()),
            ("R15A_KILL_RELAY", "1".to_string()),
        ];
        in_child(NAME, &env);
        let _ = std::fs::remove_dir_all(&d);
        return;
    }
    let d = PathBuf::from(std::env::var("R15A_DIR").unwrap());
    logind::TEST_VERDICT.with(|t| *t.borrow_mut() = Some(logind::Verdict { verdict: "linger".into(), use_scope: true }));
    let run = sys::run_dir().unwrap();
    let mut a = args(&STAY, true);
    a.bin = Some(d.join("build/pulse-hold"));
    let r = attach::spawn_holder(&run, &a, 80, 24, SECRET, Duration::from_millis(3000));
    let pid = paused_pid(&d.join("held.pid"));
    let _reap = Reap(pid);
    assert!(matches!(&r, Err(SpawnError::Uncertain(w)) if w.contains("relay")), "the relay's death proves nothing: {r:?}");
    assert!(!run.join(format!("{ID}.log")).exists() || !log_of(&run).contains(" up: "), "premise: the scoped holder has not started anything yet");
    // SAFETY: the paused scoped holder.
    unsafe { libc::kill(pid, libc::SIGCONT) };
    until("the scoped holder's session", Duration::from_secs(30), || sidecar_json(&run).is_some_and(|s| s["pid"].as_i64() == Some(pid as i64)));
    assert!(live(&run), "the holder a fallback would have run beside is up");
    let inst = sidecar_json(&run).unwrap()["inst"].as_str().unwrap().to_string();
    assert_eq!(ctl::kill_at(&run, ID, Some(&inst)).1, 0);
}

// ---------------------------------------------------------------- A4

/// Astra 6 (live leg): a creating attach whose bridge to an EXISTING holder
/// (not created here) is refused — here: another session secret — runs NO
/// shell: attach-only, `NO_SHELL_RC`, its rc removed (nothing will source
/// it). R14 ran the fallback: the session token's rc a second time (here
/// the fallback command fails to exec: 127).
#[test]
fn a_refused_bridge_to_an_existing_holder_runs_no_shell() {
    const NAME: &str = "a_refused_bridge_to_an_existing_holder_runs_no_shell";
    let rc_dir = std::env::temp_dir().join(format!("r15a-rc-{}", std::process::id()));
    let rc = rc_dir.join("rc");
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into()), ("TC_RC", rc.display().to_string())]) {
        let _ = std::fs::remove_dir_all(&rc_dir);
        return;
    }
    let rc = PathBuf::from(std::env::var("TC_RC").unwrap());
    std::fs::create_dir_all(rc.parent().unwrap()).unwrap();
    std::fs::write(&rc, "the session token's rc").unwrap();
    let run = scratch("refused");
    let (pid, inst, _) = start_holder(&run);
    let _reap = Reap(pid);
    let code = attach_with(&run, &args(&[NO_SUCH_CMD], true), &[6u8; 32], LONG);
    assert!(log_of(&run).contains("attach REFUSED: wrong session secret"), "witness: the existing holder refused the bridge");
    assert_eq!(code, NO_SHELL_RC, "attach-only: no shell beside the existing holder");
    assert!(!rc.exists(), "its rc is removed");
    assert!(live(&run), "the existing session is untouched");
    assert_eq!(ctl::kill_at(&run, ID, Some(&inst)).1, 0);
    let _ = std::fs::remove_dir_all(&run);
}

// ---------------------------------------------------------------- A5

/// A fake installed build under `~/.pulse/rt`: a script whose `version`
/// line advertises `caps` (when given) and that records every invocation.
/// Anything but `version` exits 42 — the build WITHOUT the check: being
/// handed the kill fails the child test — or 0 for the capable one (the
/// control: handed the kill, it ends the child test cleanly). Its full sha.
fn fake_build(dir: &Path, caps: Option<&str>) -> String {
    let rc = if caps.is_some() { 0 } else { 42 };
    let caps = caps.map(|c| format!(" caps {c}")).unwrap_or_default();
    let body = format!(
        "#!/bin/sh\necho \"$*\" >> \"{log}\"\ncase \"$1\" in version) echo \"pulse-hold 0.0.1 proto 1 build 000000000000{caps}\";; *) exit {rc};; esac\n",
        log = dir.join("other-build.argv").display()
    );
    let sha = pulse_hold::sha256_hex(body.as_bytes());
    let b = sys::rt_dir().unwrap().join(&sha[..12]);
    std::fs::create_dir_all(&b).unwrap();
    std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o700)).unwrap();
    script(&b.join("pulse-hold"), &body);
    std::fs::set_permissions(b.join("pulse-hold"), std::fs::Permissions::from_mode(0o700)).unwrap();
    sha
}

/// Astra 5: a qualified kill (`--inst`) of a session run by ANOTHER build is
/// handed over (re-exec) only when that build's `version` advertises
/// `QUALIFIED_KILL_CAP`. Without it: `unsupported`, `KILL_UNSUPPORTED_RC`,
/// nothing handed over (the other build ran `version` only). R14 re-exec'd
/// it (here: exit 42 — the child test fails). Control (last: it replaces
/// this process): a build that advertises it is handed the kill.
#[test]
fn a_qualified_kill_is_never_handed_to_a_build_without_the_check() {
    const NAME: &str = "a_qualified_kill_is_never_handed_to_a_build_without_the_check";
    if std::env::var("R15A_CHILD").as_deref() != Ok(NAME) {
        let d = scratch("caps");
        std::fs::create_dir_all(d.join("home")).unwrap();
        in_child(NAME, &[("PULSE_HOME", d.join("home").display().to_string()), ("R15A_DIR", d.display().to_string())]);
        let argv = std::fs::read_to_string(d.join("other-build.argv")).unwrap_or_default();
        let lines: Vec<&str> = argv.lines().collect();
        assert_eq!(lines.first(), Some(&"version"), "the build without the check was asked its version: {argv}");
        assert_eq!(lines.get(1), Some(&"version"), "nothing else was handed to it; the capable build was asked too: {argv}");
        assert!(lines.get(2).is_some_and(|l| l.contains(NAME)), "control: the capable build was handed the kill (re-exec): {argv}");
        let _ = std::fs::remove_dir_all(&d);
        return;
    }
    let d = PathBuf::from(std::env::var("R15A_DIR").unwrap());
    let run = sys::run_dir().unwrap();
    let _l = std::os::unix::net::UnixListener::bind(run.join(format!("{ID}.sock"))).unwrap();
    let side = |build: &str| serde_json::json!({ "pid": std::process::id(), "proto": pulse_hold::PROTO, "inst": "aa11", "build": build, "boot": sys::boot_id().unwrap_or_default() }).to_string();
    let old = fake_build(&d, None);
    std::fs::write(run.join(format!("{ID}.json")), side(&old)).unwrap();
    let (line, code) = ctl::kill_at(&run, ID, Some("aa11"));
    assert_eq!(code, ctl::KILL_UNSUPPORTED_RC, "{line}");
    assert!(line.starts_with(&format!("unsupported {ID} aa11")), "{line}");
    // (R16, A4: and `attach-only`.)
    assert_eq!(ctl::version_caps(&ctl::version_line()).collect::<Vec<_>>(), vec![ctl::QUALIFIED_KILL_CAP, attach::ATTACH_ONLY_CAP], "this build advertises it");
    let capable = fake_build(&d, Some(&format!("other {}", ctl::QUALIFIED_KILL_CAP)));
    std::fs::write(run.join(format!("{ID}.json")), side(&capable)).unwrap();
    let r = ctl::kill_at(&run, ID, Some("aa11"));
    panic!("control: the capable build should have been exec'd: {r:?}");
}

// ---------------------------------------------------------------- A6

/// Neon 1 F4: the build root does not resolve and the home is reached
/// through a SYMLINK (`<base>/home -> <base>/var/home`): the executable's
/// physical path lies under the home's `.pulse` but not under the logical
/// root — `Unheld`, never `NotABuild` (R14). Control: an executable
/// positively outside — standalone.
#[test]
fn an_unresolvable_root_under_a_symlinked_home_is_unheld() {
    let base = scratch("symhome");
    std::fs::create_dir_all(base.join("var/home/.pulse")).unwrap();
    std::os::unix::fs::symlink(base.join("var/home"), base.join("home")).unwrap();
    let rt = base.join("home/.pulse/rt");
    assert!(std::fs::canonicalize(&rt).is_err(), "premise: the build root does not resolve");
    let exe = base.join("var/home/.pulse/rt/abcdefabcdef/pulse-hold");
    let image = Path::new("/proc/self/exe");
    assert!(matches!(sys::hold_own_build_at(&exe, image, &rt), OwnBuild::Unheld(_)), "an installed path under the physical home is unheld");
    let logical = base.join("home/.pulse/rt/abcdefabcdef/pulse-hold");
    assert!(matches!(sys::hold_own_build_at(&logical, image, &rt), OwnBuild::Unheld(_)));
    let outside = base.join("elsewhere/pulse-hold");
    assert!(matches!(sys::hold_own_build_at(&outside, image, &rt), OwnBuild::NotABuild), "control: positively outside");
    std::fs::remove_dir_all(base.join("var/home/.pulse")).unwrap();
    assert!(matches!(sys::hold_own_build_at(&outside, image, &rt), OwnBuild::Unheld(_)), "nothing resolves: nothing is proven");
    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------- A10

/// Opus B R14-2: a holder that is alive but WEDGED (stopped) never answers
/// an attach request: the attach ends within its handshake bound, UNCERTAIN
/// — `NO_SHELL_RC`, attach-only and creating alike (no fallback shell: 127
/// here), the session not taken for stale. R14 waited forever. Continued,
/// the holder runs on (and logs the requests it was sent: they reached it).
#[test]
fn a_stopped_holders_handshake_is_bounded() {
    const NAME: &str = "a_stopped_holders_handshake_is_bounded";
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into())]) {
        return;
    }
    let run = scratch("stopped");
    let (pid, inst, _) = start_holder(&run);
    let _reap = Reap(pid);
    // SAFETY: the holder this test started.
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    for create in [false, true] {
        let t0 = Instant::now();
        let code = attach_with(&run, &args(&[NO_SUCH_CMD], create), &SECRET, Duration::from_millis(800));
        assert_eq!(code, NO_SHELL_RC, "create={create}: uncertain — no shell");
        assert!(t0.elapsed() < Duration::from_secs(20), "bounded: {:?}", t0.elapsed());
    }
    assert!(run.join(format!("{ID}.sock")).exists() && run.join(format!("{ID}.json")).exists(), "nothing was taken for stale");
    // SAFETY: as above.
    unsafe { libc::kill(pid, libc::SIGCONT) };
    until("the requests reaching the continued holder", Duration::from_secs(30), || log_of(&run).matches("attach #").count() >= 2);
    assert!(live(&run), "it runs on");
    assert_eq!(ctl::kill_at(&run, ID, Some(&inst)).1, 0);
    let _ = std::fs::remove_dir_all(&run);
}
