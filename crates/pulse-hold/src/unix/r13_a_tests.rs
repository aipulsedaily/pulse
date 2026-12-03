//! Review round 13, section A (holder side).
//!
//! A1 (Astra 2): only a VERIFIED non-terminal (`ENOTTY`) advertises the
//! handshake without raw mode; an interrupted inspection is retried, and any
//! other inspection failure fails closed (no `hauth`). Driven through
//! `RawTty::enter` and `attach::attach_tty` on a real pty whose master was
//! closed (the kernel hangs the slave up: its `tcgetattr` fails with EIO).
//!
//! A2 (Astra 3): `spawn_holder` tells a PROVEN start failure (may fall back)
//! from an UNCERTAIN one (a holder that may run the command: no second
//! shell). Driven through `attach_tty` → `spawn_holder` → the forked
//! `holder_main`, paused or ended at named points (`holder::TEST_HOLDER_POINT`).
//! These legs fork the test process, so each runs in a CHILD test process
//! of its own (`in_child`: one test thread, nothing else running at the
//! fork).
//!
//! A3 (Opus B R12-1): a build collected between an attach's exec and its
//! hold is installed again from the running image and held
//! (`sys::hold_own_build_at`); an attach whose build could not be held
//! starts no holder.
//!
//! Barriers: the collection runs at the use's named point
//! (`sys::TEST_BUILD_LOCK_OPENED`); a paused holder says where it stopped
//! (its pid file, written before it stops) and is continued by the test;
//! typed bytes are in the pipe before the read starts.

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pulse_hold::verbs;

use super::attach::{self, attach_tty, AttachArgs, AuthWaits, RawState, RawTty, SpawnError, NO_SHELL_RC};
use super::holder;
use super::r10_a_tests::{age, build, layout, no_point};
use super::sys::{self, OwnBuild};

const NONCE: &str = "1a2b3c4d";
const ID: &str = "c1300000-0000-0000-0000-00000000000a";
/// A command that can never be executed: a fallback that tries returns 127.
const NO_SUCH_CMD: &str = "/nonexistent/r13-a-fallback-must-not-run";
const LONG: Duration = Duration::from_secs(60);
const SHORT: Duration = Duration::from_millis(150);

fn pipe() -> (File, File) {
    let mut p = [0i32; 2];
    // SAFETY: two fds for a fresh pipe.
    assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
    // SAFETY: both fds are fresh and owned from here on.
    unsafe { (File::from_raw_fd(p[0]), File::from_raw_fd(p[1])) }
}

/// A pty: (master, slave).
fn pty() -> (File, File) {
    let (mut m, mut s) = (0, 0);
    // SAFETY: out-parameters for two fresh fds; no name, default termios.
    assert_eq!(unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) }, 0);
    // SAFETY: fresh fds, owned from here on.
    unsafe { (File::from_raw_fd(m), File::from_raw_fd(s)) }
}

