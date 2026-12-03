//! `pulse-hold attach`: what ssh runs. It bridges the ssh session's own
//! stdio (the sshd pty) to the session's holder over the unix socket,
//! creating the holder first when asked to. It lives exactly as long as one
//! ssh connection; the holder outlives all of them.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pulse_hold::verbs;
use pulse_hold::wire::{self, AttachReq, Since, C2H, H2C};
use pulse_hold::PROTO;

use super::holder::{self, HoldArgs};
use super::{logind, sys};

/// How long the client waits for Pulse to answer `hauth` with the secret.
const AUTH_WAIT: Duration = Duration::from_secs(20);

pub struct AttachArgs {
    pub id: String,
    pub create: bool,
    pub since: Option<Since>,
    pub size: Option<(u16, u16)>,
    pub reap_days: u64,
    pub ring_mb: usize,
    pub pipe: bool,
    pub cmd: Vec<String>,
    /// R13 (A3): set by `cmd_attach` when this process's own build could
    /// not be held (`sys::OwnBuild::Unheld`): no holder is started from it.
    pub build_unheld: Option<String>,
    /// R14 (A1, Neon 1 R13-4 / Neon 2 F2): the installed binary of the build
    /// this attach holds (`sys::BuildUse::bin`) — what a holder started under
    /// systemd-run is exec'd as. After `hold_own_build` installed a collected
    /// image again, `current_exe()` names the DELETED image (`… (deleted)`):
    /// R13 exec'd that, and the scope never started. None: not an installed
    /// build (standalone) — `current_exe()`.
    pub bin: Option<PathBuf>,
}

pub fn parse(args: &[String]) -> Result<AttachArgs, String> {
    let mut a = AttachArgs {
        id: String::new(),
        create: false,
        since: None,
        size: None,
        reap_days: 14,
        ring_mb: 48,
        pipe: false,
        cmd: Vec::new(),
        build_unheld: None,
        bin: None,
    };
    let mut i = 0;
    let val = |i: &mut usize| -> Result<String, String> {
        *i += 1;
        args.get(*i).cloned().ok_or_else(|| format!("{} needs a value", args[*i - 1]))
    };
    while i < args.len() {
        match args[i].as_str() {
            "--id" => a.id = val(&mut i)?,
            "--create" => a.create = true,
            "--since" => a.since = Since::parse(&val(&mut i)?),
            "--size" => {
                let v = val(&mut i)?;
                let (c, r) = v.split_once('x').ok_or("--size is COLSxROWS")?;
                a.size = Some((c.parse().map_err(|_| "bad cols")?, r.parse().map_err(|_| "bad rows")?));
            }
            "--reap-days" => a.reap_days = val(&mut i)?.parse().map_err(|_| "bad --reap-days")?,
            "--ring-mb" => a.ring_mb = val(&mut i)?.parse().map_err(|_| "bad --ring-mb")?,
            "--pipe" => a.pipe = true,
            // (`--fresh` from an older Pulse lands in the ignored arm below:
            // ending a holder the client cannot prove it owns is gone.)
            "--" => {
                a.cmd = args[i + 1..].to_vec();
                break;
            }
            // Unknown flags are ignored: a newer Pulse may pass options an
            // older (re-exec'd) holder binary does not know yet.
            _ => {}
        }
        i += 1;
    }
    if !sys::valid_id(&a.id) {
        return Err("--id must be a session id".into());
    }
    Ok(a)
}

/// What raw mode came to on the attach's input (see `RawTty::enter`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RawState {
    /// A terminal, raw now — no echo, no line editing, no signal keys.
    Raw,
    /// Not a terminal (a pipe): no line discipline that could echo the
    /// credential or erase it at its `^U`.
    NotTty,
    /// A terminal that did NOT become raw (R12, A3 / Astra 3): the
    /// credential typed into it would be echoed and its line-kill would
    /// erase it — the read must not ask for one.
    Failed,
}

/// Put the tty in raw mode for the bridge's lifetime; restored on drop.
pub(super) struct RawTty {
    fd: i32,
    saved: Option<libc::termios>,
    pub(super) state: RawState,
}

/// R12 (A3): the line discipline the inert credential depends on is off:
/// no echo (the secret on screen), no canonical editing (its `^U` is the
/// line-kill: the line would be erased before anyone read it), no signal
/// or literal-next keys, no input translation.
fn is_raw(t: &libc::termios) -> bool {
    t.c_lflag & (libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN) == 0
        && t.c_iflag & (libc::ICRNL | libc::INLCR | libc::IGNCR | libc::ISTRIP | libc::IXON) == 0
}

impl RawTty {
    /// R12 (A3, Astra 3): `tcsetattr` reports success when ANY of the
    /// requested changes was made (POSIX), and its result went unchecked
    /// (R11 advertised the handshake on a terminal that never became raw).
    /// The terminal's settings are read back and judged instead.
    ///
    /// R13 (A1, Astra 2): only a VERIFIED non-terminal is `NotTty` — the
    /// first inspection failed with `ENOTTY` (no line discipline at all).
    /// An inspection that is interrupted is retried; one that fails for any
    /// other reason (`EIO` on a hung-up terminal, `EBADF`, …) proves nothing
    /// about echo and canonical editing, so it is `Failed`: no handshake is
    /// advertised (R12 took every first failure for "not a terminal").
    pub(super) fn enter(fd: i32) -> Self {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        match tc_get(fd, &mut t) {
            Ok(()) => {}
            Err(e) if e == libc::ENOTTY => return Self { fd, saved: None, state: RawState::NotTty },
            Err(_) => return Self { fd, saved: None, state: RawState::Failed },
        }
        let mut raw = t;
        let mut now: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: a termios value of the right type.
        unsafe { libc::cfmakeraw(&mut raw) };
        let ok = tc_set(fd, &raw).is_ok() && tc_get(fd, &mut now).is_ok() && is_raw(&now);
        Self { fd, saved: Some(t), state: if ok { RawState::Raw } else { RawState::Failed } }
    }

    fn restore(&self) {
        if let Some(t) = &self.saved {
            unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, t) };
        }
    }
}

/// `tcgetattr(fd)`, retried while interrupted; the errno on failure.
fn tc_get(fd: i32, t: &mut libc::termios) -> Result<(), i32> {
    loop {
        #[cfg(test)]
        let fault = TEST_TCGET_FAULTS.with(|f| f.borrow_mut().pop_front());
        #[cfg(not(test))]
        let fault: Option<i32> = None;
        // SAFETY: a termios out-parameter of the right type.
        let e = match fault {
            Some(e) => e,
            None if unsafe { libc::tcgetattr(fd, t) } == 0 => return Ok(()),
            None => sys::errno().raw_os_error().unwrap_or(0),
        };
        if e != libc::EINTR {
            return Err(e);
        }
    }
}

