//! Review round 16, section A (holder side).
//!
//! A1 (Neon 1 F1, Astra 2a): `ls` and gc see a creation that has only its
//! reservation (`<id>.lock`). The listing of the paused fixture is checked
//! against a GOLDEN file the daemon's test feeds into its own decision
//! (`src/daemon/r16_a_tests.rs`: `persist::listed_sid` / `end_incarnation`).
//! A2 (Astra 2b): a failed sidecar publication — no READY, no fallback.
//! A3 (Neon 1 F5, Neon 2 N15-3): an uncheckable socket is UNCERTAIN at both
//! of `spawn_holder`'s checks.
//! A4 (Astra 7a): a skewed attach (through `cmd_attach`) hands the other
//! build a NON-creating attach, and only a build that advertises it.
//! A5 (Astra 10) is pinned in `holder.rs` (`r16_query_tests`), `engine.rs`
//! and `replies.rs`.
//! A6 (Neon 2 N15-4, Astra 11a): `own_build_from` with the build root
//! already failed, under a symlinked home.
//! A7 (Astra 11b): one monotonic handshake deadline — a trickling holder
//! (tty and pipe lanes), an interrupted connect.
//!
//! Barriers, not sleeps: a paused holder writes its pid before it stops; a
//! contested reservation is witnessed (`attach::TEST_RESERVATION_BUSY`); a
//! holder's log line witnesses what it did. The trickling holder's pace IS
//! the scenario (partial progress across time); its byte counter witnesses
//! that progress was made before the deadline.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pulse_hold::verbs;
use pulse_hold::wire::{self, pipe as pf, C2H, H2C};

use super::attach::{self, attach_tty, AttachArgs, AuthWaits, SpawnError, NO_SHELL_RC};
use super::sys::{self, OwnBuild};
use super::{ctl, holder};

const ID: &str = "c1600000-0000-0000-0000-00000000000a";
const NONCE: &str = "3a4b5c6d";
const NO_SUCH_CMD: &str = "/nonexistent/r16-a-fallback-must-not-run";
const LONG: Duration = Duration::from_secs(60);
const SECRET: [u8; 32] = [0x6b; 32];
const STAY: [&str; 3] = ["/bin/sh", "-c", "exec sleep 600"];
/// The listing of a creation paused before its bind (`<ID>.lock` held,
/// nothing else) — the daemon's test feeds THIS text to its decision.
const GOLDEN_CREATING: &str = include_str!("../../testdata/r16a-ls-creating.jsonl");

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

