//! `pulse-hold attach`: what ssh runs. It bridges the ssh session's own
//! stdio (the sshd pty) to the session's holder over the unix socket,
//! creating the holder first when asked to. It lives exactly as long as one
//! ssh connection; the holder outlives all of them.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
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

/// Put the tty in raw mode for the bridge's lifetime; restored on drop.
struct RawTty {
    saved: Option<libc::termios>,
}

impl RawTty {
    fn enter() -> Self {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut t) } != 0 {
            return Self { saved: None };
        }
        let mut raw = t;
        unsafe {
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(0, libc::TCSANOW, &raw);
        }
        Self { saved: Some(t) }
    }

    fn restore(&self) {
        if let Some(t) = &self.saved {
            unsafe { libc::tcsetattr(0, libc::TCSANOW, t) };
        }
    }
}

impl Drop for RawTty {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Run the session's command directly (today's non-persistent behaviour):
/// every failure to reach or create a holder degrades to a working shell,
/// never a dead login.
fn exec_fallback(tty: &RawTty, cmd: &[String], why: &str) -> i32 {
    tty.restore();
    eprintln!("pulse-hold: {why}; continuing without persistence");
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

/// Version skew: a holder started by another Pulse version keeps running its
/// own binary. Attach through THAT binary, so client and holder always speak
/// one protocol.
pub(super) fn maybe_reexec(run: &Path, id: &str) {
    if std::env::var_os("PULSE_HOLD_REEXEC").is_some() {
        return;
    }
    let Some(sc) = super::ctl::sidecar(run, id) else { return };
    let mine = sys::self_sha();
    if sc.proto == PROTO && (sc.build.is_empty() || sc.build == mine) {
        return;
    }
    // Only a holder that is running NOW (same boot, socket answering): a
    // stale sidecar's pid may belong to anything after a reboot.
    if !super::ctl::sidecar_live(run, id, &sc) {
        return;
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
        return;
    };
    eprintln!(
        "pulse-hold: holder {} runs another build (proto {}) — attaching through its own binary {}",
        sc.pid,
        sc.proto,
        bin.display()
    );
    std::env::set_var("PULSE_HOLD_REEXEC", "1");
    let exe = sys::cstr(&bin.to_string_lossy());
    let all: Vec<std::ffi::CString> = std::env::args().map(|a| sys::cstr(&a)).collect();
    let mut p: Vec<*const libc::c_char> = all.iter().map(|a| a.as_ptr()).collect();
    p.push(std::ptr::null());
    unsafe { libc::execv(exe.as_ptr(), p.as_ptr()) };
    eprintln!("pulse-hold: re-exec failed ({}); attaching with this build", sys::errno());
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

/// Most type-ahead kept while waiting for the secret line.
const TYPEAHEAD_CAP: usize = 256 << 10;

/// Split what the terminal delivered at the first complete secret line:
/// (secret, token, the bytes before the line's `SECRET_PREFIX` followed by
/// the bytes after the line). `None` while no complete secret line is in.
///
/// R10 (Section B's R-A1): the INERT form ends the secret line with `^U`
/// (0x15) and no CR — the line-kill of readline, zle and a canonical tty —
/// so a secret that lands at a shell prompt instead (the read here ended,
/// the link died) is erased: never run, never in history. A `^U` ends a
/// line only when that line holds the secret; anywhere else it is the
/// user's own byte, kept as type-ahead. The terminator is consumed.
pub(super) fn split_secret(seen: &[u8]) -> Option<([u8; 32], String, Vec<u8>)> {
    let mut line_start = 0;
    for (i, &c) in seen.iter().enumerate() {
        if c != b'\r' && c != b'\n' && c != INERT_END {
            continue;
        }
        let line = &seen[line_start..i];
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
                user.extend_from_slice(after);
                return Some((secret, htok, user));
            }
        }
        line_start = i + 1;
    }
    None
}

/// The inert secret line's terminator: `^U`, the line-kill character.
const INERT_END: u8 = 0x15;

/// The `hauth` payload: the inert secret line is understood, and this
/// read waits `AUTH_WAIT` (Pulse answers only well inside it).
fn hauth_json() -> String {
    serde_json::json!({ "inert": 1, "wait_ms": AUTH_WAIT.as_millis() as u64 }).to_string()
}

