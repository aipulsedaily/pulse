//! Review round 12, section A (holder side).
//!
//! A1 (Astra 1): an ATTACH-ONLY client (no `--create`) never runs its
//! command — the promotion's rc, which may carry a live shell's token — on
//! any path: Pulse's refusal, the holder refusing or closing the link, the
//! run directory or raw mode failing. Nor does a client whose own holder
//! already runs it. The tests drive `attach::attach_tty`, the production
//! function `cmd_attach` hands the tty to, with a command that cannot be
//! executed: a reverted path that tries to run it returns 127 (execvp's
//! failure) instead of `NO_SHELL_RC`.
//!
//! A2 (Astra medium): the read for the secret never reads past THIS read's
//! refusal — the keystrokes coalesced behind it stay in the terminal, the
//! fallback's input.
//!
//! A3 (Astra 3): the handshake is advertised only on a terminal that IS
//! raw (read back, not assumed from `tcsetattr`'s result).
//!
//! A5 (Opus B R11-1): another read's refusal is not the held session's
//! type-ahead.
//!
//! Barriers: everything a test types is in the pipe before the read starts
//! (the read decides on it without waiting); the fake holder reads the
//! client's whole request before it answers.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use pulse_hold::verbs;
use pulse_hold::wire::{self, C2H, H2C};

use super::attach::{
    attach_tty, fallback_after_spawn, read_secret, AttachArgs, AuthRead, AuthWaits, RawState, RawTty, NO_SHELL_RC,
};

const NONCE: &str = "0a1b2c3d";
const ID: &str = "c1200000-0000-0000-0000-00000000000a";
/// A command that can never be executed: a fallback that tries returns 127.
const NO_SUCH_CMD: &str = "/nonexistent/r12-a-fallback-must-not-run";
const LONG: Duration = Duration::from_secs(60);
const SHORT: Duration = Duration::from_millis(150);
const WAITS: AuthWaits = AuthWaits { ask: LONG, ack: LONG, trailer: LONG, spawn: LONG, handshake: super::attach::HANDSHAKE_WAIT };

/// `TC_RC` is process-wide: the tests that read or set it take turns.
static ENV: Mutex<()> = Mutex::new(());

fn pipe() -> (File, File) {
    let mut p = [0i32; 2];
    // SAFETY: two fds for a fresh pipe.
    assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
    // SAFETY: both fds are fresh and owned from here on.
    unsafe { (File::from_raw_fd(p[0]), File::from_raw_fd(p[1])) }
}

/// A "terminal" already holding `typed`: (read end, write end kept open so
/// the read sees no EOF).
fn typed(typed: &[u8]) -> (File, File) {
    let (rd, mut wr) = pipe();
    wr.write_all(typed).unwrap();
    (rd, wr)
}

/// Bytes still unread in `fd` (FIONREAD), read out.
fn left_in(fd: &mut File) -> Vec<u8> {
    let mut n: libc::c_int = 0;
    // SAFETY: FIONREAD into an int on an open fd.
    assert_eq!(unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONREAD, &mut n) }, 0);
    let mut v = vec![0u8; n as usize];
    fd.read_exact(&mut v).unwrap();
    v
}

fn credential() -> Vec<u8> {
    let mut l = verbs::secret_line(&[5u8; 32], "beef").trim_end_matches('\r').as_bytes().to_vec();
    l.extend_from_slice(verbs::SECRET_INERT_TRAILER);
    l
}

