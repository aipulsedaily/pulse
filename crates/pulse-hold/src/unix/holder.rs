//! The holder process: owns the PTY master and the session leader, serves
//! attach clients over a unix socket, and keeps the engine (mirror, ring,
//! marks) current. Single-threaded `poll(2)` loop — every decision about
//! output, marks, query answers and client hand-over happens in one place,
//! in stream order, with no locks.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pulse_hold::engine::{Config, Engine};
use pulse_hold::replies::{Pending, ReplyScan};
use pulse_hold::verbs::{self, AttachInfo};
use pulse_hold::wire::{self, AttachReq, FrameBuf, C2H, H2C};
use pulse_hold::PROTO;

use super::sys;

/// A client whose queue grows past this is dropped (it reattaches and gets
/// an image); output is never dropped from a live client's stream. Well
/// above the largest attach (image cap + hook cap), which is queued whole.
const OUT_CAP: usize = 32 << 20;
/// Connections still saying hello, at most.
const PENDING_CAP: usize = 32;
/// Unwritten input for the PTY beyond which the client is not read (the
/// shell is not reading its terminal): backpressure, never a dropped key.
const INQ_CAP: usize = 1 << 20;
/// Bytes buffered from one client that are not yet a whole frame, at most.
const RX_CAP: usize = wire::MAX_FRAME as usize + 4;
/// How long a reply/kick connection may take to drain (non-blocking).
const DRAIN_FOR: Duration = Duration::from_millis(500);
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
/// A hung-up master is looked at again this often (a process may reopen
/// the terminal — `exec >/dev/tty` — and must not write into a void).
const HUP_RECHECK: Duration = Duration::from_millis(500);
/// The final `hexit` waits behind an output backlog for as long as the
/// client keeps taking bytes — up to this long without progress, and this
/// long in all.
const EXIT_STALL: Duration = Duration::from_secs(5);
const EXIT_MAX: Duration = Duration::from_secs(30);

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
    /// R13 (A2): the creating attach's status pipe (-1: none) — the
    /// holder's `STATUS_*` words go there, and it closes when the holder
    /// is up or ends.
    pub status_fd: i32,
    /// The run directory the creating attach validated (None: resolved here).
    pub run: Option<PathBuf>,
    /// R14 (A2, Astra 2): the session's creation reservation
    /// (`attach::reserve_creation`, -1: none) — inherited from the starter,
    /// held until the socket is bound (or the holder ends), so no second
    /// creator can start a shell under this id meanwhile.
    pub lock_fd: i32,
}

/// R13 (A2): "about to start the session's shell" — written BEFORE the fork:
/// from here on the command may run, so the attach may not run it too.
pub const STATUS_STARTING: u8 = b'S';
/// R13 (A2): the shell's fork failed: no shell runs the command (the
/// holder ends) — the attach may fall back.
pub const STATUS_NO_SHELL: u8 = b'F';
/// R13 (A2): the socket is bound: the session is up.
pub const STATUS_READY: u8 = b'R';
/// R15 (A3, Astra 4): written by the systemd-scope RELAY (never by a
/// holder): it PROVED that no holder under systemd-run said a word, and a
/// plain double-forked holder follows on the same pipe. Only after it may
/// the pipe's close with no word be read as "nothing started" on the scope
/// route (see `attach::await_ready`).
pub const STATUS_SCOPE_SILENT: u8 = b'P';