fn args(create: bool) -> AttachArgs {
    AttachArgs {
        id: ID.into(),
        create,
        since: None,
        size: Some((80, 24)),
        reap_days: 14,
        ring_mb: 8,
        pipe: false,
        cmd: vec![NO_SUCH_CMD.into(), "--rcfile".into(), "rc".into()],
        build_unheld: None,
        bin: None,
    }
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("r13a-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn credential() -> Vec<u8> {
    let mut l = verbs::secret_line(&[6u8; 32], "cafe").trim_end_matches('\r').as_bytes().to_vec();
    l.extend_from_slice(verbs::SECRET_INERT_TRAILER);
    l
}

/// Wait (bounded) until `f` holds — a condition the test observes, never a
/// fixed sleep.
fn until(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------- A1

/// Astra 2: a TERMINAL whose first inspection fails for a reason other
/// than ENOTTY (here EIO: the slave of a pty whose master closed is hung up
/// by the kernel) is `Failed`, not `NotTty`: no `hauth` is written, an
/// attach-only client ends with `NO_SHELL_RC`, a creating one falls back
/// without asking. Control: a pipe (ENOTTY) is `NotTty`.
#[test]
fn a_terminal_whose_inspection_fails_is_never_asked_for_the_credential() {
    let (m, s) = pty();
    drop(m);
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: a termios out-parameter of the right type.
    let rc = unsafe { libc::tcgetattr(s.as_raw_fd(), &mut t) };
    let err = sys::errno().raw_os_error().unwrap_or(0);
    assert!(rc != 0 && err != libc::ENOTTY && err != libc::EINTR, "premise: a hung-up terminal's inspection fails with neither ENOTTY nor EINTR (rc {rc}, errno {err})");
    assert_eq!(RawTty::enter(s.as_raw_fd()).state, RawState::Failed, "an inspection failure on a terminal proves nothing: fail closed");
    let mut out = Vec::new();
    let quick = AuthWaits { ask: SHORT, ack: SHORT, trailer: SHORT, spawn: SHORT, handshake: super::attach::HANDSHAKE_WAIT };
    let run = scratch("hup");
    assert_eq!(attach_tty(&args(false), Ok(run.clone()), s.as_raw_fd(), &mut out, NONCE, quick), NO_SHELL_RC);
    assert!(out.is_empty(), "nothing is asked: {:?}", String::from_utf8_lossy(&out));
    assert_eq!(attach_tty(&args(true), Ok(run.clone()), s.as_raw_fd(), &mut out, NONCE, quick), 127, "a creating client falls back");
    assert!(out.is_empty(), "nothing is asked of it either");
    // Control: a pipe is a verified non-terminal.
    let (prd, _pwr) = pipe();
    assert_eq!(RawTty::enter(prd.as_raw_fd()).state, RawState::NotTty);
    let _ = std::fs::remove_dir_all(&run);
}

/// Astra 2: an interrupted inspection is RETRIED (a real terminal then goes
/// raw); an injected EIO or EBADF on the same terminal fails closed; an
/// injected ENOTTY is a non-terminal.
#[test]
fn an_interrupted_inspection_is_retried_and_other_failures_fail_closed() {
    let (_m, s) = pty();
    let with = |faults: &[i32]| {
        attach::TEST_TCGET_FAULTS.with(|f| *f.borrow_mut() = faults.iter().copied().collect());
        let st = RawTty::enter(s.as_raw_fd()).state;
        attach::TEST_TCGET_FAULTS.with(|f| f.borrow_mut().clear());
        st
    };
    assert_eq!(with(&[libc::EINTR]), RawState::Raw, "interrupted, retried: raw");
    assert_eq!(with(&[libc::EINTR, libc::EINTR]), RawState::Raw);
    assert_eq!(with(&[libc::EIO]), RawState::Failed);
    assert_eq!(with(&[libc::EBADF]), RawState::Failed);
    assert_eq!(with(&[libc::EINTR, libc::EIO]), RawState::Failed);
    assert_eq!(with(&[libc::ENOTTY]), RawState::NotTty);
    assert_eq!(with(&[]), RawState::Raw, "control");
}

// ---------------------------------------------------------------- A2

/// Run this test's body in a child test process of its own (`--exact`,
/// one test thread), so the forks it makes happen in a process with no
/// other test running. In the child (`R13A_CHILD` = the test's name) it
/// returns true: run the body.
fn in_child(name: &str) -> bool {
    if std::env::var("R13A_CHILD").as_deref() == Ok(name) {
        return true;
    }
    let full = format!("unix::r13_a_tests::{name}");
    let mut child = super::test_quiet::spawning(|| {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([full.as_str(), "--exact", "--test-threads=1", "--nocapture"])
            .env("R13A_CHILD", name)
            .env("PULSE_HOLD_NO_LOGIND", "1")
            .stdin(std::process::Stdio::null())
            .spawn()
    })
    .unwrap();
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

/// What a holder does at a named point: (point, action).
#[derive(Clone, Copy)]
enum At {
    /// Write the holder's pid to the file, then stop (SIGSTOP).
    Pause,
    /// End the holder at once.
    Die,
    /// Write a marker (a holder was started at all).
    Mark,
}

fn hook(point: &'static str, at: At, file: PathBuf) {
    holder::TEST_HOLDER_POINT.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |what: &str| {
            if what != point {
                return;
            }
            match at {
                At::Pause => {
                    let _ = std::fs::write(&file, std::process::id().to_string());
                    // SAFETY: stops this (holder) process until SIGCONT.
                    unsafe { libc::raise(libc::SIGSTOP) };
                }
                At::Die => unsafe { libc::_exit(9) },
                At::Mark => {
                    let _ = std::fs::write(&file, "started");
                }
            }
        }))
    });
}

fn no_hook() {
    holder::TEST_HOLDER_POINT.with(|h| *h.borrow_mut() = None);
    holder::TEST_FORK_FAIL.with(|f| f.set(false));
}