/// Read the secret line Pulse types after `hauth`, keeping everything else
/// the terminal delivers meanwhile (see `Auth`).
fn read_secret(deadline: Instant) -> Option<Auth> {
    let mut seen: Vec<u8> = Vec::new();
    let mut b = [0u8; 4096];
    while Instant::now() < deadline && seen.len() <= TYPEAHEAD_CAP {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        let r = unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(1000) as i32) };
        if r <= 0 {
            continue;
        }
        let n = unsafe { libc::read(0, b.as_mut_ptr() as *mut libc::c_void, b.len()) };
        if n < 0 && sys::errno().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if n <= 0 {
            return None;
        }
        seen.extend_from_slice(&b[..n as usize]);
        if let Some((secret, htok, rest)) = split_secret(&seen) {
            return Some(Auth { secret, htok, rest });
        }
    }
    None
}

pub(super) fn peer_label() -> String {
    // SSH_CONNECTION = "client_ip client_port server_ip server_port".
    std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|c| c.split_whitespace().next().map(|s| s.chars().take(64).collect()))
        .unwrap_or_default()
}

/// Create the holder for `a.id` (double-fork, or a systemd user scope when
/// logind would otherwise kill it at logout and linger is on). Returns once
/// its socket accepts: `Ok(true)` when THIS call created it, `Ok(false)`
/// when a concurrent attach did first.
///
/// (There is no "end whatever holds this id first" here: an attach client
/// can prove nothing about a holder it did not create, so it never ends
/// one. Each holder incarnation gets its own id from Pulse.)
pub(super) fn spawn_holder(run: &Path, a: &AttachArgs, cols: u16, rows: u16, secret: [u8; 32]) -> io::Result<bool> {
    let lockp = sys::cstr(&run.join(format!("{}.lock", a.id)).to_string_lossy());
    let lock = unsafe { libc::open(lockp.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC, 0o600) };
    if lock < 0 {
        return Err(sys::errno());
    }
    unsafe { libc::flock(lock, libc::LOCK_EX) };
    let sock = run.join(format!("{}.sock", a.id));
    let result = (|| {
        // K10: only a PROVEN absence starts a holder under this id — one
        // whose socket could not be checked may be running.
        match super::ctl::connect_verdict(&UnixStream::connect(&sock).map(|_| ())) {
            super::ctl::Liveness::Live => return Ok(false), // another attach created it meanwhile
            super::ctl::Liveness::Stale => {}
            super::ctl::Liveness::Unknown(why) => return Err(io::Error::other(format!("the session's socket could not be checked: {why}"))),
        }
        let lg = logind::verdict();
        let mut persist = lg.verdict.clone();
        let mut p = [0i32; 2];
        if unsafe { libc::pipe(p.as_mut_ptr()) } != 0 {
            return Err(sys::errno());
        }
        let (rd, wr) = (p[0], p[1]);
        sys::set_cloexec(wr);
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(sys::errno());
        }
        if pid == 0 {
            unsafe {
                libc::close(wr);
                libc::setsid();
            }
            // The secret is read HERE, once: a systemd-run that fails after
            // consuming a pipe must not leave the fallback without it.
            let secret = read_secret_fd(rd);
            if lg.use_scope {
                let mut q = [0i32; 2];
                if unsafe { libc::pipe(q.as_mut_ptr()) } != 0 {
                    unsafe { libc::_exit(7) };
                }
                let (srd, swr) = (q[0], q[1]);
                sys::set_cloexec(swr);
                // The scope makes the holder a unit of the user's systemd
                // manager (kept alive by linger) instead of a member of this
                // login session's scope, which logind tears down at logout.
                let me = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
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
                    lg.verdict.clone(),
                    "--secret-fd".into(),
                    srd.to_string(),
                    "--".into(),
                ];
                argv.extend(a.cmd.iter().cloned());
                let c: Vec<std::ffi::CString> = argv.iter().map(|s| sys::cstr(s)).collect();
                let mut cp: Vec<*const libc::c_char> = c.iter().map(|s| s.as_ptr()).collect();
                cp.push(std::ptr::null());
                // systemd-run in a grandchild, watched: when it cannot
                // register the scope (no user bus — "Failed to connect to
                // bus") it exits, and the holder still starts below as a
                // plain double fork instead of the session silently not
                // being held at all.
                let g = unsafe { libc::fork() };
                if g == 0 {
                    unsafe {
                        libc::execvp(cp[0], cp.as_ptr());
                        libc::_exit(127);
                    }
                }
                unsafe { libc::close(srd) };
                let _ = sys::write_all_fd(swr, &secret);
                unsafe { libc::close(swr) };
                if g > 0 && scope_came_up(&sock, g) {
                    unsafe { libc::_exit(0) };
                }
                // No systemd-run after all: plain double fork below — and
                // honestly so: outside a scope, logind may end it at logout.
                persist = "scope-failed".to_string();
            }
            let pid2 = unsafe { libc::fork() };
            if pid2 != 0 {
                unsafe { libc::_exit(0) };
            }
            detach_stdio(&[]);
            holder::holder_main(HoldArgs {
                id: a.id.clone(),
                cols,
                rows,
                cmd: a.cmd.clone(),
                secret,
                reap_days: a.reap_days,
                ring_mb: a.ring_mb,
                persist,
            });
        }
        unsafe { libc::close(rd) };
        let _ = sys::write_all_fd(wr, &secret);
        unsafe { libc::close(wr) };
        // The child exits promptly on every path (a scope that came up, or
        // the double fork's first half).
        let mut st = 0;
        unsafe { libc::waitpid(pid, &mut st, 0) };
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(5) {
            if UnixStream::connect(&sock).is_ok() {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(io::Error::other("holder did not come up"))
    })();
    unsafe {
        libc::flock(lock, libc::LOCK_UN);
        libc::close(lock);
    }
    result
}