/// The child test process running `name` with `env` (stdin null): its exit
/// status. In the child (`R16A_CHILD` = `name`) returns None: run the body.
fn child_status(name: &str, env: &[(&str, String)]) -> Option<std::process::ExitStatus> {
    if std::env::var("R16A_CHILD").as_deref() == Ok(name) {
        return None;
    }
    let full = format!("unix::r16_a_tests::{name}");
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args([full.as_str(), "--exact", "--test-threads=1", "--nocapture"]).env("R16A_CHILD", name).env_remove("PULSE_HOLD_REEXEC").stdin(std::process::Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = super::test_quiet::spawning(|| c.spawn()).unwrap();
    let t0 = Instant::now();
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            return Some(st);
        }
        if t0.elapsed() > Duration::from_secs(150) {
            let _ = child.kill();
            panic!("{name}: the child test timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `child_status`, the child required to succeed. True in the child.
fn in_child(name: &str, env: &[(&str, String)]) -> bool {
    match child_status(name, env) {
        None => true,
        Some(st) => {
            assert!(st.success(), "{name}: the child test failed ({st})");
            false
        }
    }
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("r16a-{}-{tag}", std::process::id()));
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

fn paused_pid(file: &Path) -> i32 {
    until(&format!("the paused pid in {}", file.display()), Duration::from_secs(30), || std::fs::read_to_string(file).is_ok_and(|s| !s.trim().is_empty()));
    std::fs::read_to_string(file).unwrap().trim().parse().unwrap()
}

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

fn sidecar_json(run: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(run.join(format!("{ID}.json"))).ok()?).ok()
}

fn ls_of(run: &Path) -> String {
    let mut out = Vec::new();
    ctl::ls_at(run, &mut out);
    String::from_utf8(out).unwrap()
}

fn lines(s: &str) -> Vec<String> {
    s.lines().map(|l| l.trim_end_matches('\r').to_string()).filter(|l| !l.is_empty()).collect()
}

fn credential(secret: &[u8; 32]) -> Vec<u8> {
    let mut l = verbs::secret_line(secret, "cafe").trim_end_matches('\r').as_bytes().to_vec();
    l.extend_from_slice(verbs::SECRET_INERT_TRAILER);
    l
}

/// One attach (tty lane) with `secret`'s credential typed: its exit code.
fn attach_with(run: &Path, a: &AttachArgs, secret: &[u8; 32], handshake: Duration) -> i32 {
    attach_out(run, a, secret, handshake).0
}

/// `attach_with`, and what the attach wrote to its terminal (its `hauth`,
/// its notes).
fn attach_out(run: &Path, a: &AttachArgs, secret: &[u8; 32], handshake: Duration) -> (i32, Vec<u8>) {
    let mut p = [0i32; 2];
    // SAFETY: two fds for a fresh pipe.
    assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
    // SAFETY: both fds are fresh and owned from here on.
    let (rd, mut wr) = unsafe { (File::from_raw_fd(p[0]), File::from_raw_fd(p[1])) };
    wr.write_all(&credential(secret)).unwrap();
    let mut out = Vec::new();
    let waits = AuthWaits { ask: LONG, ack: LONG, trailer: LONG, spawn: LONG, handshake };
    let code = attach_tty(a, Ok(run.to_path_buf()), rd.as_raw_fd(), &mut out, NONCE, waits);
    drop(wr);
    (code, out)
}

/// A listener at `path` whose backlog is FULL (listen backlog 0, filled):
/// a connect to it waits — a wedged holder. Returned with its fillers.
fn wedged_listener(path: &Path) -> (File, Vec<UnixStream>) {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: a fresh socket, owned by the File from here on.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(fd >= 0);
    // SAFETY: as above.
    let owner = unsafe { File::from_raw_fd(fd) };
    // SAFETY: plain old data, zeroed.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, b) in addr.sun_path.iter_mut().zip(path.as_os_str().as_bytes()) {
        *d = *b as libc::c_char;
    }
    let len = (std::mem::size_of::<libc::sa_family_t>() + path.as_os_str().len() + 1) as libc::socklen_t;
    // SAFETY: a sockaddr_un of the given length; our socket.
    assert_eq!(unsafe { libc::bind(fd, &addr as *const libc::sockaddr_un as *const libc::sockaddr, len) }, 0);
    // SAFETY: our bound socket.
    assert_eq!(unsafe { libc::listen(fd, 0) }, 0);
    let mut fillers = Vec::new();
    loop {
        // SAFETY: a fresh non-blocking socket per filler.
        let c = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
        assert!(c >= 0);
        // SAFETY: as above.
        let s = unsafe { UnixStream::from_raw_fd(c) };
        // SAFETY: as above.
        if unsafe { libc::connect(c, &addr as *const libc::sockaddr_un as *const libc::sockaddr, len) } != 0 {
            assert_eq!(sys::errno().raw_os_error(), Some(libc::EAGAIN), "the backlog fills up");
            break;
        }
        fillers.push(s);
        assert!(fillers.len() < 64, "premise: a backlog of 0 fills");
    }
    (owner, fillers)
}

// ---------------------------------------------------------------- A1

/// Neon 1 F1 / Astra 2a: a creation paused after its holder forked the
/// shell, before the bind — only `<ID>.lock` exists, held. `ls` lists the
/// id `unknown` and the listing INCOMPLETE — exactly the golden text the
/// daemon's test feeds into its End decision (`listed_sid`: not absent).
/// gc meets the held reservation (witnessed) and removes nothing. R15
/// listed nothing at all (a complete, empty listing: "absent", no kill).
/// Continued, the session comes up.
#[test]
fn a_creation_before_bind_is_listed_unknown_and_kept_by_gc() {
    const NAME: &str = "a_creation_before_bind_is_listed_unknown_and_kept_by_gc";
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into())]) {
        return;
    }
    let base = scratch("lsbind");
    let (root, rt) = (base.join("run"), base.join("rt"));
    let run = root.join("m1");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::create_dir_all(&rt).unwrap();
    let pidf = base.join("held.pid");
    pause_at("forked", pidf.clone());
    let first = attach::spawn_holder(&run, &args(&STAY, true), 80, 24, SECRET, Duration::from_millis(1500));
    no_hook();
    let pid = paused_pid(&pidf);
    let _reap = Reap(pid);
    assert!(matches!(first, Err(SpawnError::Uncertain(_))), "premise: the creation is under way: {first:?}");
    let names: Vec<String> = std::fs::read_dir(&run).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, vec![format!("{ID}.lock")], "premise: only the creation reservation exists");
    let ls = ls_of(&run);
    assert_eq!(lines(&ls), lines(GOLDEN_CREATING), "the listing of a creation before its bind (the daemon's golden)");
    let lock = run.join(format!("{ID}.lock"));
    let ino = std::fs::metadata(&lock).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).ok();
    let witness = base.join("gc-busy");
    witness_busy_into(witness.clone());
    let _ = ctl::gc_at(&root, &run, &rt, None);
    no_hook();
    assert!(witness.exists(), "witness: gc reached the creation's reservation");
    assert_eq!(std::fs::metadata(&lock).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).ok(), ino, "gc removed nothing of it");
    // SAFETY: the paused holder this test started.
    unsafe { libc::kill(pid, libc::SIGCONT) };
    until("the continued holder's sidecar", Duration::from_secs(30), || sidecar_json(&run).is_some_and(|s| s["pid"].as_i64() == Some(pid as i64)));
    assert!(live(&run), "the session the listing must not have called absent is up");
    let ls = ls_of(&run);
    assert!(!ls.contains("\"incomplete\""), "up and published: a complete listing: {ls}");
    let inst = sidecar_json(&run).unwrap()["inst"].as_str().unwrap().to_string();
    assert_eq!(ctl::kill_at(&run, ID, Some(&inst)).1, 0);
    let _ = std::fs::remove_dir_all(&base);
}

