//! The holder process: owns the PTY master and the session leader, serves
//! attach clients over a unix socket, and keeps the engine (mirror, ring,
//! marks) current. Single-threaded `poll(2)` loop — every decision about
//! output, marks, query answers and client hand-over happens in one place,
//! in stream order, with no locks.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pulse_hold::engine::{Config, Engine};
use pulse_hold::verbs::{self, AttachInfo};
use pulse_hold::wire::{self, AttachReq, FrameBuf, C2H, H2C};
use pulse_hold::PROTO;

use super::sys;

/// A client whose queue grows past this is dropped (it reattaches and gets
/// an image); output is never dropped from a live client's stream.
const OUT_CAP: usize = 8 << 20;
/// A queue that made no progress for this long is "stalled": the holder
/// answers terminal queries itself and hands the client off (Phase 4).
const STALL: Duration = Duration::from_secs(2);
/// Idle/streaming mark cadence.
const MARK_IDLE: Duration = Duration::from_millis(100);
const MARK_STREAM: Duration = Duration::from_millis(250);
/// Longest an attach waits for the PTY stream to reach VT ground.
const GROUND_WAIT: Duration = Duration::from_millis(300);
/// How long an attached client may leave a terminal query unanswered.
const QUERY_WAIT: Duration = Duration::from_secs(3);
/// Output bytes between size-triggered marks (the engine's default).
const MARK_EVERY_BYTES: usize = 16 << 10;

pub struct HoldArgs {
    pub id: String,
    pub cols: u16,
    pub rows: u16,
    pub cmd: Vec<String>,
    pub secret: [u8; 32],
    pub reap_days: u64,
    pub ring_mb: usize,
    /// logind verdict computed at creation ("", ok, linger, killed-on-logout).
    pub persist: String,
}

struct Conn {
    stream: UnixStream,
    rx: FrameBuf,
    out: Vec<u8>,
    last_progress: Instant,
    peer: String,
}

impl Conn {
    fn new(stream: UnixStream) -> Self {
        let _ = stream.set_nonblocking(true);
        Self {
            stream,
            rx: FrameBuf::default(),
            out: Vec::new(),
            last_progress: Instant::now(),
            peer: String::new(),
        }
    }

    fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    fn queue(&mut self, m: &H2C) -> bool {
        match wire::encode(m) {
            Ok(b) => {
                if self.out.is_empty() {
                    self.last_progress = Instant::now();
                }
                self.out.extend(b);
                self.out.len() <= OUT_CAP
            }
            Err(_) => false,
        }
    }