/// Wait for a holder started under `systemd-run` (pid `g`) to come up:
/// true once its socket accepts; false when systemd-run exited first (it
/// could not register the scope) or hung (a dead user bus) — then it is
/// stopped and the caller starts the holder itself.
fn scope_came_up(sock: &Path, g: i32) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(4) {
        if UnixStream::connect(sock).is_ok() {
            return true;
        }
        let mut st = 0;
        if unsafe { libc::waitpid(g, &mut st, libc::WNOHANG) } == g {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe {
        libc::kill(g, libc::SIGKILL);
        let mut st = 0;
        libc::waitpid(g, &mut st, 0);
    }
    false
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
    let _use = sys::hold_build();
    let a = match parse(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("pulse-hold attach: {e}");
            return 2;
        }
    };
    let run = match sys::run_dir() {
        Ok(r) => r,
        Err(e) => {
            let tty = RawTty { saved: None };
            return exec_fallback(&tty, &a.cmd, &e.to_string());
        }
    };
    maybe_reexec(&run, &a.id);
    if a.pipe {
        return super::pipe::run(&run, a);
    }
    // PULSE_HTOK on the command line is a one-shot NONCE (argv is world-
    // readable): it stamps `hauth` only. The token every later verb is
    // stamped with comes back in the secret line, over the encrypted link.
    let nonce = std::env::var("PULSE_HTOK").unwrap_or_else(|_| pulse_hold::hex(&sys::random_bytes::<8>()));
    // The secret will sit in this process's memory: same-uid processes
    // must not be able to read it out (or core-dump it).
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    // Raw mode keeps what is already queued: keystrokes typed into the
    // reconnecting terminal are the session's first input (read_secret
    // separates them from the secret line and keeps their order).
    let tty = RawTty::enter();
    let mut out = io::stdout();
    // R10 (R-A1): Pulse may answer with the INERT line (`^U`-terminated,
    // see `split_secret`); how long this read waits is said, so Pulse never
    // answers a read that has ended.
    let _ = out.write_all(&verbs::osc(&nonce, verbs::HAUTH, &hauth_json()));
    let _ = out.flush();
    let Some(auth) = read_secret(Instant::now() + AUTH_WAIT) else {
        return exec_fallback(&tty, &a.cmd, "no session secret from Pulse");
    };
    let Auth { secret, htok, rest } = auth;
    let htok = if htok.is_empty() { nonce } else { htok };
    let (cols, rows) = a.size.or_else(|| sys::get_winsize(0)).unwrap_or((80, 24));
    let sock = run.join(format!("{}.sock", a.id));
    let mut created_here = false;
    let stream = match UnixStream::connect(&sock) {
        Ok(s) => s,
        Err(_) if a.create => {
            match spawn_holder(&run, &a, cols, rows, secret) {
                Ok(c) => created_here = c,
                Err(e) => {
                    return exec_fallback(&tty, &a.cmd, &format!("could not start the session holder: {e}"))
                }
            }
            match UnixStream::connect(&sock) {
                Ok(s) => s,
                Err(e) => return exec_fallback(&tty, &a.cmd, &format!("holder socket: {e}")),
            }
        }
        Err(e) => {
            tty.restore();
            eprintln!("pulse-hold: no session {}: {e}", a.id);
            return 3;
        }
    };
    let link = Link { secret, htok, cols, rows, created_here, early: rest };
    bridge(stream, &a, &tty, link)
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
}

