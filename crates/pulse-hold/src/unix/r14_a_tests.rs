//! Review round 14, section A (holder side).
//!
//! A1 (Astra 1, Neon 1 R13-1/R13-4, Neon 2 F2): the systemd scope route is
//! driven through the PRODUCTION exec: `spawn_holder` → `start_in_scope` →
//! `execvp("systemd-run", …)`, where `systemd-run` is a local stand-in (first
//! on `PATH`) that really execs the holder argv it receives, with the fds it
//! inherited. The holder binary in that argv is the attach's HELD build
//! (`AttachArgs::bin`), here a wrapper that re-enters this test binary as
//! `ctl::cmd_hold` (`scope_hold_entry`) — the real `__hold` path, reading
//! the real `--secret-fd`.
//!
//! A2 (Astra 2): the creation reservation (`attach::reserve_creation`) goes
//! with the holder until its socket is bound: a second creating attach
//! issued while the first holder is paused (before `SIGCONT`) starts
//! nothing — on the double-fork route and on the scope route.
//!
//! A3 (Astra 3b): an installed holder that cannot hold its build starts no
//! shell; only a positively standalone binary is exempt.
//!
//! A5 (Astra 5, with r14-b): `kill --inst` ends only the instance it names.
//!
//! Barriers: a paused holder writes its pid before it stops; the second
//! creator's arrival at the contested lock is witnessed
//! (`attach::TEST_RESERVATION_BUSY`); the stand-in records each exec. The
//! only waits are bounded condition polls (pid files, sockets, logs).

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pulse_hold::verbs;
use pulse_hold::wire::{C2H, H2C};

use super::attach::{self, attach_tty, AttachArgs, AuthWaits, SpawnError, NO_SHELL_RC};
use super::r10_a_tests::{age, build, layout, no_point};
use super::sys::{self, OwnBuild};
use super::{ctl, holder, logind};

const ID: &str = "c1400000-0000-0000-0000-00000000000a";
const NONCE: &str = "1a2b3c4d";
const NO_SUCH_CMD: &str = "/nonexistent/r14-a-fallback-must-not-run";
const LONG: Duration = Duration::from_secs(60);
const SECRET: [u8; 32] = [0x5a; 32];

fn pipe() -> (File, File) {
    let mut p = [0i32; 2];
    // SAFETY: two fds for a fresh pipe.
    assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
    // SAFETY: both fds are fresh and owned from here on.
    unsafe { (File::from_raw_fd(p[0]), File::from_raw_fd(p[1])) }
}