/// The other side of A1: a reservation LEFT BEHIND (its creation ended
/// before a holder bound; nobody holds it, no sidecar, no socket) is not a
/// session — `ls` omits it (a complete, empty listing) and sweeps it; gc
/// sweeps one too. Control: while it is held, it is listed unknown.
#[test]
fn a_leftover_reservation_is_swept_not_listed() {
    let _quiet = super::test_quiet::fd_quiet();
    let base = scratch("leftover");
    let (root, rt) = (base.join("run"), base.join("rt"));
    let run = root.join("m1");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::create_dir_all(&rt).unwrap();
    let lock = run.join(format!("{ID}.lock"));
    let held = match attach::reserve_creation(&run, ID, Duration::ZERO) {
        Ok(fd) => fd,
        Err(_) => panic!("premise: a free reservation is taken"),
    };
    assert_eq!(lines(&ls_of(&run)), lines(GOLDEN_CREATING), "control: a HELD reservation is a creation under way");
    // SAFETY: our reservation (released as it closes).
    unsafe { libc::close(held) };
    assert!(lock.exists(), "premise: the reservation's file is left behind");
    assert_eq!(ls_of(&run), "", "a leftover reservation is not a session: a complete, empty listing");
    assert!(!lock.exists(), "and it is swept (under the reservation)");
    std::fs::write(&lock, "").unwrap();
    let _ = ctl::gc_at(&root, &run, &rt, None);
    assert!(!lock.exists(), "gc sweeps one too");
    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------- A2

/// Astra 2b: the sidecar's publication FAILS (here: its temporary's name is
/// taken by a directory, then its own name is — the write and the rename
/// each fail). The holder says no READY: its creator reports UNCERTAIN (it
/// saw "starting") and — through the tty lane — runs no fallback shell
/// (`NO_SHELL_RC`, not the 127 of a fallback exec). The holder retired what
/// it started under its reservation: its shell is gone, its socket is gone,
/// the reservation is free. R15 ignored the error and said READY: a running
/// session with no (or another holder's) identity.
#[test]
fn a_failed_publication_says_no_ready_and_retires_its_session() {
    const NAME: &str = "a_failed_publication_says_no_ready_and_retires_its_session";
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into())]) {
        return;
    }
    for blocker in [format!("{ID}.json.tmp"), format!("{ID}.json")] {
        let run = scratch("publish");
        std::fs::create_dir_all(run.join(&blocker)).unwrap();
        let shellpid = run.join("shell.pid");
        let cmd = format!("echo $$ > {}; exec sleep 600", shellpid.display());
        let r = attach::spawn_holder(&run, &args(&["/bin/sh", "-c", &cmd], true), 80, 24, SECRET, LONG);
        assert!(matches!(&r, Err(SpawnError::Uncertain(w)) if w.contains("started")), "{blocker}: no READY — uncertain, never up: {r:?}");
        assert!(log_of(&run).contains("could not be published"), "{blocker}: witness: the publication was attempted and failed: {}", log_of(&run));
        until("the shell's pid", Duration::from_secs(30), || std::fs::read_to_string(&shellpid).is_ok_and(|s| !s.trim().is_empty()));
        let shell: i64 = std::fs::read_to_string(&shellpid).unwrap().trim().parse().unwrap();
        until("the unannounced shell's end", Duration::from_secs(30), || sys::proven_gone(shell));
        assert!(!run.join(format!("{ID}.sock")).exists(), "{blocker}: its socket is retired");
        assert!(!live(&run));
        let free = attach::reserve_creation(&run, ID, Duration::ZERO);
        assert!(free.is_ok(), "{blocker}: the reservation was released after the retirement");
        // SAFETY: our reservation.
        unsafe { libc::close(free.unwrap_or(-1)) };
        // Through the tty lane: no fallback shell after the failure.
        let code = attach_with(&run, &args(&[NO_SUCH_CMD], true), &SECRET, LONG);
        assert_eq!(code, NO_SHELL_RC, "{blocker}: no second (fallback) shell");
        let _ = std::fs::remove_dir_all(&run);
    }
}

// ---------------------------------------------------------------- A3