fn refusal(nonce: &str) -> Vec<u8> {
    format!("{}\x15", verbs::noauth_line(nonce)).into_bytes()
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

fn run_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("r12a-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

// ---------------------------------------------------------------- A2

/// A refusal and the user's next keystrokes in ONE write (Astra: R11 read
/// 4 KiB at a time and the keystrokes went with the refusal): the read ends
/// at the refusal's `^U`; every byte behind it is still in the terminal.
/// Also when the refusal is preceded by a partial one (the read's bound
/// follows the longest partial match) and by another read's refusal.
#[test]
fn a_refusal_leaves_what_follows_it_in_the_terminal() {
    let cases: [&[u8]; 3] = [b"", b"PULSE-NOAUTH:0a1b", b"before PULSE-NOAUTH:ffffffff\x15PULSE-NOAUTH:0a1b2c3"];
    for pre in cases {
        let mut all = pre.to_vec();
        all.extend_from_slice(&refusal(NONCE));
        all.extend_from_slice(b"AFTER-REFUSAL\r");
        let (mut rd, _wr) = typed(&all);
        let mut out = Vec::new();
        let r = read_secret(rd.as_raw_fd(), &mut out, NONCE, WAITS);
        assert!(matches!(r, AuthRead::Refused), "{pre:?}: the refusal ends the read");
        assert_eq!(
            String::from_utf8_lossy(&left_in(&mut rd)),
            "AFTER-REFUSAL\r",
            "{pre:?}: what was typed behind the refusal is left for the fallback"
        );
    }
}

// ---------------------------------------------------------------- A5

/// Opus B R11-1: another read's refusal in front of the credential (one
/// write) is Pulse's, not the user's: the held session gets only the
/// user's bytes around it.
#[test]
fn a_foreign_refusal_is_not_the_sessions_type_ahead() {
    let mut all = b"ab".to_vec();
    all.extend_from_slice(&refusal("ffffffff"));
    all.extend_from_slice(b"cd");
    all.extend_from_slice(&credential());
    all.extend_from_slice(b"ef");
    let (rd, _wr) = typed(&all);
    let mut out = Vec::new();
    match read_secret(rd.as_raw_fd(), &mut out, NONCE, WAITS) {
        AuthRead::Got(a) => assert_eq!(String::from_utf8_lossy(&a.rest), "abcdef", "the user's bytes, and only those"),
        _ => panic!("the credential is taken"),
    }
    // Control: a ^U the user typed, and text that only looks like a
    // refusal (no nonce, no ^U), are the user's.
    let mut all = b"PULSE-NOAUTH:\x15x PULSE-NOAUTH:ab\r".to_vec();
    all.extend_from_slice(&credential());
    let (rd, _wr) = typed(&all);
    match read_secret(rd.as_raw_fd(), &mut out, NONCE, WAITS) {
        AuthRead::Got(a) => assert_eq!(a.rest, b"PULSE-NOAUTH:\x15x PULSE-NOAUTH:ab\r".to_vec()),
        _ => panic!("the credential is taken"),
    }
}

// ---------------------------------------------------------------- A1

/// Pulse's refusal to an attach-only client: no shell, `NO_SHELL_RC`, and
/// the rc it was handed is removed. Control: a creating client falls back
/// to its command (here: tries to, and cannot — 127).
#[test]
fn an_attach_only_refusal_runs_no_shell() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let run = run_dir("refused");
    let rc = run.join("rc");
    std::fs::write(&rc, "__TC_TOK=held\n").unwrap();
    std::env::set_var("TC_RC", &rc);
    let (rd, _wr) = typed(&refusal(NONCE));
    let mut out = Vec::new();
    let code = attach_tty(&args(false), Ok(run.clone()), rd.as_raw_fd(), &mut out, NONCE, WAITS);
    let rc_left = rc.exists();
    std::env::remove_var("TC_RC");
    assert_eq!(code, NO_SHELL_RC, "an attach-only client never runs its command");
    assert!(!rc_left, "nothing will source the rc: it is removed");
    let (rd, _wr) = typed(&refusal(NONCE));
    assert_eq!(attach_tty(&args(true), Ok(run.clone()), rd.as_raw_fd(), &mut out, NONCE, WAITS), 127, "control: a creating client falls back to its command");
    let _ = std::fs::remove_dir_all(&run);
}

/// The run directory is unusable: an attach-only client ends, runs nothing.
#[test]
fn an_attach_only_client_without_a_run_dir_runs_no_shell() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let (rd, _wr) = typed(b"");
    let mut out = Vec::new();
    let e = || Err(std::io::Error::other("no run dir"));
    assert_eq!(attach_tty(&args(false), e(), rd.as_raw_fd(), &mut out, NONCE, WAITS), NO_SHELL_RC);
    assert!(out.is_empty(), "nothing was asked");
    assert_eq!(attach_tty(&args(true), e(), rd.as_raw_fd(), &mut out, NONCE, WAITS), 127, "control");
}

/// A fake holder at the session's socket that reads the client's whole
/// attach request (the barrier) and then answers `reply` — or, with
/// `None`, closes the connection.
fn fake_holder(run: &std::path::Path, reply: Option<H2C>) -> std::thread::JoinHandle<bool> {
    let l = UnixListener::bind(run.join(format!("{ID}.sock"))).unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let asked = matches!(wire::read_frame::<C2H>(&mut s), Ok(C2H::Attach(_)));
        if let Some(r) = reply {
            let _ = wire::write_frame(&mut s, &r);
        }
        asked
    })
}