/// One status word to the creating attach (best effort: an attach that is
/// gone has nothing left to decide).
fn status_word(fd: i32, w: u8) {
    if fd >= 0 {
        let _ = sys::write_all_fd(fd, &[w]);
    }
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: called in the holder at "starting" (its word written, the
    /// shell not yet forked) and "forked" (the shell forked, the socket not
    /// yet bound); a hook may pause the holder there.
    pub(super) static TEST_HOLDER_POINT: std::cell::RefCell<Option<HolderHook>> = std::cell::RefCell::new(None);
    /// TEST ONLY: the shell's fork fails (as `PULSE_HOLD_TEST_FORKFAIL`).
    pub(super) static TEST_FORK_FAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// TEST ONLY: a hook at a named point of `holder_main`.
#[cfg(test)]
pub(super) type HolderHook = Box<dyn FnMut(&str)>;

#[cfg(test)]
fn holder_point(what: &str) {
    if let Some(mut f) = TEST_HOLDER_POINT.with(|h| h.borrow_mut().take()) {
        f(what);
        TEST_HOLDER_POINT.with(|h| {
            h.borrow_mut().get_or_insert(f);
        });
    }
}

struct Conn {
    stream: UnixStream,
    rx: FrameBuf,
    out: Vec<u8>,
    /// Unwritten bytes of each queued frame, in order (the front one may
    /// be partly written).
    frames: VecDeque<usize>,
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
            frames: VecDeque::new(),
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
                self.frames.push_back(b.len());
                self.out.extend(b);
                self.out.len() <= OUT_CAP
            }
            Err(_) => false,
        }
    }

    /// Queue output of any size as CHUNK-sized frames (an attach image is
    /// never one frame the other side must refuse).
    fn queue_output(&mut self, bytes: &[u8]) -> bool {
        let mut ok = true;
        for c in bytes.chunks(wire::CHUNK) {
            ok &= self.queue(&H2C::Output(c.to_vec()));
        }
        ok
    }

    /// Forget every queued frame that has not started going out (a kicked
    /// client gets its kick notice next, not after megabytes of backlog).
    fn drop_unsent(&mut self) {
        if let Some(&front) = self.frames.front() {
            self.out.truncate(front);
            self.frames.truncate(1);
        }
    }

    /// Non-blocking flush. False = the peer is gone.
    fn flush(&mut self) -> bool {
        while !self.out.is_empty() {
            match self.stream.write(&self.out) {
                Ok(0) => return false,
                Ok(n) => {
                    self.out.drain(..n);
                    let mut left = n;
                    while left > 0 {
                        let Some(f) = self.frames.front_mut() else { break };
                        if *f <= left {
                            left -= *f;
                            self.frames.pop_front();
                        } else {
                            *f -= left;
                            left = 0;
                        }
                    }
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

    /// Final flush that lasts as long as the peer keeps taking bytes (a
    /// slow link draining a burst), giving up after `stall` without any
    /// progress or `max` in all.
    fn flush_while_progressing(&mut self, stall: Duration, max: Duration) {
        let t0 = Instant::now();
        self.last_progress = Instant::now();
        while !self.out.is_empty() && t0.elapsed() < max && self.last_progress.elapsed() < stall {
            if !self.flush() {
                return;
            }
            if !self.out.is_empty() {
                let mut p = libc::pollfd { fd: self.fd(), events: libc::POLLOUT, revents: 0 };
                unsafe { libc::poll(&mut p, 1, 50) };
            }
        }
    }

    fn stalled(&self) -> bool {
        !self.out.is_empty() && self.last_progress.elapsed() >= STALL
    }

    /// Read what is available into the frame buffer — a bounded amount per
    /// loop turn (a peer that never stops writing cannot starve the loop),
    /// and never more than one whole frame's worth unparsed. False =
    /// EOF/error/over the cap.
    fn fill(&mut self) -> bool {
        let mut buf = [0u8; 64 * 1024];
        for _ in 0..8 {
            match self.stream.read(&mut buf) {
                Ok(0) => return false,
                Ok(n) => {
                    self.rx.push(&buf[..n]);
                    if self.rx.len() > RX_CAP {
                        return false;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        true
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
    /// The session's socket; None once the holder is ending (R15, A2:
    /// closed BEFORE its files are cleaned up — a creator that finds the
    /// session stale from then on finds it so truthfully).
    listener: Option<UnixListener>,
    pending: Vec<(Conn, Instant)>,
    /// Connections being closed after a reply or a kick: flushed without
    /// blocking the loop, closed when empty or after DRAIN_FOR.
    draining: Vec<(Conn, Instant)>,
    /// The master hung up while the leader lives (it closed its terminal):
    /// not polled until HUP_RECHECK has passed (instead of spinning on
    /// POLLHUP), then looked at again — a process may have reopened it.
    master_hup: Option<Instant>,
    /// When SIGKILL went to a leader that ignored the hangup.
    sigkilled: Option<Instant>,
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
    /// Queries the attached client has not answered yet, oldest first:
    /// (when, the reply that settles it, the answer the mirror would give).
    unanswered: Pending<Instant>,
    /// The active client's input, scanned for the replies that settle them
    /// (across frames; reset with every new client).
    rscan: ReplyScan,
    /// A mark was placed since the last QUIET (checkpoint-grade) one: an
    /// idle mark is still owed once the stream goes quiet, even with no
    /// new output (an idle reattach must still get a checkpoint).
    idle_owed: bool,
    started: Instant,
    log: Option<std::fs::File>,
    log_bytes: u64,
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

/// One turn's poll set, and where each kind of fd sits in it.
struct PollSet {
    fds: Vec<libc::pollfd>,
    master_ix: Option<usize>,
    pend_base: usize,
    pend_n: usize,
    /// The fd polled for the active client, to tell whether the revents
    /// still belong to it after handshakes (a takeover replaces it within
    /// this turn).
    polled_active: Option<i32>,
    active_ix: Option<usize>,
}

impl Holder {
    /// The loop's poll set for this turn (J15: the WHOLE set the loop polls
    /// — its draining part is pinned by a test of this, not of a helper).
    fn poll_set(&self) -> PollSet {
        let mut fds: Vec<libc::pollfd> = Vec::new();
        // (A negative fd is ignored by poll: an ending holder accepts nothing.)
        fds.push(libc::pollfd { fd: self.listener.as_ref().map_or(-1, |l| l.as_raw_fd()), events: libc::POLLIN, revents: 0 });
        let hup_wait = self.master_hup.is_some_and(|t| t.elapsed() < HUP_RECHECK);
        let master_ix = if self.master >= 0 && !hup_wait {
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
        let pend_n = self.pending.len();
        for (c, _) in &self.pending {
            fds.push(libc::pollfd { fd: c.fd(), events: libc::POLLIN, revents: 0 });
        }
        let polled_active = self.active.as_ref().map(|a| a.conn.fd());
        let active_ix = self.active.as_ref().map(|a| {
            // Not read while the shell is not taking input: the client
            // waits (its socket fills) instead of the holder buffering.
            let mut ev = if self.inq.len() < INQ_CAP { libc::POLLIN } else { 0 };
            if !a.conn.out.is_empty() {
                ev |= libc::POLLOUT;
            }
            fds.push(libc::pollfd { fd: a.conn.fd(), events: ev, revents: 0 });
            fds.len() - 1
        });
        // Replies and kicks still draining wake the loop as soon as their
        // peer can take more (not on the next 50 ms tick).
        fds.extend(draining_pollfds(self.draining.iter().map(|(c, _)| (c.fd(), !c.out.is_empty()))));
        PollSet { fds, master_ix, pend_base, pend_n, polled_active, active_ix }
    }

    fn log(&mut self, msg: &str) {
        if self.log_bytes > 1 << 20 {
            // Bounded for the holder's whole life, not just at start.
            self.log = log_open(&self.run, &self.args.id);
            self.log_bytes = 0;
        }
        if let Some(f) = &mut self.log {
            let line = format!("[{}] {msg}\n", sys::now_s());
            self.log_bytes += line.len() as u64;
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn attached_live(&self) -> bool {
        self.active.as_ref().is_some_and(|a| !a.conn.stalled())
    }

    fn sidecar(&self) -> String {
        // `build` (the sha of the binary this holder runs) and `boot` are
        // what a skewed attach and gc rely on — `/proc/<pid>/exe` of a
        // non-dumpable holder is unreadable to its own user.
        serde_json::json!({
            "pid": std::process::id(),
            "proto": PROTO,
            "inst": self.engine.inst(),
            "child": self.child,
            "started": sys::now_s(),
            "build": self.build,
            "boot": sys::boot_id().unwrap_or_default(),
        })
        .to_string()
    }

    fn ls_json(&self) -> String {
        let (cols, rows, alt, head, marks) = self.engine.summary();
        let fg_shell = self.master >= 0 && unsafe { libc::tcgetpgrp(self.master) } == self.child;
        let detached_s = match (&self.active, self.detached_since) {
            (None, Some(t)) => t.elapsed().as_secs().to_string(),
            _ => "null".into(),
        };
        let detached_s: serde_json::Value = serde_json::from_str(&detached_s).unwrap_or(serde_json::Value::Null);
        serde_json::json!({
            "id": self.args.id,
            "holder": std::process::id(),
            "child": self.child,
            "proto": PROTO,
            "inst": self.engine.inst(),
            "size": format!("{cols}x{rows}"),
            "attached": self.active.is_some(),
            "stalled": self.active.as_ref().is_some_and(|a| a.conn.stalled()),
            "alt": alt,
            "head": head,
            "ring": self.engine.ring_len(),
            "marks": marks,
            "keyframes": self.engine.keyframes(),
            "attaches": self.attaches,
            "detached_s": detached_s,
            "up_s": self.started.elapsed().as_secs(),
            "fg_shell": fg_shell,
            "persist": self.args.persist,
            "build": self.build,
            "queries_answered_detached": self.queries_answered,
            "reap_days": self.args.reap_days,
        })
        .to_string()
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
        // A client leaving with queries it never answered (an ordinary
        // disconnect included): the holder is the responder now — answer
        // every one of them, exactly once. The departed client is closed,
        // so its late answer can never be a second one.
        self.answer_unsettled();
        self.rscan = ReplyScan::default();
        if let Some(a) = self.active.take() {
            let _ = a.conn.stream.shutdown(std::net::Shutdown::Both);
            self.detached_since = Some(Instant::now());
            // The agent the link forwarded is gone with it.
            let _ = std::fs::remove_file(self.agent_link());
        }
    }

    /// Close `conn` after its queue drains (bounded, without blocking).
    fn retire(&mut self, conn: Conn) {
        self.draining.push((conn, Instant::now()));
    }

    /// A mark is wanted by size or time (placement safety is separate). With
    /// no output since the last mark, only an owed IDLE mark is wanted.
    fn mark_wanted(&self, force_idle: bool) -> bool {
        if !self.attached_live() {
            return false;
        }
        let quiet = self.last_out.elapsed() >= MARK_IDLE;
        if self.engine.since_mark() == 0 {
            return self.idle_owed && quiet;
        }
        self.engine.since_mark() >= MARK_EVERY_BYTES
            || force_idle
            || quiet
            || self.last_mark.elapsed() >= MARK_STREAM
    }

    fn maybe_mark(&mut self, force_idle: bool) {
        if !self.mark_wanted(force_idle) || !self.engine.mark_safe() {
            return;
        }
        let htok = self.active.as_ref().map(|a| a.htok.clone()).unwrap_or_default();
        // Quiet for MARK_IDLE: nothing can be reordered across this mark by a
        // re-rendering client — the checkpoint-grade kind.
        let m = if self.last_out.elapsed() >= MARK_IDLE {
            self.idle_owed = false;
            self.engine.mark_idle(&htok)
        } else {
            self.idle_owed = true;
            self.engine.mark(&htok)
        };
        self.last_mark = Instant::now();
        self.send_active(m);
    }

    /// The holder is the responder now: answer every query no client
    /// settled — each exactly once, in order.
    fn answer_unsettled(&mut self) {
        let (n, r) = self.unanswered.drain_answers();
        if n > 0 {
            self.queries_answered += n as u64;
            self.inq.extend_from_slice(&r);
        }
    }

    fn on_pty_output(&mut self, bytes: &[u8]) {
        self.last_out = Instant::now();
        let want = self.mark_wanted(false);
        let htok = self.active.as_ref().map(|a| a.htok.clone()).unwrap_or_default();
        let r = catch_unwind(AssertUnwindSafe(|| self.engine.ingest_with_mark(bytes, want, &htok)));
        let (out, marked) = match r {
            Ok(x) => x,
            Err(_) => {
                // A panic in the mirror/serializer must never end the
                // session (the PTY and its programs are fine): start the
                // engine over and keep relaying. Marks of the old instance
                // are unknown to the new one, so the next reattach reports
                // the gap honestly.
                self.log("engine panic on output — engine restarted, session kept");
                self.restart_engine();
                (bytes.to_vec(), false)
            }
        };
        if marked {
            // A mark right behind output is never checkpoint-grade: the
            // quiet one is owed.
            self.last_mark = Instant::now();
            self.idle_owed = true;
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
        let replies = self.engine.take_reply_list();
        if !replies.is_empty() {
            let stalled = self.active.as_ref().is_some_and(|a| a.conn.stalled());
            if stalled {
                self.log("client stalled with a terminal query pending — holder answers, client handed off");
                self.drop_active();
            }
            if self.active.is_none() {
                self.queries_answered += replies.len() as u64;
                self.inq.extend(replies.concat());
                return;
            }
            // Attached: the client's terminal answers. Remember what we
            // WOULD answer, per query, until the client's own reply to THAT
            // query arrives (Phase 4, below; settled in the input path).
            let now = Instant::now();
            for r in replies {
                self.unanswered.push(now, r);
            }
        }
        // Phase 4: a client that sends nothing back within QUERY_WAIT of a
        // query is a dead link the kernel has not noticed yet (a PC that
        // lost power leaves sshd holding a silent TCP connection): the app
        // must not hang on its DSR. Answer from the mirror and hand that
        // client off — closing it is what guarantees its terminal's late
        // answer can never arrive as a second one.
        //
        //
        // R15 (A1, Neon 1 F1 / Astra 10 / Opus A L1): only a REQUIRED query
        // (`ReplyKey::required`: exactly the replies the attached terminal
        // was measured to give — DA1/DA2, DSR/CPR, DECRQM, XTWINOPS 14t/18t)
        // is evidence of a
        // dead link, and it stays owed until ITS reply or the handoff: no
        // other input retires it (R14 retired it on any newer keystroke —
        // a key in flight before a CPR, then a dead link, and the program
        // waited forever: the handoff found nothing left to answer).
        // An OPTIONAL query (OSC 4/10/11/12 — the background colour fish 4
        // and others ask at every start, swallowed by a Windows console) is
        // never a reason to hand a client off, alone: once its wait is over
        // it is retired unanswered (declined, as by any terminal without
        // the feature) and the attached terminal stays the one responder.
        // A handoff for a required query answers the optional ones still
        // owed with it, once, in order.
        if self.unanswered.oldest_required().is_some_and(|t| t.elapsed() >= QUERY_WAIT) {
            self.log("terminal query unanswered by the client — holder answers, client handed off");
            // drop_active answers every unsettled query, once.
            self.drop_active();
        } else {
            let declined = self.unanswered.retire_optional(|t| t.elapsed() >= QUERY_WAIT);
            if declined > 0 {
                self.log(&format!("{declined} optional terminal query(ies) (colour, or another the attached terminal does not answer) not answered — left unanswered"));
            }
        }
    }

    /// The active client's input (`C2H::Input`): replies in it settle
    /// exactly the queries they answer (keys, pastes and other input settle
    /// nothing; replies may span frames); all of it goes to the PTY.
    fn on_client_input(&mut self, b: Vec<u8>) {
        let (scan, pend) = (&mut self.rscan, &mut self.unanswered);
        scan.feed(&b, |k| {
            pend.settle(&k);
        });
        self.inq.extend(b);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if cols < 2 || rows < 2 {
            return;
        }
        let (cols, rows) = pulse_hold::engine::clamp_size(cols, rows);
        if self.master >= 0 {
            sys::set_winsize(self.master, cols, rows);
        }
        self.engine.resize(cols, rows);
    }

    fn restart_engine(&mut self) {
        let (cols, rows) = self.engine.size();
        let cfg = Config {
            ring_cap: self.args.ring_mb.clamp(4, 1024) << 20,
            ..Config::default()
        };
        self.engine = Engine::new(cols, rows, pulse_hold::hex(&sys::random_bytes::<6>()), cfg);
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
                    self.retire(conn);
                    return;
                }
                if !sys::ct_eq(&req.secret, &self.args.secret) {
                    self.log("attach REFUSED: wrong session secret");
                    // A small penalty against guessing, without blocking the
                    // loop: the refusal is simply delayed by the client's own
                    // read timeout (we close right away).
                    let _ = conn.queue(&H2C::Refused("session secret mismatch".into()));
                    self.retire(conn);
                    return;
                }
                conn.peer = req.peer.chars().take(128).collect();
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
                self.retire(conn);
            }
            C2H::Screen { secret } => {
                let r = if sys::ct_eq(&secret, &self.args.secret) {
                    H2C::Reply(self.engine.screen_text())
                } else {
                    H2C::Refused("session secret mismatch".into())
                };
                let _ = conn.queue(&r);
                self.retire(conn);
            }
            C2H::Kill { expect } => {
                // R14 (A5, Astra 5; agreed with r14-b): an end is for ONE
                // instance. Compared here, under the holder's own loop, in
                // the step that would end it: a successor that replaced the
                // expected instance under this id before the request arrived
                // is refused — never ended — and the reply names the
                // instance this holder runs (or ended).
                let inst = self.engine.inst().to_string();
                if let Some(want) = expect.as_deref().filter(|w| *w != inst) {
                    self.log(&format!("kill REFUSED: it was for instance {want}, this holder runs {inst}"));
                    let _ = conn.queue(&H2C::Refused(format!("inst {inst}")));
                    self.retire(conn);
                    return;
                }
                self.log("kill requested: closing the PTY (hangs up every process on it)");
                let _ = conn.queue(&H2C::Reply(format!("ok {inst}")));
                // The acknowledgement must reach the killer before we go.
                conn.flush_for(Duration::from_millis(200));
                self.begin_kill();
            }
            C2H::Handoff { .. } => {
                let _ = conn.queue(&H2C::Refused("live upgrade is not supported by this holder".into()));
                self.retire(conn);
            }
            C2H::Input(_) | C2H::Resize { .. } | C2H::Detach => {}
            #[cfg(feature = "test-proto-next")]
            C2H::NextOnly => {}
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
            // The bounded label (the request's own field is unbounded).
            let by = if conn.peer.is_empty() { "another client".to_string() } else { conn.peer.clone() };
            self.log(&format!("attach from {by} takes over from {}", old.conn.peer));
            let kick = verbs::osc(
                &old.htok,
                verbs::HKICK,
                &serde_json::json!({ "by": by }).to_string(),
            );
            // The kick goes out NEXT — not behind a backlog the old link
            // may never drain (then it would only see EOF and reconnect).
            old.conn.drop_unsent();
            let _ = old.conn.queue(&H2C::Output(kick));
            let _ = old.conn.queue(&H2C::Kicked(by));
            self.retire(old.conn);
        }
        self.resize(req.cols, req.rows);
        let created = self.attaches == 0;
        self.attaches += 1;
        // A raw stream already ends inside any string that is still open
        // (it IS the bytes): only a rebuilt image needs the string reopened.
        let raw_stream = created && self.queries_answered == 0;
        let built = catch_unwind(AssertUnwindSafe(|| {
            if created && self.queries_answered == 0 {
                // The creator: hand over the raw output so far (the shell
                // may already have printed; nothing local exists to splice
                // against).
                let raw = self.engine.raw_since(self.engine.ring_start());
                (pulse_hold::engine::ImageMeta::default(), raw)
            } else if created {
                // ...unless the holder already ANSWERED a query in it (a
                // prompt asked for the cursor before anyone attached): the
                // raw bytes would make the client answer it a second time.
                // The image carries the same screen and no queries.
                self.engine.image(None)
            } else {
                self.engine.image(req.since.as_ref())
            }
        }));
        let built_failed = built.is_err();
        let (meta, body) = match built {
            Ok(x) => x,
            Err(_) => {
                self.log("engine panic building the image — engine restarted, client gets the live stream");
                self.restart_engine();
                (pulse_hold::engine::ImageMeta { gap: true, ..Default::default() }, b"\x1b[H\x1b[J".to_vec())
            }
        };
        // A long string still arriving (the attach waited GROUND_WAIT for it
        // to end): the client must read its remainder as the mirror does —
        // as a string, not as text.
        let mut body = body;
        if !raw_stream || built_failed {
            body.extend(self.engine.reopen());
        }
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
            complete: meta.complete,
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
        if !conn.queue_output(&out) {
            self.log("attach image over the queue cap — refused");
            return;
        }
        self.repoint_agent(req.agent_sock.as_deref());
        // A query the replaced client never answered will not reach the new
        // one (the image carries no queries): answer it now, once.
        self.answer_unsettled();
        self.rscan = ReplyScan::default();
        self.engine.set_direct_client(req.pipe);
        self.active = Some(Active { conn, htok: req.htok });
        self.detached_since = None;
        // A fresh mark right after the image, even when nothing new arrived
        // since the last one (an idle session): it ends Pulse's re-delivery
        // window at once instead of by timeout. NOT an idle (checkpoint)
        // mark: a re-rendering client may still be painting the image, so
        // the checkpoint-grade mark is OWED and follows real quiet — with or
        // without new output.
        self.last_out = Instant::now();
        self.idle_owed = true;
        if self.engine.mark_safe() {
            let htok = self.active.as_ref().map(|a| a.htok.clone()).unwrap_or_default();
            let m = self.engine.mark(&htok);
            self.last_mark = Instant::now();
            self.send_active(m);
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
            // `hexit` is what tells Pulse the session ended on purpose: it
            // must not be cut off behind a burst a slow link is still
            // draining (an EOF instead reads as a dropped link).
            a.conn.flush_while_progressing(EXIT_STALL, EXIT_MAX);
        }
        // R15 (A2, Neon 2 R14-1 / Neon 1 F3 / Astra 3): the socket is CLOSED
        // first — from here on a connect is refused, so a creator that finds
        // the session stale finds it truthfully, and replaces it under its
        // reservation. R14 cleaned up with the listener still open.
        self.listener = None;
        #[cfg(test)]
        holder_point("cleanup");
        let done = cleanup(&self.run, &self.args.id, std::process::id());
        self.log(&format!("cleanup: {done}"));
        std::process::exit(0);
    }

    /// R16 (A2, Astra 2b): a holder whose sidecar could not be published
    /// retires everything it started — still under the creation reservation
    /// (its caller holds it): the listener closed and its socket unlinked
    /// (only the inode it bound — `bound`, its path's identity read right
    /// after the bind: a socket's own `fstat` names its sockfs inode, never
    /// the path's), the PTY closed (a hangup for the session), the shell's
    /// process group killed and reaped. Nothing of it answers under the id
    /// afterwards; no client ever attached.
    fn retire_unpublished(&mut self, sock: &Path, bound: Option<(u64, u64)>) {
        use std::os::unix::fs::MetadataExt;
        self.listener = None;
        if bound.is_some_and(|b| std::fs::symlink_metadata(sock).is_ok_and(|m| (m.dev(), m.ino()) == b)) {
            let _ = std::fs::remove_file(sock);
        }
        if self.master >= 0 {
            unsafe { libc::close(self.master) };
            self.master = -1;
        }
        if self.child > 0 {
            let mut st = 0;
            // SAFETY: our own child (a session and process-group leader
            // since its `setsid`), not yet reaped: its pid is still ours.
            unsafe {
                libc::kill(-self.child, libc::SIGKILL);
                libc::kill(self.child, libc::SIGKILL);
                libc::waitpid(self.child, &mut st, 0);
            }
        }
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
        if since.elapsed() < Duration::from_secs(self.args.reap_days.saturating_mul(86_400)) {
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
                // Only OUR child (never -1: that would reap anything).
                let r = if self.child > 0 { unsafe { libc::waitpid(self.child, &mut st, libc::WNOHANG) } } else { -1 };
                if r > 0 && r == self.child {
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
                if self.leader_exit.is_none() && k.elapsed() >= Duration::from_secs(5) && self.child > 0 {
                    match self.sigkilled {
                        None => {
                            // Once. A leader we may not signal (it became
                            // root via exec sudo) answers EPERM: the session
                            // is hung up already; end the holder.
                            let r = unsafe { libc::kill(self.child, libc::SIGKILL) };
                            self.sigkilled = Some(Instant::now());
                            if r != 0 {
                                self.finish(137);
                            }
                        }
                        Some(t) if t.elapsed() >= Duration::from_secs(5) => self.finish(137),
                        Some(_) => {}
                    }
                }
            }

            let PollSet { mut fds, master_ix, pend_base, pend_n, polled_active, active_ix } = self.poll_set();
            let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 50) };
            if r < 0 && sys::errno().kind() != io::ErrorKind::Interrupted {
                std::thread::sleep(Duration::from_millis(50));
            }

            // New connections: same uid only, and a bounded number saying
            // hello. Kept apart from `pending` until the handshakes below
            // are done, so `fds[pend_base + i]` always is pending[i].
            let mut accepted: Vec<(Conn, Instant)> = Vec::new();
            if fds[0].revents & libc::POLLIN != 0 {
                while let Some(Ok((s, _))) = self.listener.as_ref().map(UnixListener::accept) {
                    if sys::peer_uid(&s) != Some(sys::euid()) {
                        let u = sys::peer_uid(&s);
                        self.log(&format!("REJECTED connection from uid {u:?}"));
                        continue;
                    }
                    if pend_n + accepted.len() >= PENDING_CAP {
                        continue; // dropped: too many half-open hellos
                    }
                    accepted.push((Conn::new(s), Instant::now()));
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
                        self.master_hup = None;
                        let chunk = buf[..n as usize].to_vec();
                        self.on_pty_output(&chunk);
                    } else if n == 0 || (n < 0 && sys::errno().raw_os_error() == Some(libc::EIO)) {
                        // Every slave fd closed. The leader's exit is reaped
                        // above; until then the master is looked at only
                        // every HUP_RECHECK (it reports POLLHUP on every
                        // turn) — a process may reopen the terminal.
                        if self.leader_exit.is_some() {
                            unsafe { libc::close(self.master) };
                            self.master = -1;
                        } else {
                            self.master_hup = Some(Instant::now());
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
                // A peer may send its one frame and close in the same turn:
                // read, then pop ONCE — the frame counts even with EOF.
                let eof = rev != 0 && !c.fill();
                match c.rx.pop::<C2H>() {
                    Ok(Some(m)) => firsts.push((c, m)),
                    Ok(None) if !eof && at.elapsed() < Duration::from_secs(10) => keep.push((c, at)),
                    _ => {}
                }
            }
            keep.extend(accepted);
            self.pending = keep;
            for (c, m) in firsts {
                self.handle_first_frame(c, m);
            }
            self.try_complete_attach();

            // The active client — only if it is still the one polled.
            let same_active = self.active.as_ref().map(|a| a.conn.fd()) == polled_active;
            if let Some(ix) = active_ix.filter(|_| same_active) {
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
                        C2H::Input(b) => self.on_client_input(b),
                        C2H::Resize { cols, rows } => self.resize(cols, rows),
                        C2H::Detach => gone = true,
                        // (R14: an attached client's end, for this instance only.)
                        C2H::Kill { expect } if expect.as_deref().is_none_or(|w| w == self.engine.inst()) => self.begin_kill(),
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

            // Replies and kicks on their way out.
            let draining = std::mem::take(&mut self.draining);
            for (mut c, at) in draining {
                let alive = c.flush();
                if alive && !c.out.is_empty() && at.elapsed() < DRAIN_FOR {
                    self.draining.push((c, at));
                } else {
                    let _ = c.stream.shutdown(std::net::Shutdown::Both);
                }
            }

            self.maybe_mark(false);
            self.answer_queries();
            self.reap_check();
        }
    }
}

/// What an ending holder's `cleanup` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cleanup {
    /// Its own files are removed (and the reservation's file, held here).
    Removed,
    /// Another party holds the creation reservation: NOTHING is removed —
    /// that party owns what is under the id now (a creator replaces a stale
    /// endpoint itself), and gc sweeps what is left once it is free.
    Busy,
    /// Under the reservation, the files are not this holder's (another
    /// holder's live socket, a sidecar naming another holder, or none):
    /// nothing is removed.
    NotOurs,
}

impl std::fmt::Display for Cleanup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Cleanup::Removed => "its files removed",
            Cleanup::Busy => "another party holds the creation reservation — nothing removed (it owns the id now; gc sweeps the rest)",
            Cleanup::NotOurs => "the session's files are another holder's (or unproven) — nothing removed",
        })
    }
}

/// An ending holder's cleanup of session `id`, on behalf of the holder
/// process `pid` (its listener already closed).
///
/// R15 (A2, Neon 2 R14-1 / Neon 1 F3 / Astra 3): R14 unlinked `sock`,
/// `json` and `agent` whenever the reservation was BUSY — the busy party
/// was a creator replacing this very session, and the unlinks hit ITS new
/// socket and sidecar (a session no kill, gc or listing could name). Now:
///  - reservation busy: nothing is removed (see `Cleanup::Busy`);
///  - reservation held here (so nothing can be starting under the id): the
///    socket must be PROVEN stale, and only files whose sidecar names THIS
///    holder (its pid, this boot) are removed — with the lock file, which
///    is only ever unlinked while it is held (R14, A2: a lock file unlinked
///    under a starter that holds it would let the next creator lock a fresh
///    file beside it — two starters, one id).
pub fn cleanup(run: &Path, id: &str, pid: u32) -> Cleanup {
    let Ok(fd) = super::attach::reserve_creation(run, id, Duration::ZERO) else { return Cleanup::Busy };
    let stale = super::ctl::sock_verdict(run, id) == super::ctl::Liveness::Stale;
    let ours = super::ctl::sidecar_read(run, id).ok().flatten().is_some_and(|sc| {
        sc.pid == i64::from(pid) && sys::boot_id().is_none_or(|b| sc.boot.is_empty() || sc.boot == b)
    });
    let r = if stale && ours {
        cleanup_held(run, id);
        Cleanup::Removed
    } else {
        Cleanup::NotOurs
    };
    // SAFETY: our reservation's descriptor (released as it closes).
    unsafe { libc::close(fd) };
    r
}

/// The files of session `id`, removed by a caller that holds `id`'s
/// reservation and PROVED the session dead (gc, kill) or its own
/// (`cleanup`): the lock file too.
pub fn cleanup_held(run: &Path, id: &str) {
    // The socket last: while it is there, nothing that checks the id finds
    // it stale before its sidecar and agent link are gone.
    for ext in ["agent", "json", "sock"] {
        let _ = std::fs::remove_file(run.join(format!("{id}.{ext}")));
    }
    let _ = std::fs::remove_file(run.join(format!("{id}.lock")));
}

/// Become the holder (called in the detached grandchild, or by `__hold`).
///
/// R13 (A2): it tells the creating attach (`args.status_fd`) what it did —
/// see `STATUS_*`. Every end before `STATUS_STARTING` (no run directory, no
/// pty) closes the pipe unannounced: proven, no shell. The shell never
/// inherits the pipe (close-on-exec, and closed in the child).
pub fn holder_main(args: HoldArgs) -> ! {
    let status = args.status_fd;
    let lock = args.lock_fd;
    for fd in [status, lock] {
        if fd >= 0 {
            sys::set_cloexec(fd);
        }
    }
    #[cfg(test)]
    holder_point("begin");
    let run = match args.run.clone().map_or_else(sys::run_dir, Ok) {
        Ok(r) => r,
        Err(_) => unsafe { libc::_exit(4) },
    };
    // R10: the holder runs its build for its whole life: held, so no gc on
    // this machine collects it — even before (or without) the sidecar that
    // names it. (Opened here: the fds it inherited are closed by now.)
    // R13 (A3): its RUNNING image's build — installed again from the image
    // if a collection took it meanwhile (see `sys::hold_own_build`).
    // R14 (A3, Astra 3b): and REQUIRED: an image that may be an installed
    // build and is not held starts nothing (R13 went on unheld). It ends
    // before saying a word: proven, no shell — its starter may fall back.
    // Only a positively standalone binary runs without a hold.
    let _use = match sys::hold_own_build() {
        sys::OwnBuild::Held(u) => Some(u),
        sys::OwnBuild::NotABuild => None,
        sys::OwnBuild::Unheld(_) => unsafe { libc::_exit(4) },
    };
    // R14 (A2, Astra 2): an endpoint is replaced only on PROOF that nothing
    // answers it (`ctl::connect_verdict`: no socket, or nobody listening).
    // A live (or unverifiable) one is another holder's: this one ends
    // before its first word (its starter then finds that session up).
    let sock_path = run.join(format!("{}.sock", args.id));
    if super::ctl::path_verdict(&sock_path) != super::ctl::Liveness::Stale {
        unsafe { libc::_exit(4) };
    }
    // Same-uid processes must not ptrace the holder to lift the PTY master
    // or the session secret, and a crash must not leave a core with them.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        let lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        libc::setrlimit(libc::RLIMIT_CORE, &lim);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }

    let (mut args, (mut master, mut slave)) = (args, (0, 0));
    let (cols, rows) = pulse_hold::engine::clamp_size(args.cols, args.rows);
    args.cols = cols;
    args.rows = rows;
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
    // R13 (A2): from the fork on, the command may run: said BEFORE it, so
    // a holder stopped anywhere past this point is never taken for one
    // that started nothing.
    status_word(status, STATUS_STARTING);
    #[cfg(test)]
    holder_point("starting");
    let child = unsafe { libc::fork() };
    // TEST ONLY (harness S15): a fork that fails, as under RLIMIT_NPROC.
    #[cfg(feature = "test-faults")]
    let child = if std::env::var_os("PULSE_HOLD_TEST_FORKFAIL").is_some() {
        if child == 0 {
            unsafe { libc::_exit(0) };
        }
        -1
    } else {
        child
    };
    #[cfg(test)]
    let child = if TEST_FORK_FAIL.with(|f| f.get()) {
        if child == 0 {
            unsafe { libc::_exit(0) };
        }
        -1
    } else {
        child
    };
    if child < 0 {
        // No session could start (RLIMIT_NPROC, EAGAIN): end here — never
        // carry on with pid -1, which signal/wait calls read as "every
        // process of this user". R13 (A2): and said — no shell runs the
        // command, so the attach may run it (S15's plain-shell fallback).
        status_word(status, STATUS_NO_SHELL);
        unsafe {
            libc::close(master);
            libc::close(slave);
            libc::_exit(5);
        }
    }
    if child == 0 {
        unsafe {
            libc::setsid();
            libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
            libc::dup2(slave, 0);
            libc::dup2(slave, 1);
            libc::dup2(slave, 2);
        }
        sys::close_fds_from(3, &[]);
        unsafe {
            for sig in [libc::SIGPIPE, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGCHLD] {
                libc::signal(sig, libc::SIG_DFL);
            }
            // J13: the validated home is the HOLDER's plumbing (it keeps
            // it); the user's shell never inherits it (`su` without `-`
            // would carry it into root's shell). The holder is
            // single-threaded at this fork.
            libc::unsetenv(c"PULSE_HOME".as_ptr());
            // Debuggability inside the session is the user's: dumpable is
            // reset by execve for non-setuid binaries anyway.
            libc::execvp(argp[0], argp.as_ptr());
            libc::_exit(127);
        }
    }
    unsafe { libc::close(slave) };
    sys::set_cloexec(master);
    let _ = sys::set_nonblocking(master, true);
    #[cfg(test)]
    holder_point("forked");

    // R14 (A2): the staleness proof again, at the unlink itself (the
    // reservation keeps every Pulse creator out meanwhile; this keeps a
    // live endpoint of anything else from ever being unlinked).
    let stale = super::ctl::path_verdict(&sock_path) == super::ctl::Liveness::Stale;
    if stale {
        let _ = std::fs::remove_file(&sock_path);
    }
    let old = unsafe { libc::umask(0o077) };
    let listener = UnixListener::bind(&sock_path);
    unsafe { libc::umask(old) };
    let listener = match listener {
        Ok(l) => l,
        Err(_) => {
            if child > 0 {
                unsafe { libc::kill(child, libc::SIGHUP) };
            }
            unsafe { libc::_exit(6) };
        }
    };
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    // R16 (A2): the identity of the endpoint THIS holder bound (see
    // `Holder::retire_unpublished`).
    let bound = std::fs::symlink_metadata(&sock_path).ok().map(|m| (std::os::unix::fs::MetadataExt::dev(&m), std::os::unix::fs::MetadataExt::ino(&m)));
    let _ = listener.set_nonblocking(true);
    sys::set_cloexec(listener.as_raw_fd());
    // Only now (the socket answers): a gc that finds this session's log
    // finds a live session behind it, never a half-started one.
    let log = log_open(&run, &args.id);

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
        listener: Some(listener),
        pending: Vec::new(),
        draining: Vec::new(),
        master_hup: None,
        sigkilled: None,
        waiting: None,
        active: None,
        inq: Vec::new(),
        attaches: 0,
        last_out: Instant::now(),
        last_mark: Instant::now(),
        // Counted from the start: a session whose creating link died
        // before it ever attached is reapable like any other.
        detached_since: Some(Instant::now()),
        leader_exit: None,
        killing: None,
        queries_answered: 0,
        unanswered: Pending::default(),
        rscan: ReplyScan::default(),
        idle_owed: false,
        started: Instant::now(),
        log,
        log_bytes: 0,
        build: sys::self_sha(),
        last_reap_check: Instant::now(),
        args,
    };
    // R15 (A2, Neon 2 R14-1 / Astra 3): the sidecar is PUBLISHED before
    // the holder says it is up and releases the creation reservation: from
    // the release on, the id names this holder in full (socket AND sidecar)
    // — no gc, kill, listing or ending predecessor can meet a live socket
    // without its sidecar, or an old sidecar beside the new socket, outside
    // the reservation. (R14 released first and published after.)
    #[cfg(test)]
    holder_point("publish");
    let side = h.sidecar();
    // R16 (A2, Astra 2b): the publication's RESULT decides. R15 ignored a
    // failed write or rename (a full filesystem, a read-only run dir) and
    // said READY: a running holder beside a missing — or another holder's,
    // obsolete — identity, which no listing, gc or kill could name truly.
    // A failed publication retires what this holder started (its shell and
    // its endpoint) while it STILL holds the creation reservation, and ends
    // without READY: its attach saw "starting", so it reports UNCERTAIN and
    // runs no second shell (no fallback); nothing is left under the id.
    if let Err(e) = write_atomic(&run.join(format!("{}.json", h.args.id)), side.as_bytes()) {
        h.log(&format!("the session's sidecar could not be published ({e}) — its shell and socket are retired, nothing announced"));
        h.retire_unpublished(&sock_path, bound);
        // The reservation is released only now (the endpoint is gone): its
        // file is unlinked while held, as every lock is (and only when this
        // holder holds it: an older starter passes none).
        if lock >= 0 {
            let _ = std::fs::remove_file(run.join(format!("{}.lock", h.args.id)));
        }
        for fd in [status, lock] {
            if fd >= 0 {
                unsafe { libc::close(fd) };
            }
        }
        unsafe { libc::_exit(6) };
    }
    // R13 (A2): up — the last word; the pipe is closed.
    status_word(status, STATUS_READY);
    // R14 (A2): up — the reservation is released (the socket answers from
    // here on: the next creator finds the session live).
    for fd in [status, lock] {
        if fd >= 0 {
            unsafe { libc::close(fd) };
        }
    }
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

/// Write `data` to `p` atomically (a temporary beside it, renamed into
/// place). R16 (A2, Astra 2b): the result is the caller's to act on — R15
/// returned nothing and its caller announced a sidecar that may never have
/// been written. A failed attempt leaves no temporary behind.
pub fn write_atomic(p: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = p.with_extension("json.tmp");
    let r = std::fs::write(&tmp, data).and_then(|()| std::fs::rename(&tmp, p));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// The poll entries for connections still draining (a reply or a kick on
/// its way out): each one with bytes pending wakes the loop as soon as its
/// peer can take more (POLLOUT) — not on the next 50 ms tick. Pure.
fn draining_pollfds(conns: impl Iterator<Item = (i32, bool)>) -> Vec<libc::pollfd> {
    conns
        .filter(|(_, pending)| *pending)
        .map(|(fd, _)| libc::pollfd { fd, events: libc::POLLOUT, revents: 0 })
        .collect()
}

#[cfg(test)]
mod poll_set_tests {
    use super::*;

    /// J15: the loop's REAL poll set (not the helper alone): a connection
    /// still draining with bytes pending is polled for POLLOUT; one with
    /// nothing pending is not polled.
    #[test]
    fn the_holders_poll_set_wakes_on_a_draining_peer() {
        let dir = std::env::temp_dir().join(format!("pulse-pollset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let listener = UnixListener::bind(dir.join("t.sock")).unwrap();
        let args = HoldArgs { id: "a0000000-0000-0000-0000-0000000000aa".into(), cols: 80, rows: 24, cmd: Vec::new(), secret: [0; 32], reap_days: 0, ring_mb: 1, persist: String::new(), status_fd: -1, run: None, lock_fd: -1 };
        let mut h = Holder {
            run: dir.clone(),
            engine: Engine::new(80, 24, "i".into(), Config::default()),
            master: -1,
            child: -1,
            listener: Some(listener),
            pending: Vec::new(),
            draining: Vec::new(),
            master_hup: None,
            sigkilled: None,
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
            unanswered: Pending::default(),
            rscan: ReplyScan::default(),
            idle_owed: false,
            started: Instant::now(),
            log: None,
            log_bytes: 0,
            build: String::new(),
            last_reap_check: Instant::now(),
            args,
        };
        let (a, _pa) = UnixStream::pair().unwrap();
        let (b, _pb) = UnixStream::pair().unwrap();
        let mut busy = Conn::new(a);
        busy.out.extend_from_slice(b"a reply still on its way");
        let idle = Conn::new(b);
        let (busy_fd, idle_fd) = (busy.fd(), idle.fd());
        h.draining.push((busy, Instant::now()));
        h.draining.push((idle, Instant::now()));
        let set = h.poll_set();
        let ev = |fd: i32| set.fds.iter().find(|p| p.fd == fd).map(|p| p.events);
        assert_eq!(ev(busy_fd), Some(libc::POLLOUT), "a draining peer with bytes pending wakes the loop");
        assert_eq!(ev(idle_fd), None, "nothing pending: not polled");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// R15 (A1, Neon 1 F1 / Astra 10 / Opus A L1): Phase 4 on REAL mirror
/// answers (the engine's own replies to the queries asked), the production
/// input path (`on_client_input`) and the production handoff
/// (`answer_queries`, `drop_active`). Replaces R14's test, which pinned the
/// keystroke heuristic (any newer input retired every expired query).
#[cfg(test)]
mod r15_query_tests {
    use super::*;

    /// A holder (no PTY, no child) with an attached client: (holder, the
    /// client's end of its connection, its scratch dir).
    pub(super) fn attached(tag: &str) -> (Holder, UnixStream, PathBuf) {
        let dir = std::env::temp_dir().join(format!("pulse-r15q-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let listener = UnixListener::bind(dir.join("t.sock")).unwrap();
        let args = HoldArgs { id: "a0000000-0000-0000-0000-0000000000bb".into(), cols: 80, rows: 24, cmd: Vec::new(), secret: [0; 32], reap_days: 0, ring_mb: 1, persist: String::new(), status_fd: -1, run: None, lock_fd: -1 };
        let (mine, peer) = UnixStream::pair().unwrap();
        let h = Holder {
            run: dir.clone(),
            engine: Engine::new(80, 24, "i".into(), Config::default()),
            master: -1,
            child: -1,
            listener: Some(listener),
            pending: Vec::new(),
            draining: Vec::new(),
            master_hup: None,
            sigkilled: None,
            waiting: None,
            active: Some(Active { conn: Conn::new(mine), htok: "t".into() }),
            inq: Vec::new(),
            attaches: 1,
            last_out: Instant::now(),
            last_mark: Instant::now(),
            detached_since: None,
            leader_exit: None,
            killing: None,
            queries_answered: 0,
            unanswered: Pending::default(),
            rscan: ReplyScan::default(),
            idle_owed: false,
            started: Instant::now(),
            log: None,
            log_bytes: 0,
            build: String::new(),
            last_reap_check: Instant::now(),
            args,
        };
        (h, peer, dir)
    }

    /// The program on the PTY asks `queries`, `QUERY_WAIT` (and a bit) ago,
    /// while the client is attached: the mirror's own answers, one per
    /// query, are owed (as `answer_queries` records them, aged).
    pub(super) fn asked_long_ago(h: &mut Holder, queries: &[u8]) -> Vec<Vec<u8>> {
        let asked = Instant::now().checked_sub(QUERY_WAIT + Duration::from_millis(200)).expect("an instant 3 s ago");
        let _ = h.engine.ingest_with_mark(queries, false, "");
        let answers = h.engine.take_reply_list();
        for a in &answers {
            h.unanswered.push(asked, a.clone());
        }
        answers
    }

    pub(super) fn count(hay: &[u8], needle: &[u8]) -> usize {
        hay.windows(needle.len()).filter(|w| *w == needle).count()
    }

    /// A REQUIRED query (a CPR) and an optional one (OSC 11), asked
    /// together; the user types (unrelated keys, after the queries); the
    /// link is dead. Phase 4 hands the client off and the holder answers
    /// the CPR — once. R14 retired both on the keystroke and the
    /// disconnect that followed answered NOTHING: the program waited on its
    /// cursor position forever.
    #[test]
    fn a_required_query_is_answered_after_unrelated_keys_and_a_disconnect() {
        let (mut h, _peer, dir) = attached("req");
        let answers = asked_long_ago(&mut h, b"\x1b]11;?\x07\x1b[6n");
        assert_eq!(answers.len(), 2, "premise: the mirror answers both queries: {answers:?}");
        let cpr = answers.iter().find(|a| a.ends_with(b"R")).expect("premise: the CPR answer").clone();
        assert!(!pulse_hold::replies::key_of(&cpr).unwrap().optional(), "premise: a CPR is required");
        h.on_client_input(b"ls -l\x1b[A".to_vec());
        // Phase 4 (the loop's every turn), then the disconnect.
        h.answer_queries();
        h.drop_active();
        assert_eq!(count(&h.inq, &cpr), 1, "the holder answered the CPR, once: {:?}", String::from_utf8_lossy(&h.inq));
        assert!(h.unanswered.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An OPTIONAL query alone (OSC 11, which a Windows console swallows),
    /// the client IDLE: Phase 4 reached it (witness: it is retired) and the
    /// client stays attached — never handed off for a colour query alone
    /// (R14 dropped an idle client's link 3 s after every such query).
    /// Nothing is answered behind the attached terminal.
    #[test]
    fn an_idle_client_is_not_dropped_for_an_optional_query() {
        let (mut h, _peer, dir) = attached("opt");
        let answers = asked_long_ago(&mut h, b"\x1b]11;?\x07");
        assert_eq!(answers.len(), 1, "premise: {answers:?}");
        assert!(pulse_hold::replies::key_of(&answers[0]).unwrap().optional(), "premise: OSC 11 is optional");
        h.answer_queries();
        assert!(h.unanswered.is_empty(), "witness: Phase 4 reached the expired query (retired, declined)");
        assert!(h.active.is_some(), "an idle live client is never handed off for a colour query");
        assert!(h.inq.is_empty(), "and the mirror answered nothing behind it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// fish 4's start: OSC 11, DSR and DA1. The attached terminal answers
    /// DSR and DA1 and swallows OSC 11: the client stays attached and the
    /// mirror answers nothing (the terminal is the one responder). Control:
    /// a REQUIRED query the client leaves unanswered (a second DA1) still
    /// hands a silent link off.
    #[test]
    fn a_fish_start_keeps_its_client() {
        let (mut h, _peer, dir) = attached("fish");
        let answers = asked_long_ago(&mut h, b"\x1b]11;?\x1b\\\x1b[5n\x1b[c");
        assert_eq!(answers.len(), 3, "premise: {answers:?}");
        h.on_client_input(b"\x1b[0n\x1b[?62;22c".to_vec());
        h.answer_queries();
        assert!(h.active.is_some() && h.unanswered.is_empty(), "the fish start keeps its client");
        assert_eq!(h.inq, b"\x1b[0n\x1b[?62;22c", "only the terminal's own answers reach the PTY");
        let _ = std::fs::remove_dir_all(&dir);
        let (mut h, _peer, dir) = attached("fish-dead");
        let answers = asked_long_ago(&mut h, b"\x1b]11;?\x1b\\\x1b[5n\x1b[c");
        h.on_client_input(b"\x1b[0n".to_vec());
        h.answer_queries();
        assert!(h.active.is_none(), "control: a required DA1 left unanswered hands the link off");
        let da1 = &answers[2];
        assert_eq!(count(&h.inq, da1), 1, "and the holder answers it once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R15 integration: vim's start asks DA2 and DECRQM (and a CPR); the
    /// attached terminal — Pulse behind ConPTY and ssh.exe — ANSWERS them
    /// (its replies below are the ones recorded on the R15 integration
    /// run), so they are required, and an idle vim keeps its client: the
    /// terminal's own replies settle the mirror's queries, nothing is
    /// injected. Control: the same start with the DECRQM reply lost — a
    /// required query unanswered — hands the silent link off and the
    /// holder answers it once.
    #[test]
    fn a_vim_start_keeps_its_client() {
        const VIM: &[u8] = b"\x1b[>c\x1b[?2004$p\x1b[6n";
        const TERMINAL: &[u8] = b"\x1b[>0;10;1c\x1b[?2004;2$y\x1b[1;1R";
        let (mut h, _peer, dir) = attached("vim");
        let answers = asked_long_ago(&mut h, VIM);
        assert_eq!(answers.len(), 3, "premise: the mirror answers DA2, DECRQM and the CPR: {answers:?}");
        assert!(answers.iter().all(|a| pulse_hold::replies::key_of(a).is_some_and(|k| k.required())), "premise: all three required");
        h.on_client_input(TERMINAL.to_vec());
        h.answer_queries();
        assert!(h.active.is_some() && h.unanswered.is_empty(), "an idle vim start keeps its client");
        assert_eq!(h.inq, TERMINAL, "only the terminal's own answers reach the PTY");
        let _ = std::fs::remove_dir_all(&dir);
        let (mut h, _peer, dir) = attached("vim-dead");
        let answers = asked_long_ago(&mut h, VIM);
        h.on_client_input(b"\x1b[>0;10;1c\x1b[1;1R".to_vec());
        h.answer_queries();
        assert!(h.active.is_none(), "control: the DECRQM left unanswered hands the link off");
        assert_eq!(count(&h.inq, &answers[1]), 1, "and the holder answers it once");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
/// R16 (A5, Astra 10): DA3 and DECRQSS — answered by the attached terminal
/// (measured), now owed by the mirror too (`replies::QueryScan`) and keyed
/// (`ReplyKey::Dcs`). The production paths: the engine's answers as the
/// holder records them, the client input path, Phase 4 and the disconnect.
#[cfg(test)]
mod r16_query_tests {
    use super::*;
    use pulse_hold::replies::{key_of, DA3_ANSWER, DECRQSS_ANSWER};

    /// (name, query, owed answer, the terminal's reply)
    type Family = (&'static str, &'static [u8], &'static [u8], &'static [u8]);

    const FAMILIES: [Family; 2] = [
        // (name, the program's query, what the mirror owes, the attached
        // terminal's own reply — recorded on the R15 integration run)
        ("DA3", b"\x1b[=c", DA3_ANSWER, b"\x1bP!|00000000\x1b\\"),
        ("DECRQSS", b"\x1bP$qm\x1b\\", DECRQSS_ANSWER, b"\x1bP1$r0m\x1b\\"),
    ];

    /// The terminal's reply WITHHELD, the client typing other keys, then
    /// the link drops: the holder answers the query exactly once. And with
    /// the link silent past `QUERY_WAIT` (Phase 4): handed off, answered once.
    #[test]
    fn a_withheld_dcs_query_is_answered_once_by_the_holder() {
        for (name, query, owed, _) in FAMILIES {
            let (mut h, _peer, dir) = r15_query_tests::attached(&format!("r16-{name}"));
            let answers = r15_query_tests::asked_long_ago(&mut h, query);
            assert_eq!(answers, vec![owed.to_vec()], "{name}: the mirror owes its answer");
            assert!(key_of(owed).is_some_and(|k| k.required()), "{name}: required");
            h.on_client_input(b"ls -l\x1b[A".to_vec());
            h.drop_active();
            assert_eq!(r15_query_tests::count(&h.inq, owed), 1, "{name}: answered once at the disconnect: {:?}", String::from_utf8_lossy(&h.inq));
            assert!(h.unanswered.is_empty());
            let _ = std::fs::remove_dir_all(&dir);

            let (mut h, _peer, dir) = r15_query_tests::attached(&format!("r16-{name}-p4"));
            let _ = r15_query_tests::asked_long_ago(&mut h, query);
            h.answer_queries();
            assert!(h.active.is_none(), "{name}: a silent link is handed off (Phase 4)");
            assert_eq!(r15_query_tests::count(&h.inq, owed), 1, "{name}: and the holder answers it once");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Control: the attached terminal's own reply (split across frames)
    /// settles the query — the client is kept, nothing is injected behind
    /// it, and a later disconnect owes nothing.
    #[test]
    fn the_terminals_own_dcs_reply_settles_it() {
        for (name, query, _, reply) in FAMILIES {
            let (mut h, _peer, dir) = r15_query_tests::attached(&format!("r16-{name}-ok"));
            let _ = r15_query_tests::asked_long_ago(&mut h, query);
            let (a, b) = reply.split_at(reply.len() / 2);
            h.on_client_input(a.to_vec());
            h.on_client_input(b.to_vec());
            h.answer_queries();
            assert!(h.active.is_some() && h.unanswered.is_empty(), "{name}: settled by the terminal, the client kept");
            h.drop_active();
            assert_eq!(h.inq, reply, "{name}: only the terminal's own reply reached the PTY");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(test)]
mod draining_tests {
    /// F5 (draining POLLOUT): a draining connection with bytes pending is
    /// polled for POLLOUT; one with nothing pending is not polled at all.
    #[test]
    fn draining_connections_with_pending_bytes_wake_on_pollout() {
        let fds = super::draining_pollfds([(7, true), (8, false), (9, true)].into_iter());
        let got: Vec<(i32, i16)> = fds.iter().map(|p| (p.fd, p.events)).collect();
        assert_eq!(got, vec![(7, libc::POLLOUT), (9, libc::POLLOUT)]);
    }
}