/// Neon 1 F5 / Neon 2 N15-3: `spawn_holder`'s socket checks. (1) Under the
/// reservation the session's socket cannot be judged (a wedged listener:
/// its backlog full, the bounded connect times out): UNCERTAIN, nothing
/// forked. (2) The check said stale, the holder it forked met an endpoint it
/// could not judge (bound meanwhile by another party, wedged) and ended
/// before its first word: the post-check cannot judge it either — UNCERTAIN.
/// R15 said `NotStarted` at both, and the tty lane ran the fallback shell
/// beside a session that may be live.
#[test]
fn an_uncheckable_socket_is_uncertain_at_both_checks() {
    const NAME: &str = "an_uncheckable_socket_is_uncertain_at_both_checks";
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into())]) {
        return;
    }
    // (1)
    let run = scratch("unk1");
    let sock = run.join(format!("{ID}.sock"));
    let (_l, _f) = wedged_listener(&sock);
    let r = attach::spawn_holder(&run, &args(&STAY, true), 80, 24, SECRET, Duration::from_millis(3000));
    // (Decided at the FIRST check — under the reservation, before any fork
    // — not only by the post-check that follows a `NotStarted`.)
    assert!(matches!(&r, Err(SpawnError::Uncertain(w)) if w.contains("could not be checked") && !w.contains("afterwards")), "(1): {r:?}");
    assert!(!run.join(format!("{ID}.log")).exists(), "(1): no holder was started");
    let _ = std::fs::remove_dir_all(&run);
    // (2)
    let run = scratch("unk2");
    let sock = run.join(format!("{ID}.sock"));
    let (at_begin, wedged) = (run.join("at-begin"), run.join("wedged"));
    let (ab, wd) = (at_begin.clone(), wedged.clone());
    holder::TEST_HOLDER_POINT.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |what: &str| {
            if what == "begin" {
                let _ = std::fs::write(&ab, "");
                let t0 = Instant::now();
                while !wd.exists() && t0.elapsed() < Duration::from_secs(30) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }))
    });
    let (s2, ab2, wd2) = (sock.clone(), at_begin.clone(), wedged.clone());
    let other = std::thread::spawn(move || {
        let t0 = Instant::now();
        while !ab2.exists() {
            assert!(t0.elapsed() < Duration::from_secs(30), "the holder never reached its first point");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Another party binds the id's socket — and is wedged.
        let w = wedged_listener(&s2);
        std::fs::write(&wd2, "").unwrap();
        w
    });
    let r = attach::spawn_holder(&run, &args(&STAY, true), 80, 24, SECRET, Duration::from_secs(20));
    no_hook();
    let _w = other.join().unwrap();
    assert!(at_begin.exists() && wedged.exists(), "witness: the forked holder met the other party's endpoint");
    assert!(matches!(&r, Err(SpawnError::Uncertain(w)) if w.contains("could not be checked afterwards")), "(2): {r:?}");
    let _ = std::fs::remove_dir_all(&run);
}

// ---------------------------------------------------------------- A4