fn args(cmd: &[&str]) -> AttachArgs {
    AttachArgs {
        id: ID.into(),
        create: true,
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

/// A shell that stays until the session is ended.
const STAY: [&str; 3] = ["/bin/sh", "-c", "exec sleep 600"];

fn until(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A holder process this test started: never outlives the test.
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
/// child (`R14A_CHILD` = `name`) it returns true: run the body.
fn in_child(name: &str, env: &[(&str, String)]) -> bool {
    if std::env::var("R14A_CHILD").as_deref() == Ok(name) {
        return true;
    }
    let full = format!("unix::r14_a_tests::{name}");
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args([full.as_str(), "--exact", "--test-threads=1", "--nocapture"]).env("R14A_CHILD", name).stdin(std::process::Stdio::null());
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
    let d = std::env::temp_dir().join(format!("r14a-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

fn script(p: &Path, body: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The scope rig in `d`: `bin/systemd-run` — a stand-in that records its
/// argv (one line per exec), skips its own options up to `--` and EXECS the
/// rest, as `systemd-run --scope` does — and `build/pulse-hold`, the held
/// build's "binary": it re-enters this test binary as `__hold`
/// (`scope_hold_entry`), the fds it was handed still open. `home/` is the
/// runtime root (`PULSE_HOME`).
fn scope_rig(tag: &str) -> PathBuf {
    let d = scratch(tag);
    script(
        &d.join("bin/systemd-run"),
        "#!/bin/sh\necho \"$*\" >> \"$R14A_DIR/systemd-run.argv\"\nwhile [ $# -gt 0 ]; do a=$1; shift; [ \"$a\" = -- ] && break; done\nexec \"$@\"\n",
    );
    script(
        &d.join("build/pulse-hold"),
        "#!/bin/sh\n[ \"$1\" = __hold ] || exit 99\nshift\nR14A_HOLD_ARGS=$(printf '%s\\037' \"$@\")\nexport R14A_HOLD_ARGS\nR14A_CHILD=scope_hold_entry\nexport R14A_CHILD\nexec \"$R14A_TESTBIN\" unix::r14_a_tests::scope_hold_entry --exact --test-threads=1 --nocapture\n",
    );
    std::fs::create_dir_all(d.join("home")).unwrap();
    d
}

fn scope_env(d: &Path, extra: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    let mut v = vec![
        ("PATH", format!("{}:{}", d.join("bin").display(), std::env::var("PATH").unwrap_or_default())),
        ("PULSE_HOME", d.join("home").display().to_string()),
        ("R14A_DIR", d.display().to_string()),
        ("R14A_TESTBIN", std::env::current_exe().unwrap().display().to_string()),
    ];
    v.extend(extra.iter().map(|(k, val)| (*k, val.to_string())));
    v
}

/// The `__hold` a scoped holder runs (exec'd through the stand-in and the
/// wrapper above): `ctl::cmd_hold` with the argv it was given. Outside that
/// exec it does nothing.
#[test]
fn scope_hold_entry() {
    if std::env::var("R14A_CHILD").as_deref() != Ok("scope_hold_entry") {
        return;
    }
    let all = std::env::var("R14A_HOLD_ARGS").unwrap_or_default();
    let mut args: Vec<String> = all.split('\x1f').map(str::to_string).collect();
    if args.last().is_some_and(|a| a.is_empty()) {
        args.pop();
    }
    if let (Ok(point), Ok(dir)) = (std::env::var("R14A_HOLD_PAUSE"), std::env::var("R14A_DIR")) {
        let pidf = PathBuf::from(dir).join("held.pid");
        holder::TEST_HOLDER_POINT.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |what: &str| {
                if what == point {
                    let _ = std::fs::write(&pidf, std::process::id().to_string());
                    // SAFETY: stops this (holder) process until SIGCONT.
                    unsafe { libc::raise(libc::SIGSTOP) };
                }
            }))
        });
    }
    std::process::exit(ctl::cmd_hold(&args));
}

fn sidecar(run: &Path) -> Option<ctl::Sidecar> {
    ctl::sidecar(run, ID)
}

fn scope_on() {
    logind::TEST_VERDICT.with(|t| *t.borrow_mut() = Some(logind::Verdict { verdict: "linger".into(), use_scope: true }));
}

fn live(run: &Path) -> bool {
    UnixStream::connect(run.join(format!("{ID}.sock"))).is_ok()
}

// ---------------------------------------------------------------- A1

/// Astra 1 / Neon 1 R13-1 and R13-4: a scoped holder is exec'd through
/// systemd-run as the HELD build's binary and reads the session secret from
/// the `--secret-fd` it inherited. R13 closed that fd on exec (the holder
/// ended unread, the session fell back unscoped: `persist 'scope-failed'`)
/// and exec'd `current_exe()` (after a reinstall: a deleted image).
#[test]
fn a_scoped_holder_is_execd_as_its_build_and_reads_its_secret() {
    const NAME: &str = "a_scoped_holder_is_execd_as_its_build_and_reads_its_secret";
    if std::env::var("R14A_CHILD").as_deref() != Ok(NAME) {
        let d = scope_rig("scope");
        in_child(NAME, &scope_env(&d, &[]));
        let _ = std::fs::remove_dir_all(&d);
        return;
    }
    let d = PathBuf::from(std::env::var("R14A_DIR").unwrap());
    scope_on();
    let run = sys::run_dir().unwrap();
    let mut a = args(&STAY);
    a.bin = Some(d.join("build/pulse-hold"));
    let r = attach::spawn_holder(&run, &a, 80, 24, SECRET, LONG);
    until("the holder's sidecar", Duration::from_secs(30), || sidecar(&run).is_some());
    let sc = sidecar(&run).unwrap();
    let _reap = Reap(sc.pid as i32);
    assert!(matches!(r, Ok(true)), "the scoped holder came up: {r:?}");
    let argv = std::fs::read_to_string(d.join("systemd-run.argv")).unwrap_or_default();
    assert_eq!(argv.lines().count(), 1, "systemd-run ran once: {argv}");
    assert!(
        argv.contains(&format!("-- {} __hold", d.join("build/pulse-hold").display())) && argv.contains("--secret-fd") && argv.contains("--lock-fd"),
        "the held build's binary, with its fds: {argv}"
    );
    let logp = run.join(format!("{ID}.log"));
    until("the holder's up line", Duration::from_secs(30), || std::fs::read_to_string(&logp).is_ok_and(|l| l.contains(" up: ")));
    let log = std::fs::read_to_string(&logp).unwrap();
    assert!(log.contains("persist 'linger'"), "the holder that came up is the SCOPED one (not the unscoped fallback): {log}");
    // Its secret is the attach's (read whole from the inherited fd).
    let screen = |s: &[u8]| ctl::ctl(&run, ID, &C2H::Screen { secret: s.to_vec() });
    assert!(matches!(screen(&SECRET), Ok(H2C::Reply(_))), "the attach's secret is the holder's");
    assert!(matches!(screen(&[0u8; 32]), Ok(H2C::Refused(_))), "control: another secret is refused");
    let (line, code) = ctl::kill_at(&run, ID, Some(&sc.inst));
    assert_eq!((line, code), (format!("ended {ID} {}\nkilled {ID}", sc.inst), 0));
    until("the ended session's socket gone", Duration::from_secs(30), || !live(&run));
}

/// Neon 1 R13-4 / Neon 2 F2: the build an attach holds after a REINSTALL
/// (the image was collected between its exec and its hold; `current_exe()`
/// now names `… (deleted)`) is the reinstalled binary — and that is what
/// the attach's arguments carry for the scoped holder's exec.
#[test]
fn a_reinstalled_build_is_what_the_scope_execs() {
    let (base, root, run, rt) = layout("r14bin");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let bytes = b"r14-a image reinstalled".to_vec();
    let name = pulse_hold::sha256_hex(&bytes)[..12].to_string();
    let dir = rt.join(&name);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("pulse-hold");
    std::fs::write(&bin, &bytes).unwrap();
    age(&bin, 200 * 86_400);
    age(&dir, 3600);
    let image_f = File::open(&bin).unwrap();
    let image = PathBuf::from(format!("/proc/self/fd/{}", image_f.as_raw_fd()));
    let _ = ctl::gc_at(&root, &run, &rt, Some(me));
    assert!(!bin.exists(), "premise: the build was collected");
    // `current_exe()` of a collected image.
    let deleted = PathBuf::from(format!("{} (deleted)", bin.display()));
    let own = sys::hold_own_build_at(&deleted, &image, &rt);
    let mut a = args(&STAY);
    let held = attach::own_build_into(&mut a, own).expect("held after the reinstall");
    assert!(bin.exists(), "installed again");
    assert_eq!(a.bin.as_deref(), Some(bin.as_path()), "the scope execs the reinstalled binary, never {}", deleted.display());
    assert_eq!(held.bin, bin);
    drop(held);
    drop(image_f);
    no_point();
    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------- A2

fn credential() -> Vec<u8> {
    let mut l = verbs::secret_line(&[6u8; 32], "cafe").trim_end_matches('\r').as_bytes().to_vec();
    l.extend_from_slice(verbs::SECRET_INERT_TRAILER);
    l
}

/// One creating attach (tty lane) of `NO_SUCH_CMD`: its exit code.
fn create_attach(run: &Path, spawn: Duration) -> i32 {
    let (rd, mut wr) = pipe();
    wr.write_all(&credential()).unwrap();
    let mut out = Vec::new();
    let waits = AuthWaits { ask: LONG, ack: LONG, trailer: LONG, spawn, handshake: super::attach::HANDSHAKE_WAIT };
    let code = attach_tty(&args(&[NO_SUCH_CMD]), Ok(run.to_path_buf()), rd.as_raw_fd(), &mut out, NONCE, waits);
    drop(wr);
    code
}

fn hook_point(point: &'static str, file: PathBuf, pause: bool) {
    holder::TEST_HOLDER_POINT.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |what: &str| {
            if what != point {
                return;
            }
            if pause {
                let _ = std::fs::write(&file, std::process::id().to_string());
                // SAFETY: stops this (holder) process until SIGCONT.
                unsafe { libc::raise(libc::SIGSTOP) };
            } else {
                let _ = std::fs::write(&file, "x");
            }
        }))
    });
}