fn bridge(stream: UnixStream, a: &AttachArgs, tty: &RawTty, link: Link) -> i32 {
    let Link { secret, htok, cols, rows, created_here, early } = link;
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
        Err(e) => return exec_fallback(tty, &a.cmd, &e.to_string()),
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
    if !send(&w, &C2H::Attach(req)) {
        return exec_fallback(tty, &a.cmd, "holder went away");
    }
    let mut rd = match stream.try_clone() {
        Ok(r) => r,
        Err(e) => return exec_fallback(tty, &a.cmd, &e.to_string()),
    };
    // The first frame decides: output (attached) or a refusal.
    let first = match wire::read_frame::<H2C>(&mut rd) {
        Ok(f) => f,
        Err(_) => return exec_fallback(tty, &a.cmd, "holder closed the connection"),
    };
    let mut out = io::stdout().lock();
    match first {
        H2C::Output(b) => {
            let _ = out.write_all(&b);
            let _ = out.flush();
        }
        H2C::Refused(r) => return exec_fallback(tty, &a.cmd, &format!("holder refused: {r}")),
        H2C::Exit(c) => return c,
        _ => return exec_fallback(tty, &a.cmd, "unexpected holder reply"),
    }
    // Attached to a session that already existed: the rcfile (and the hook
    // token in it) we were handed for a fresh shell will never be sourced —
    // remove it now. A shell this attach created sources it and deletes it
    // itself (removing it here would race that read).
    if !created_here {
        if let Ok(rc) = std::env::var("TC_RC") {
            if !rc.is_empty() && Path::new(&rc).is_file() {
                let _ = std::fs::remove_file(&rc);
            }
        }
    }
    // Every attach tidies up: stale sockets and old binary versions (this
    // build was marked used, and is held, since `cmd_attach` began).
    std::thread::spawn(|| {
        let _ = super::ctl::gc();
    });
    if !early.is_empty() && !send(&w, &C2H::Input(early)) {
        return exec_fallback(tty, &a.cmd, "holder went away");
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
    use super::split_secret;
    use pulse_hold::verbs::secret_line;

    #[test]
    fn type_ahead_around_the_secret_is_kept_in_order() {
        let s = [7u8; 32];
        let line = secret_line(&s, "abcd");
        // Whole lines and a partial line typed before it, bytes after it.
        let mut seen = b"ls\rcd /tmp\r\xffpar".to_vec();
        seen.extend_from_slice(line.as_bytes());
        seen.extend_from_slice(b"\nnext");
        let (secret, tok, user) = split_secret(&seen).expect("secret line found");
        assert_eq!((secret, tok.as_str()), (s, "abcd"));
        assert_eq!(user, b"ls\rcd /tmp\r\xffparnext".to_vec());
        // Not complete yet: nothing is split off.
        assert!(split_secret(&seen[..seen.len() - 10 - line.len()]).is_none());
        // A line longer than any fixed buffer still yields the secret.
        let mut long = vec![b'x'; 4096];
        long.extend_from_slice(line.as_bytes());
        assert_eq!(split_secret(&long).map(|x| x.2.len()), Some(4096));
    }

    /// R10 (R-A1): the INERT secret line ends with `^U` and no CR. It is
    /// split off, its `^U` consumed; what follows is type-ahead, and a `^U`
    /// the user typed on a line without the secret stays the user's byte.
    /// The CR form still works. And `hauth` tells Pulse the inert line is
    /// understood, and how long the read waits (≥ 20 s).
    #[test]
    fn an_inert_secret_line_ends_at_its_line_kill() {
        let s = [9u8; 32];
        let cr = secret_line(&s, "abcd");
        let inert = format!("{}\x15", cr.trim_end_matches(['\r', '\n']));
        let mut seen = b"ls\x15pwd\r".to_vec();
        seen.extend_from_slice(inert.as_bytes());
        seen.extend_from_slice(b"after\r");
        let (secret, tok, user) = split_secret(&seen).expect("the inert line is split off");
        assert_eq!((secret, tok.as_str()), (s, "abcd"));
        assert_eq!(user, b"ls\x15pwd\rafter\r".to_vec(), "the user's own ^U kept, the line's consumed");
        assert!(split_secret(inert.trim_end_matches('\x15').as_bytes()).is_none(), "not complete before its ^U");
        assert!(split_secret(b"ls\x15").is_none(), "a ^U without the secret ends nothing");
        let (_, _, user) = split_secret(cr.as_bytes()).expect("the CR form still");
        assert!(user.is_empty());
        assert!(super::AUTH_WAIT >= std::time::Duration::from_secs(20), "Pulse's answer window is a quarter of it");
        let h: serde_json::Value = serde_json::from_str(&super::hauth_json()).unwrap();
        assert_eq!((h["inert"].as_u64(), h["wait_ms"].as_u64()), (Some(1), Some(super::AUTH_WAIT.as_millis() as u64)), "hauth announces the inert line and the wait");
    }
}