/// One creating attach against an empty run dir: its exit code.
fn create_attach(run: &Path, spawn: Duration) -> i32 {
    let (rd, mut wr) = pipe();
    wr.write_all(&credential()).unwrap();
    let mut out = Vec::new();
    let waits = AuthWaits { ask: LONG, ack: LONG, trailer: LONG, spawn, handshake: super::attach::HANDSHAKE_WAIT };
    let code = attach_tty(&args(true), Ok(run.to_path_buf()), rd.as_raw_fd(), &mut out, NONCE, waits);
    drop(wr);
    code
}

/// Astra 3: the holder was forked, forked the session's shell, and is
/// paused before its socket is up — the attach's wait ends. R12 ran the
/// command as a plain shell here while the delayed holder runs the same
/// one: the attach now ends with `NO_SHELL_RC`. Continued, that holder
/// comes up (its socket answers): it was the session's one shell.
#[test]
fn a_holder_paused_after_its_fork_is_never_doubled_by_a_fallback() {
    if !in_child("a_holder_paused_after_its_fork_is_never_doubled_by_a_fallback") {
        return;
    }
    let run = scratch("paused");
    let pidf = run.join("holder.pid");
    hook("forked", At::Pause, pidf.clone());
    let code = create_attach(&run, Duration::from_millis(1500));
    no_hook();
    until("the paused holder's pid", Duration::from_secs(30), || std::fs::read_to_string(&pidf).is_ok_and(|s| !s.is_empty()));
    let pid: i32 = std::fs::read_to_string(&pidf).unwrap().trim().parse().unwrap();
    // The holder this test started (its pid from its own file) never
    // outlives the test, whatever is asserted.
    struct Reap(i32);
    impl Drop for Reap {
        fn drop(&mut self) {
            // SAFETY: a process this test started.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }
    let _reap = Reap(pid);
    assert_eq!(code, NO_SHELL_RC, "a holder that may run the command: no second shell");
    // SAFETY: as above.
    unsafe { libc::kill(pid, libc::SIGCONT) };
    let sock = run.join(format!("{ID}.sock"));
    until("the continued holder's socket", Duration::from_secs(30), || std::os::unix::net::UnixStream::connect(&sock).is_ok());
    let _ = std::fs::remove_dir_all(&run);
}

/// Astra 3: the holder ends right AFTER forking the shell (before its
/// socket): the shell may have run the command — `NO_SHELL_RC`, no
/// fallback. (Its word "starting" came before the fork.)
#[test]
fn a_holder_that_ends_after_its_fork_is_never_doubled_by_a_fallback() {
    if !in_child("a_holder_that_ends_after_its_fork_is_never_doubled_by_a_fallback") {
        return;
    }
    let run = scratch("diedafter");
    hook("forked", At::Die, run.join("unused"));
    let code = create_attach(&run, LONG);
    no_hook();
    assert_eq!(code, NO_SHELL_RC, "the shell may run the command: no second one");
    let _ = std::fs::remove_dir_all(&run);
}

/// S15's genuine start failure keeps its fallback, and it is PROVEN, not
/// waited out (the wait here is a minute): the shell's fork failed (the
/// holder says so), or the holder ended before it was about to start one.
#[test]
fn a_proven_start_failure_still_falls_back_at_once() {
    if !in_child("a_proven_start_failure_still_falls_back_at_once") {
        return;
    }
    let run = scratch("proven");
    holder::TEST_FORK_FAIL.with(|f| f.set(true));
    let t0 = Instant::now();
    assert_eq!(create_attach(&run, LONG), 127, "the shell's fork failed: the plain shell runs the command");
    no_hook();
    hook("begin", At::Die, run.join("unused"));
    assert_eq!(create_attach(&run, LONG), 127, "the holder ended before it started a shell: the plain shell runs it");
    no_hook();
    assert!(t0.elapsed() < Duration::from_secs(30), "proven at once, not waited out: {:?}", t0.elapsed());
    let _ = std::fs::remove_dir_all(&run);
}

/// The scope path's relay (`start_in_scope` watching systemd-run): once the
/// holder under it said it is starting the shell, no second holder may be
/// started — whether it then ends or stays silent; only a systemd-run that
/// said nothing and exited lets the caller start the holder itself. The
/// words are relayed to the attach's pipe.
#[test]
fn a_scope_holder_that_said_it_is_starting_is_never_doubled() {
    if !in_child("a_scope_holder_that_said_it_is_starting_is_never_doubled") {
        return;
    }
    // A stand-in for systemd-run: writes `say` on the holder's status pipe,
    // then exits (`stay`: pauses).
    let run_case = |say: &[u8], stay: bool| -> (bool, Vec<u8>) {
        let (qr, qw) = pipe();
        let (ar, aw) = pipe();
        // SAFETY: the child only writes, pauses or exits.
        let g = unsafe { libc::fork() };
        if g == 0 {
            let _ = sys::write_all_fd(qw.as_raw_fd(), say);
            unsafe {
                if stay {
                    libc::pause();
                }
                libc::_exit(0);
            }
        }
        drop(qw);
        let r = attach::relay_scope(qr.as_raw_fd(), aw.as_raw_fd(), g, SHORT);
        drop(aw);
        // SAFETY: the stand-in, if still there.
        unsafe {
            libc::kill(g, libc::SIGKILL);
            let mut st = 0;
            libc::waitpid(g, &mut st, 0);
        }
        let mut relayed = Vec::new();
        let _ = std::io::Read::read_to_end(&mut { ar }, &mut relayed);
        (r, relayed)
    };
    let s = [holder::STATUS_STARTING];
    assert_eq!(run_case(&s, false), (true, s.to_vec()), "said starting, then ended: no second holder");
    assert_eq!(run_case(&s, true), (true, s.to_vec()), "said starting, then silent: no second holder");
    let sr = [holder::STATUS_STARTING, holder::STATUS_READY];
    assert_eq!(run_case(&sr, true), (true, sr.to_vec()), "up");
    assert_eq!(run_case(&[holder::STATUS_NO_SHELL], false), (true, vec![holder::STATUS_NO_SHELL]), "said no shell: reported");
    assert_eq!(run_case(b"", false), (false, Vec::new()), "control: systemd-run exited having said nothing — the caller starts the holder");
}

/// The status words themselves (`await_ready`), on a pipe.
#[test]
fn the_status_words_decide_what_may_fall_back() {
    let verdict = |say: &[u8], keep_open: bool| {
        let (r, mut w) = pipe();
        w.write_all(say).unwrap();
        let keep = keep_open.then_some(w);
        let v = attach::await_ready(r.as_raw_fd(), SHORT, false);
        drop(keep);
        v
    };
    assert!(verdict(&[holder::STATUS_STARTING, holder::STATUS_READY], false).is_ok());
    assert!(matches!(verdict(&[], false), Err(SpawnError::NotStarted(_))), "ended before starting");
    assert!(matches!(verdict(&[holder::STATUS_STARTING, holder::STATUS_NO_SHELL], false), Err(SpawnError::NotStarted(_))));
    assert!(matches!(verdict(&[holder::STATUS_STARTING], false), Err(SpawnError::Uncertain(_))), "ended after starting");
    assert!(matches!(verdict(&[holder::STATUS_STARTING], true), Err(SpawnError::Uncertain(_))), "silent after starting");
    assert!(matches!(verdict(&[], true), Err(SpawnError::Uncertain(_))), "alive and silent: it may still start");
}

// ---------------------------------------------------------------- A3

/// A build directory named by its content (`rt/<sha12>/pulse-hold`), last
/// used `days` ago: (binary path, its bytes).
fn content_build(rt: &Path, tag: &str, days: i64) -> (PathBuf, Vec<u8>) {
    let bytes = format!("r13-a image {tag}").into_bytes();
    let name = pulse_hold::sha256_hex(&bytes)[..12].to_string();
    let d = rt.join(&name);
    std::fs::create_dir_all(&d).unwrap();
    let bin = d.join("pulse-hold");
    std::fs::write(&bin, &bytes).unwrap();
    // Its lock exists already (a use opening it must not make the
    // directory young).
    std::fs::write(d.join(sys::BUILD_LOCK), b"").unwrap();
    age(&bin, days * 86_400);
    age(&d, 3600);
    (bin, bytes)
}

/// Opus B R12-1 (reproduced 8/59): a collection runs between the use's
/// open of the build lock and its `LOCK_SH` — the attach's exec→hold
/// window — and takes the build. The use is now held anyway: the image
/// (read through an fd, as `/proc/self/exe` reads an unlinked binary) is
/// installed again under its content name and THAT is held — a later
/// collection keeps it. Second leg: the collection removes the binary but
/// cannot remove the directory; the lock is re-created and holds by path —
/// still the image is installed again (the held build must BE the image).
#[test]
fn a_build_collected_before_its_use_was_held_is_installed_again_and_held() {
    for leaves_dir in [false, true] {
        let (base, root, run, rt) = layout(&format!("r13own{leaves_dir}"));
        let me = build(&rt, "aaaaaaaaaaaa", 0);
        let _newer = build(&rt, "bbbbbbbbbbbb", 100);
        let (bin, bytes) = content_build(&rt, "old", 200);
        let dir = bin.parent().unwrap().to_path_buf();
        if leaves_dir {
            std::fs::write(dir.join("keep-me"), b"x").unwrap();
            age(&dir, 3600);
        }
        // The running image: open, as a process holds its own executable.
        let image_f = File::open(&bin).unwrap();
        let image = PathBuf::from(format!("/proc/self/fd/{}", image_f.as_raw_fd()));
        let (root2, run2, rt2, me2, bin2) = (root.clone(), run.clone(), rt.clone(), me.clone(), bin.clone());
        let collected = std::rc::Rc::new(std::cell::Cell::new(false));
        let c2 = collected.clone();
        sys::TEST_BUILD_LOCK_OPENED.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let _ = super::ctl::gc_at(&root2, &run2, &rt2, Some(me2));
                c2.set(!bin2.exists());
            }))
        });
        let own = sys::hold_own_build_at(&bin, &image, &rt);
        sys::TEST_BUILD_LOCK_OPENED.with(|h| *h.borrow_mut() = None);
        assert!(collected.get(), "premise ({leaves_dir}): the collection took the binary inside the exec→hold window");
        let held = match own {
            OwnBuild::Held(u) => u,
            other => panic!("({leaves_dir}) the running image's build is held: {other:?}"),
        };
        assert_eq!(std::fs::read(&bin).ok().as_deref(), Some(bytes.as_slice()), "({leaves_dir}) installed again, the image's bytes");
        // A collection now keeps it.
        age(&bin, 200 * 86_400);
        age(&dir, 3600);
        let r = super::ctl::gc_at(&root, &run, &rt, Some(me.clone()));
        assert!(bin.exists(), "({leaves_dir}) the held build is never collected: {r:?}");
        drop(held);
        drop(image_f);
        no_point();
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// Controls: an image that IS the installed build is held as is (nothing
/// rewritten); an executable outside the build root is not a build.
#[test]
fn an_installed_image_is_held_as_is_and_a_stray_is_not_a_build() {
    let (base, _root, _run, rt) = layout("r13ownctl");
    let (bin, _) = content_build(&rt, "fresh", 0);
    let ino = std::fs::metadata(&bin).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).unwrap();
    match sys::hold_own_build_at(&bin, &bin, &rt) {
        OwnBuild::Held(_) => {}
        other => panic!("held: {other:?}"),
    }
    assert_eq!(std::fs::metadata(&bin).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).unwrap(), ino, "not rewritten");
    let stray = base.join("pulse-hold");
    std::fs::write(&stray, b"stray").unwrap();
    assert!(matches!(sys::hold_own_build_at(&stray, &stray, &rt), OwnBuild::NotABuild));
    let _ = std::fs::remove_dir_all(&base);
}