    /// Non-blocking flush. False = the peer is gone.
    fn flush(&mut self) -> bool {
        while !self.out.is_empty() {
            match self.stream.write(&self.out) {
                Ok(0) => return false,
                Ok(n) => {
                    self.out.drain(..n);
                    self.last_progress = Instant::now();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        true
    }

    /// Blocking-ish final flush (bounded), for exit and kick notices.
    fn flush_for(&mut self, d: Duration) {
        let end = Instant::now() + d;
        while !self.out.is_empty() && Instant::now() < end {
            if !self.flush() {
                return;
            }
            if !self.out.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn stalled(&self) -> bool {
        !self.out.is_empty() && self.last_progress.elapsed() >= STALL
    }

    /// Read what is available into the frame buffer. False = EOF/error.
    fn fill(&mut self) -> bool {
        let mut buf = [0u8; 64 * 1024];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => return false,
                Ok(n) => self.rx.push(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
    }
}

struct Active {
    conn: Conn,
    htok: String,
}

struct PendingAttach {
    conn: Conn,
    req: AttachReq,
    since: Instant,
}

struct Holder {
    args: HoldArgs,
    run: PathBuf,
    engine: Engine,
    master: RawFd,
    child: i32,
    listener: UnixListener,
    pending: Vec<(Conn, Instant)>,
    waiting: Option<PendingAttach>,
    active: Option<Active>,
    inq: Vec<u8>,
    attaches: u64,
    last_out: Instant,
    last_mark: Instant,
    detached_since: Option<Instant>,
    leader_exit: Option<(i32, Instant)>,
    killing: Option<Instant>,
    queries_answered: u64,
    /// A query the attached client has not answered yet: (since, the reply
    /// the mirror would give).
    unanswered: Option<(Instant, Vec<u8>)>,
    started: Instant,
    log: Option<std::fs::File>,
    build: String,
    last_reap_check: Instant,
}

fn log_open(run: &Path, id: &str) -> Option<std::fs::File> {
    let p = run.join(format!("{id}.log"));
    // Bound the log: a long-lived holder must not grow a file forever.
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::rename(&p, run.join(format!("{id}.log.1")));
    }
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&p)
        .ok()
}

impl Holder {
    fn log(&mut self, msg: &str) {
        if let Some(f) = &mut self.log {
            let _ = writeln!(f, "[{}] {msg}", sys::now_s());
        }
    }

    fn attached_live(&self) -> bool {
        self.active.as_ref().is_some_and(|a| !a.conn.stalled())
    }

    fn sidecar(&self) -> String {
        format!(
            "{{\"pid\":{},\"proto\":{PROTO},\"inst\":\"{}\",\"child\":{},\"started\":{},\"build\":\"{}\"}}",
            std::process::id(),
            self.engine.inst(),
            self.child,
            sys::now_s(),
            self.build
        )
    }

    fn ls_json(&self) -> String {
        let (cols, rows, alt, head, marks) = self.engine.summary();
        let fg_shell = self.master >= 0 && unsafe { libc::tcgetpgrp(self.master) } == self.child;
        let detached_s = match (&self.active, self.detached_since) {
            (None, Some(t)) => t.elapsed().as_secs().to_string(),
            _ => "null".into(),
        };
        format!(
            "{{\"id\":\"{}\",\"holder\":{},\"child\":{},\"proto\":{PROTO},\"inst\":\"{}\",\"size\":\"{cols}x{rows}\",\"attached\":{},\"stalled\":{},\"alt\":{alt},\"head\":{head},\"ring\":{},\"marks\":{marks},\"keyframes\":{},\"attaches\":{},\"detached_s\":{detached_s},\"up_s\":{},\"fg_shell\":{fg_shell},\"persist\":\"{}\",\"build\":\"{}\",\"queries_answered_detached\":{},\"reap_days\":{}}}",
            self.args.id,
            std::process::id(),
            self.child,
            self.engine.inst(),
            self.active.is_some(),
            self.active.as_ref().is_some_and(|a| a.conn.stalled()),
            self.engine.ring_len(),
            self.engine.keyframes(),
            self.attaches,
            self.started.elapsed().as_secs(),
            self.args.persist,
            self.build,
            self.queries_answered,
            self.args.reap_days,
        )
    }

    fn send_active(&mut self, bytes: Vec<u8>) {
        let mut drop_it = false;
        if let Some(a) = &mut self.active {
            if !a.conn.queue(&H2C::Output(bytes)) {
                drop_it = true;
            }
        }
        if drop_it {
            self.log("client queue over its cap — handed off (it reattaches with an image)");
            self.drop_active();
        }
    }

    fn drop_active(&mut self) {
        self.unanswered = None;
        if let Some(a) = self.active.take() {
            let _ = a.conn.stream.shutdown(std::net::Shutdown::Both);
            self.detached_since = Some(Instant::now());
        }
    }

    /// A mark is wanted by size or time (placement safety is separate).
    fn mark_wanted(&self, force_idle: bool) -> bool {
        self.attached_live()
            && self.engine.since_mark() > 0
            && (self.engine.since_mark() >= MARK_EVERY_BYTES
                || force_idle
                || self.last_out.elapsed() >= MARK_IDLE
                || self.last_mark.elapsed() >= MARK_STREAM)
    }

    fn maybe_mark(&mut self, force_idle: bool) {
        if !self.mark_wanted(force_idle) || !self.engine.mark_safe() {
            return;
        }
        let htok = self.active.as_ref().map(|a| a.htok.clone()).unwrap_or_default();
        // Quiet for MARK_IDLE: nothing can be reordered across this mark by a
        // re-rendering client — the checkpoint-grade kind.
        let m = if self.last_out.elapsed() >= MARK_IDLE {
            self.engine.mark_idle(&htok)
        } else {
            self.engine.mark(&htok)
        };
        self.last_mark = Instant::now();
        self.send_active(m);
    }

    fn on_pty_output(&mut self, bytes: &[u8]) {
        self.last_out = Instant::now();
        let want = self.mark_wanted(false);
        let htok = self.active.as_ref().map(|a| a.htok.clone()).unwrap_or_default();
        let (out, marked) = self.engine.ingest_with_mark(bytes, want, &htok);
        if marked {
            self.last_mark = Instant::now();
        }
        if self.active.is_some() {
            self.send_active(out);
        }
        self.answer_queries();
    }

    /// Exactly one responder: the attached terminal answers while a client
    /// is live; the mirror answers while none is. A client whose queue has
    /// stalled (a dead link the kernel has not noticed yet) cannot answer
    /// in time — the holder answers instead and hands that client off, so
    /// the query it will never deliver can never be answered twice.
    fn answer_queries(&mut self) {
        let replies = self.engine.take_replies();
        if !replies.is_empty() {
            let stalled = self.active.as_ref().is_some_and(|a| a.conn.stalled());
            if self.active.is_none() || stalled {
                if stalled {
                    self.log("client stalled with a terminal query pending — holder answers, client handed off");
                    self.drop_active();
                }
                self.queries_answered += 1;
                self.inq.extend_from_slice(&replies);
                return;
            }
            // Attached: the client's terminal answers. Remember what we
            // WOULD answer, in case it never does (Phase 4, below).
            if self.unanswered.is_none() {
                self.unanswered = Some((Instant::now(), replies));
            }
        }
        // Phase 4: a client that sends nothing back within QUERY_WAIT of a
        // query is a dead link the kernel has not noticed yet (a PC that
        // lost power leaves sshd holding a silent TCP connection): the app
        // must not hang on its DSR. Answer from the mirror and hand that
        // client off — closing it is what guarantees its terminal's late
        // answer can never arrive as a second one.
        if self.unanswered.as_ref().is_some_and(|(t, _)| t.elapsed() >= QUERY_WAIT) {
            if let Some((_, r)) = self.unanswered.take() {
                self.log("terminal query unanswered by the client — holder answers, client handed off");
                self.drop_active();
                self.queries_answered += 1;
                self.inq.extend_from_slice(&r);
            }
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if cols < 2 || rows < 2 {
            return;
        }
        if self.master >= 0 {
            sys::set_winsize(self.master, cols, rows);
        }
        self.engine.resize(cols, rows);
    }

    fn agent_link(&self) -> PathBuf {
        self.run.join(format!("{}.agent", self.args.id))
    }

    /// Re-point the stable agent symlink the shell's SSH_AUTH_SOCK names at
    /// this connection's forwarded agent (or remove it when there is none).
    fn repoint_agent(&self, sock: Option<&str>) {
        let link = self.agent_link();
        let tmp = self.run.join(format!("{}.agent.tmp", self.args.id));
        let _ = std::fs::remove_file(&tmp);
        match sock.filter(|s| !s.is_empty() && Path::new(s).is_absolute()) {
            Some(s) => {
                if std::os::unix::fs::symlink(s, &tmp).is_ok() {
                    let _ = std::fs::rename(&tmp, &link);
                }
            }
            None => {
                let _ = std::fs::remove_file(&link);
            }
        }
    }

    fn handle_first_frame(&mut self, mut conn: Conn, msg: C2H) {
        match msg {
            C2H::Attach(req) => {
                if req.proto != PROTO {
                    let _ = conn.queue(&H2C::Refused(format!(
                        "protocol mismatch: holder {PROTO}, client {}",
                        req.proto
                    )));
                    conn.flush_for(Duration::from_millis(200));
                    return;
                }
                if !sys::ct_eq(&req.secret, &self.args.secret) {
                    self.log("attach REFUSED: wrong session secret");
                    // A small penalty against guessing, without blocking the
                    // loop: the refusal is simply delayed by the client's own
                    // read timeout (we close right away).
                    let _ = conn.queue(&H2C::Refused("session secret mismatch".into()));
                    conn.flush_for(Duration::from_millis(200));
                    return;
                }
                conn.peer = req.peer.clone();
                self.waiting = Some(PendingAttach {
                    conn,
                    req,
                    since: Instant::now(),
                });
                self.try_complete_attach();
            }
            C2H::Ls => {
                let r = self.ls_json();
                let _ = conn.queue(&H2C::Reply(r));
                conn.flush_for(Duration::from_millis(500));
            }
            C2H::Screen { secret } => {
                let r = if sys::ct_eq(&secret, &self.args.secret) {
                    H2C::Reply(self.engine.screen_text())
                } else {
                    H2C::Refused("session secret mismatch".into())
                };
                let _ = conn.queue(&r);
                conn.flush_for(Duration::from_millis(500));
            }
            C2H::Kill => {
                self.log("kill requested: closing the PTY (hangs up every process on it)");
                let _ = conn.queue(&H2C::Reply("ok".into()));
                conn.flush_for(Duration::from_millis(200));
                self.begin_kill();
            }
            C2H::Handoff { .. } => {
                let _ = conn.queue(&H2C::Refused("live upgrade is not supported by this holder".into()));
                conn.flush_for(Duration::from_millis(200));
            }
            C2H::Input(_) | C2H::Resize { .. } | C2H::Detach => {}
        }
    }

    /// Attaches complete only at VT ground (the client must never receive
    /// the tail of an escape sequence whose head is inside the image), or
    /// after `GROUND_WAIT` regardless.
    fn try_complete_attach(&mut self) {
        let Some(w) = &self.waiting else { return };
        if !self.engine.at_ground() && w.since.elapsed() < GROUND_WAIT {
            return;
        }
        let PendingAttach { mut conn, req, .. } = self.waiting.take().unwrap();
        if let Some(mut old) = self.active.take() {
            // Latest attach wins. The old client is usually a half-open ssh
            // from a PC that lost power; if it is a live second device it is
            // told why it lost the session (`hkick`), and must not
            // auto-reconnect.
            let by = if req.peer.is_empty() { "another client".to_string() } else { req.peer.clone() };
            self.log(&format!("attach from {by} takes over from {}", old.conn.peer));
            let kick = verbs::osc(
                &old.htok,
                verbs::HKICK,
                &serde_json::json!({ "by": by }).to_string(),
            );
            let _ = old.conn.queue(&H2C::Output(kick));
            let _ = old.conn.queue(&H2C::Kicked(by));
            old.conn.flush_for(Duration::from_millis(300));
            let _ = old.conn.stream.shutdown(std::net::Shutdown::Both);
        }
        self.resize(req.cols, req.rows);
        let created = self.attaches == 0;
        self.attaches += 1;
        let (meta, body) = if created {
            // The creator: hand over the raw output so far (the shell may
            // already have printed; nothing local exists to splice against).
            let raw = self.engine.raw_since(self.engine.ring_start());
            (pulse_hold::engine::ImageMeta::default(), raw)
        } else {
            self.engine.image(req.since.as_ref())
        };
        let (cols, rows) = self.engine.size();
        let info = AttachInfo {
            v: PROTO,
            created,
            pid: self.child,
            inst: self.engine.inst().to_string(),
            since_found: meta.since_found,
            since_bytes: meta.since_bytes,
            hooks: meta.hooks,
            gap: meta.gap,
            alt: meta.alt,
            cols,
            rows,
            build_ms: meta.build_ms,
            persist: self.args.persist.clone(),
            build: self.build.clone(),
        };
        let json = serde_json::to_string(&info).unwrap_or_default();
        self.log(&format!(
            "attach #{} from {}: {json} image={}B",
            self.attaches,
            if req.peer.is_empty() { "?" } else { &req.peer },
            body.len()
        ));
        let mut out = verbs::osc(&req.htok, verbs::HATTACH, &json);
        out.extend(body);
        let _ = conn.queue(&H2C::Output(out));
        self.repoint_agent(req.agent_sock.as_deref());
        self.active = Some(Active { conn, htok: req.htok });
        // A query the replaced client never answered will not reach the new
        // one (the image carries no queries): answer it now, once.
        if let Some((_, r)) = self.unanswered.take() {
            self.queries_answered += 1;
            self.inq.extend_from_slice(&r);
        }
        self.detached_since = None;
        // A fresh mark right after the image, even when nothing new arrived
        // since the last one (an idle session): it ends Pulse's re-delivery
        // window at once instead of by timeout, and the client's splice
        // point for the NEXT reconnect is never older than this attach.
        if self.engine.mark_safe() {
            let htok = self.active.as_ref().map(|a| a.htok.clone()).unwrap_or_default();
            let m = if self.last_out.elapsed() >= MARK_IDLE {
                self.engine.mark_idle(&htok)
            } else {
                self.engine.mark(&htok)
            };
            self.last_mark = Instant::now();
            self.send_active(m);
        } else {
            self.maybe_mark(true);
        }
    }

    fn begin_kill(&mut self) {
        if self.killing.is_some() {
            return;
        }
        self.killing = Some(Instant::now());
        if self.master >= 0 {
            unsafe { libc::close(self.master) };
            self.master = -1;
        }
    }

    fn finish(&mut self, code: i32) -> ! {
        self.log(&format!("session leader exited with {code} — holder ends"));
        if let Some(a) = &mut self.active {
            let osc = verbs::osc(&a.htok, verbs::HEXIT, &format!("{{\"code\":{code}}}"));
            let _ = a.conn.queue(&H2C::Output(osc));
            let _ = a.conn.queue(&H2C::Exit(code));
            a.conn.flush_for(Duration::from_secs(1));
        }
        cleanup(&self.run, &self.args.id);
        std::process::exit(0);
    }

    fn reap_check(&mut self) {
        if self.last_reap_check.elapsed() < Duration::from_secs(60) {
            return;
        }
        self.last_reap_check = Instant::now();
        if self.args.reap_days == 0 || self.active.is_some() || self.master < 0 {
            return;
        }
        let Some(since) = self.detached_since else { return };
        if since.elapsed() < Duration::from_secs(self.args.reap_days * 86_400) {
            return;
        }
        // Only a session sitting at its bare prompt (the shell itself owns
        // the terminal's foreground) is ever reaped. Anything running — a
        // build, `sudo su`, claude — is never touched.
        let fg = unsafe { libc::tcgetpgrp(self.master) };
        if fg == self.child {
            self.log(&format!(
                "reaping: detached {}d at a bare prompt (policy {}d)",
                since.elapsed().as_secs() / 86_400,
                self.args.reap_days
            ));
            self.begin_kill();
        }
    }

    fn run(&mut self) -> ! {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            // Session leader exit (checked every iteration; WNOHANG).
            if self.leader_exit.is_none() {
                let mut st = 0;
                let r = unsafe { libc::waitpid(self.child, &mut st, libc::WNOHANG) };
                if r == self.child {
                    let code = if libc::WIFEXITED(st) {
                        libc::WEXITSTATUS(st)
                    } else {
                        128 + libc::WTERMSIG(st)
                    };
                    self.leader_exit = Some((code, Instant::now()));
                }
            }
            if let Some((code, at)) = self.leader_exit {
                // Drain what is left (≤200ms), then end: a background job
                // still holding the slave must not keep an exited session
                // alive — exiting closes the master and hangs it up.
                if self.master < 0 || at.elapsed() >= Duration::from_millis(200) {
                    self.finish(code);
                }
            }
            if let Some(k) = self.killing {
                if self.leader_exit.is_none() && k.elapsed() >= Duration::from_secs(5) {
                    unsafe { libc::kill(self.child, libc::SIGKILL) };
                }
            }

            let mut fds: Vec<libc::pollfd> = Vec::new();
            fds.push(libc::pollfd { fd: self.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            let master_ix = if self.master >= 0 {
                let mut ev = libc::POLLIN;
                if !self.inq.is_empty() {
                    ev |= libc::POLLOUT;
                }
                fds.push(libc::pollfd { fd: self.master, events: ev, revents: 0 });
                Some(fds.len() - 1)
            } else {
                None
            };
            let pend_base = fds.len();
            for (c, _) in &self.pending {
                fds.push(libc::pollfd { fd: c.fd(), events: libc::POLLIN, revents: 0 });
            }
            let active_ix = self.active.as_ref().map(|a| {
                let mut ev = libc::POLLIN;
                if !a.conn.out.is_empty() {
                    ev |= libc::POLLOUT;
                }
                fds.push(libc::pollfd { fd: a.conn.fd(), events: ev, revents: 0 });
                fds.len() - 1
            });
            let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 50) };
            if r < 0 && sys::errno().kind() != io::ErrorKind::Interrupted {
                std::thread::sleep(Duration::from_millis(50));
            }

            // New connections: same uid only.
            if fds[0].revents & libc::POLLIN != 0 {
                while let Ok((s, _)) = self.listener.accept() {
                    if sys::peer_uid(&s) != Some(sys::euid()) {
                        let u = sys::peer_uid(&s);
                        self.log(&format!("REJECTED connection from uid {u:?}"));
                        continue;
                    }
                    self.pending.push((Conn::new(s), Instant::now()));
                }
            }

            // PTY.
            if let Some(ix) = master_ix {
                let rev = fds[ix].revents;
                if rev & libc::POLLOUT != 0 && !self.inq.is_empty() {
                    let n = unsafe {
                        libc::write(self.master, self.inq.as_ptr() as *const libc::c_void, self.inq.len())
                    };
                    if n > 0 {
                        self.inq.drain(..n as usize);
                    }
                }
                if rev & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    let n = unsafe { libc::read(self.master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                    if n > 0 {
                        let chunk = buf[..n as usize].to_vec();
                        self.on_pty_output(&chunk);
                    } else if n == 0 || (n < 0 && sys::errno().raw_os_error() == Some(libc::EIO)) {
                        // Every slave fd closed: nothing more will come. The
                        // leader's exit is reaped above.
                        if self.leader_exit.is_some() {
                            unsafe { libc::close(self.master) };
                            self.master = -1;
                        } else {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
            }

            // Handshakes.
            let mut firsts: Vec<(Conn, C2H)> = Vec::new();
            let mut keep: Vec<(Conn, Instant)> = Vec::new();
            let pending = std::mem::take(&mut self.pending);
            for (i, (mut c, at)) in pending.into_iter().enumerate() {
                let rev = fds.get(pend_base + i).map(|p| p.revents).unwrap_or(0);
                if rev != 0 && !c.fill() && c.rx.pop::<C2H>().ok().flatten().is_none() {
                    continue; // closed before saying anything
                }
                match c.rx.pop::<C2H>() {
                    Ok(Some(m)) => firsts.push((c, m)),
                    Ok(None) if at.elapsed() < Duration::from_secs(10) => keep.push((c, at)),
                    _ => {}
                }
            }
            self.pending = keep;
            for (c, m) in firsts {
                self.handle_first_frame(c, m);
            }
            self.try_complete_attach();

            // The active client.
            if let Some(ix) = active_ix {
                let rev = fds.get(ix).map(|p| p.revents).unwrap_or(0);
                let mut gone = false;
                let mut msgs = Vec::new();
                if let Some(a) = &mut self.active {
                    if rev & libc::POLLOUT != 0 && !a.conn.flush() {
                        gone = true;
                    }
                    if rev & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 && !a.conn.fill() {
                        gone = true;
                    }
                    loop {
                        match a.conn.rx.pop::<C2H>() {
                            Ok(Some(m)) => msgs.push(m),
                            Ok(None) => break,
                            Err(_) => {
                                gone = true;
                                break;
                            }
                        }
                    }
                }
                for m in msgs {
                    match m {
                        C2H::Input(b) => {
                            // Anything from the client proves it is alive
                            // and answering (its terminal's reply rides here).
                            self.unanswered = None;
                            self.inq.extend(b);
                        }
                        C2H::Resize { cols, rows } => self.resize(cols, rows),
                        C2H::Detach => gone = true,
                        C2H::Kill => self.begin_kill(),
                        _ => {}
                    }
                }
                if gone {
                    self.log("client detached");
                    self.drop_active();
                } else if let Some(a) = &mut self.active {
                    if !a.conn.out.is_empty() && !a.conn.flush() {
                        self.log("client write failed — detached");
                        self.drop_active();
                    }
                }
            }

            self.maybe_mark(false);
            self.answer_queries();
            self.reap_check();
        }
    }
}

/// Remove every runtime artifact of session `id`.
pub fn cleanup(run: &Path, id: &str) {
    for ext in ["sock", "json", "agent", "lock"] {
        let _ = std::fs::remove_file(run.join(format!("{id}.{ext}")));
    }
}

/// Become the holder (called in the detached grandchild, or by `__hold`).
pub fn holder_main(args: HoldArgs) -> ! {
    let run = match sys::run_dir() {
        Ok(r) => r,
        Err(_) => unsafe { libc::_exit(4) },
    };
    let log = log_open(&run, &args.id);
    // Same-uid processes must not ptrace the holder to lift the PTY master
    // or the session secret, and a crash must not leave a core with them.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        let lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        libc::setrlimit(libc::RLIMIT_CORE, &lim);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }

    let (mut master, mut slave) = (0, 0);
    let ws = libc::winsize { ws_row: args.rows, ws_col: args.cols, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &ws) } != 0 {
        unsafe { libc::_exit(5) };
    }
    let cmd = if args.cmd.is_empty() {
        vec!["bash".to_string(), "-l".to_string()]
    } else {
        args.cmd.clone()
    };
    let argv: Vec<std::ffi::CString> = cmd.iter().map(|a| sys::cstr(a)).collect();
    let mut argp: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    argp.push(std::ptr::null());
    // The shell's environment: the creating sshd session's, minus our own
    // plumbing, plus a STABLE agent socket path the holder re-points on
    // every attach.
    std::env::remove_var("PULSE_HTOK");
    std::env::remove_var("PULSE_HOLD_REEXEC");
    std::env::set_var("PULSE_HOLD_ID", &args.id);
    if std::env::var_os("SSH_AUTH_SOCK").is_some() {
        std::env::set_var("SSH_AUTH_SOCK", run.join(format!("{}.agent", args.id)));
    }
    let child = unsafe { libc::fork() };
    if child == 0 {
        unsafe {
            libc::setsid();
            libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
            libc::dup2(slave, 0);
            libc::dup2(slave, 1);
            libc::dup2(slave, 2);
            for fd in 3..4096 {
                libc::close(fd);
            }
            for sig in [libc::SIGPIPE, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGCHLD] {
                libc::signal(sig, libc::SIG_DFL);
            }
            // Debuggability inside the session is the user's: dumpable is
            // reset by execve for non-setuid binaries anyway.
            libc::execvp(argp[0], argp.as_ptr());
            libc::_exit(127);
        }
    }
    unsafe { libc::close(slave) };
    sys::set_cloexec(master);
    let _ = sys::set_nonblocking(master, true);

    let sock_path = run.join(format!("{}.sock", args.id));
    let _ = std::fs::remove_file(&sock_path);
    let old = unsafe { libc::umask(0o077) };
    let listener = UnixListener::bind(&sock_path);
    unsafe { libc::umask(old) };
    let listener = match listener {
        Ok(l) => l,
        Err(_) => {
            unsafe { libc::kill(child, libc::SIGHUP) };
            unsafe { libc::_exit(6) };
        }
    };
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    let _ = listener.set_nonblocking(true);
    sys::set_cloexec(listener.as_raw_fd());

    let inst = pulse_hold::hex(&sys::random_bytes::<6>());
    let cfg = Config {
        ring_cap: args.ring_mb.clamp(4, 1024) << 20,
        ..Config::default()
    };
    let engine = Engine::new(args.cols, args.rows, inst, cfg);
    let mut h = Holder {
        run: run.clone(),
        engine,
        master,
        child,
        listener,
        pending: Vec::new(),
        waiting: None,
        active: None,
        inq: Vec::new(),
        attaches: 0,
        last_out: Instant::now(),
        last_mark: Instant::now(),
        detached_since: None,
        leader_exit: None,
        killing: None,
        queries_answered: 0,
        unanswered: None,
        started: Instant::now(),
        log,
        build: sys::self_sha(),
        last_reap_check: Instant::now(),
        args,
    };
    let side = h.sidecar();
    write_atomic(&run.join(format!("{}.json", h.args.id)), side.as_bytes());
    let up = format!(
        "{} up: holder pid {} child pid {child} {}x{} proto {PROTO} persist '{}'",
        h.args.id,
        std::process::id(),
        h.args.cols,
        h.args.rows,
        h.args.persist
    );
    h.log(&up);
    h.run()
}

pub fn write_atomic(p: &Path, data: &[u8]) {
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, data).is_ok() {
        let _ = std::fs::rename(&tmp, p);
    }
}