fn no_hook() {
    holder::TEST_HOLDER_POINT.with(|h| *h.borrow_mut() = None);
    holder::TEST_FORK_FAIL.with(|f| f.set(false));
    sys::TEST_OWN_BUILD.with(|t| *t.borrow_mut() = None);
}

/// A witness that the next creator reached the contested reservation.
fn witness_busy() -> std::rc::Rc<std::cell::Cell<bool>> {
    let hit = std::rc::Rc::new(std::cell::Cell::new(false));
    let h2 = hit.clone();
    attach::TEST_RESERVATION_BUSY.with(|h| *h.borrow_mut() = Some(Box::new(move || h2.set(true))));
    hit
}

/// Astra 2: the first creating attach timed out on a holder paused after
/// forking its shell (rc 8). A SECOND creating attach for the same id,
/// BEFORE that holder is continued, reaches the reservation (witnessed),
/// finds it still held by the paused holder, and starts NOTHING (rc 8, no
/// holder began). R13 released the lock with `LOCK_UN` after the first
/// attach's wait: the second started a second shell. Continued, the first
/// holder comes up — the one shell.
#[test]
fn a_second_creator_never_starts_beside_a_paused_holder() {
    const NAME: &str = "a_second_creator_never_starts_beside_a_paused_holder";
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into())]) {
        return;
    }
    let run = scratch("second");
    let pidf = run.join("first.pid");
    hook_point("forked", pidf.clone(), true);
    let first = create_attach(&run, Duration::from_millis(1500));
    no_hook();
    until("the paused holder's pid", Duration::from_secs(30), || std::fs::read_to_string(&pidf).is_ok_and(|s| !s.is_empty()));
    let pid: i32 = std::fs::read_to_string(&pidf).unwrap().trim().parse().unwrap();
    let _reap = Reap(pid);
    assert_eq!(first, NO_SHELL_RC, "premise: the first attach timed out on its holder");
    let began = run.join("second-began");
    hook_point("begin", began.clone(), false);
    let busy = witness_busy();
    let second = create_attach(&run, Duration::from_millis(500));
    no_hook();
    assert!(busy.get(), "witness: the second creator reached the reservation while the first holder had it");
    assert_eq!(second, NO_SHELL_RC, "a holder may still start the shell: no second shell, no fallback");
    assert!(!began.exists(), "no second holder began");
    // SAFETY: the paused holder this test started.
    unsafe { libc::kill(pid, libc::SIGCONT) };
    // Up (its socket bound — then its shell, `NO_SUCH_CMD`, ends it): the
    // session's one holder was the first one.
    let logp = run.join(format!("{ID}.log"));
    until("the continued holder's up line", Duration::from_secs(30), || std::fs::read_to_string(&logp).is_ok_and(|l| l.contains(" up: ")));
    let log = std::fs::read_to_string(&logp).unwrap();
    assert_eq!(log.matches(" up: ").count(), 1, "one holder came up: {log}");
    assert!(log.contains(&format!(" up: holder pid {pid} ")), "the first one: {log}");
    let _ = std::fs::remove_dir_all(&run);
}