/// `tcsetattr(fd, TCSANOW)`, retried while interrupted.
fn tc_set(fd: i32, t: &libc::termios) -> Result<(), i32> {
    loop {
        // SAFETY: a termios value of the right type, on the caller's fd.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, t) } == 0 {
            return Ok(());
        }
        let e = sys::errno().raw_os_error().unwrap_or(0);
        if e != libc::EINTR {
            return Err(e);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: errnos `tc_get` reports before it inspects the terminal,
    /// one per call, in order (an `EINTR` is retried like the real one).
    pub(super) static TEST_TCGET_FAULTS: std::cell::RefCell<std::collections::VecDeque<i32>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

impl Drop for RawTty {
    fn drop(&mut self) {
        self.restore();
    }
}

/// R12 (A1, Astra 1): the exit status of a client that could not attach
/// and may not start its command either: an ATTACH-ONLY client (no
/// `--create`) — Pulse refused it, the holder refused or closed the
/// connection, the run directory or raw mode failed — or one whose holder,
/// created by THIS attach, already runs that command. Its command (an rc
/// whose token another shell runs) is never run: see `exec_fallback`.
pub(super) const NO_SHELL_RC: i32 = 8;

/// The rc file this connection was handed (`TC_RC`) when nothing will ever
/// source it: no shell runs here (the connection ends), or the session it
/// attached to already has its shell.
fn drop_rc() {
    if let Ok(rc) = std::env::var("TC_RC") {
        if !rc.is_empty() && Path::new(&rc).is_file() {
            let _ = std::fs::remove_file(&rc);
        }
    }
}

/// Run the session's command directly (today's non-persistent behaviour):
/// every failure to reach or create a holder degrades to a working shell,
/// never a dead login.
///
/// R12 (A1, Astra 1): EXCEPT an attach-only client (no `--create`): its
/// command is the promotion's rc, which may carry the token of the live
/// session it was sent to reattach — a second shell running it would speak
/// with that shell's identity. It runs nothing: the rc is removed and the
/// connection ends with `NO_SHELL_RC`. Every fallback of `cmd_attach`
/// comes through here, so no path can run that rc.
fn exec_fallback(tty: &RawTty, a: &AttachArgs, why: &str) -> i32 {
    tty.restore();
    if !a.create {
        drop_rc();
        eprintln!("pulse-hold: {why}; this connection only reattaches — ending it (no shell started)");
        return NO_SHELL_RC;
    }
    eprintln!("pulse-hold: {why}; continuing without persistence");
    let cmd = &a.cmd;
    if cmd.is_empty() {
        return 5;
    }
    std::env::remove_var("PULSE_HTOK");
    // J13: the fallback shell is the user's: none of our plumbing (the
    // validated home — possibly the very value just refused).
    std::env::remove_var("PULSE_HOME");
    let argv: Vec<std::ffi::CString> = cmd.iter().map(|a| sys::cstr(a)).collect();
    let mut argp: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    argp.push(std::ptr::null());
    unsafe { libc::execvp(argp[0], argp.as_ptr()) };
    127
}

/// R16 (A4, Astra 7a): the capability word in `pulse-hold version`'s `caps`
/// list that says: an attach WITHOUT `--create` never runs its command — no
/// fallback shell on any failure (it ends, `NO_SHELL_RC`, its rc removed).
/// A skewed attach hands an existing session's attach only to a build that
/// is known to keep that promise (see `maybe_reexec`).
pub const ATTACH_ONLY_CAP: &str = "attach-only";

/// The `version` capabilities that prove a build keeps `ATTACH_ONLY_CAP`'s
/// promise: the word itself (R16 on), or R15's `kill-inst` — every build
/// that advertises it already ended a non-creating attach without a shell
/// (R12's `exec_fallback` rule, R15's refused-bridge rule).
const ATTACH_ONLY_PROOF: [&str; 2] = [ATTACH_ONLY_CAP, super::ctl::QUALIFIED_KILL_CAP];

/// The arguments of `pulse-hold attach` (`args`: everything after `attach`)
/// for a build that only ATTACHES: `--create` removed from the options
/// (never from the command after `--`). Pure.
pub(super) fn attach_only_args(args: &[String]) -> Vec<String> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    args.iter().enumerate().filter(|(i, a)| *i >= end || a.as_str() != "--create").map(|(_, a)| a.clone()).collect()
}

/// Version skew: a holder started by another Pulse version keeps running its
/// own binary. Attach through THAT binary, so client and holder always speak
/// one protocol. `args` are this attach's arguments (after `attach`).
///
/// R16 (A4, Astra 7a): the session EXISTS (its holder answers): the other
/// build is handed a NON-CREATING attach — `--create` dropped — and only
/// when it advertises that such an attach never runs its command
/// (`ATTACH_ONLY_PROOF`). R15 passed the original argv, `--create` included,
/// to an older build whose refused bridge ran its fallback shell: the
/// session token's rc a second time, beside the live session. A build that
/// cannot be shown to keep the promise is not handed the attach: the
/// connection ends here (`Some(NO_SHELL_RC)`, its rc removed — nothing will
/// source it; the session runs on). After a Pulse update EVERY reattach to
/// a session the previous build started comes through here.
///
/// Returns `None` when this build attaches itself (same build, no live
/// skewed holder, its build not installed, or the exec failed).
pub(super) fn maybe_reexec(run: &Path, id: &str, args: &[String]) -> Option<i32> {
    if std::env::var_os("PULSE_HOLD_REEXEC").is_some() {
        return None;
    }
    let sc = super::ctl::sidecar(run, id)?;
    let mine = sys::self_sha();
    if sc.proto == PROTO && (sc.build.is_empty() || sc.build == mine) {
        return None;
    }
    // Only a holder that is running NOW (same boot, socket answering): a
    // stale sidecar's pid may belong to anything after a reboot.
    if !super::ctl::sidecar_live(run, id, &sc) {
        return None;
    }
    // The holder's own build, found by its hash under ~/.pulse/rt and
    // verified before it runs (`/proc/<pid>/exe` of a non-dumpable holder
    // is unreadable to its own user).
    let Some(bin) = sys::verified_build(&sc.build) else {
        eprintln!(
            "pulse-hold: holder {} runs build {} which is not installed; attaching with this build",
            sc.pid,
            sys::build_label(&sc.build)
        );
        return None;
    };
    let caps = super::ctl::build_caps(&sc.build);
    if !caps.as_ref().is_ok_and(|c| c.iter().any(|w| ATTACH_ONLY_PROOF.contains(&w.as_str()))) {
        let why = match caps {
            Ok(_) => format!("build {} does not advertise {ATTACH_ONLY_CAP}", sys::build_label(&sc.build)),
            Err(e) => e,
        };
        drop_rc();
        eprintln!(
            "pulse-hold: holder {} runs another build that cannot be handed a non-creating attach ({why}); ending this connection (no shell started — the session runs on)",
            sc.pid
        );
        return Some(NO_SHELL_RC);
    }
    eprintln!(
        "pulse-hold: holder {} runs another build (proto {}) — attaching through its own binary {} (attach only: never creating)",
        sc.pid,
        sc.proto,
        bin.display()
    );
    std::env::set_var("PULSE_HOLD_REEXEC", "1");
    let exe = sys::cstr(&bin.to_string_lossy());
    let mut argv = vec![bin.to_string_lossy().into_owned(), "attach".to_string()];
    argv.extend(attach_only_args(args));
    let all: Vec<std::ffi::CString> = argv.iter().map(|a| sys::cstr(a)).collect();
    let mut p: Vec<*const libc::c_char> = all.iter().map(|a| a.as_ptr()).collect();
    p.push(std::ptr::null());
    unsafe { libc::execv(exe.as_ptr(), p.as_ptr()) };
    eprintln!("pulse-hold: re-exec failed ({}); attaching with this build", sys::errno());
    std::env::remove_var("PULSE_HOLD_REEXEC");
    None
}

/// What `hauth` brings back: the session secret, this connection's holder
/// token, and every byte the user typed around it — before it (type-ahead
/// into the reconnecting terminal) and right behind it — in order: the
/// session's first input, forwarded once, never dropped.
pub(super) struct Auth {
    pub secret: [u8; 32],
    pub htok: String,
    pub rest: Vec<u8>,
}

/// Most type-ahead kept while waiting for the secret line. R11: past it the
/// read does not end (that would hand the tty on while a credential may
/// still come): the oldest bytes are dropped, the last `TAIL_KEEP` kept —
/// enough for any line the read is waiting for.
const TYPEAHEAD_CAP: usize = 256 << 10;
const TAIL_KEEP: usize = 4096;

/// R11 (A3): after its close notice, how long the read waits on for the
/// credential or Pulse's refusal before it ENDS the connection (no plain
/// shell: one could receive the credential late).
const ACK_WAIT: Duration = Duration::from_secs(20);

/// R11 (A3): after a credential line's `^U`, how long the rest of
/// `SECRET_INERT_TRAILER` (one write with the line on Pulse's side) may take
/// to arrive before what came is taken as the user's.
const TRAILER_WAIT: Duration = Duration::from_secs(2);

/// R11 (A3): the attach's exit status when its read for the secret ended
/// with neither the credential nor Pulse's refusal (`AuthRead::Closed`).
pub(super) const AUTH_CLOSED_RC: i32 = 6;

/// What the bytes delivered so far settle (see `split_secret`).
pub(super) enum Split {
    /// The secret line: (secret, token, the bytes before the line's
    /// `SECRET_PREFIX` followed by the bytes after the line).
    Secret([u8; 32], String, Vec<u8>),
    /// A complete inert secret line whose trailer may still be on its way.
    Trailer,
    /// Pulse's refusal for THIS read (`verbs::noauth_line(nonce)` + `^U`):
    /// no credential follows. (`read_secret` never reads past its `^U`:
    /// what follows it is still in the terminal, the fallback's input.)
    Refused,
    /// Nothing complete yet.
    Open,
}

/// Split what the terminal delivered at the first complete secret line or
/// refusal of the read stamped `nonce`.
///
/// R10 (Section B's R-A1): the INERT form ends the secret line with `^U`
/// (0x15) and no CR — the line-kill of readline, zle and a canonical tty —
/// so a secret that lands at a shell prompt instead is erased: never run,
/// never in history. A `^U` ends a line only when that line holds the
/// secret or the refusal; anywhere else it is the user's own byte, kept as
/// type-ahead. The terminator is consumed. R11 (A3): so is the second,
/// harmless kill behind it (`x^U`, see `verbs::SECRET_INERT_TRAILER`) —
/// when exactly that follows; while only part of it has come, `Trailer`
/// (unless `last`: then what came is the user's).
pub(super) fn split_secret(seen: &[u8], nonce: &str, last: bool) -> Split {
    let tail = &verbs::SECRET_INERT_TRAILER[1..];
    let refusal = verbs::noauth_line(nonce);
    let mut line_start = 0;
    for (i, &c) in seen.iter().enumerate() {
        if c != b'\r' && c != b'\n' && c != INERT_END {
            continue;
        }
        let line = &seen[line_start..i];
        if c == INERT_END && !nonce.is_empty() && line.ends_with(refusal.as_bytes()) {
            return Split::Refused;
        }
        if c == INERT_END && memchr::memmem::rfind(line, verbs::SECRET_PREFIX.as_bytes()).is_none() {
            continue;
        }
        if let Some(at) = memchr::memmem::rfind(line, verbs::SECRET_PREFIX.as_bytes()) {
            if let Some((secret, htok)) = verbs::parse_secret_line(&line[at..]) {
                let mut user = seen[..line_start + at].to_vec();
                let mut after = &seen[i + 1..];
                // The line's own LF after its CR is not the user's.
                if c == b'\r' && after.first() == Some(&b'\n') {
                    after = &after[1..];
                }
                if c == INERT_END {
                    if after.starts_with(tail) {
                        after = &after[tail.len()..];
                    } else if tail.starts_with(after) && !last {
                        return Split::Trailer;
                    }
                }
                user.extend_from_slice(after);
                return Split::Secret(secret, htok, strip_refusals(user));
            }
        }
        line_start = i + 1;
    }
    Split::Open
}

/// The inert secret line's terminator: `^U`, the line-kill character.
const INERT_END: u8 = 0x15;

/// R12 (A5, Opus B R11-1): a refusal Pulse typed for ANOTHER read
/// (`PULSE-NOAUTH:<nonce>^U`, any nonce) is Pulse's bytes, not the user's:
/// it is taken out of the type-ahead the held session receives (R11 sent it
/// on, where the session's line editor killed it). Everything around it —
/// what the user typed before it on the same line included — is kept.
fn strip_refusals(mut v: Vec<u8>) -> Vec<u8> {
    let pre = verbs::NOAUTH_PREFIX.as_bytes();
    let mut from = 0;
    while let Some(at) = memchr::memmem::find(&v[from..], pre).map(|p| from + p) {
        let body = v[at + pre.len()..]
            .iter()
            .take(65)
            .take_while(|&&c| c.is_ascii_alphanumeric() || c == b':' || c == b'-')
            .count();
        let end = at + pre.len() + body;
        if (1..=64).contains(&body) && v.get(end) == Some(&INERT_END) {
            v.drain(at..=end);
            from = at;
        } else {
            from = at + 1;
        }
    }
    v
}

/// R12 (A2, Astra medium): how many bytes the read may take next without
/// reading past THIS read's refusal (`pat` = the refusal line + `^U`):
/// the bytes still missing from the longest partial refusal `seen` ends
/// with. A refusal can complete no earlier than that, so every byte typed
/// after it stays in the terminal for the fallback shell (R11 read 4 KiB at
/// a time, and a refusal coalesced with the next keystrokes swallowed them).
fn refusal_room(seen: &[u8], pat: &[u8], max: usize) -> usize {
    if pat.is_empty() {
        return max;
    }
    let have = (1..pat.len()).rev().find(|&k| seen.ends_with(&pat[..k])).unwrap_or(0);
    (pat.len() - have).clamp(1, max)
}

/// The `hauth` payload: the inert secret line is understood, this read
/// waits `AUTH_WAIT`, and (R11, A3: `verbs::HAUTH_ACK`) it never hands its
/// tty to a plain shell before Pulse refused it.
fn hauth_json() -> String {
    serde_json::json!({ "inert": 1, "wait_ms": AUTH_WAIT.as_millis() as u64, verbs::HAUTH_ACK: 1 }).to_string()
}

/// R11 (A3): the close notice — this read's own wait is over; it waits on
/// only for the credential or Pulse's refusal.
pub(super) fn hauth_closed_json() -> String {
    serde_json::json!({ verbs::HAUTH_CLOSED: 1, verbs::HAUTH_ACK: 1 }).to_string()
}

/// How a read for the secret ended.
pub(super) enum AuthRead {
    /// The credential.
    Got(Auth),
    /// Pulse refused this read: no credential can follow — the plain shell
    /// may have the tty.
    Refused,
    /// Neither came (or the tty is gone): the connection must END — no
    /// plain shell may read a tty a credential can still be typed into.
    Closed(&'static str),
}

/// The read's two waits (`AUTH_WAIT`, `ACK_WAIT` in production).
#[derive(Debug, Clone, Copy)]
pub(super) struct AuthWaits {
    pub ask: Duration,
    pub ack: Duration,
    pub trailer: Duration,
    /// R13 (A2): how long a creating attach waits for its holder's word
    /// (`READY_WAIT`; see `spawn_holder`).
    pub spawn: Duration,
    /// R15 (A10): how long the attach waits for the holder to take the
    /// connection and answer its request (`HANDSHAKE_WAIT`).
    pub handshake: Duration,
}

pub(super) const AUTH_WAITS: AuthWaits = AuthWaits { ask: AUTH_WAIT, ack: ACK_WAIT, trailer: TRAILER_WAIT, spawn: READY_WAIT, handshake: HANDSHAKE_WAIT };

/// R15 (A10, Opus B R14-2): the longest an attach waits for a session's
/// holder to accept its connection (`connect_bounded`) and to answer its
/// attach request with the first frame (as `ctl` waits for a reply). A
/// holder that is alive but wedged (stopped, deadlocked) made every
/// reattach hang forever; now the attach ends UNCERTAIN — `NO_SHELL_RC`,
/// no fallback beside a holder that may be live, nothing taken for stale.
pub(super) const HANDSHAKE_WAIT: Duration = Duration::from_secs(10);

/// R15 (A10): connect to a session's socket, bounded. A listener whose
/// backlog is full (a wedged holder no longer accepting) makes a unix
/// `connect` WAIT for room — up to the socket's send timeout, set to
/// `limit` here; then `WouldBlock`: unknown, never "gone".
pub(super) fn connect_bounded(path: &Path, limit: Duration) -> io::Result<UnixStream> {
    connect_until(path, Instant::now() + limit)
}

/// The time left until `until` — `TimedOut` once it has passed.
fn left_until(until: Instant) -> io::Result<Duration> {
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "the handshake's deadline passed"));
    }
    Ok(left)
}