/// An attach whose build could not be held (`build_unheld`) starts NO
/// holder — it falls back to a plain shell (here: tries to, 127), proven.
/// The marker proves no holder process ever began.
#[test]
fn a_creating_attach_without_its_build_starts_no_holder() {
    if !in_child("a_creating_attach_without_its_build_starts_no_holder") {
        return;
    }
    let run = scratch("unheld");
    let marker = run.join("holder-began");
    hook("begin", At::Mark, marker.clone());
    let (rd, mut wr) = pipe();
    wr.write_all(&credential()).unwrap();
    let mut a = args(true);
    a.build_unheld = Some("collected".into());
    let mut out = Vec::new();
    let waits = AuthWaits { ask: LONG, ack: LONG, trailer: LONG, spawn: LONG, handshake: super::attach::HANDSHAKE_WAIT };
    let code = attach_tty(&a, Ok(run.clone()), rd.as_raw_fd(), &mut out, NONCE, waits);
    no_hook();
    assert_eq!(code, 127, "a plain shell instead");
    assert!(!marker.exists(), "no holder was started from an unheld build");
    // Control: the same attach with its build held starts one.
    let (rd, mut wr) = pipe();
    wr.write_all(&credential()).unwrap();
    hook("begin", At::Mark, marker.clone());
    holder::TEST_FORK_FAIL.with(|f| f.set(true));
    let code = attach_tty(&args(true), Ok(run.clone()), rd.as_raw_fd(), &mut out, NONCE, waits);
    no_hook();
    assert_eq!(code, 127);
    assert!(marker.exists(), "control: a holder began");
    let _ = std::fs::remove_dir_all(&run);
}