/// Astra 2, the scope route: the reservation crosses systemd-run's exec
/// (`--lock-fd`) to the scoped holder. Paused after its fork, it still holds
/// it after the attach's wait ended: a second creation reaches the lock
/// (witnessed) and starts nothing — systemd-run ran once.
#[test]
fn a_paused_scoped_holder_keeps_the_reservation() {
    const NAME: &str = "a_paused_scoped_holder_keeps_the_reservation";
    if std::env::var("R14A_CHILD").as_deref() != Ok(NAME) {
        let d = scope_rig("scopepause");
        in_child(NAME, &scope_env(&d, &[("R14A_HOLD_PAUSE", "forked")]));
        let _ = std::fs::remove_dir_all(&d);
        return;
    }
    let d = PathBuf::from(std::env::var("R14A_DIR").unwrap());
    scope_on();
    let run = sys::run_dir().unwrap();
    let mut a = args(&STAY);
    a.bin = Some(d.join("build/pulse-hold"));
    let first = attach::spawn_holder(&run, &a, 80, 24, SECRET, Duration::from_millis(1500));
    let pidf = d.join("held.pid");
    until("the paused scoped holder's pid", Duration::from_secs(30), || std::fs::read_to_string(&pidf).is_ok_and(|s| !s.is_empty()));
    let pid: i32 = std::fs::read_to_string(&pidf).unwrap().trim().parse().unwrap();
    let _reap = Reap(pid);
    assert!(matches!(first, Err(SpawnError::Uncertain(_))), "premise: the first creation timed out on its holder: {first:?}");
    let busy = witness_busy();
    let second = attach::spawn_holder(&run, &a, 80, 24, SECRET, Duration::from_millis(500));
    assert!(busy.get(), "witness: the second creation reached the reservation");
    assert!(matches!(&second, Err(SpawnError::Uncertain(w)) if w.contains("another connection")), "{second:?}");
    let argv = std::fs::read_to_string(d.join("systemd-run.argv")).unwrap_or_default();
    assert_eq!(argv.lines().count(), 1, "no second holder was started: {argv}");
    // SAFETY: the paused holder this test started.
    unsafe { libc::kill(pid, libc::SIGCONT) };
    until("the continued holder's socket", Duration::from_secs(30), || live(&run));
    until("its sidecar", Duration::from_secs(30), || sidecar(&run).is_some());
    let sc = sidecar(&run).unwrap();
    assert_eq!(sc.pid, pid as i64);
    let (_, code) = ctl::kill_at(&run, ID, Some(&sc.inst));
    assert_eq!(code, 0);
}