/// The holder refuses an attach-only client, or closes the connection
/// after its request: the client ends, runs nothing. R15 (A4, Astra 6): a
/// CREATING client that did not start that holder runs nothing either (R12's
/// control fell back: the session token's rc a second time) — attach-only.
#[test]
fn an_attach_only_client_the_holder_turns_away_runs_no_shell() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    for (tag, reply) in [("hrefused", Some(H2C::Refused("wrong session secret".into()))), ("hclosed", None)] {
        for (create, want) in [(false, NO_SHELL_RC), (true, NO_SHELL_RC)] {
            let run = run_dir(&format!("{tag}-{create}"));
            let holder = fake_holder(&run, reply.clone());
            let (rd, _wr) = typed(&credential());
            let mut out = Vec::new();
            let code = attach_tty(&args(create), Ok(run.clone()), rd.as_raw_fd(), &mut out, NONCE, WAITS);
            assert!(holder.join().unwrap(), "{tag}: the client sent its attach request");
            assert_eq!(code, want, "{tag}, create {create}");
            let _ = std::fs::remove_dir_all(&run);
        }
    }
}

/// A holder THIS attach created already runs the command: when the link to
/// it fails, the client ends instead of running it a second time (the same
/// rc, the same token). R15 (A4): so does one facing a holder it did NOT
/// create (R12's control fell back): it may run the session's rc already.
#[test]
fn a_client_whose_own_holder_runs_the_command_never_runs_it_again() {
    let tty = RawTty::enter(-1);
    assert_eq!(fallback_after_spawn(&tty, &args(true), true, "holder closed the connection"), NO_SHELL_RC);
    assert_eq!(fallback_after_spawn(&tty, &args(true), false, "holder closed the connection"), NO_SHELL_RC, "an existing holder: attach-only");
}

// ---------------------------------------------------------------- A3

/// A pty: (master, slave).
fn pty() -> (File, File) {
    let (mut m, mut s) = (0, 0);
    // SAFETY: out-parameters for two fresh fds; no name, default termios.
    assert_eq!(unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) }, 0);
    // SAFETY: fresh fds, owned from here on.
    unsafe { (File::from_raw_fd(m), File::from_raw_fd(s)) }
}

/// Lock `lflag` bits of a terminal's settings (TIOCSLCKTRMIOS): a later
/// `tcsetattr` still SUCCEEDS but leaves them as they are — the partial
/// success POSIX allows. Needs CAP_SYS_ADMIN: false when not permitted.
fn lock_lflag(fd: RawFd, bits: libc::tcflag_t) -> bool {
    let mut lock: libc::termios = unsafe { std::mem::zeroed() };
    lock.c_lflag = bits;
    // SAFETY: a termios-sized argument (the kernel reads its prefix).
    unsafe { libc::ioctl(fd, libc::TIOCSLCKTRMIOS, &lock) == 0 }
}

/// Astra 3: a terminal whose settings did not become raw — `tcsetattr`
/// reported success — is never asked for the credential (no `hauth`, so
/// Pulse types nothing into a tty that would echo it and erase it at its
/// `^U`), and an attach-only client ends. Controls: the same pty unlocked
/// goes raw and the handshake is advertised with `ack`.
#[test]
fn a_terminal_that_did_not_go_raw_is_never_asked_for_the_credential() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let (_m, s) = pty();
    {
        let t = RawTty::enter(s.as_raw_fd());
        assert_eq!(t.state, RawState::Raw, "control: a pty goes raw");
    }
    // R13 (A1, Astra 2): only a VERIFIED non-terminal (ENOTTY: a pipe) is
    // `NotTty`; a bad fd proves nothing — `Failed`.
    let (prd, _pwr) = pipe();
    assert_eq!(RawTty::enter(prd.as_raw_fd()).state, RawState::NotTty);
    assert_eq!(RawTty::enter(-1).state, RawState::Failed);
    let mut out = Vec::new();
    let quick = AuthWaits { ask: SHORT, ack: SHORT, trailer: SHORT, spawn: SHORT, handshake: super::attach::HANDSHAKE_WAIT };
    assert_eq!(attach_tty(&args(false), Ok(run_dir("rawok")), s.as_raw_fd(), &mut out, NONCE, quick), super::attach::AUTH_CLOSED_RC);
    let hauth = String::from_utf8_lossy(&out).into_owned();
    assert!(hauth.contains(&format!("7717;{NONCE};hauth;")), "control: a raw terminal is asked: {hauth:?}");
    if !lock_lflag(s.as_raw_fd(), libc::ICANON | libc::ECHO) {
        eprintln!("skipped: locking terminal settings needs CAP_SYS_ADMIN (run as root)");
        return;
    }
    let t = RawTty::enter(s.as_raw_fd());
    assert_eq!(t.state, RawState::Failed, "tcsetattr succeeded, the terminal is not raw");
    drop(t);
    let mut out = Vec::new();
    let code = attach_tty(&args(false), Ok(run_dir("rawfail")), s.as_raw_fd(), &mut out, NONCE, quick);
    assert!(out.is_empty(), "nothing is asked of a terminal that is not raw: {:?}", String::from_utf8_lossy(&out));
    assert_eq!(code, NO_SHELL_RC);
    lock_lflag(s.as_raw_fd(), 0);
}