/// A fake installed build under `~/.pulse/rt` (`PULSE_HOME` set): its
/// `version` advertises `caps` (when given); every invocation is recorded.
/// `attach` with `--create` among its options does what an R14 build did on
/// a refused bridge — runs the command after `--` (the fallback); without
/// it, ends `NO_SHELL_RC`. Its full sha.
fn fake_skewed_build(dir: &Path, caps: Option<&str>) -> String {
    let caps = caps.map(|c| format!(" caps {c}")).unwrap_or_default();
    let body = format!(
        "#!/bin/sh\necho \"$*\" >> \"{log}\"\ncase \"$1\" in\nversion) echo \"pulse-hold 0.0.1 proto 1 build 000000000000{caps}\"; exit 0;;\nattach) create=; for a in \"$@\"; do [ \"$a\" = -- ] && break; [ \"$a\" = --create ] && create=1; done\n  if [ -n \"$create\" ]; then while [ $# -gt 0 ] && [ \"$1\" != -- ]; do shift; done; shift; exec \"$@\"; fi; exit 8;;\nesac\nexit 42\n",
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

/// The child of `a_skewed_attach_never_hands_on_create`: a live session of
/// the fake build (`R16A_CAPS`) under `ID`, then the production
/// `cmd_attach` with Pulse's own (creating) arguments.
#[test]
fn skewed_attach_child_r16() {
    if std::env::var("R16A_CHILD").as_deref() != Ok("skewed_attach_child_r16") {
        return;
    }
    let d = PathBuf::from(std::env::var("R16A_DIR").unwrap());
    let caps = std::env::var("R16A_CAPS").ok().filter(|c| !c.is_empty());
    let run = sys::run_dir().unwrap();
    let _l = UnixListener::bind(run.join(format!("{ID}.sock"))).unwrap();
    let build = fake_skewed_build(&d, caps.as_deref());
    let side = serde_json::json!({ "pid": std::process::id(), "proto": pulse_hold::PROTO, "inst": "aa11", "build": build, "boot": sys::boot_id().unwrap_or_default() });
    std::fs::write(run.join(format!("{ID}.json")), side.to_string()).unwrap();
    let marker = d.join("fallback.sh");
    script(&marker, &format!("#!/bin/sh\necho ran > \"{}\"\nexit 0\n", d.join("FALLBACK-RAN").display()));
    let argv: Vec<String> = ["--id", ID, "--create", "--reap-days", "14", "--", marker.to_str().unwrap(), "--create"].iter().map(|s| s.to_string()).collect();
    std::process::exit(attach::cmd_attach(&argv));
}

/// Astra 7a: Pulse's (creating) attach to a session a DIFFERENT build runs,
/// through the production `cmd_attach` → `maybe_reexec`:
///  - a build that advertises `attach-only` (or R15's `kill-inst`) is
///    handed a NON-creating attach: `--create` dropped from the options
///    (kept in the command after `--`); here it ends `NO_SHELL_RC` and its
///    fallback never runs. R15 handed it the original argv: the old build's
///    refused bridge ran the fallback — the session token's rc again.
///  - a build that advertises neither is handed nothing: the connection
///    ends here (`NO_SHELL_RC`), its rc removed; the build was only asked
///    its `version`.
#[test]
fn a_skewed_attach_never_hands_on_create() {
    for (caps, handed) in [(Some(attach::ATTACH_ONLY_CAP), true), (Some(ctl::QUALIFIED_KILL_CAP), true), (None, false)] {
        let d = scratch("skew");
        std::fs::create_dir_all(d.join("home")).unwrap();
        let rc = d.join("rc");
        std::fs::write(&rc, "the session token's rc").unwrap();
        let env = [
            ("PULSE_HOME", d.join("home").display().to_string()),
            ("R16A_DIR", d.display().to_string()),
            ("R16A_CAPS", caps.unwrap_or("").to_string()),
            ("TC_RC", rc.display().to_string()),
        ];
        let st = child_status("skewed_attach_child_r16", &env).unwrap();
        let argv = std::fs::read_to_string(d.join("other-build.argv")).unwrap_or_default();
        let lines: Vec<&str> = argv.lines().collect();
        assert_eq!(st.code(), Some(NO_SHELL_RC), "{caps:?}: attach-only, no shell: {argv}");
        assert!(!d.join("FALLBACK-RAN").exists(), "{caps:?}: the fallback never ran: {argv}");
        assert_eq!(lines.first(), Some(&"version"), "{caps:?}: the other build was asked first: {argv}");
        if handed {
            let attach_line = lines.get(1).copied().unwrap_or("");
            assert!(attach_line.starts_with(&format!("attach --id {ID} --reap-days 14 -- ")), "{caps:?}: handed a NON-creating attach: {argv}");
            assert!(attach_line.ends_with("fallback.sh --create"), "{caps:?}: the command after `--` untouched: {argv}");
        } else {
            assert_eq!(lines.len(), 1, "no cap: nothing handed over: {argv}");
            assert!(!rc.exists(), "no cap: the rc is removed (nothing will source it)");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// `attach_only_args` (pure): `--create` leaves the options only.
#[test]
fn attach_only_args_drop_create_from_the_options_only() {
    let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(attach::attach_only_args(&v(&["--pipe", "--id", "x", "--create", "--since", "a:1", "--", "bash", "--create"])), v(&["--pipe", "--id", "x", "--since", "a:1", "--", "bash", "--create"]));
    assert_eq!(attach::attach_only_args(&v(&["--id", "x", "--create"])), v(&["--id", "x"]));
}

// ---------------------------------------------------------------- A6

/// Neon 2 N15-4 / Astra 11a: the PUBLIC decision with the build root
/// already failed (no `PULSE_HOME`, an older wrapper), the home reached
/// through a symlink (`<base>/home -> <base>/var/home`) and its `.pulse`
/// not resolvable: an executable whose PHYSICAL path lies under it is
/// `Unheld`, never `NotABuild` (R15 compared it with the logical path
/// twice). Controls: `.pulse` resolving — physical under it is held back
/// (`Unheld`), outside is standalone; nothing resolving — outside is unknown.
#[test]
fn own_build_from_a_failed_root_under_a_symlinked_home() {
    let base = scratch("ownfrom");
    std::fs::create_dir_all(base.join("var/home")).unwrap();
    std::os::unix::fs::symlink(base.join("var/home"), base.join("home")).unwrap();
    let home = || Ok(base.join("home"));
    let failed = || Err(std::io::Error::other("the build root could not be validated"));
    let image = Path::new("/proc/self/exe");
    let physical = base.join("var/home/.pulse/rt/abcdefabcdef/pulse-hold");
    let outside = base.join("elsewhere/pulse-hold");
    assert!(std::fs::canonicalize(base.join("home/.pulse")).is_err(), "premise: `.pulse` does not resolve");
    assert!(matches!(sys::own_build_from(Ok(physical.clone()), failed(), home(), image), OwnBuild::Unheld(_)), "physical, `.pulse` unresolvable: unheld");
    assert!(matches!(sys::own_build_from(Ok(outside.clone()), failed(), home(), image), OwnBuild::Unheld(_)), "nothing resolves: nothing is proven");
    std::fs::create_dir_all(base.join("var/home/.pulse")).unwrap();
    assert!(matches!(sys::own_build_from(Ok(physical), failed(), home(), image), OwnBuild::Unheld(_)), "control: under the resolved `.pulse`");
    assert!(matches!(sys::own_build_from(Ok(outside), failed(), home(), image), OwnBuild::NotABuild), "control: positively outside");
    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------- A7

/// A fake holder at `sock` that takes ONE connection, reads its request
/// and then TRICKLES a valid first frame (`Output`) one byte per `step`.
/// Returns (the bytes sent so far, the frame's length, a stop flag, the
/// thread).
type Trickle = (Arc<AtomicUsize>, usize, Arc<AtomicBool>, std::thread::JoinHandle<()>);

fn trickling_holder(sock: &Path, step: Duration) -> Trickle {
    let l = UnixListener::bind(sock).unwrap();
    let frame = wire::encode(&H2C::Output(b"the session's screen, slowly".to_vec())).unwrap();
    let total = frame.len();
    let (sent, stop) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let (s2, st2) = (sent.clone(), stop.clone());
    let t = std::thread::spawn(move || {
        let Ok((mut c, _)) = l.accept() else { return };
        let _ = wire::read_frame::<C2H>(&mut c);
        for b in frame {
            if st2.load(Ordering::SeqCst) || c.write_all(&[b]).is_err() {
                return;
            }
            s2.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(step);
        }
        while !st2.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    (sent, total, stop, t)
}

/// Astra 11b, tty lane: a holder that answers the attach request one byte
/// per 300 ms (each read makes progress well within the 900 ms bound). The
/// attach ends at its ONE deadline — `NO_SHELL_RC`, uncertain, no shell —
/// with the frame still incomplete (witness: bytes WERE received before the
/// deadline). R15's per-call socket timeout restarted with every byte: the
/// attach went on for the whole frame (and attached).
#[test]
fn a_trickling_holder_cannot_stretch_the_handshake() {
    const NAME: &str = "a_trickling_holder_cannot_stretch_the_handshake";
    if !in_child(NAME, &[]) {
        return;
    }
    let run = scratch("trickle");
    let (sent, total, stop, t) = trickling_holder(&run.join(format!("{ID}.sock")), Duration::from_millis(300));
    let t0 = Instant::now();
    let code = attach_with(&run, &args(&[NO_SUCH_CMD], false), &SECRET, Duration::from_millis(900));
    let (took, got) = (t0.elapsed(), sent.load(Ordering::SeqCst));
    stop.store(true, Ordering::SeqCst);
    let _ = t.join();
    assert!(got >= 2, "witness: the holder made progress before the deadline ({got} of {total} bytes)");
    assert!(got < total, "the attach ended before the frame was complete ({got} of {total})");
    assert_eq!(code, NO_SHELL_RC, "uncertain: no shell");
    assert!(took < Duration::from_millis(2500), "one deadline: {took:?}");
    let _ = std::fs::remove_dir_all(&run);
}

/// Astra 11b, pipe lane (the production `pipe::run`, its stdout a file, its
/// HELLO on stdin): the same trickling holder — the lane REFUSES at its one
/// deadline ("did not answer in time", exit 5) with the frame incomplete.
#[test]
fn the_pipe_lane_keeps_one_handshake_deadline() {
    const NAME: &str = "the_pipe_lane_keeps_one_handshake_deadline";
    if std::env::var("R16A_CHILD").as_deref() == Ok(NAME) {
        let run = PathBuf::from(std::env::var("R16A_RUN").unwrap());
        let out = File::create(run.join("pipe.out")).unwrap();
        // SAFETY: the lane's stdout is this file from here on.
        unsafe { libc::dup2(out.as_raw_fd(), 1) };
        let mut a = args(&[NO_SUCH_CMD], false);
        a.pipe = true;
        std::process::exit(super::pipe::run_with(&run, a, Duration::from_millis(900)));
    }
    let run = scratch("pipe");
    let (sent, total, stop, t) = trickling_holder(&run.join(format!("{ID}.sock")), Duration::from_millis(300));
    let hello = pf::PipeHello { secret: pulse_hold::hex(&SECRET), cols: 80, rows: 24, term: "xterm-256color".into(), htok: "beef".into() };
    let full = format!("unix::r16_a_tests::{NAME}");
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args([full.as_str(), "--exact", "--test-threads=1", "--nocapture"])
        .env("R16A_CHILD", NAME)
        .env("R16A_RUN", &run)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null());
    let mut child = super::test_quiet::spawning(|| c.spawn()).unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&pf::frame(pf::HELLO, serde_json::to_string(&hello).unwrap().as_bytes())).unwrap();
    let t0 = Instant::now();
    let st = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(t0.elapsed() < Duration::from_secs(60), "the pipe lane never ended");
        std::thread::sleep(Duration::from_millis(20));
    };
    let (took, got) = (t0.elapsed(), sent.load(Ordering::SeqCst));
    drop(stdin);
    stop.store(true, Ordering::SeqCst);
    let _ = t.join();
    let mut bytes = Vec::new();
    File::open(run.join("pipe.out")).unwrap().read_to_end(&mut bytes).unwrap();
    let mut dec = pf::Decoder::default();
    dec.push(&bytes);
    let mut frames = Vec::new();
    while let Ok(Some(f)) = dec.pop() {
        frames.push(f);
    }
    assert!(got >= 2, "witness: progress before the deadline ({got} of {total})");
    assert!(got < total, "ended before the frame was complete ({got} of {total})");
    assert_eq!(st.code(), Some(5), "refused: {frames:?}");
    assert!(
        frames.iter().any(|(k, p)| *k == pf::REFUSED && String::from_utf8_lossy(p).contains("did not answer in time")),
        "refused at the deadline: {frames:?}"
    );
    assert!(!frames.iter().any(|(k, _)| *k == pf::OUTPUT), "never attached: {frames:?}");
    assert!(took < Duration::from_millis(3500), "one deadline: {took:?}");
    let _ = std::fs::remove_dir_all(&run);
}

static ALARMS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count_alarm(_: libc::c_int) {
    ALARMS.fetch_add(1, Ordering::SeqCst);
}

/// Astra 11b, the connect: a wedged holder (its backlog full) and a signal
/// every 100 ms interrupting the connecting thread (`EINTR`, as any
/// signal-handling process sees). The bounded connect ends at its ONE
/// deadline while the interruptions go on (witness: several arrived). R15
/// retried each interrupted connect with the full limit again: it waited for
/// as long as the signals kept coming.
#[test]
fn an_interrupted_connect_keeps_its_deadline() {
    const NAME: &str = "an_interrupted_connect_keeps_its_deadline";
    if !in_child(NAME, &[]) {
        return;
    }
    let run = scratch("eintr");
    let sock = run.join(format!("{ID}.sock"));
    let (_l, _f) = wedged_listener(&sock);
    // SAFETY: a handler that only counts; no SA_RESTART (the interrupted
    // call returns EINTR, as in any process that handles signals).
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = count_alarm as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(libc::SIGALRM, &sa, std::ptr::null_mut()), 0);
    }
    // SAFETY: this thread's id (it stays alive until the interrupter ends).
    // (Carried as an integer: musl's `pthread_t` is a pointer.)
    let me = unsafe { libc::pthread_self() } as usize;
    let stop = Arc::new(AtomicBool::new(false));
    let st2 = stop.clone();
    let interrupter = std::thread::spawn(move || {
        let t0 = Instant::now();
        while !st2.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(8) {
            // SAFETY: the connecting thread (joined after this ends).
            unsafe { libc::pthread_kill(me as libc::pthread_t, libc::SIGALRM) };
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let t0 = Instant::now();
    let r = attach::connect_bounded(&sock, Duration::from_millis(700));
    let took = t0.elapsed();
    let alarms = ALARMS.load(Ordering::SeqCst);
    stop.store(true, Ordering::SeqCst);
    let _ = interrupter.join();
    assert!(r.is_err(), "a wedged holder never takes the connection");
    assert!(alarms >= 3, "witness: the connect was interrupted repeatedly ({alarms})");
    assert!(took < Duration::from_millis(2000), "the deadline held through the interruptions: {took:?}");
    assert_ne!(ctl::connect_verdict(&r.map(|_| ())), ctl::Liveness::Stale, "and the verdict is never 'gone'");
    let _ = std::fs::remove_dir_all(&run);
}

// ---------------------------------------------------------------- A10

/// A10 (r16-b's Astra 4 contract), tty lane: an ATTACH-ONLY attach (no
/// `--create`: Pulse's lane for a session id it already knows).
///  - no session under the id, PROVEN under its reservation: the attach
///    says so in-band (`hnote` {"kind":"absent"} stamped with its nonce) and
///    exits `ATTACH_ABSENT_RC` — nothing started, its rc removed;
///  - a creation of that id under way (the reservation held): not proven —
///    `NO_SHELL_RC`, no note (R15 answered 3 either way, unproven);
///  - control: the session there, it attaches (the holder logs the attach).
#[test]
fn an_attach_only_attach_says_absent_only_when_proven() {
    const NAME: &str = "an_attach_only_attach_says_absent_only_when_proven";
    let rc_dir = std::env::temp_dir().join(format!("r16a-rc-{}", std::process::id()));
    let rc = rc_dir.join("rc");
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into()), ("TC_RC", rc.display().to_string())]) {
        let _ = std::fs::remove_dir_all(&rc_dir);
        return;
    }
    let rc = PathBuf::from(std::env::var("TC_RC").unwrap());
    std::fs::create_dir_all(rc.parent().unwrap()).unwrap();
    let note = verbs::osc(NONCE, verbs::HNOTE, &serde_json::json!({ "kind": verbs::NOTE_ABSENT, "text": format!("no session {ID} on this host") }).to_string());
    let has = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
    let run = scratch("absent");
    std::fs::write(&rc, "the session token's rc").unwrap();
    let (code, out) = attach_out(&run, &args(&[NO_SUCH_CMD], false), &SECRET, LONG);
    assert_eq!(code, verbs::ATTACH_ABSENT_RC, "proven absent: the distinct exit");
    assert!(has(&out, &note), "and the in-band word, stamped with the nonce: {:?}", String::from_utf8_lossy(&out));
    assert!(!rc.exists(), "its rc removed");
    assert!(!run.join(format!("{ID}.log")).exists() && !run.join(format!("{ID}.sock")).exists(), "nothing started");
    // A creation under way: not proven.
    std::fs::write(&rc, "the session token's rc").unwrap();
    let held = match attach::reserve_creation(&run, ID, Duration::ZERO) {
        Ok(fd) => fd,
        Err(_) => panic!("premise: the reservation is taken"),
    };
    let (code, out) = attach_out(&run, &args(&[NO_SUCH_CMD], false), &SECRET, LONG);
    // SAFETY: our reservation.
    unsafe { libc::close(held) };
    assert_eq!(code, NO_SHELL_RC, "a holder may be starting: uncertain, never absent");
    assert!(!has(&out, b";hnote;"), "no absent word");
    assert!(!rc.exists());
    // Control: the session there — attached.
    let r = attach::spawn_holder(&run, &args(&STAY, true), 80, 24, SECRET, LONG);
    assert!(matches!(r, Ok(true)), "premise: {r:?}");
    until("its sidecar", Duration::from_secs(30), || sidecar_json(&run).is_some());
    let sc = sidecar_json(&run).unwrap();
    let (pid, inst) = (sc["pid"].as_i64().unwrap() as i32, sc["inst"].as_str().unwrap().to_string());
    let _reap = Reap(pid);
    let (code, _) = attach_out(&run, &args(&[NO_SUCH_CMD], false), &SECRET, LONG);
    assert!(log_of(&run).contains("attach #"), "control: attached ({code})");
    assert_ne!(code, verbs::ATTACH_ABSENT_RC);
    assert_eq!(ctl::kill_at(&run, ID, Some(&inst)).1, 0);
    let _ = std::fs::remove_dir_all(&run);
}

/// A10, pipe lane (the production `pipe::run`): an attach-only pipe attach
/// to an id with no session REFUSES with `"absent":true` and exits
/// `ATTACH_ABSENT_RC`; nothing is started.
#[test]
fn the_pipe_lane_says_absent_only_when_proven() {
    const NAME: &str = "the_pipe_lane_says_absent_only_when_proven";
    if std::env::var("R16A_CHILD").as_deref() == Ok(NAME) {
        let run = PathBuf::from(std::env::var("R16A_RUN").unwrap());
        let out = File::create(run.join("pipe.out")).unwrap();
        // SAFETY: the lane's stdout is this file from here on.
        unsafe { libc::dup2(out.as_raw_fd(), 1) };
        let mut a = args(&[NO_SUCH_CMD], false);
        a.pipe = true;
        std::process::exit(super::pipe::run_with(&run, a, Duration::from_millis(900)));
    }
    let run = scratch("pipeabsent");
    let hello = pf::PipeHello { secret: pulse_hold::hex(&SECRET), cols: 80, rows: 24, term: "xterm-256color".into(), htok: "beef".into() };
    let full = format!("unix::r16_a_tests::{NAME}");
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args([full.as_str(), "--exact", "--test-threads=1", "--nocapture"]).env("R16A_CHILD", NAME).env("R16A_RUN", &run).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null());
    let mut child = super::test_quiet::spawning(|| c.spawn()).unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&pf::frame(pf::HELLO, serde_json::to_string(&hello).unwrap().as_bytes())).unwrap();
    let t0 = Instant::now();
    let st = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(t0.elapsed() < Duration::from_secs(60), "the pipe lane never ended");
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(stdin);
    let mut bytes = Vec::new();
    File::open(run.join("pipe.out")).unwrap().read_to_end(&mut bytes).unwrap();
    let mut dec = pf::Decoder::default();
    dec.push(&bytes);
    let mut frames = Vec::new();
    while let Ok(Some(f)) = dec.pop() {
        frames.push(f);
    }
    assert_eq!(st.code(), Some(verbs::ATTACH_ABSENT_RC), "{frames:?}");
    let refused: Vec<serde_json::Value> = frames.iter().filter(|(k, _)| *k == pf::REFUSED).filter_map(|(_, p)| serde_json::from_slice(p).ok()).collect();
    assert!(refused.len() == 1 && refused[0]["absent"].as_bool() == Some(true), "REFUSED, absent: {refused:?}");
    assert!(!run.join(format!("{ID}.log")).exists() && !run.join(format!("{ID}.sock")).exists(), "nothing started");
    let _ = std::fs::remove_dir_all(&run);
}