/// Astra 2: a holder's end never unlinks a reservation someone else holds
/// (the next creator would lock a fresh file beside it); the reservation
/// is path-verified. Control: free, the same cleanup removes it.
#[test]
fn a_held_reservation_is_never_unlinked() {
    let _quiet = super::test_quiet::fd_quiet();
    let run = scratch("unlink");
    let lock = run.join(format!("{ID}.lock"));
    let held = match attach::reserve_creation(&run, ID, Duration::ZERO) {
        Ok(fd) => fd,
        Err(_) => panic!("premise: a free reservation is taken"),
    };
    // (R15: the ending holder's own sidecar, its socket gone: its files.)
    let me = std::process::id();
    std::fs::write(run.join(format!("{ID}.json")), format!(r#"{{"pid":{me},"proto":{}}}"#, pulse_hold::PROTO)).unwrap();
    assert_eq!(holder::cleanup(&run, ID, me), holder::Cleanup::Busy);
    assert!(lock.exists(), "a held reservation's file stays");
    assert!(matches!(attach::reserve_creation(&run, ID, Duration::ZERO), Err(attach::Reserve::Busy)), "and still excludes the next creator");
    // SAFETY: our reservation.
    unsafe { libc::close(held) };
    assert_eq!(holder::cleanup(&run, ID, me), holder::Cleanup::Removed);
    assert!(!lock.exists(), "control: free, it is removed");
    let _ = std::fs::remove_dir_all(&run);
}

/// Astra 2 (scope relay): systemd-run is stopped after saying nothing, but
/// ANOTHER process it started still holds the holder's status pipe — the
/// read finds `EAGAIN`, not EOF: nothing is proven. R13 took that for
/// "said nothing" and the caller started a second holder; now the attach is
/// told a holder may be starting (no second one).
#[test]
fn a_silent_scope_with_a_live_writer_is_not_proven_silent() {
    if !in_child("a_silent_scope_with_a_live_writer_is_not_proven_silent", &[]) {
        return;
    }
    let (qr, qw) = pipe();
    let (ar, aw) = pipe();
    let gpid = scratch("relay").join("grand.pid");
    // SAFETY: the stand-in forks a writer that pauses, then pauses itself.
    let g = unsafe { libc::fork() };
    if g == 0 {
        // SAFETY: as above.
        unsafe {
            let w = libc::fork();
            if w == 0 {
                libc::pause();
                libc::_exit(0);
            }
            let _ = std::fs::write(&gpid, w.to_string());
            libc::pause();
            libc::_exit(0);
        }
    }
    drop(qw);
    until("the stand-in's writer", Duration::from_secs(30), || std::fs::read_to_string(&gpid).is_ok_and(|s| !s.is_empty()));
    let w: i32 = std::fs::read_to_string(&gpid).unwrap().trim().parse().unwrap();
    let reap = Reap(w);
    let reported = attach::relay_scope(qr.as_raw_fd(), aw.as_raw_fd(), g, Duration::from_millis(200));
    drop(aw);
    // (The writer holds the attach's pipe too: gone before it is drained.)
    drop(reap);
    let mut relayed = Vec::new();
    let _ = std::io::Read::read_to_end(&mut { ar }, &mut relayed);
    assert!(reported, "not proven silent: no second holder");
    assert_eq!(relayed, vec![holder::STATUS_STARTING], "the attach is told a holder may be starting");
    let _ = std::fs::remove_dir_all(gpid.parent().unwrap());
}

/// Astra 2: a holder replaces its endpoint only on PROOF that nothing
/// answers it. Here another listener is live at the session's socket path
/// (a holder the reservation did not exclude): the holder ends before its
/// first word (nothing started: `NotStarted`) and the live endpoint is
/// still there, still answering. R13 unlinked it unconditionally.
#[test]
fn a_live_endpoint_is_never_unlinked() {
    if !in_child("a_live_endpoint_is_never_unlinked", &[]) {
        return;
    }
    let run = scratch("liveep");
    let sock = run.join(format!("{ID}.sock"));
    let other = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let (rd, wr) = pipe();
    // SAFETY: the child becomes a holder and never returns.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        drop(rd);
        holder::holder_main(holder::HoldArgs {
            id: ID.into(),
            cols: 80,
            rows: 24,
            cmd: vec![NO_SUCH_CMD.into()],
            secret: SECRET,
            reap_days: 0,
            ring_mb: 4,
            persist: String::new(),
            status_fd: wr.as_raw_fd(),
            run: Some(run.clone()),
            lock_fd: -1,
        });
    }
    let _reap = Reap(pid);
    drop(wr);
    let v = attach::await_ready(rd.as_raw_fd(), LONG, false);
    assert!(matches!(v, Err(SpawnError::NotStarted(_))), "nothing started beside a live endpoint: {v:?}");
    let mut st = 0;
    // SAFETY: our own child.
    unsafe { libc::waitpid(pid, &mut st, 0) };
    assert!(UnixStream::connect(&sock).is_ok(), "the live endpoint was not unlinked");
    other.set_nonblocking(true).unwrap();
    assert!(other.accept().is_ok(), "and it is still the one answering");
    let _ = std::fs::remove_dir_all(&run);
}

// ---------------------------------------------------------------- A3

/// Astra 3b: the classification — only an executable whose path resolved
/// and lies outside `~/.pulse` is standalone (`NotABuild`); an unresolvable
/// executable, or a build root that cannot be used for one under `~/.pulse`,
/// is `Unheld` (R13: `NotABuild`, and the holder ran unheld).
#[test]
fn only_a_positively_standalone_binary_is_not_a_build() {
    let base = scratch("classify");
    let home = base.join("home");
    std::fs::create_dir_all(home.join(".pulse/rt")).unwrap();
    let image = Path::new("/proc/self/exe");
    let err = || std::io::Error::other("unresolvable");
    let standalone = base.join("pulse-hold");
    let installed = home.join(".pulse/rt/abcdefabcdef/pulse-hold");
    assert!(matches!(sys::own_build_from(Err(err()), Ok(home.join(".pulse/rt")), Ok(home.clone()), image), OwnBuild::Unheld(_)), "no executable path: unheld");
    assert!(matches!(sys::own_build_from(Ok(installed.clone()), Err(err()), Ok(home.clone()), image), OwnBuild::Unheld(_)), "under ~/.pulse, no usable build root: unheld");
    assert!(matches!(sys::own_build_from(Ok(installed), Err(err()), Err(err()), image), OwnBuild::Unheld(_)), "nothing resolvable: unheld");
    assert!(matches!(sys::own_build_from(Ok(standalone.clone()), Err(err()), Ok(home.clone()), image), OwnBuild::NotABuild), "positively outside: standalone");
    assert!(matches!(sys::own_build_from(Ok(standalone), Ok(home.join(".pulse/rt")), Ok(home), image), OwnBuild::NotABuild), "control");
    let _ = std::fs::remove_dir_all(&base);
}

/// Astra 3b: a holder whose own build is `Unheld` starts NO shell — it ends
/// before its first word ("starting" never written: the marker), so its
/// attach falls back, proven (127). R13 went on unheld. Control: a
/// standalone holder (`NotABuild`) does start one.
#[test]
fn an_unheld_installed_holder_starts_no_shell() {
    const NAME: &str = "an_unheld_installed_holder_starts_no_shell";
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into())]) {
        return;
    }
    let run = scratch("unheld");
    let marker = run.join("starting");
    sys::TEST_OWN_BUILD.with(|t| *t.borrow_mut() = Some(Box::new(|| OwnBuild::Unheld("collected, not installed again".into()))));
    hook_point("starting", marker.clone(), false);
    let t0 = Instant::now();
    let code = create_attach(&run, LONG);
    no_hook();
    assert_eq!(code, 127, "proven, nothing started: the plain shell");
    assert!(!marker.exists(), "the unheld holder never reached its shell's fork");
    assert!(t0.elapsed() < Duration::from_secs(30), "proven at once: {:?}", t0.elapsed());
    // Control: standalone — it starts (its shell's fork fails: 127 again,
    // but past "starting").
    sys::TEST_OWN_BUILD.with(|t| *t.borrow_mut() = Some(Box::new(|| OwnBuild::NotABuild)));
    hook_point("starting", marker.clone(), false);
    holder::TEST_FORK_FAIL.with(|f| f.set(true));
    let code = create_attach(&run, LONG);
    no_hook();
    assert_eq!(code, 127);
    assert!(marker.exists(), "control: a standalone holder starts");
    let _ = std::fs::remove_dir_all(&run);
}