/// `connect_bounded` against one monotonic DEADLINE. R16 (A7, Astra 11b):
/// each attempt waits only for the time still left — R15 set the full
/// limit once and retried an interrupted connect with it again, so a signal
/// arriving more often than the limit kept a wedged connect waiting forever.
pub(super) fn connect_until(path: &Path, until: Instant) -> io::Result<UnixStream> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: a fresh socket, owned by the stream from here on.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(sys::errno());
    }
    // SAFETY: `fd` is a valid socket nothing else owns.
    let s = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: plain old data, zeroed.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the session's socket path is too long"));
    }
    for (d, b) in addr.sun_path.iter_mut().zip(bytes) {
        *d = *b as libc::c_char;
    }
    let len = (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
    loop {
        // A full backlog makes a unix `connect` wait up to the socket's send
        // timeout: the time still left, recomputed for every attempt.
        s.set_write_timeout(Some(left_until(until)?.max(Duration::from_millis(1))))?;
        // SAFETY: a sockaddr_un of the given length, on our socket.
        if unsafe { libc::connect(fd, &addr as *const libc::sockaddr_un as *const libc::sockaddr, len) } == 0 {
            break;
        }
        let e = sys::errno();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    s.set_write_timeout(None)?;
    Ok(s)
}

/// R16 (A7, Astra 11b): a stream whose every read and write waits at most
/// for the time left until ONE deadline (`until`) — the attach handshake's:
/// its request, the first frame's header and its body. R15 set a socket
/// timeout, which bounds each system call: a holder that trickled the frame
/// a byte at a time restarted the wait with every byte. An interrupted call
/// is retried with the time still left; a call that times out before the
/// deadline (a spurious early wake) is retried too; past the deadline every
/// call fails `TimedOut`.
pub(super) struct Until<'a> {
    pub s: &'a UnixStream,
    pub until: Instant,
}

impl Read for Until<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        loop {
            self.s.set_read_timeout(Some(left_until(self.until)?.max(Duration::from_millis(1))))?;
            match (&*self.s).read(b) {
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
                r => return r,
            }
        }
    }
}

