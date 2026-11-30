//! `pulse-hold attach`: what ssh runs. It bridges the ssh session's own
//! stdio (the sshd pty) to the session's holder over the unix socket,
//! creating the holder first when asked to. It lives exactly as long as one
//! ssh connection; the holder outlives all of them.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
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
    let argv: Vec<std::ffi::CString> = cmd.iter().map(|a| sys::cstr(a)).collect();
    let mut argp: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    argp.push(std::ptr::null());
    unsafe { libc::execvp(argp[0], argp.as_ptr()) };
    127
}

/// Version skew: a holder started by another Pulse version keeps running its
/// own binary. Attach through THAT binary (`/proc/<pid>/exe` works even
/// after the file was replaced or deleted), so client and holder always
/// speak one protocol.
fn maybe_reexec(run: &Path, id: &str) {
    if std::env::var_os("PULSE_HOLD_REEXEC").is_some() {
        return;
    }
    let Ok(meta) = std::fs::read_to_string(run.join(format!("{id}.json"))) else { return };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&meta) else { return };
    let (Some(pid), Some(proto)) = (v["pid"].as_i64(), v["proto"].as_u64()) else { return };
    let build = v["build"].as_str().unwrap_or("");
    let mine = sys::self_sha();
    if (proto as u32 == PROTO && (build.is_empty() || build == mine)) || !sys::alive(pid as i32) {
        return;
    }
    eprintln!("pulse-hold: holder {pid} runs another build (proto {proto}) — attaching through its own binary");
    std::env::set_var("PULSE_HOLD_REEXEC", "1");
    let exe = sys::cstr(&format!("/proc/{pid}/exe"));
    let all: Vec<std::ffi::CString> = std::env::args().map(|a| sys::cstr(&a)).collect();
    let mut p: Vec<*const libc::c_char> = all.iter().map(|a| a.as_ptr()).collect();
    p.push(std::ptr::null());
    unsafe { libc::execv(exe.as_ptr(), p.as_ptr()) };
    eprintln!("pulse-hold: re-exec failed ({}); attaching with this build", sys::errno());
}

/// Read the secret line Pulse types after `hauth`. Lines that are not a
/// secret line (keystrokes typed into a reconnecting terminal) are dropped.
fn read_secret(deadline: Instant) -> Option<[u8; 32]> {
    let mut line = Vec::new();
    let mut b = [0u8; 256];
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        let r = unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(1000) as i32) };
        if r <= 0 {
            continue;
        }
        let n = unsafe { libc::read(0, b.as_mut_ptr() as *mut libc::c_void, b.len()) };
        if n <= 0 {
            return None;
        }
        for &c in &b[..n as usize] {
            if c == b'\r' || c == b'\n' {
                if let Some(s) = verbs::parse_secret_line(&line) {
                    return Some(s);
                }
                line.clear();
            } else if line.len() < 512 {
                line.push(c);
            }
        }
    }
    None
}

pub(super) fn peer_label() -> String {
    // SSH_CONNECTION = "client_ip client_port server_ip server_port".
    std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|c| c.split_whitespace().next().map(str::to_string))
        .unwrap_or_default()
}

/// Create the holder for `a.id` (double-fork, or a systemd user scope when
/// logind would otherwise kill it at logout and linger is on). Returns once
/// its socket accepts: `Ok(true)` when THIS call created it, `Ok(false)`
/// when a concurrent attach did first.
pub(super) fn spawn_holder(run: &Path, a: &AttachArgs, cols: u16, rows: u16, secret: [u8; 32]) -> io::Result<bool> {
    let lockp = sys::cstr(&run.join(format!("{}.lock", a.id)).to_string_lossy());
    let lock = unsafe { libc::open(lockp.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC, 0o600) };
    if lock < 0 {
        return Err(sys::errno());
    }
    unsafe { libc::flock(lock, libc::LOCK_EX) };
    let sock = run.join(format!("{}.sock", a.id));
    let result = (|| {
        if UnixStream::connect(&sock).is_ok() {
            return Ok(false); // another attach created it meanwhile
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
            if lg.use_scope {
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
                    rd.to_string(),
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
            let secret = read_secret_fd(rd);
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
/// true once its socket accepts (or it is still starting after the wait —
/// systemd-run is then busy being the holder); false when systemd-run
/// exited first (it could not register the scope).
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
    true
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
        for fd in 3..4096 {
            if !keep.contains(&fd) {
                libc::close(fd);
            }
        }
    }
}

pub fn cmd_attach(args: &[String]) -> i32 {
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
    let htok = std::env::var("PULSE_HTOK").unwrap_or_else(|_| pulse_hold::hex(&sys::random_bytes::<8>()));
    let tty = RawTty::enter();
    // Keystrokes typed into a reconnecting terminal must not be read as the
    // secret: drop what is queued, THEN ask.
    unsafe { libc::tcflush(0, libc::TCIFLUSH) };
    let mut out = io::stdout();
    let _ = out.write_all(&verbs::osc(&htok, verbs::HAUTH, "{}"));
    let _ = out.flush();
    let Some(secret) = read_secret(Instant::now() + AUTH_WAIT) else {
        return exec_fallback(&tty, &a.cmd, "no session secret from Pulse");
    };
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
    let link = Link { secret, htok, cols, rows, created_here };
    bridge(stream, &a, &tty, link)
}

/// What one attach brings to the holder.
struct Link {
    secret: [u8; 32],
    htok: String,
    cols: u16,
    rows: u16,
    created_here: bool,
}

fn bridge(stream: UnixStream, a: &AttachArgs, tty: &RawTty, link: Link) -> i32 {
    let Link { secret, htok, cols, rows, created_here } = link;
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
    let mut w = match stream.try_clone() {
        Ok(w) => w,
        Err(e) => return exec_fallback(tty, &a.cmd, &e.to_string()),
    };
    if wire::write_frame(&mut w, &C2H::Attach(req)).is_err() {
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
    // Every attach tidies up: stale sockets and old binary versions.
    std::thread::spawn(|| {
        let _ = super::ctl::gc();
    });
    {
        let mut w = w.try_clone().expect("socket clone");
        std::thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut b = [0u8; 16 * 1024];
            loop {
                match stdin.read(&mut b) {
                    Ok(0) | Err(_) => {
                        let _ = wire::write_frame(&mut w, &C2H::Detach);
                        break;
                    }
                    Ok(n) => {
                        if wire::write_frame(&mut w, &C2H::Input(b[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    if a.size.is_none() {
        let mut w = w.try_clone().expect("socket clone");
        std::thread::spawn(move || {
            let mut last = (cols, rows);
            loop {
                std::thread::sleep(Duration::from_millis(100));
                if let Some(s) = sys::get_winsize(0) {
                    if s != last {
                        last = s;
                        if wire::write_frame(&mut w, &C2H::Resize { cols: s.0, rows: s.1 }).is_err() {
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