// ---------------------------------------------------------------- A5

/// Astra 5 (with r14-b's B2): `kill --inst` is checked BY THE HOLDER: an
/// instance that is not the one running is refused — `replaced <id>
/// <running>`, exit 5, the session untouched; the running instance is ended
/// and named (`ended <id> <inst>` + `killed <id>`).
#[test]
fn a_kill_ends_only_the_instance_it_names() {
    const NAME: &str = "a_kill_ends_only_the_instance_it_names";
    if !in_child(NAME, &[("PULSE_HOLD_NO_LOGIND", "1".into())]) {
        return;
    }
    let run = scratch("kill");
    let r = attach::spawn_holder(&run, &args(&STAY), 80, 24, SECRET, LONG);
    assert!(matches!(r, Ok(true)), "{r:?}");
    until("the sidecar", Duration::from_secs(30), || sidecar(&run).is_some());
    let sc = sidecar(&run).unwrap();
    let _reap = Reap(sc.pid as i32);
    let other = if sc.inst == "0123456789ab" { "ba9876543210" } else { "0123456789ab" };
    assert_eq!(ctl::kill_at(&run, ID, Some(other)), (format!("replaced {ID} {}", sc.inst), ctl::KILL_REPLACED_RC));
    assert!(live(&run), "the running instance was not ended");
    assert!(!sys::proven_gone(sc.pid), "its holder runs on");
    assert_eq!(ctl::kill_at(&run, ID, Some(&sc.inst)), (format!("ended {ID} {}\nkilled {ID}", sc.inst), 0));
    until("the ended session's socket gone", Duration::from_secs(30), || !live(&run));
    assert_eq!(ctl::kill_at(&run, ID, Some(&sc.inst)), (format!("absent {ID}"), 0), "gone: absent");
    let _ = std::fs::remove_dir_all(&run);
}