impl Write for Until<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        loop {
            self.s.set_write_timeout(Some(left_until(self.until)?.max(Duration::from_millis(1))))?;
            match (&*self.s).write(b) {
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
                r => return r,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// How an attach handshake (`handshake`) failed.
#[derive(Debug)]
pub(super) enum Handshake {
    /// The deadline passed (the holder is alive but not answering — it may
    /// be stopped, wedged or trickling: never taken for gone).
    TimedOut,
    /// The connection failed or closed (the holder went away).
    Failed(io::Error),
}

/// R16 (A7): the attach handshake on `stream` — the request written, the
/// first frame read whole — within ONE deadline `until` (the one its connect
/// already counted against); the stream's timeouts are cleared after (an
/// attached, idle session is silent). Shared by the tty and the pipe lanes.
pub(super) fn handshake_on(stream: &UnixStream, req: AttachReq, until: Instant) -> Result<H2C, Handshake> {
    let judge = |e: io::Error| if e.kind() == io::ErrorKind::TimedOut || Instant::now() >= until { Handshake::TimedOut } else { Handshake::Failed(e) };
    let mut u = Until { s: stream, until };
    wire::write_frame(&mut u, &C2H::Attach(req)).map_err(judge)?;
    let first = wire::read_frame::<H2C>(&mut u).map_err(judge)?;
    stream.set_read_timeout(None).and_then(|()| stream.set_write_timeout(None)).map_err(Handshake::Failed)?;
    Ok(first)
}

/// Read the secret line Pulse types after `hauth`, keeping everything else
/// the terminal delivers meanwhile (see `Auth`).
///
/// R11 (A3, Astra 3): the read OWNS the tty until Pulse said which: the
/// credential, or the refusal line for this read's `nonce`. When its own
/// wait (`waits.ask`) is over, or the type-ahead outgrew its cap, it says
/// so (the close notice, `hauth {"closed":1}` under the same nonce) and
/// reads on — discarding — for `waits.ack`: a credential that comes
/// meanwhile is still taken (this read still owns the tty); the refusal
/// ends it (`Refused`: Pulse writes the credential and the refusal under
/// one lock, at most one of them per read, so nothing can follow a
/// refusal). Neither, an EOF or a read error: `Closed` — the caller ends
/// the connection rather than exec a plain shell a late credential would
/// reach (R10 exec'd that shell when its 20 s were up).
pub(super) fn read_secret(fd: i32, out: &mut dyn Write, nonce: &str, waits: AuthWaits) -> AuthRead {
    let mut seen: Vec<u8> = Vec::new();
    let mut b = [0u8; 4096];
    let mut deadline = Instant::now() + waits.ask;
    let mut closed = false;
    let mut trailer_by: Option<Instant> = None;
    // R12 (A2): this read's refusal, as it ends (see `refusal_room`).
    let refusal: Vec<u8> = if nonce.is_empty() {
        Vec::new()
    } else {
        let mut r = verbs::noauth_line(nonce).into_bytes();
        r.push(INERT_END);
        r
    };
    loop {
        let now = Instant::now();
        if let Some(t) = trailer_by {
            if now >= t {
                // The rest of the trailer never came: what did is the user's.
                if let Split::Secret(secret, htok, rest) = split_secret(&seen, nonce, true) {
                    return AuthRead::Got(Auth { secret, htok, rest });
                }
                trailer_by = None;
                continue;
            }
        } else if now >= deadline || seen.len() > TYPEAHEAD_CAP {
            if seen.len() > TYPEAHEAD_CAP {
                seen.drain(..seen.len() - TAIL_KEEP);
            }
            if closed && now >= deadline {
                return AuthRead::Closed("Pulse neither sent the session secret nor refused it");
            }
            if !closed {
                // The close notice; from here on the read only waits for
                // Pulse's word (what is typed meanwhile is discarded).
                let _ = out.write_all(&verbs::osc(nonce, verbs::HAUTH, &hauth_closed_json()));
                let _ = out.flush();
                closed = true;
                deadline = now + waits.ack;
            }
            continue;
        }
        let left = trailer_by.unwrap_or(deadline).saturating_duration_since(now);
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let r = unsafe { libc::poll(&mut pfd, 1, left.as_millis().clamp(1, 1000) as i32) };
        if r <= 0 {
            continue;
        }
        // R12 (A2): never past the end of this read's refusal — what follows
        // it is the fallback shell's input, left in the terminal.
        let room = refusal_room(&seen, &refusal, b.len());
        // SAFETY: reads into a buffer of at least `room` bytes.
        let n = unsafe { libc::read(fd, b.as_mut_ptr() as *mut libc::c_void, room) };
        if n < 0 && sys::errno().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if n <= 0 {
            // A trailer half in when the tty went away: the credential is.
            if let Split::Secret(secret, htok, rest) = split_secret(&seen, nonce, true) {
                return AuthRead::Got(Auth { secret, htok, rest });
            }
            return AuthRead::Closed("the terminal closed while waiting for the session secret");
        }
        seen.extend_from_slice(&b[..n as usize]);
        match split_secret(&seen, nonce, false) {
            Split::Secret(secret, htok, rest) => return AuthRead::Got(Auth { secret, htok, rest }),
            Split::Refused => return AuthRead::Refused,
            Split::Trailer => {
                trailer_by.get_or_insert_with(|| Instant::now() + waits.trailer);
            }
            Split::Open => {}
        }
    }
}

pub(super) fn peer_label() -> String {
    // SSH_CONNECTION = "client_ip client_port server_ip server_port".
    std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|c| c.split_whitespace().next().map(|s| s.chars().take(64).collect()))
        .unwrap_or_default()
}

/// Why `spawn_holder` did not leave a running holder behind.
///
/// R13 (A2, Astra 3): R12 answered every failure after its fork with one
/// "holder did not come up", and the caller ran its command as a plain
/// shell — while the delayed holder could still run that same command (the
/// same rc, the same created token) a moment later: two shells, one
/// identity. A failure is now one of two kinds, and only one may fall back.
#[derive(Debug)]
pub(super) enum SpawnError {
    /// PROVEN: no holder this call started runs the command, nor ever will
    /// — the failure came before any fork, or the holder said it could not
    /// start the shell (`holder::STATUS_NO_SHELL`), or it ended before it
    /// said it was about to start one (its status pipe closed with no
    /// word). The caller may run the command itself.
    NotStarted(String),
    /// A holder was forked and may have started — or may still start — the
    /// session's shell with this command: no other shell may run it.
    Uncertain(String),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnError::NotStarted(w) | SpawnError::Uncertain(w) => f.write_str(w),
        }
    }
}

/// How long a creating attach waits for its holder to say it is up
/// (`holder::STATUS_READY`). A holder that ends sooner is known sooner (its
/// status pipe closes); this bounds only a holder that is alive and silent.
pub(super) const READY_WAIT: Duration = Duration::from_secs(10);

/// How long a holder started under `systemd-run` may take to say it is
/// starting before systemd-run is taken for hung (a dead user bus).
const SCOPE_WAIT: Duration = Duration::from_secs(4);

/// A pipe: (read end, write end). R14 (A1, Astra 1 / Neon 1 R13-1): each
/// end's inheritance across an exec is stated SEPARATELY — `cloexec_rd`,
/// `cloexec_wr` — never implied. R13's `status_pipe(inherit_wr)` always
/// closed the read end on exec; `start_in_scope` passed exactly that end to
/// systemd-run as `--secret-fd`, so every scoped holder found no secret,
/// ended, and the session fell back unscoped (killed at logout on
/// `KillUserProcesses=yes` hosts) with a false "no user bus" note.
pub(super) fn pipe_fds(cloexec_rd: bool, cloexec_wr: bool) -> io::Result<(i32, i32)> {
    let mut p = [0i32; 2];
    // SAFETY: two fds for a fresh pipe.
    if unsafe { libc::pipe(p.as_mut_ptr()) } != 0 {
        return Err(sys::errno());
    }
    set_inherit(p[0], !cloexec_rd);
    set_inherit(p[1], !cloexec_wr);
    Ok((p[0], p[1]))
}

/// `fd` survives an exec (`inherit`) or is closed by it.
pub(super) fn set_inherit(fd: i32, inherit: bool) {
    // SAFETY: fcntl on an fd the caller owns.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFD);
        if fl >= 0 {
            libc::fcntl(fd, libc::F_SETFD, if inherit { fl & !libc::FD_CLOEXEC } else { fl | libc::FD_CLOEXEC });
        }
    }
}

/// A status pipe: the read end is the waiter's alone (closed on exec); the
/// write end goes to the holder across an exec when `inherit_wr`.
fn status_pipe(inherit_wr: bool) -> io::Result<(i32, i32)> {
    pipe_fds(true, !inherit_wr)
}

/// R14 (A2, Astra 2): why a creation reservation (`reserve_creation`) was
/// not taken.
pub(super) enum Reserve {
    /// Another starter holds it — a creating attach, or a holder it started
    /// that has neither bound its socket nor ended: it may still start the
    /// session's shell.
    Busy,
    /// The lock itself failed (open, flock): nothing was started.
    Failed(io::Error),
}

/// R14 (A2, Astra 2): take session `id`'s creation reservation — `<id>.lock`
/// in `run`, `flock`ed EXCLUSIVE, CHECKED (R13 ignored the result), and the
/// path re-checked to name the locked file (a lock removed and re-created
/// meanwhile guards nothing). Waits at most `wait` for a starter that holds
/// it. The descriptor is close-on-exec; the reservation is TRANSFERRED to
/// the holder that is started (it inherits the open file and keeps it until
/// its socket is bound, or it ends) — never released with `LOCK_UN`, which
/// releases it for every process sharing it.
pub(super) fn reserve_creation(run: &Path, id: &str, wait: Duration) -> Result<i32, Reserve> {
    use std::os::unix::fs::MetadataExt;
    let path = run.join(format!("{id}.lock"));
    let lockp = sys::cstr(&path.to_string_lossy());
    let until = Instant::now() + wait;
    let mut said_busy = false;
    loop {
        // SAFETY: a NUL-terminated path; a fresh fd owned from here on.
        let fd = unsafe { libc::open(lockp.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOFOLLOW, 0o600) };
        if fd < 0 {
            return Err(Reserve::Failed(sys::errno()));
        }
        let got = loop {
            // SAFETY: a valid fd.
            if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break Ok(());
            }
            let e = sys::errno();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EWOULDBLOCK) => {
                    if !said_busy {
                        said_busy = true;
                        #[cfg(test)]
                        TEST_RESERVATION_BUSY.with(|h| {
                            if let Some(f) = h.borrow_mut().take() {
                                f();
                            }
                        });
                    }
                    if Instant::now() >= until {
                        break Err(Reserve::Busy);
                    }
                    // A bounded wait for the holder's own release (its bind
                    // or its end), polled.
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => break Err(Reserve::Failed(e)),
            }
        };
        if let Err(e) = got {
            close_fd(fd);
            return Err(e);
        }
        // The path must still name the file locked.
        // SAFETY: a stat out-parameter of the right type.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: a valid fd.
        let same = unsafe { libc::fstat(fd, &mut st) } == 0
            && std::fs::symlink_metadata(&path).is_ok_and(|m| m.dev() == st.st_dev && m.ino() == st.st_ino);
        if same {
            return Ok(fd);
        }
        close_fd(fd);
        if Instant::now() >= until {
            return Err(Reserve::Busy);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: run once when `reserve_creation` first finds the
    /// reservation held by another starter (the witness that a second
    /// creator reached the contested lock).
    pub(super) static TEST_RESERVATION_BUSY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

fn close_fd(fd: i32) {
    // SAFETY: an fd the caller owns and gives up.
    unsafe { libc::close(fd) };
}

/// Create the holder for `a.id` (double-fork, or a systemd user scope when
/// logind would otherwise kill it at logout and linger is on). Returns once
/// it said it is up (its socket accepts): `Ok(true)` when THIS call created
/// it, `Ok(false)` when a concurrent attach did first.
///
/// R13 (A2): readiness is REPORTED, not polled for: the holder writes its
/// words on a status pipe (`holder::STATUS_*`) — "starting the shell" just
/// before it forks it, "no shell" when that fork failed, "ready" once its
/// socket is bound — and the pipe closes when it ends. What the words prove
/// decides between `SpawnError::NotStarted` (the caller may fall back) and
/// `SpawnError::Uncertain` (it may not); see `await_ready`.
///
/// (There is no "end whatever holds this id first" here: an attach client
/// can prove nothing about a holder it did not create, so it never ends
/// one. Each holder incarnation gets its own id from Pulse.)
pub(super) fn spawn_holder(run: &Path, a: &AttachArgs, cols: u16, rows: u16, secret: [u8; 32], ready_wait: Duration) -> Result<bool, SpawnError> {
    let not_started = |e: io::Error| SpawnError::NotStarted(e.to_string());
    // R13 (A3): never a holder from an image no build holds (it was
    // collected and could not be installed again): proven, nothing started.
    if let Some(why) = &a.build_unheld {
        return Err(SpawnError::NotStarted(format!(
            "this build was removed and could not be installed again ({why}); Pulse uploads it again on the next connection"
        )));
    }
    // R14 (A2, Astra 2): the creation reservation — checked, and handed to
    // the holder this call starts (see `reserve_creation`).
    let lock = match reserve_creation(run, &a.id, ready_wait) {
        Ok(fd) => fd,
        Err(Reserve::Failed(e)) => return Err(SpawnError::NotStarted(format!("the session's creation lock could not be taken: {e}"))),
        Err(Reserve::Busy) => {
            return Err(SpawnError::Uncertain(
                "another connection is creating this session (its holder may still start the session's shell)".into(),
            ))
        }
    };
    let sock = run.join(format!("{}.sock", a.id));
    let result = (|| {
        // K10: only a PROVEN absence starts a holder under this id — one
        // whose socket could not be checked may be running.
        // R16 (A3, Neon 1 F5 / Neon 2 N15-3): and that is UNCERTAIN, never
        // "not started": the session may be live behind a socket that could
        // not be judged (a wedged holder's full backlog, a holder some other
        // creator bound meanwhile) — the caller must not run its command
        // beside it. R15 said `NotStarted` and the tty lane ran the fallback.
        match super::ctl::path_verdict(&sock) {
            super::ctl::Liveness::Live => return Ok(false), // another attach created it meanwhile
            super::ctl::Liveness::Stale => {}
            super::ctl::Liveness::Unknown(why) => return Err(SpawnError::Uncertain(format!("the session's socket could not be checked: {why}"))),
        }
        let lg = logind::verdict();
        let mut persist = lg.verdict.clone();
        let (rd, wr) = status_pipe(false).map_err(not_started)?;
        // The holder's status words; its write end is the holder's only.
        let (srd, swr) = match status_pipe(true) {
            Ok(p) => p,
            Err(e) => {
                close_fd(rd);
                close_fd(wr);
                return Err(not_started(e));
            }
        };
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let e = sys::errno();
            for fd in [rd, wr, srd, swr] {
                close_fd(fd);
            }
            return Err(not_started(e));
        }
        if pid == 0 {
            close_fd(wr);
            close_fd(srd);
            unsafe { libc::setsid() };
            // The secret is read HERE, once: a systemd-run that fails after
            // consuming a pipe must not leave the fallback without it.
            let secret = read_secret_fd(rd);
            if lg.use_scope {
                let fds = ScopeFds { status: swr, lock };
                if start_in_scope(a, (cols, rows), &lg.verdict, &secret, fds, ready_wait) {
                    unsafe { libc::_exit(0) };
                }
                // No systemd-run after all (and PROVEN: no holder under it
                // started a shell): plain double fork below — and honestly
                // so: outside a scope, logind may end it at logout. R15 (A3):
                // the attach is TOLD it is proven (see `await_ready`).
                let _ = sys::write_all_fd(swr, &[holder::STATUS_SCOPE_SILENT]);
                persist = "scope-failed".to_string();
            }
            let pid2 = unsafe { libc::fork() };
            if pid2 != 0 {
                // (A failed fork: the status pipe closes unannounced —
                // proven, nothing started.)
                unsafe { libc::_exit(0) };
            }
            // R14 (A2): the reservation goes with the holder (kept open
            // across the detach) until its socket is bound or it ends.
            detach_stdio(&[swr, lock]);
            holder::holder_main(HoldArgs {
                id: a.id.clone(),
                cols,
                rows,
                cmd: a.cmd.clone(),
                secret,
                reap_days: a.reap_days,
                ring_mb: a.ring_mb,
                persist,
                status_fd: swr,
                run: Some(run.to_path_buf()),
                lock_fd: lock,
            });
        }
        close_fd(rd);
        // Only the holder's side may keep the status pipe open: its end of
        // it closing is what proves it ended.
        close_fd(swr);
        let _ = sys::write_all_fd(wr, &secret);
        close_fd(wr);
        let verdict = await_ready(srd, ready_wait, lg.use_scope);
        close_fd(srd);
        // The first child: gone at once on the double-fork path; on the
        // scope path it relays the holder's words — nothing it could still
        // say changes this verdict.
        let mut st = 0;
        // SAFETY: our own child, not yet reaped (its pid cannot be reused).
        unsafe {
            if libc::waitpid(pid, &mut st, libc::WNOHANG) == 0 {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut st, 0);
            }
        }
        verdict.map(|()| true)
    })();
    // R14 (A2, Astra 2): only OUR descriptor is closed — the reservation
    // stays with a holder that still has it (released when that holder's
    // socket is bound, or it ends). R13 `flock(LOCK_UN)`ed here, which
    // releases the lock for every process sharing it: a second creating
    // attach then started a second shell beside a holder that had only
    // timed out.
    close_fd(lock);
    // A holder that ended before starting anything because the session
    // came up meanwhile (`holder_main`'s staleness proof): it is up.
    // R16 (A3): a socket that cannot be judged here is UNCERTAIN — the
    // holder that ended may have ended exactly because it met a live (or
    // unverifiable) endpoint; R15 kept `NotStarted` and fell back beside it.
    match result {
        Err(SpawnError::NotStarted(why)) => match super::ctl::path_verdict(&sock) {
            super::ctl::Liveness::Live => Ok(false),
            super::ctl::Liveness::Stale => Err(SpawnError::NotStarted(why)),
            super::ctl::Liveness::Unknown(e) => Err(SpawnError::Uncertain(format!("{why}; and the session's socket could not be checked afterwards: {e}"))),
        },
        r => r,
    }
}

/// The descriptors `start_in_scope` hands across systemd-run: the attach's
/// status pipe (relayed to) and the creation reservation (inherited by the
/// holder, see `reserve_creation`).
pub(super) struct ScopeFds {
    pub status: i32,
    pub lock: i32,
}

/// R13 (A2): wait at most `wait` for what a holder's status pipe `fd`
/// proves (see `holder::STATUS_*`):
/// - "ready" → `Ok`;
/// - "no shell" → `NotStarted` (it could not fork the shell, and ended);
/// - the pipe closed with no word → `NotStarted` (it ended before it was
///   about to start the shell: nothing runs the command);
/// - the pipe closed after "starting" → `Uncertain` (the shell may run);
/// - nothing decisive within `wait` → `Uncertain`: a holder that is alive
///   and silent may still start the shell later.
///
/// R15 (A3, Astra 4): on the systemd-scope route (`scoped`) the pipe's
/// writer is the RELAY (the first child), not the holder: its close without
/// a word proves nothing about a scoped holder it started — a relay that
/// died (killed, OOM) leaves that holder running, maybe about to start the
/// shell. There, "closed with no word" is `NotStarted` only after the relay
/// said `holder::STATUS_SCOPE_SILENT` (it proved no scoped holder spoke, and
/// a plain holder follows on the same pipe); otherwise `Uncertain`. R14
/// took it for `NotStarted` and ran the fallback shell beside the scoped one.
pub(super) fn await_ready(fd: i32, wait: Duration, scoped: bool) -> Result<(), SpawnError> {
    let until = Instant::now() + wait;
    let mut started = false;
    let mut scope_silent = false;
    let mut b = [0u8; 64];
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(SpawnError::Uncertain(if started {
                "the session holder started the session's shell but did not come up in time".into()
            } else {
                "the session holder did not report in time (it may still start the session's shell)".into()
            }));
        }
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut pfd, 1, left.as_millis().clamp(1, 1000) as i32) } <= 0 {
            continue;
        }
        // SAFETY: reads into a buffer of the given length.
        let n = unsafe { libc::read(fd, b.as_mut_ptr() as *mut libc::c_void, b.len()) };
        if n < 0 {
            let e = sys::errno();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(SpawnError::Uncertain(format!("the session holder's status could not be read ({e})")));
        }
        if n == 0 {
            return Err(if started {
                SpawnError::Uncertain("the session holder ended after it started the session's shell".into())
            } else if scoped && !scope_silent {
                SpawnError::Uncertain("the systemd scope's relay ended without a word (a holder it started may still start the session's shell)".into())
            } else {
                SpawnError::NotStarted("the session holder ended before it started the session's shell".into())
            });
        }
        for &c in &b[..n as usize] {
            match c {
                holder::STATUS_READY => return Ok(()),
                holder::STATUS_NO_SHELL => return Err(SpawnError::NotStarted("the session holder could not start the session's shell".into())),
                holder::STATUS_STARTING => started = true,
                holder::STATUS_SCOPE_SILENT => scope_silent = true,
                _ => {}
            }
        }
    }
}