/// Astra 5: a session run by ANOTHER build (which may not know the check)
/// is compared against its sidecar's instance before anything is handed
/// over: a mismatch is `replaced`, nothing re-executed or ended.
#[test]
fn a_skewed_session_of_another_instance_is_not_handed_a_kill() {
    let run = scratch("skew");
    let _l = std::os::unix::net::UnixListener::bind(run.join(format!("{ID}.sock"))).unwrap();
    let side = serde_json::json!({ "pid": std::process::id(), "proto": pulse_hold::PROTO, "inst": "aa11", "build": "0".repeat(64), "boot": sys::boot_id().unwrap_or_default() });
    std::fs::write(run.join(format!("{ID}.json")), side.to_string()).unwrap();
    assert_eq!(ctl::kill_at(&run, ID, Some("bb22")), (format!("replaced {ID} aa11"), ctl::KILL_REPLACED_RC));
    let _ = std::fs::remove_dir_all(&run);
}

/// The holder's answers, as the CLI reports them (pure).
#[test]
fn kill_answers_name_the_instance() {
    let id = ID;
    assert_eq!(ctl::kill_answer(id, Ok(H2C::Reply("ok 0a1b".into()))), (format!("ended {id} 0a1b\nkilled {id}"), 0));
    assert_eq!(ctl::kill_answer(id, Ok(H2C::Refused("inst 0a1b".into()))), (format!("replaced {id} 0a1b"), 5));
    assert_eq!(ctl::kill_answer(id, Ok(H2C::Reply("ok".into()))).1, 3, "an older holder's bare ok names nothing");
    assert_eq!(ctl::kill_answer(id, Ok(H2C::Refused("session secret mismatch".into()))).1, 3);
    assert_eq!(ctl::kill_answer(id, Err("gone".into())).1, 3);
}