/// In the first child: start the holder under `systemd-run --user --scope`
/// (logind would otherwise end it at logout), its status words relayed to
/// `status` (the attach's pipe). True when the holder REPORTED — it is up,
/// it said it could not start the shell, or it said it is starting one
/// (then no second holder may start one, whatever follows); false when it
/// is PROVEN that no holder under systemd-run said it is starting a shell
/// (systemd-run could not register the scope, or hung and was stopped
/// first): the caller then starts the holder itself.
pub(super) fn start_in_scope(a: &AttachArgs, (cols, rows): (u16, u16), verdict: &str, secret: &[u8; 32], fds: ScopeFds, ready_wait: Duration) -> bool {
    let ScopeFds { status, lock } = fds;
    // The holder's status words: their write end crosses the exec.
    let Ok((qr, qw)) = pipe_fds(true, false) else { return false };
    // R14 (A1): the secret — its READ end crosses the exec (`--secret-fd`),
    // its write end is ours only.
    let Ok((srd, swr)) = pipe_fds(false, true) else {
        close_fd(qr);
        close_fd(qw);
        return false;
    };
    // The scope makes the holder a unit of the user's systemd manager (kept
    // alive by linger) instead of a member of this login session's scope,
    // which logind tears down at logout. R14 (A1): exec'd as the HELD
    // build's binary (`a.bin`), never a deleted image.
    let me = a
        .bin
        .clone()
        .or_else(|| std::env::current_exe().ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let unit = format!("--unit=pulse-hold-{}", &a.id[..a.id.len().min(36)]);
    let mut argv: Vec<String> = vec![
        "systemd-run".into(),
        "--user".into(),
        "--scope".into(),
        "--quiet".into(),
        "--collect".into(),
        unit,
        "--".into(),
        me,
        "__hold".into(),
        "--id".into(),
        a.id.clone(),
        "--size".into(),
        format!("{cols}x{rows}"),
        "--reap-days".into(),
        a.reap_days.to_string(),
        "--ring-mb".into(),
        a.ring_mb.to_string(),
        "--persist".into(),
        verdict.to_string(),
        "--secret-fd".into(),
        srd.to_string(),
        "--status-fd".into(),
        qw.to_string(),
        // R14 (A2): the creation reservation, held by the holder until its
        // socket is bound (an older holder build ignores the flag).
        "--lock-fd".into(),
        lock.to_string(),
        "--".into(),
    ];
    argv.extend(a.cmd.iter().cloned());
    let c: Vec<std::ffi::CString> = argv.iter().map(|s| sys::cstr(s)).collect();
    let mut cp: Vec<*const libc::c_char> = c.iter().map(|s| s.as_ptr()).collect();
    cp.push(std::ptr::null());
    // systemd-run in a grandchild, watched: when it cannot register the
    // scope (no user bus — "Failed to connect to bus") it exits, and the
    // holder still starts as a plain double fork instead of the session
    // silently not being held at all.
    let g = unsafe { libc::fork() };
    if g == 0 {
        // Its holder speaks on `qw` only: the attach's pipe is relayed.
        close_fd(status);
        // R14 (A2): the reservation crosses the exec to the holder.
        set_inherit(lock, true);
        unsafe {
            libc::execvp(cp[0], cp.as_ptr());
            libc::_exit(127);
        }
    }
    close_fd(srd);
    close_fd(qw);
    if g > 0 {
        let _ = sys::write_all_fd(swr, secret);
    }
    close_fd(swr);
    if g < 0 {
        close_fd(qr);
        return false;
    }
    let reported = relay_scope(qr, status, g, ready_wait);
    close_fd(qr);
    reported
}

/// `start_in_scope`'s watch over systemd-run (pid `g`): the holder's words
/// on `qr` are relayed to `status` as they come. True once one of them
/// settles the attach's verdict (see `await_ready`), or once the holder
/// said it is starting the shell; false when it is proven that it said
/// neither: every writer of `qr` is gone first (systemd-run exited), or
/// nothing came within `SCOPE_WAIT` and systemd-run was stopped (what it
/// got out before it died is still read and counted).
pub(super) fn relay_scope(qr: i32, status: i32, g: i32, ready_wait: Duration) -> bool {
    let t0 = Instant::now();
    let mut started = false;
    let mut b = [0u8; 64];
    let relay = |b: &[u8], started: &mut bool| -> bool {
        let _ = sys::write_all_fd(status, b);
        *started |= b.contains(&holder::STATUS_STARTING);
        b.contains(&holder::STATUS_READY) || b.contains(&holder::STATUS_NO_SHELL)
    };
    loop {
        if t0.elapsed() >= if started { ready_wait } else { SCOPE_WAIT } {
            if started {
                // It said it is starting the shell: the attach's own wait
                // decides; no second holder.
                return true;
            }
            // systemd-run hung (a dead user bus): stopped — and whatever it
            // or its holder said before it died still counts.
            unsafe {
                libc::kill(g, libc::SIGKILL);
                let mut st = 0;
                libc::waitpid(g, &mut st, 0);
            }
            let _ = sys::set_nonblocking(qr, true);
            loop {
                // SAFETY: reads into a buffer of the given length.
                let n = unsafe { libc::read(qr, b.as_mut_ptr() as *mut libc::c_void, b.len()) };
                if n > 0 {
                    if relay(&b[..n as usize], &mut started) {
                        return true;
                    }
                    continue;
                }
                if n < 0 && sys::errno().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if n == 0 || started {
                    // EOF: every writer is gone — what they said is all
                    // there is (R14: only EOF proves it).
                    return started;
                }
                // R14 (A2, Astra 2): `EAGAIN` (or an error) after stopping
                // systemd-run proves nothing — another process still holds
                // the holder's status pipe (a starter systemd-run forked
                // before it died) and may yet start the session's shell. Not
                // proven silent: the attach is told a holder may be starting
                // (its verdict is `Uncertain`, no second holder).
                let _ = sys::write_all_fd(status, &[holder::STATUS_STARTING]);
                return true;
            }
        }
        let mut pfd = libc::pollfd { fd: qr, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut pfd, 1, 50) } <= 0 {
            continue;
        }
        // SAFETY: reads into a buffer of the given length.
        let n = unsafe { libc::read(qr, b.as_mut_ptr() as *mut libc::c_void, b.len()) };
        if n < 0 && sys::errno().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if n < 0 && !started {
            // R14 (A2): a failed read proves no writer gone: not silent.
            let _ = sys::write_all_fd(status, &[holder::STATUS_STARTING]);
            return true;
        }
        if n <= 0 {
            // Every writer is gone: systemd-run exited (it could not
            // register the scope), or its holder ended.
            let mut st = 0;
            // SAFETY: our own child, not yet reaped.
            unsafe {
                if libc::waitpid(g, &mut st, libc::WNOHANG) == 0 {
                    libc::kill(g, libc::SIGKILL);
                    libc::waitpid(g, &mut st, 0);
                }
            }
            return started;
        }
        if relay(&b[..n as usize], &mut started) {
            return true;
        }
    }
}

pub fn read_secret_fd(fd: i32) -> [u8; 32] {
    let mut s = [0u8; 32];
    let mut got = 0;
    while got < 32 {
        let n = unsafe { libc::read(fd, s[got..].as_mut_ptr() as *mut libc::c_void, 32 - got) };
        if n <= 0 {
            break;
        }
        got += n as usize;
    }
    unsafe { libc::close(fd) };
    if got < 32 {
        // Never run a holder with a guessable secret.
        unsafe { libc::_exit(7) };
    }
    s
}

/// Fully detach from the sshd session: no inherited fds (the sshd pty would
/// otherwise stay pinned open by us), stdio on /dev/null.
pub fn detach_stdio(keep: &[i32]) {
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        libc::dup2(null, 0);
        libc::dup2(null, 1);
        libc::dup2(null, 2);
    }
    sys::close_fds_from(3, keep);
}

pub fn cmd_attach(args: &[String]) -> i32 {
    // R10 (Astra 9): this build is in use from the first step on — marked
    // used and held (`sys::BUILD_LOCK`) for as long as this process runs it,
    // and BEFORE any re-exec: an install that keeps being re-executed into
    // another build still refreshes its own (R9 marked only after the
    // attach, so a re-exec never marked the build that was invoked).
    //
    // R13 (A3, Opus B R12-1): the build held is the RUNNING image — one a
    // collection took between this exec and the hold is installed again
    // from the image itself (`sys::hold_own_build`). When that fails, this
    // attach starts no holder (`spawn_holder`): a session would run from a
    // deleted binary that no later Pulse can find, re-exec or end. It may
    // still attach to a session that runs (its own build, held by it).
    let own = sys::hold_own_build();
    let mut a = match parse(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("pulse-hold attach: {e}");
            return 2;
        }
    };
    let _use = own_build_into(&mut a, own);
    let run = sys::run_dir();
    if let Ok(run) = &run {
        if let Some(rc) = maybe_reexec(run, &a.id, args) {
            return rc;
        }
        if a.pipe {
            return super::pipe::run(run, a);
        }
    }
    // PULSE_HTOK on the command line is a one-shot NONCE (argv is world-
    // readable): it stamps `hauth` only. The token every later verb is
    // stamped with comes back in the secret line, over the encrypted link.
    let nonce = std::env::var("PULSE_HTOK").unwrap_or_else(|_| pulse_hold::hex(&sys::random_bytes::<8>()));
    // The secret will sit in this process's memory: same-uid processes
    // must not be able to read it out (or core-dump it).
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    attach_tty(&a, run, 0, &mut io::stdout(), &nonce, AUTH_WAITS)
}

/// What this attach's own build came to, applied to its arguments: a held
/// build's binary is what a scoped holder is exec'd as (R14, A1: after a
/// reinstall it is not `current_exe()`); an unheld one starts no holder
/// (R13, A3). The held use is returned (kept for the process's life).
pub(super) fn own_build_into(a: &mut AttachArgs, own: sys::OwnBuild) -> Option<sys::BuildUse> {
    match own {
        sys::OwnBuild::Held(u) => {
            a.bin = Some(u.bin.clone());
            Some(u)
        }
        sys::OwnBuild::NotABuild => None,
        sys::OwnBuild::Unheld(why) => {
            a.build_unheld = Some(why);
            None
        }
    }
}

/// The tty lane of `cmd_attach` from raw mode on: `fd` is the terminal
/// (0 in production), `out` the stream `hauth` goes to (stdout).
pub(super) fn attach_tty(a: &AttachArgs, run: io::Result<PathBuf>, fd: i32, out: &mut dyn Write, nonce: &str, waits: AuthWaits) -> i32 {
    // Raw mode keeps what is already queued: keystrokes typed into the
    // reconnecting terminal are the session's first input (read_secret
    // separates them from the secret line and keeps their order).
    let tty = RawTty::enter(fd);
    let run = match run {
        Ok(r) => r,
        Err(e) => return exec_fallback(&tty, a, &e.to_string()),
    };
    // R12 (A3, Astra 3): the handshake (and its `ack`) is advertised only
    // on a terminal that IS raw: in a cooked one the credential would echo
    // and its own `^U` would erase it. Nothing is asked — so Pulse types
    // nothing — and this connection does not attach.
    if tty.state == RawState::Failed {
        return exec_fallback(&tty, a, "the terminal could not be put in raw mode, so no session secret was asked for");
    }
    // R10 (R-A1): Pulse may answer with the INERT line (`^U`-terminated,
    // see `split_secret`); how long this read waits is said, so Pulse never
    // answers a read that has ended.
    let _ = out.write_all(&verbs::osc(nonce, verbs::HAUTH, &hauth_json()));
    let _ = out.flush();
    // R11 (A3): a plain shell gets this tty only once Pulse said no
    // credential follows; otherwise the connection ends (see `read_secret`).
    let auth = match read_secret(fd, out, nonce, waits) {
        AuthRead::Got(auth) => auth,
        AuthRead::Refused => return exec_fallback(&tty, a, "Pulse sent no session secret"),
        AuthRead::Closed(why) => {
            tty.restore();
            drop_rc();
            eprintln!("pulse-hold: {why}; ending this connection (a plain shell here could still receive it)");
            return AUTH_CLOSED_RC;
        }
    };
    let Auth { secret, htok, rest } = auth;
    let htok = if htok.is_empty() { nonce.to_string() } else { htok };
    let (cols, rows) = a.size.or_else(|| sys::get_winsize(fd)).unwrap_or((80, 24));
    let sock = run.join(format!("{}.sock", a.id));
    let mut created_here = false;
    // R16 (A7, Astra 11b): ONE deadline for the handshake with an existing
    // session — its connect, the request, the first frame's header and body.
    let mut until = Instant::now() + waits.handshake;
    let stream = match connect_until(&sock, until) {
        Ok(s) => s,
        // R15 (A10): only a PROVEN absence (no socket, nobody listening)
        // creates; a connect that could not be judged (a wedged holder's
        // full backlog, permissions) may face a live session — attach-only.
        Err(e) if super::ctl::connect_verdict(&Err(io::Error::new(e.kind(), ""))) != super::ctl::Liveness::Stale => {
            return fallback_after_spawn(&tty, a, false, &format!("the session's socket could not be checked ({e})"));
        }
        Err(_) if a.create => {
            match spawn_holder(&run, a, cols, rows, secret, waits.spawn) {
                Ok(c) => created_here = c,
                Err(SpawnError::NotStarted(e)) => return exec_fallback(&tty, a, &format!("could not start the session holder: {e}")),
                // R13 (A2): a holder that may run the command (the same
                // rc) is as good as one this attach created: no second shell.
                Err(SpawnError::Uncertain(e)) => return fallback_after_spawn(&tty, a, true, &e),
            }
            // The session's own handshake starts now (the holder's start
            // had its own wait, `waits.spawn`).
            until = Instant::now() + waits.handshake;
            match connect_until(&sock, until) {
                Ok(s) => s,
                Err(e) => return fallback_after_spawn(&tty, a, created_here, &format!("holder socket: {e}")),
            }
        }
        // R16 (A10): attach-only, and no socket answers: "absent" only when
        // PROVEN under the id's creation reservation (no holder starting
        // either) — said in-band (`hnote` absent, stamped with this read's
        // nonce) and by `ATTACH_ABSENT_RC`; otherwise uncertain (rc 8). No
        // shell either way, the rc removed. (R15: exit 3, unproven.)
        Err(e) => {
            tty.restore();
            drop_rc();
            return match proven_absent(&run, &a.id) {
                Ok(()) => {
                    let json = serde_json::json!({ "kind": verbs::NOTE_ABSENT, "text": format!("no session {} on this host", a.id) }).to_string();
                    let _ = out.write_all(&verbs::osc(nonce, verbs::HNOTE, &json));
                    let _ = out.flush();
                    eprintln!("pulse-hold: no session {} runs on this host ({e}); this connection only attaches — nothing started", a.id);
                    verbs::ATTACH_ABSENT_RC
                }
                Err(why) => {
                    eprintln!("pulse-hold: session {} not reachable and not proven gone ({why}); this connection only attaches — nothing started", a.id);
                    NO_SHELL_RC
                }
            };
        }
    };
    let link = Link { secret, htok, cols, rows, created_here, early: rest, handshake: waits.handshake, until };
    bridge(stream, a, &tty, link)
}

/// R16 (A10): is session `id` PROVEN absent from `run`? Decided under its
/// creation reservation (taken without waiting): with it held nothing can be
/// starting under the id, and the socket must provably not answer (none, or
/// nobody listening). A held (or unusable) reservation, or a socket that
/// answers or cannot be judged, is not a proof: Err says why.
pub(super) fn proven_absent(run: &Path, id: &str) -> Result<(), String> {
    let lock = match reserve_creation(run, id, Duration::ZERO) {
        Ok(fd) => fd,
        Err(Reserve::Busy) => return Err("a holder may be starting under this id".into()),
        Err(Reserve::Failed(e)) => return Err(format!("its creation reservation could not be checked ({e})")),
    };
    let v = super::ctl::sock_verdict(run, id);
    close_fd(lock);
    match v {
        super::ctl::Liveness::Stale => Ok(()),
        super::ctl::Liveness::Live => Err("its holder answers now".into()),
        super::ctl::Liveness::Unknown(why) => Err(format!("its socket could not be checked ({why})")),
    }
}

/// The end of an attach whose link to a holder failed AFTER that holder
/// was found or started — it never runs a shell (`NO_SHELL_RC`):
///  - R12 (A1): a holder THIS attach created (`created_here`) already runs
///    `a.cmd` — its rc, its token: no second shell may run the same rc. The
///    rc stays (that holder's shell sources and removes it).
///  - R15 (A4, Astra 6, live leg; agreed with r15-b): a holder this attach
///    did NOT create — an existing session it connected to (that refused
///    it, closed, or never answered), or one a concurrent attach created —
///    may run the session's rc and token already. The attach is then
///    ATTACH-ONLY whatever `--create` said: no fallback shell, its own rc
///    removed (nothing will source it). R14 `exec_fallback`ed here: a
///    refused bridge to an existing holder ran the session token's rc a
///    second time.
pub(super) fn fallback_after_spawn(tty: &RawTty, _a: &AttachArgs, created_here: bool, why: &str) -> i32 {
    tty.restore();
    if created_here {
        eprintln!("pulse-hold: {why}; the session's shell was started by this connection — ending it (no second shell)");
    } else {
        drop_rc();
        eprintln!("pulse-hold: {why}; a session exists under this id — this connection only attaches to it, and ends (no shell started)");
    }
    NO_SHELL_RC
}

/// What one attach brings to the holder.
struct Link {
    secret: [u8; 32],
    htok: String,
    cols: u16,
    rows: u16,
    created_here: bool,
    /// Keystrokes typed around the secret line (before and behind it).
    early: Vec<u8>,
    /// R15 (A10): how long the holder may take to answer the request.
    handshake: Duration,
    /// R16 (A7): the handshake's one deadline (its connect counted).
    until: Instant,
}

fn bridge(stream: UnixStream, a: &AttachArgs, tty: &RawTty, link: Link) -> i32 {
    let Link { secret, htok, cols, rows, created_here, early, handshake, until } = link;
    let fail = |why: &str| -> i32 { fallback_after_spawn(tty, a, created_here, why) };
    let req = AttachReq {
        proto: PROTO,
        cols,
        rows,
        since: a.since.clone(),
        htok,
        secret: secret.to_vec(),
        agent_sock: std::env::var("SSH_AUTH_SOCK").ok(),
        peer: peer_label(),
        pipe: false,
    };
    let w = match stream.try_clone() {
        Ok(w) => w,
        Err(e) => return fail(&e.to_string()),
    };
    // ONE writer for the socket: input and resize frames are written whole,
    // never interleaved (two threads on dup'ed fds would splice frames).
    let w = Arc::new(Mutex::new(w));
    let send = |w: &Arc<Mutex<UnixStream>>, m: &C2H| -> bool {
        let mut g = w.lock().unwrap_or_else(|e| e.into_inner());
        wire::write_frame(&mut *g, m).is_ok()
    };
    // TEST ONLY (harness S27): the attach request is held back so the
    // creator's snapshot is taken while the shell's output is already in
    // the ring (inside a string it opened).
    #[cfg(feature = "test-faults")]
    if let Some(ms) = std::env::var("PULSE_HOLD_TEST_HELLO_DELAY_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(std::time::Duration::from_millis(ms.min(10_000)));
    }
    // R15 (A10): the handshake is bounded — a holder that is alive but
    // wedged never answers (see `HANDSHAKE_WAIT`). R16 (A7): by ONE deadline
    // (`until`, its connect counted): the request, and the first frame —
    // output (attached) or a refusal — header and body; the stream is
    // unbounded again after it (an idle session is silent).
    let first = match handshake_on(&stream, req, until) {
        Ok(f) => f,
        Err(Handshake::TimedOut) => {
            return fail(&format!("the session holder did not answer within {}s (alive but not answering: it may be stopped, busy or trickling — not known gone)", handshake.as_secs()))
        }
        Err(Handshake::Failed(e)) => return fail(&format!("holder closed the connection ({e})")),
    };
    let mut rd = match stream.try_clone() {
        Ok(r) => r,
        Err(e) => return fail(&e.to_string()),
    };
    let mut out = io::stdout().lock();
    match first {
        H2C::Output(b) => {
            let _ = out.write_all(&b);
            let _ = out.flush();
        }
        H2C::Refused(r) => return fail(&format!("holder refused: {r}")),
        H2C::Exit(c) => return c,
        _ => return fail("unexpected holder reply"),
    }
    // Attached to a session that already existed: the rcfile (and the hook
    // token in it) we were handed for a fresh shell will never be sourced —
    // remove it now. A shell this attach created sources it and deletes it
    // itself (removing it here would race that read).
    if !created_here {
        drop_rc();
    }
    // Every attach tidies up: stale sockets and old binary versions (this
    // build was marked used, and is held, since `cmd_attach` began).
    std::thread::spawn(|| {
        let _ = super::ctl::gc();
    });
    if !early.is_empty() && !send(&w, &C2H::Input(early)) {
        return fail("holder went away");
    }
    {
        let w = w.clone();
        std::thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut b = [0u8; 16 * 1024];
            loop {
                match stdin.read(&mut b) {
                    Ok(0) | Err(_) => {
                        send(&w, &C2H::Detach);
                        break;
                    }
                    Ok(n) => {
                        if !send(&w, &C2H::Input(b[..n].to_vec())) {
                            break;
                        }
                    }
                }
            }
        });
    }
    if a.size.is_none() {
        let w = w.clone();
        std::thread::spawn(move || {
            let mut last = (cols, rows);
            loop {
                std::thread::sleep(Duration::from_millis(100));
                if let Some(s) = sys::get_winsize(0) {
                    if s != last {
                        last = s;
                        if !send(&w, &C2H::Resize { cols: s.0, rows: s.1 }) {
                            break;
                        }
                    }
                }
            }
        });
    }
    let code = loop {
        match wire::read_frame::<H2C>(&mut rd) {
            Ok(H2C::Output(b)) => {
                if out.write_all(&b).is_err() {
                    break 255;
                }
                let _ = out.flush();
            }
            Ok(H2C::Exit(c)) => break c,
            Ok(H2C::Kicked(_)) => break 4,
            Ok(_) => {}
            Err(_) => break 255, // holder gone
        }
    };
    tty.restore();
    code
}

#[cfg(test)]
mod tests {
    use super::{split_secret, Split};
    use pulse_hold::verbs::{noauth_line, secret_line, SECRET_INERT_TRAILER};

    /// (secret, token, user bytes) of a split that found the secret line.
    fn got(s: Split) -> Option<([u8; 32], String, Vec<u8>)> {
        match s {
            Split::Secret(a, b, c) => Some((a, b, c)),
            _ => None,
        }
    }

    #[test]
    fn type_ahead_around_the_secret_is_kept_in_order() {
        let s = [7u8; 32];
        let line = secret_line(&s, "abcd");
        // Whole lines and a partial line typed before it, bytes after it.
        let mut seen = b"ls\rcd /tmp\r\xffpar".to_vec();
        seen.extend_from_slice(line.as_bytes());
        seen.extend_from_slice(b"\nnext");
        let (secret, tok, user) = got(split_secret(&seen, "n1", false)).expect("secret line found");
        assert_eq!((secret, tok.as_str()), (s, "abcd"));
        assert_eq!(user, b"ls\rcd /tmp\r\xffparnext".to_vec());
        // Not complete yet: nothing is split off.
        assert!(matches!(split_secret(&seen[..seen.len() - 10 - line.len()], "n1", false), Split::Open));
        // A line longer than any fixed buffer still yields the secret.
        let mut long = vec![b'x'; 4096];
        long.extend_from_slice(line.as_bytes());
        assert_eq!(got(split_secret(&long, "n1", false)).map(|x| x.2.len()), Some(4096));
    }

    /// R10 (R-A1): the INERT secret line ends with `^U` and no CR. It is
    /// split off, its `^U` consumed; what follows is type-ahead, and a `^U`
    /// the user typed on a line without the secret stays the user's byte.
    /// The CR form still works. R11 (A3): `hauth` also announces `ack`.
    #[test]
    fn an_inert_secret_line_ends_at_its_line_kill() {
        let s = [9u8; 32];
        let cr = secret_line(&s, "abcd");
        let inert = format!("{}\x15", cr.trim_end_matches(['\r', '\n']));
        let mut seen = b"ls\x15pwd\r".to_vec();
        seen.extend_from_slice(inert.as_bytes());
        seen.extend_from_slice(b"after\r");
        let (secret, tok, user) = got(split_secret(&seen, "n1", false)).expect("the inert line is split off");
        assert_eq!((secret, tok.as_str()), (s, "abcd"));
        assert_eq!(user, b"ls\x15pwd\rafter\r".to_vec(), "the user's own ^U kept, the line's consumed");
        assert!(matches!(split_secret(inert.trim_end_matches('\x15').as_bytes(), "n1", false), Split::Open), "not complete before its ^U");
        assert!(matches!(split_secret(b"ls\x15", "n1", false), Split::Open), "a ^U without the secret ends nothing");
        let (_, _, user) = got(split_secret(cr.as_bytes(), "n1", false)).expect("the CR form still");
        assert!(user.is_empty());
        let h: serde_json::Value = serde_json::from_str(&super::hauth_json()).unwrap();
        assert_eq!(
            (h["inert"].as_u64(), h["wait_ms"].as_u64(), h["ack"].as_u64()),
            (Some(1), Some(super::AUTH_WAIT.as_millis() as u64), Some(1)),
            "hauth announces the inert line, the wait and the refusal handshake"
        );
        let c: serde_json::Value = serde_json::from_str(&super::hauth_closed_json()).unwrap();
        assert_eq!((c["closed"].as_u64(), c["ack"].as_u64()), (Some(1), Some(1)));
    }

    /// R11 (A3, Opus B R10-1): Pulse's second, harmless kill behind the
    /// line's `^U` (`x^U`) is consumed, also when it comes in a later read;
    /// bytes that are not it are the user's.
    #[test]
    fn the_second_kill_behind_the_secret_is_consumed() {
        let s = [3u8; 32];
        let line = secret_line(&s, "ab12");
        let line = line.trim_end_matches('\r');
        let mut whole = b"ty".to_vec();
        whole.extend_from_slice(line.as_bytes());
        whole.extend_from_slice(SECRET_INERT_TRAILER);
        whole.extend_from_slice(b"pe");
        assert_eq!(got(split_secret(&whole, "n", false)).map(|x| x.2), Some(b"type".to_vec()), "one write: line + trailer");
        // The trailer split across reads: wait for it (not yet the user's).
        // (`cut`: right after the line's own ^U.)
        let cut = whole.len() - 2 - (SECRET_INERT_TRAILER.len() - 1);
        for part in cut..whole.len() - 2 {
            assert!(matches!(split_secret(&whole[..part], "n", false), Split::Trailer), "{} of the trailer", part - cut + 1);
        }
        assert_eq!(got(split_secret(&whole[..cut + 1], "n", true)).map(|x| x.2), Some(b"tyx".to_vec()), "the wait is over: what came is the user's");
        // A different byte behind the ^U: the user's, at once.
        let mut other = line.as_bytes().to_vec();
        other.extend_from_slice(b"\x15ls");
        assert_eq!(got(split_secret(&other, "n", false)).map(|x| x.2), Some(b"ls".to_vec()));
    }

    /// R11 (A3): the refusal of THIS read ends it; another read's refusal,
    /// a refusal ended by CR, or the bare prefix do not.
    #[test]
    fn only_this_reads_refusal_ends_it() {
        let mine = format!("{}\x15", noauth_line("0a0b"));
        assert!(matches!(split_secret(format!("typed{mine}").as_bytes(), "0a0b", false), Split::Refused));
        assert!(matches!(split_secret(format!("{}\x15", noauth_line("ffff")).as_bytes(), "0a0b", false), Split::Open));
        assert!(matches!(split_secret(format!("{}\r", noauth_line("0a0b")).as_bytes(), "0a0b", false), Split::Open));
        assert!(matches!(split_secret(format!("{}\x15", noauth_line("0a0b")).as_bytes(), "", false), Split::Open), "no nonce, no refusal");
        assert!(matches!(split_secret(format!("{}\x15", noauth_line("0a0b0")).as_bytes(), "0a0b", false), Split::Open), "a longer nonce is another read's");
    }
}
