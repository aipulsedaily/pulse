//! GUI-side connection to the daemon, with auto-spawn.

use std::net::TcpStream;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::gui::daemon_gate::{GateHeld, StartUnderWay};
use crate::gui::portowner::PortOwner;
use crate::protocol::{write_frame, C2D, D2C, DaemonInfo, MAX_FRAME};
use crate::state::daemon_info_path;

pub struct IpcClient {
    writer: Mutex<TcpStream>,
    /// Frames paired with their socket-arrival Instant, so the app can
    /// measure scheduling latency (arrival → drain) when latency tracing is
    /// enabled (TC_TRACE_LATENCY=1).
    pub rx: Receiver<(Instant, D2C)>,
    pub connected: Arc<AtomicBool>,
    /// pid of the daemon we connected to (drives the restart notice, R8a).
    pub pid: u32,
    /// Protocol generation of the daemon we connected to. The GUI never
    /// sends C2D::BlockText to a proto < 2 daemon (an old daemon DROPS the
    /// client on an undecodable frame); everything else degrades silently.
    pub proto: u32,
    /// R14-E: the service's effective typed-ssh persistence lane, from its
    /// published record (`daemon_gate::ServiceRecord`). Off: nothing of the
    /// typed lane is offered (its session list included).
    pub typed_lane: bool,
    /// Millis-since-start of the last frame received; a stale value forces a
    /// reconnect even if the socket looks open (R7).
    last_rx_ms: Arc<AtomicU64>,
    epoch: Instant,
    /// The app's currently selected terminal, mirrored here each `logic()`
    /// tick (perf-wave-2). Output frames for OTHER terminals never paint the
    /// grid — only a sidebar dot/badge, which already animates on a 100ms
    /// cadence — so the reader coalesces their repaints to 100ms instead of
    /// letting 20 background streams pin the UI at 60fps.
    selected: Arc<Mutex<Option<Uuid>>>,
    /// r2-M3: bytes currently sitting in the (otherwise unbounded) `rx`
    /// channel. The drain is budgeted at ~2MiB/frame while N simultaneous
    /// floods against a minimized GUI can produce more than it consumes;
    /// past `QUEUE_BYTE_CAP` the reader DROPS the connection — mirroring
    /// the daemon's own wedged-client policy — and the existing reconnect
    /// path rebuilds losslessly from journal replay.
    queued: Arc<AtomicUsize>,
}

/// r2-M3: same order of magnitude as the daemon's per-client cap
/// (CLIENT_QUEUE_DEPTH 1024 × ≤64KiB = 64MB).
const QUEUE_BYTE_CAP: usize = 64 * 1024 * 1024;

/// r2-06: the longest one `IpcClient::send` may block. Sends run on the UI
/// thread, and a daemon connection that stops reading (its thread parked
/// on a PTY whose program stopped reading its input, say, under a big
/// paste) used to block the WHOLE GUI for ever once the socket buffer
/// filled. Past this the connection is given up (`connected` false) and
/// the reconnect path takes over. Generous: a healthy daemon reads
/// continuously, so only a stuck one ever gets near it.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Bytes one queued frame is accounted as (payload + a fixed overhead so
/// payload-less frames still count).
fn frame_cost(msg: &D2C) -> usize {
    64 + match msg {
        D2C::Output { bytes, .. } | D2C::Replay { bytes, .. } => bytes.len(),
        _ => 0,
    }
}

impl IpcClient {
    pub fn send(&self, msg: &C2D) {
        let mut w = self.writer.lock().unwrap();
        if write_frame(&mut *w, msg).is_err() {
            self.connected.store(false, Ordering::Relaxed);
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// Seconds since the last frame arrived from the daemon.
    pub fn silent_secs(&self) -> u64 {
        let now = self.epoch.elapsed().as_millis() as u64;
        now.saturating_sub(self.last_rx_ms.load(Ordering::Relaxed)) / 1000
    }

    /// Mirror the app's selected terminal for the reader thread's repaint
    /// decisions. Called once per `logic()` tick — selection changes are
    /// input-driven, and input already repaints, so the mirror is never more
    /// than one frame stale.
    pub fn set_selected(&self, id: Option<Uuid>) {
        *self.selected.lock().unwrap() = id;
    }

    /// r2-M3: the drain calls this for every frame it pulls off `rx`, so the
    /// reader's byte accounting stays balanced.
    pub fn note_drained(&self, msg: &D2C) {
        self.queued.fetch_sub(frame_cost(msg), Ordering::Relaxed);
    }

    /// R15-E tests: a client over a loopback socket pair, as the GUI's
    /// reducers see one: what the test `deliver`s arrives on `rx` as the
    /// reader thread would put it there, and what the GUI sends is read off
    /// the peer's end of the socket.
    #[cfg(test)]
    pub(crate) fn for_test(pid: u32, proto: u32) -> (IpcClient, TestPeer) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let writer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let client = IpcClient {
            writer: Mutex::new(writer),
            rx,
            connected: Arc::new(AtomicBool::new(true)),
            pid,
            proto,
            typed_lane: false,
            last_rx_ms: Arc::new(AtomicU64::new(0)),
            epoch: Instant::now(),
            selected: Arc::new(Mutex::new(None)),
            queued: queued.clone(),
        };
        (client, TestPeer { tx, queued, peer })
    }
}

/// R15-E tests: the daemon's side of `IpcClient::for_test`.
#[cfg(test)]
pub(crate) struct TestPeer {
    tx: std::sync::mpsc::Sender<(Instant, D2C)>,
    queued: Arc<AtomicUsize>,
    peer: TcpStream,
}

#[cfg(test)]
impl TestPeer {
    /// A frame arrives (accounted as the reader thread accounts it).
    pub(crate) fn deliver(&self, msg: D2C) {
        self.queued.fetch_add(frame_cost(&msg), Ordering::Relaxed);
        self.tx.send((Instant::now(), msg)).unwrap();
    }

    /// Every frame the GUI sent before its next `C2D::Ping` (the test's
    /// marker: what precedes it was sent earlier, so the absence of a frame
    /// before the marker is witnessed, not waited for).
    pub(crate) fn sent_before_ping(&mut self) -> Vec<C2D> {
        self.peer.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut out = Vec::new();
        loop {
            let m: C2D = crate::protocol::read_frame(&mut self.peer).expect("a frame before the marker");
            if matches!(m, C2D::Ping) {
                return out;
            }
            out.push(m);
        }
    }
}

/// What the IPC reader should do about a repaint for one incoming frame.
#[derive(Debug, PartialEq)]
enum RepaintDecision {
    /// Wake the UI now — interactive traffic (keystroke echo) rides this.
    Immediate,
    /// Coalesce into one repaint at the throttle window's edge.
    Defer(Duration),
}

/// Byte-gated trailing-edge repaint throttle (~60/s under load).
///
/// Under an output flood every 64KiB frame used to request its own repaint,
/// so egui painted back-to-back for the flood's whole duration; frames inside
/// a 16ms window are instead coalesced into one deferred repaint at the
/// window's edge — which always fires, so the queue drains even when a flood
/// stops mid-window.
///
/// The BYTE GATE is the typing-latency fix: keystroke echo arrives as SEVERAL
/// tiny chunks per key (PSReadLine and TUI renders write in pieces), and the
/// old time-only throttle deferred every chunk after the first — measured
/// +16–31ms on every echoed character, stacking with vsync into the
/// user-visible "echo keeps typing after I stop" lag. Throttling now only
/// engages once the current window has carried flood-sized volume; tiny
/// traffic always repaints immediately. Vsync still caps the real paint rate,
/// so typing burns no extra CPU.
struct RepaintGate {
    window_start: Option<Instant>,
    window_bytes: usize,
}

impl RepaintGate {
    const WINDOW: Duration = Duration::from_millis(16);
    const MIN_BYTES: usize = 32 * 1024;

    fn new() -> Self {
        Self {
            window_start: None,
            window_bytes: 0,
        }
    }

    fn on_frame(&mut self, now: Instant, frame_bytes: usize) -> RepaintDecision {
        match self.window_start {
            Some(t0) if now.duration_since(t0) < Self::WINDOW => {
                self.window_bytes = self.window_bytes.saturating_add(frame_bytes);
                if self.window_bytes < Self::MIN_BYTES {
                    RepaintDecision::Immediate
                } else {
                    RepaintDecision::Defer(Self::WINDOW - now.duration_since(t0))
                }
            }
            _ => {
                // Quiet spell over (or first frame ever): new window, leading
                // edge repaints immediately.
                self.window_start = Some(now);
                self.window_bytes = frame_bytes;
                RepaintDecision::Immediate
            }
        }
    }
}

/// Read one D2C frame, decoding the two payload-carrying hot variants by
/// hand. `bincode::deserialize` walks a `Vec<u8>` field BYTE-BY-BYTE through
/// serde's seq machinery — the mirror image of the daemon-side cost wave 1
/// killed with `output_frame` — and the generic `read_frame` also
/// zero-initializes a fresh buffer per frame. Here Output (variant 2) and
/// Replay (variant 1) payloads are `read_exact` straight into their final,
/// exactly-sized Vec (no scratch copy, no memset); every other variant is
/// rare and small and falls back to the derived Deserialize via `scratch`.
///
/// Wire layout (bincode 1.3 defaults: LE, fixed-width ints), pinned by the
/// daemon's `output_frame_matches_derived_encoding` and this file's
/// `hand_decode_matches_derived_encoding`:
///   [variant: u32][uuid len: u64 = 16][uuid: 16B][payload len: u64][payload]
fn read_d2c<R: std::io::Read>(r: &mut R, scratch: &mut Vec<u8>) -> anyhow::Result<D2C> {
    use std::io::Read as _;
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    anyhow::ensure!(len as u32 <= MAX_FRAME, "frame too large: {len}");

    const HDR: usize = 4 + 8 + 16 + 8;
    let mut hdr = [0u8; HDR];
    let n0 = len.min(HDR);
    r.read_exact(&mut hdr[..n0])?;

    if len >= HDR {
        let variant = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        if variant == 1 || variant == 2 {
            let uuid_len = u64::from_le_bytes(hdr[4..12].try_into().unwrap());
            let payload_len = u64::from_le_bytes(hdr[28..36].try_into().unwrap());
            if uuid_len == 16 && payload_len == (len - HDR) as u64 {
                let id = uuid::Uuid::from_slice(&hdr[12..28])?;
                let mut bytes = vec![0u8; len - HDR];
                r.read_exact(&mut bytes)?;
                return Ok(if variant == 1 {
                    D2C::Replay { id, bytes }
                } else {
                    D2C::Output { id, bytes }
                });
            }
            // Structurally not what the derive emits — fall through and let
            // the derived Deserialize be the authority.
        }
    }

    scratch.clear();
    scratch.extend_from_slice(&hdr[..n0]);
    if len > n0 {
        let read = r.take((len - n0) as u64).read_to_end(scratch)?;
        anyhow::ensure!(read == len - n0, "socket closed mid-frame");
    }
    Ok(bincode::deserialize(scratch)?)
}

/// J14: the running service is of an OLDER protocol generation — what it
/// sends cannot be read. Not a "not running": never spawn over it, never
/// loop on decode failures; say so. (r2-06 follow-up: a NEWER generation,
/// which refuses this window, is said the same way.)
#[derive(Debug)]
pub struct ProtoSkew(pub String);

impl std::fmt::Display for ProtoSkew {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtoSkew {}

/// M4: the recorded older service is a LIVE Pulse process that does not
/// answer (wedged — a frozen daemon still accepts connections). Never
/// spawned over (it holds the single-instance lock); the user is told which
/// process to end.
#[derive(Debug)]
pub struct StuckService(pub String);

impl std::fmt::Display for StuckService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StuckService {}

/// The notice a failed connect shows: an older running service, or one
/// that is not responding (anything else is retried in silence by the
/// reconnect loop).
///
/// R12-E: an update's handoff holding starts (`UpdateHeld`: "an update is
/// being applied (vA to vB)…") and an unended start that blocks new ones
/// (`UnendedStart`) are said too: the GUI shows them instead of the generic
/// "Daemon unreachable" banner.
///
/// R14-E (Astra 13, Opus A, Neon 1 R13-5, Neon 2 F4): a start under way
/// that has not published (`StartUnderWay`) is said too, by its pid and how
/// long it has been starting, escalating past `START_PATIENCE`
/// (`start_notice`). R13 waited 5 s, then dropped it into "could not reach
/// the daemon after launching it" and the generic banner.
pub fn skew_notice(e: &anyhow::Error) -> Option<String> {
    use crate::gui::daemon_gate::{filetime_now, StartUnderWay, UnendedStart, UpdateHeld};
    e.downcast_ref::<ProtoSkew>()
        .map(|s| s.0.clone())
        .or_else(|| e.downcast_ref::<StuckService>().map(|s| s.0.clone()))
        .or_else(|| e.downcast_ref::<UpdateHeld>().map(|s| s.0.clone()))
        .or_else(|| e.downcast_ref::<UnendedStart>().map(|s| s.0.clone()))
        .or_else(|| e.downcast_ref::<StartUnderWay>().map(|s| start_notice(s, filetime_now()).0))
}

/// R14-E (pure): what the GUI says about a start under way `s`, as of `now`
/// (FILETIME u64), and whether it has escalated (past `START_PATIENCE`: it
/// is not responding, and the user is told which process to end). It never
/// says who launched it: any process may have (another GUI, the Run key).
pub fn start_notice(s: &crate::gui::daemon_gate::StartUnderWay, now: u64) -> (String, bool) {
    use crate::gui::daemon_gate::{age_of, START_PATIENCE};
    let age = age_of(s.created, now);
    let pid = s.pid;
    if age < START_PATIENCE {
        (format!("The Pulse service is starting (pid {pid}, {}s)\u{2026}", age.as_secs()), false)
    } else {
        (
            format!(
                "The Pulse service (pid {pid}) is not responding: it has been starting for {}s. End it in Task Manager (pid {pid}), then reopen Pulse.",
                age.as_secs()
            ),
            true,
        )
    }
}

/// A connect failure that is said and never retried into a start (an
/// older or wedged service, an update holding starts, an unended start).
fn is_said(e: &anyhow::Error) -> bool {
    skew_notice(e).is_some()
}

/// M4: what the pid a daemon.json records is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedPid {
    /// No such process: the record is stale.
    Gone,
    /// A process of another program reused the pid: stale too.
    NotPulse,
    /// A live Pulse process.
    Pulse,
    /// N8: a process may run as that pid, but it cannot be identified
    /// (not inspectable, or its image unreadable): never taken for gone.
    Unknown,
}

/// The production judgement: the process with that pid, by its image name.
pub fn judge_recorded_pid(pid: u32) -> RecordedPid {
    judge_from(pid, std::process::id(), crate::daemon::procinfo::process_image(pid))
}

/// N8 (pure): the judgement of `pid` seen as `image`, by the process `own`.
/// This very process is never "an older Pulse service" (right after an
/// upgrade the new GUI can be given the old daemon's freed pid — R8 then
/// told the user to end the GUI itself).
pub fn judge_from(pid: u32, own: u32, image: crate::daemon::procinfo::ProcImage) -> RecordedPid {
    use crate::daemon::procinfo::ProcImage;
    if pid == own {
        return RecordedPid::NotPulse;
    }
    match image {
        ProcImage::Gone => RecordedPid::Gone,
        ProcImage::Unknown => RecordedPid::Unknown,
        ProcImage::Running(name) if name.is_empty() => RecordedPid::Unknown,
        ProcImage::Running(name) if name == "pulse.exe" => RecordedPid::Pulse,
        ProcImage::Running(_) => RecordedPid::NotPulse,
    }
}

/// How long a live older Pulse gets to answer its own token (bounded; the
/// whole connect runs off the GUI thread anyway).
const OLDER_ANSWER_WAIT: Duration = Duration::from_millis(1500);

/// What an older record's service answered to the legacy `Hello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OlderAnswer {
    /// Its Snapshot, decoded completely as a layout of its protocol.
    Snapshot(crate::gui::legacy_snapshot::Decoded),
    /// A whole reply arrived, but it is not that: a frame of another shape,
    /// an impossible length, bytes that are not a frame.
    Unreadable,
    /// Nothing complete within the deadline (wedged, or closed).
    Silent,
}

/// M4/N8/R10-E: ask the stream the legacy `Hello` (variant 0, decoded by
/// every generation) and judge the reply under ONE deadline. Only a frame
/// whose whole body arrives and decodes EXACTLY as the Snapshot of one of
/// `proto`'s released layouts, every byte consumed, is an older Pulse's
/// answer (`legacy_snapshot`). R8 accepted 8 plausible header bytes; R9 a
/// complete body of the right tag and a plausible shape.
fn older_answer(mut stream: TcpStream, token: &str, proto: u32, wait: Duration) -> OlderAnswer {
    use std::io::Read;
    let deadline = Instant::now() + wait;
    if write_frame(&mut stream, &C2D::Hello { token: token.to_string() }).is_err() {
        return OlderAnswer::Silent;
    }
    let mut read_all = |buf: &mut [u8]| -> bool {
        let mut got = 0;
        while got < buf.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
                return false;
            }
            match stream.read(&mut buf[got..]) {
                Ok(0) | Err(_) => return false,
                Ok(n) => got += n,
            }
        }
        true
    };
    let mut hdr = [0u8; 4];
    if !read_all(&mut hdr) {
        return OlderAnswer::Silent;
    }
    let len = u32::from_le_bytes(hdr) as usize;
    if !(28..=MAX_FRAME as usize).contains(&len) {
        return OlderAnswer::Unreadable;
    }
    let mut body = vec![0u8; len];
    if !read_all(&mut body) {
        return OlderAnswer::Silent;
    }
    crate::gui::legacy_snapshot::older_snapshot(&body, proto).map_or(OlderAnswer::Unreadable, OlderAnswer::Snapshot)
}

/// R10-E: what an older record's pid and port are now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Judged {
    /// The process at the recorded pid.
    pub image: RecordedPid,
    /// Who listens on the recorded port.
    pub port: PortOwner,
}

/// The production judgement of an older record: its pid's image, and the
/// owner of its port's listener (GetExtendedTcpTable).
pub fn judge_record(info: &DaemonInfo) -> Judged {
    Judged { image: judge_recorded_pid(info.pid), port: crate::gui::portowner::listener_of(info.port) }
}

/// R10-E/R11-E: how a connect judges an older record: before connecting,
/// its pid and its port's listener (`record`); once connected, which process
/// accepted THIS connection (`served_by`, the server side of its own TCP
/// tuple). Any `Fn(&DaemonInfo) -> Judged` is a judge whose `served_by` is
/// the production one; tests that fake ownership fake both.
pub trait Judge {
    fn record(&self, info: &DaemonInfo) -> Judged;
    fn served_by(&self, _info: &DaemonInfo, stream: &TcpStream) -> PortOwner {
        crate::gui::portowner::server_of(stream)
    }
}

impl<F: Fn(&DaemonInfo) -> Judged> Judge for F {
    fn record(&self, info: &DaemonInfo) -> Judged {
        self(info)
    }
}

/// R10-E (pure): the notice for an older record's process that did not
/// answer as an older Pulse. Only a pid PROVEN to be `pulse.exe` and to own
/// the record's listening port is named as the process to end; otherwise
/// the user is asked to check it.
fn stuck_notice(pid: u32, image: RecordedPid, owns_port: bool, answer: OlderAnswer) -> String {
    let what = match answer {
        OlderAnswer::Unreadable => "answered in a form this Pulse cannot read",
        _ => "is not responding",
    };
    if image == RecordedPid::Pulse && owns_port {
        format!("an older Pulse service (pid {pid}) {what}: end it in Task Manager (pulse.exe, pid {pid}), then reopen Pulse")
    } else if image == RecordedPid::Pulse {
        format!(
            "a Pulse process (pid {pid}) may be an older Pulse service, but Pulse cannot confirm it owns the service's port, and it {what}: check pid {pid} in Task Manager, then reopen Pulse"
        )
    } else {
        format!(
            "an older Pulse service may still be running (pid {pid}, which Pulse cannot inspect) and it {what}: check pid {pid} in Task Manager, then reopen Pulse"
        )
    }
}

fn try_connect(ctx: egui::Context, info_path: &std::path::Path, judge: &dyn Judge) -> anyhow::Result<IpcClient> {
    let bytes = std::fs::read(info_path)?;
    let info: DaemonInfo = serde_json::from_slice(&bytes)?;
    // R14-E (Astra 15, Neon 1 R13-6): the service's effective typed-ssh
    // lane, as its record advertises it (absent, an older Pulse: off).
    let typed_lane = serde_json::from_slice::<crate::gui::daemon_gate::ServiceRecord>(&bytes).is_ok_and(|r| r.typed_lane);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], info.port));
    if let Err(msg) = crate::protocol::daemon_proto_verdict(info.proto) {
        // M4: an OLDER record. Its pid decides first — never "whatever
        // answers on the port" (a reused port's server answers too):
        // - no such process, or another program: a stale file (every
        //   upgrade leaves one) — its plain error lets the caller start a
        //   service at once, no probe;
        // - R10-E: the port's listener is another process: the record's
        //   pid is not its service (a Pulse GUI, a sandboxed daemon took
        //   the pid): stale too;
        // - a live Pulse that owns the port (or that cannot be told): it
        //   answers its own token with its Snapshot, decoded exactly (the
        //   older-service notice), or it does not: it is said by pid, and
        //   nothing is ever spawned over it.
        let judged = judge.record(&info);
        if matches!(judged.image, RecordedPid::Gone | RecordedPid::NotPulse) {
            anyhow::bail!(
                "daemon.json names protocol {} and pid {}, which is not a running Pulse: a stale record",
                info.proto,
                info.pid
            );
        }
        // The listener table is a fast path to "stale" only: one unambiguous
        // IPv4 owner that is another process, or nobody at all. Who may be
        // NAMED is decided below by the connection itself (R11-E).
        match judged.port {
            PortOwner::Pid(p) if p != info.pid => anyhow::bail!(
                "daemon.json names protocol {} and pid {}, but port {} is pid {p}'s: a stale record",
                info.proto,
                info.pid,
                info.port
            ),
            PortOwner::Nobody => anyhow::bail!(
                "daemon.json names protocol {} and port {}, where nothing listens: a stale record",
                info.proto,
                info.port
            ),
            PortOwner::Pid(_) | PortOwner::Unknown => {}
        }
        // (Windows answers a refused LOCAL connect only after its SYN
        // retries — about two seconds — so the bound is longer than a live
        // service ever needs to accept.)
        let conn = TcpStream::connect_timeout(&addr, Duration::from_millis(3000));
        // N8: a service always listens — nobody listening on its port is no
        // service at all: stale. A wedged service still accepts.
        if conn.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused) {
            anyhow::bail!("daemon.json names protocol {} and port {}, where nothing listens: a stale record", info.proto, info.port);
        }
        // r2-06 follow-up (integrated at round 2): a NEWER service, alive at
        // its pid and listening on its port (the stale cases bailed above),
        // refuses this window's `Hello2` by design and closes. Connecting
        // anyway reconnected every 2s forever with nothing said; no legacy
        // probe applies to a layout this build cannot know. Say so.
        if info.proto > crate::protocol::PROTO {
            log::warn!("{msg}");
            return Err(ProtoSkew(msg).into());
        }
        // R11-E (Astra 13): a listener row does not prove which socket
        // accepted THIS connection (shared bindings, a `::` that may or may
        // not take IPv4, a listener replaced before the probe). The server
        // side of this connection's own tuple does: only a pid that accepted
        // it owns the port; another accepting process makes the record
        // stale; anything else is unproven.
        let owns_port = match conn.as_ref().map(|s| judge.served_by(&info, s)) {
            // (pid 0 is the kernel's: never an accepting process, R12-E.)
            Ok(PortOwner::Pid(p)) if p == info.pid && p != 0 => true,
            Ok(PortOwner::Pid(p)) if p != 0 => anyhow::bail!(
                "daemon.json names protocol {} and pid {}, but pid {p} accepted the connection to port {}: a stale record",
                info.proto,
                info.pid,
                info.port
            ),
            _ => false,
        };
        let answer = conn.map_or(OlderAnswer::Silent, |stream| older_answer(stream, &info.token, info.proto, OLDER_ANSWER_WAIT));
        if let OlderAnswer::Snapshot(d) = answer {
            log::warn!("{msg} (its Snapshot: {} folders, {} terminals)", d.folders, d.terminals);
            return Err(ProtoSkew(msg).into());
        }
        let stuck = stuck_notice(info.pid, judged.image, owns_port, answer);
        log::warn!("{stuck}");
        return Err(StuckService(stuck).into());
    }
    let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500))?;
    stream.set_nodelay(true)?;
    // TCP keepalive so a dead daemon eventually errors our reads (R7).
    let sock = socket2::SockRef::from(&stream);
    let _ = sock.set_keepalive(true);
    let _ = sock.set_tcp_keepalive(&socket2::TcpKeepalive::new().with_time(Duration::from_secs(15)));
    let mut writer = stream.try_clone()?;
    // r2-06: sends are bounded (see SEND_TIMEOUT).
    writer.set_write_timeout(Some(SEND_TIMEOUT))?;
    // Generation-carrying handshake (proto 12): the daemon needs to know we
    // re-attach ourselves on D2C::Reset so it suppresses its blind-size
    // Replay push in the restore resync (the width-mismatch garble fix). An
    // older daemon cannot decode the appended variant — it gets the legacy
    // Hello (and keeps its legacy push; the GUI gates the re-attach on
    // `proto >= 12` to match, so nothing doubles under skew).
    if info.proto >= 12 {
        write_frame(
            &mut writer,
            &C2D::Hello2 { token: info.token, proto: crate::protocol::PROTO },
        )?;
    } else {
        write_frame(&mut writer, &C2D::Hello { token: info.token })?;
    }

    let (tx, rx) = std::sync::mpsc::channel::<(Instant, D2C)>();
    let connected = Arc::new(AtomicBool::new(true));
    let connected_reader = connected.clone();
    let epoch = Instant::now();
    let last_rx_ms = Arc::new(AtomicU64::new(0));
    let last_rx_reader = last_rx_ms.clone();
    let selected: Arc<Mutex<Option<Uuid>>> = Arc::new(Mutex::new(None));
    let selected_reader = selected.clone();
    let queued = Arc::new(AtomicUsize::new(0));
    let queued_reader = queued.clone();
    let mut read_stream = stream;
    std::thread::Builder::new()
        .name("ipc-reader".into())
        .spawn(move || {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let mut gate = RepaintGate::new();
                let mut scratch: Vec<u8> = Vec::new();
                while let Ok(msg) = read_d2c(&mut read_stream, &mut scratch) {
                    last_rx_reader.store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                    let sz = match &msg {
                        D2C::Output { bytes, .. } | D2C::Replay { bytes, .. } => bytes.len(),
                        _ => 0,
                    };
                    // Output for a non-selected terminal repaints
                    // nothing but a sidebar dot/badge (100ms-cadence
                    // chrome): coalesce to that cadence instead of
                    // painting the whole window per chunk. Selection
                    // is None only before the first Snapshot, when
                    // there is nothing to paint anyway. Every other
                    // frame kind keeps its immediate/gated path.
                    let background = match &msg {
                        D2C::Output { id, .. } => {
                            *selected_reader.lock().unwrap() != Some(*id)
                        }
                        _ => false,
                    };
                    // r2-M3: byte-cap the channel — a wedged/minimized drain
                    // must not accumulate unboundedly. Dropping the
                    // connection forces the lossless reconnect+replay path.
                    let cost = frame_cost(&msg);
                    if queued_reader.fetch_add(cost, Ordering::Relaxed) + cost > QUEUE_BYTE_CAP {
                        log::warn!(
                            "ipc receive queue exceeded {}MB — dropping the connection to rebuild from replay",
                            QUEUE_BYTE_CAP / (1024 * 1024)
                        );
                        break;
                    }
                    if tx.send((Instant::now(), msg)).is_err() {
                        break;
                    }
                    if background {
                        ctx.request_repaint_after(Duration::from_millis(100));
                    } else {
                        match gate.on_frame(Instant::now(), sz) {
                            RepaintDecision::Immediate => ctx.request_repaint(),
                            RepaintDecision::Defer(d) => ctx.request_repaint_after(d),
                        }
                    }
                }
            }));
            // r2-06: a connection the reader gives up on (the byte cap, a
            // gone app side) is CLOSED now: `IpcClient.writer` still holds
            // the socket until the reconnect replaces the client (2s+), and
            // the daemon kept serializing and queueing frames into it
            // meanwhile, nobody reading.
            let _ = read_stream.shutdown(std::net::Shutdown::Both);
            connected_reader.store(false, Ordering::Relaxed);
            ctx.request_repaint();
        })?;

    Ok(IpcClient {
        writer: Mutex::new(writer),
        rx,
        connected,
        pid: info.pid,
        proto: info.proto,
        typed_lane,
        last_rx_ms,
        epoch,
        selected,
        queued,
    })
}

/// Start the service with the gate held (R10-E): returns only once the
/// child has published its own record or has exited (`spawn_acked`).
fn spawn_daemon(held: &crate::gui::daemon_gate::GateHeld) -> anyhow::Result<()> {
    use crate::gui::daemon_gate::{spawn_acked, Ack, ACK_WAIT};
    // DETACHED_PROCESS only — NEVER CREATE_NEW_PROCESS_GROUP: that flag
    // starts the new group with Ctrl+C DISABLED, a default that ConPTY
    // children inherit, so native commands in every terminal the daemon owns
    // (ping, ssh, …) silently ignore Ctrl+C. Found by the keys probe: it
    // passed against a directly-started daemon and failed against an
    // installed/GUI-spawned one. The flag bought nothing here anyway — a
    // detached process has no console to share signals with
    // (`crate::detached_command`).
    // Prefer the stable installed copy so a moved build dir can't orphan things.
    let exe = crate::installed_exe_path()
        .filter(|p| p.exists())
        .map(Ok)
        .unwrap_or_else(std::env::current_exe)?;
    let mut cmd = crate::detached_command(exe);
    cmd.arg("--daemon")
        // v0.1.2 field bug A (hygiene): a shortcut/Update.exe-launched GUI
        // runs with CWD=<velopack-root>\current\, and everything it spawns
        // inherits that — an open CWD handle inside `current\` blocks the
        // update swap and the uninstall rmdir (Update.exe's process sweep
        // only kills exes under the root; the daemon runs from data bin\ and
        // survives it). Pin the long-lived daemon to the data dir, which
        // exists before this call and outlives every install.
        .current_dir(crate::state::data_dir());
    match spawn_acked(held, &mut cmd, ACK_WAIT)? {
        Ack::Ready | Ack::Exited => Ok(()),
        Ack::Killed(why) | Ack::Unended(why) => anyhow::bail!("{why}"),
    }
}

/// Connect to a running daemon (if any) and ask it to shut down. Best effort.
pub fn request_shutdown() -> anyhow::Result<()> {
    request_shutdown_within(&daemon_info_path(), crate::gui::daemon_gate::SHUTDOWN_WAIT)
}

/// `request_shutdown` against an explicit daemon.json, the WHOLE exchange
/// (connect, ask, read until the service closes) bounded by `total` (R11-E:
/// a per-read timeout let a peer that keeps answering hold its caller, and
/// the service gate with it, for ever). The rebrand data-dir migration
/// hand-shakes the OLD daemon, whose socket info lives in the old dir.
pub fn request_shutdown_within(info_path: &std::path::Path, total: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + total;
    let left = || deadline.saturating_duration_since(Instant::now());
    let info: DaemonInfo = serde_json::from_slice(&std::fs::read(info_path)?)?;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], info.port));
    let mut stream = TcpStream::connect_timeout(&addr, left().min(Duration::from_millis(500)).max(Duration::from_millis(1)))?;
    stream.set_write_timeout(Some(left().max(Duration::from_millis(1))))?;
    write_frame(&mut stream, &C2D::Hello { token: info.token })?;
    write_frame(&mut stream, &C2D::Shutdown)?;
    // Don't drop the socket the instant the bytes are queued: the daemon
    // answers Hello with a Snapshot, and writing that to an already-closed
    // socket RSTs the connection — which discards its receive buffer, i.e.
    // the still-unread Shutdown frame. (Observed live: --install's shutdown
    // was a no-op and the binary copy failed with "file in use".) Read until
    // the daemon closes its end on exit, under the one deadline.
    let mut buf = [0u8; 4096];
    use std::io::Read;
    loop {
        let left = left();
        if left.is_zero() {
            log::warn!("shutdown: the service at port {} still answers after {:.1}s: no longer waiting for it to close", info.port, total.as_secs_f32());
            break;
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break, // daemon closed, or the deadline
            Ok(_) => {}
        }
    }
    Ok(())
}

/// Connect to the daemon, launching it if needed. R14-E: `watch` is the
/// start under way the last connect reported (`StartUnderWay`), if any.
pub fn connect_or_spawn(ctx: egui::Context, watch: Option<&StartUnderWay>) -> anyhow::Result<IpcClient> {
    let info_path = daemon_info_path();
    connect_or_spawn_watching(ctx, &info_path, spawn_daemon, &judge_record, &SPAWN_GATE, watch)
}

/// M4: `connect_or_spawn` on its own thread — the GUI never blocks on a
/// connect, a probe or a spawn (a wedged older daemon once held it ~107 s
/// per attempt). The result arrives on the returned channel.
pub fn connect_async(ctx: egui::Context, watch: Option<StartUnderWay>) -> std::sync::mpsc::Receiver<anyhow::Result<IpcClient>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("ipc-connect".into()).spawn(move || {
        let _ = tx.send(connect_or_spawn(ctx, watch.as_ref()));
    });
    if let Err(e) = spawned {
        // No thread: the result says so at once (the reconnect loop
        // retries); the GUI thread never connects itself.
        let (tx2, rx2) = std::sync::mpsc::channel();
        let _ = tx2.send(Err(anyhow::anyhow!("could not start the connect thread: {e}")));
        return rx2;
    }
    rx
}

/// `connect_or_spawn` against an explicit daemon.json, service starter and
/// pid judgement (the tests pass fakes; production `spawn_daemon` and
/// `judge_record`), watching no start.
#[cfg(test)]
fn connect_or_spawn_with(
    ctx: egui::Context,
    info_path: &std::path::Path,
    spawn: impl FnOnce(&GateHeld) -> anyhow::Result<()>,
    judge: &dyn Judge,
) -> anyhow::Result<IpcClient> {
    connect_or_spawn_gated(ctx, info_path, spawn, judge, &SPAWN_GATE)
}

/// `connect_or_spawn_with` under an explicit in-process spawn gate (tests
/// use their own), watching no start.
#[cfg(test)]
pub(crate) fn connect_or_spawn_gated(
    ctx: egui::Context,
    info_path: &std::path::Path,
    spawn: impl FnOnce(&GateHeld) -> anyhow::Result<()>,
    judge: &dyn Judge,
    gate: &SpawnGate,
) -> anyhow::Result<IpcClient> {
    connect_or_spawn_watching(ctx, info_path, spawn, judge, gate, None)
}

/// R14-E: `connect_or_spawn_gated`, keeping the CAUSE of a start under way
/// across retries and timeouts. `watch` is the start the previous connect
/// reported (`StartUnderWay`). A failure that is not itself said (the gate
/// stayed busy past this connect's bound, the service did not answer in
/// time) while that very start is still alive and unpublished is reported
/// as that start again, never as a generic failure; once it has published
/// or is gone, the failure is what it is.
pub(crate) fn connect_or_spawn_watching(
    ctx: egui::Context,
    info_path: &std::path::Path,
    spawn: impl FnOnce(&GateHeld) -> anyhow::Result<()>,
    judge: &dyn Judge,
    gate: &SpawnGate,
    watch: Option<&StartUnderWay>,
) -> anyhow::Result<IpcClient> {
    match connect_once(ctx, info_path, spawn, judge, gate) {
        Err(e) if !is_said(&e) => match watch.filter(|w| still_under_way(info_path, w)) {
            Some(w) => {
                log::info!("ipc connect: {e:#}; the service start (pid {}) it waits for is still under way", w.pid);
                Err(w.clone().into())
            }
            None => Err(e),
        },
        r => r,
    }
}

/// Is the start `w` still alive AND unpublished (its record does not name
/// it)? Judged on the connect thread (a process query and a file read).
fn still_under_way(info_path: &std::path::Path, w: &StartUnderWay) -> bool {
    use crate::gui::daemon_gate::{read_record, stray_state, RecordRead, StrayStart, StrayState};
    stray_state(&StrayStart { pid: w.pid, created: w.created }) == StrayState::Alive
        && !matches!(read_record(info_path), RecordRead::Present(r) if r.is_of(w.pid, w.created))
}

fn connect_once(
    ctx: egui::Context,
    info_path: &std::path::Path,
    spawn: impl FnOnce(&GateHeld) -> anyhow::Result<()>,
    judge: &dyn Judge,
    gate: &SpawnGate,
) -> anyhow::Result<IpcClient> {
    match try_connect(ctx.clone(), info_path, judge) {
        Ok(client) => return Ok(client),
        // An older service answered, or a live older Pulse is wedged:
        // spawning another would not help (it holds the instance lock).
        Err(e) if is_said(&e) => return Err(e),
        Err(_) => {}
    }
    // L / R10-E (update race): a start runs under the CROSS-PROCESS gate of
    // its data dir, from before the spawn until the child's ready-or-exit;
    // a quiesce takes the same gate, so it waits out a start under way and
    // then stops what started. While this process applies an update, no
    // start is attempted (checked before the gate, for a prompt refusal,
    // and again under it, where it is decisive).
    let updating = || gate.0.load(Ordering::SeqCst) > 0;
    let in_process = || crate::gui::daemon_gate::UpdateHeld("an update is being applied — the service starts once it is done".into());
    if updating() {
        return Err(in_process().into());
    }
    // R14-E: the start under way this connect found (it launched nothing).
    let mut under_way: Option<StartUnderWay> = None;
    {
        let dir = info_path.parent().unwrap_or(std::path::Path::new("."));
        let held = crate::gui::daemon_gate::acquire_with(dir, crate::gui::daemon_gate::START_GATE_WAIT, &|| gate.on_gate_busy())?;
        if updating() {
            return Err(in_process().into());
        }
        // Another process may have started the service while this one
        // waited for the gate: connect to it rather than start a loser.
        match try_connect(ctx.clone(), info_path, judge) {
            Ok(client) => return Ok(client),
            Err(e) if is_said(&e) => return Err(e),
            Err(_) => {}
        }
        // R11-E/R12-E: THE admission decision (`GateHeld::admit`), under this
        // same gate, as every starter makes it: an update handed off in
        // ANOTHER (or an exited) process holds starts until its target is
        // deployed (typed `UpdateHeld`, said by the GUI); a recorded unended
        // start that is alive or unverifiable holds them too.
        //
        // R13-E: an admitted start that has not published yet (its starter
        // may have died) is waited for below by connecting, never started
        // over and never said as a failure.
        //
        // R14-E: if it has not published by the end of the poll below, the
        // connect reports THAT start (said by its pid and age), never "could
        // not reach the daemon after launching it": this caller launched
        // nothing.
        match held.admit() {
            Ok(()) => spawn(&held)?,
            Err(e) => {
                let s = e.downcast::<StartUnderWay>()?;
                log::info!("{s}: connecting once it is up");
                under_way = Some(s);
            }
        }
    }
    #[cfg(test)]
    if let Some(s) = &under_way {
        poll_hook(info_path, s);
    }
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        match try_connect(ctx.clone(), info_path, judge) {
            Ok(client) => return Ok(client),
            // N8: a typed refusal (an older service answered, or one is
            // wedged) is said at once, not polled away into a generic error.
            Err(e) if is_said(&e) => return Err(e),
            Err(_) => {}
        }
    }
    if let Some(s) = under_way {
        // R15-E (Astra 15): the start found before the poll is named (and,
        // past its patience, the user is told to end it by pid) only if it
        // is STILL that start, alive and unpublished, now: by pid AND
        // creation time. One that exited (or published) during the poll is
        // not said, so no instruction ever names a gone or reused pid.
        if still_under_way(info_path, &s) {
            return Err(s.into());
        }
        log::info!("the service start (pid {}) this connect waited for is no longer under way", s.pid);
        anyhow::bail!("the service start this connect waited for is over, and the service did not answer");
    }
    anyhow::bail!("could not reach the daemon after launching it")
}

/// R15-E tests: run once by a connect that found a start under way, after
/// it released the gate and before its poll, for the daemon.json it names.
#[cfg(test)]
pub(crate) static POLL_HOOK: std::sync::Mutex<Option<(std::path::PathBuf, PollHook)>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) type PollHook = Box<dyn FnMut(&StartUnderWay) + Send>;

#[cfg(test)]
fn poll_hook(info_path: &std::path::Path, s: &StartUnderWay) {
    let mut g = POLL_HOOK.lock().unwrap();
    if let Some((p, h)) = g.as_mut() {
        if p == info_path {
            h(s);
        }
    }
}

/// L: while its count is > 0, no connect of THIS process starts a service
/// (an update apply in this process). The exclusion that waits out a start
/// under way, in any process, is the cross-process gate
/// (`daemon_gate`), which the apply's quiesce takes after raising this.
pub struct SpawnGate(
    AtomicU32,
    /// Tests: told when a connect finds the cross-process gate busy.
    #[cfg(test)]
    pub(crate) std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
);

impl SpawnGate {
    pub const fn new() -> Self {
        SpawnGate(
            AtomicU32::new(0),
            #[cfg(test)]
            std::sync::Mutex::new(None),
        )
    }

    /// Tests: the busy hook (production: nothing).
    fn on_gate_busy(&self) {
        #[cfg(test)]
        if let Some(tx) = self.1.lock().unwrap().as_ref() {
            let _ = tx.send(());
        }
    }

    pub fn block(&self) -> SpawnBlock<'_> {
        self.0.fetch_add(1, Ordering::SeqCst);
        SpawnBlock(self)
    }
}

static SPAWN_GATE: SpawnGate = SpawnGate::new();

/// L: no connect of this process starts a service until the returned guard
/// drops (an update apply holds it across its quiesce and handoff).
pub fn block_spawns() -> SpawnBlock<'static> {
    SPAWN_GATE.block()
}

pub struct SpawnBlock<'a>(&'a SpawnGate);

impl Drop for SpawnBlock<'_> {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hand-rolled reader must decode EXACTLY what the derived
    /// Deserialize would, for the hot variants (any payload shape, empty
    /// included), for small non-hot variants shorter than the fixed header
    /// (Pong), and for structured ones (Blocks/PromptState). Equality is
    /// checked by re-encoding the decoded value: bincode encoding is
    /// deterministic, so byte-identical re-encode ⇔ identical value. Frames
    /// are streamed through one Cursor to prove framing stays aligned.
    #[test]
    fn hand_decode_matches_derived_encoding() {
        let id = uuid::Uuid::new_v4();
        let big: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let msgs = vec![
            D2C::Output { id, bytes: b"x".to_vec() },
            D2C::Output { id, bytes: Vec::new() },
            D2C::Replay { id, bytes: big },
            D2C::Pong,
            D2C::Exited { id, code: Some(3) },
            D2C::StreamPos { id, off: 987654321 },
            D2C::PromptState { id, at_prompt: true, line: -4, col: 17, clean: false },
            D2C::Error { message: "boom".into() },
            D2C::Output { id, bytes: b"hello \x1b[31m wor\xffld\x00".to_vec() },
        ];
        let mut wire = Vec::new();
        let mut encodings = Vec::new();
        for m in &msgs {
            let enc = bincode::serialize(m).unwrap();
            wire.extend_from_slice(&(enc.len() as u32).to_le_bytes());
            wire.extend_from_slice(&enc);
            encodings.push(enc);
        }
        let mut cursor = std::io::Cursor::new(wire);
        let mut scratch = Vec::new();
        for (i, enc) in encodings.iter().enumerate() {
            let decoded = read_d2c(&mut cursor, &mut scratch).expect("decode");
            assert_eq!(
                &bincode::serialize(&decoded).unwrap(),
                enc,
                "frame {i} decoded to a different value"
            );
        }
    }

    /// Typing echo — a few tiny chunks per keystroke, keystrokes far apart —
    /// must NEVER be deferred. This is the regression test for the reported
    /// "I stop typing and it keeps typing" lag: the old time-only throttle
    /// deferred every chunk that landed within 16ms of the previous one.
    #[test]
    fn typing_echo_is_never_deferred() {
        let mut gate = RepaintGate::new();
        let t0 = Instant::now();
        // 20 keystrokes at ~80ms cadence, each echoing as 3 chunks 2ms apart.
        for key in 0..20u64 {
            let key_t = t0 + Duration::from_millis(key * 80);
            for chunk in 0..3u64 {
                let now = key_t + Duration::from_millis(chunk * 2);
                assert_eq!(
                    gate.on_frame(now, 48),
                    RepaintDecision::Immediate,
                    "echo chunk {chunk} of key {key} was throttled"
                );
            }
        }
    }

    /// A flood (64KiB frames back-to-back) must coalesce: leading edge
    /// repaints, followers inside the window defer to the window's edge.
    #[test]
    fn flood_coalesces_to_window_edge() {
        let mut gate = RepaintGate::new();
        let t0 = Instant::now();
        assert_eq!(gate.on_frame(t0, 64 * 1024), RepaintDecision::Immediate);
        for i in 1..8u64 {
            let now = t0 + Duration::from_millis(i * 2);
            match gate.on_frame(now, 64 * 1024) {
                RepaintDecision::Defer(d) => {
                    assert!(d <= RepaintGate::WINDOW, "deferral exceeds the window");
                }
                RepaintDecision::Immediate => panic!("flood frame {i} not throttled"),
            }
        }
        // Next window: leading edge again (fixed cadence, not a resettable
        // debounce — a debounce here would postpone paints for a flood's
        // whole duration).
        let next = t0 + Duration::from_millis(17);
        assert_eq!(gate.on_frame(next, 64 * 1024), RepaintDecision::Immediate);
    }

    /// Small frames right after a flood window expires are immediate again —
    /// the gate never leaks throttling into a following quiet spell.
    #[test]
    fn quiet_after_flood_is_immediate() {
        let mut gate = RepaintGate::new();
        let t0 = Instant::now();
        let _ = gate.on_frame(t0, 64 * 1024);
        let _ = gate.on_frame(t0 + Duration::from_millis(1), 64 * 1024);
        let later = t0 + Duration::from_millis(40);
        assert_eq!(gate.on_frame(later, 32), RepaintDecision::Immediate);
    }

    // ---- K1: connect_or_spawn against old and stale records ----

    fn k1_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tc-k1-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A port nothing listens on (bound, then released).
    fn dead_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    /// A fake service of the CURRENT protocol, started by the spawner the
    /// way `spawn_daemon` starts one: it writes daemon.json, then accepts.
    /// Returns what the client sent first.
    fn fake_current_service(
        info_path: std::path::PathBuf,
        token: &'static str,
    ) -> std::sync::mpsc::Receiver<C2D> {
        let (tx, rx) = std::sync::mpsc::channel();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let info = DaemonInfo {
            port: l.local_addr().unwrap().port(),
            token: token.into(),
            pid: std::process::id(),
            proto: crate::protocol::PROTO,
        };
        std::fs::write(&info_path, serde_json::to_vec(&info).unwrap()).unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let first: C2D = crate::protocol::read_frame(&mut s).unwrap();
            let _ = tx.send(first);
            // Hold the connection open for the client's lifetime.
            let mut buf = [0u8; 64];
            while std::io::Read::read(&mut s, &mut buf).is_ok_and(|n| n > 0) {}
        });
        rx
    }

    /// The upgrade path every v0.1.22 user takes: the old service exited and
    /// left its daemon.json (compact serde_json, proto 14) behind. The new
    /// GUI must start its own service and connect — never refuse.
    #[test]
    fn a_stale_v0_1_22_daemon_json_starts_a_new_service() {
        let dir = k1_dir();
        let info_path = dir.join("daemon.json");
        // Byte-for-byte the shape v0.1.22 writes (`serde_json::to_vec`).
        let stale = format!(
            "{{\"port\":{},\"token\":\"{}\",\"pid\":{},\"proto\":14}}",
            dead_port(),
            "ab".repeat(32),
            4_000_000_000u32
        );
        std::fs::write(&info_path, stale).unwrap();
        let spawned = AtomicUsize::new(0);
        let mut seen = None;
        let client = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            seen = Some(fake_current_service(info_path.clone(), "new-token"));
            Ok(())
        }, &judge_record)
        .expect("a stale v0.1.22 record must not stop the GUI from starting");
        assert_eq!(spawned.load(Ordering::SeqCst), 1, "a new service was started");
        assert_eq!(client.proto, crate::protocol::PROTO);
        match seen.unwrap().recv_timeout(Duration::from_secs(10)).unwrap() {
            C2D::Hello2 { token, proto } => {
                assert_eq!(token, "new-token");
                assert_eq!(proto, crate::protocol::PROTO);
            }
            other => panic!("the new service got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stale record of the previous protocol (15), port unreachable.
    #[test]
    fn a_stale_unreachable_older_record_starts_a_new_service() {
        let dir = k1_dir();
        let info_path = dir.join("daemon.json");
        let stale = DaemonInfo {
            port: dead_port(),
            token: "old".into(),
            pid: 4_000_000_000,
            proto: crate::protocol::PROTO - 1,
        };
        std::fs::write(&info_path, serde_json::to_vec(&stale).unwrap()).unwrap();
        let spawned = AtomicUsize::new(0);
        let mut seen = None;
        let client = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            seen = Some(fake_current_service(info_path.clone(), "new-token"));
            Ok(())
        }, &judge_record)
        .expect("a stale older record must not stop the GUI from starting");
        assert_eq!(spawned.load(Ordering::SeqCst), 1);
        assert_eq!(client.proto, crate::protocol::PROTO);
        assert!(matches!(
            seen.unwrap().recv_timeout(Duration::from_secs(10)).unwrap(),
            C2D::Hello2 { .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Something else listens on an older record's port (a reused port):
    /// it does not answer the record's token, so the record is stale.
    #[test]
    fn an_older_record_whose_port_does_not_answer_starts_a_new_service() {
        let dir = k1_dir();
        let info_path = dir.join("daemon.json");
        let squatter = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = squatter.local_addr().unwrap().port();
        // Accepts, reads nothing, closes: not a Pulse service.
        std::thread::spawn(move || {
            if let Ok((s, _)) = squatter.accept() {
                drop(s);
            }
        });
        let stale = DaemonInfo {
            port,
            token: "old".into(),
            pid: 4_000_000_000,
            proto: crate::protocol::PROTO - 1,
        };
        std::fs::write(&info_path, serde_json::to_vec(&stale).unwrap()).unwrap();
        let spawned = AtomicUsize::new(0);
        let mut seen = None;
        let client = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            seen = Some(fake_current_service(info_path.clone(), "new-token"));
            Ok(())
        }, &judge_record)
        .expect("a port that does not answer as Pulse is a stale record");
        assert_eq!(spawned.load(Ordering::SeqCst), 1);
        assert_eq!(client.proto, crate::protocol::PROTO);
        drop(seen);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A LIVE older service answers its own token: refused with the notice,
    /// and no second service is started over it.
    #[test]
    fn a_live_older_service_is_refused_with_the_notice() {
        let dir = k1_dir();
        let info_path = dir.join("daemon.json");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let old = DaemonInfo {
            port: l.local_addr().unwrap().port(),
            token: "old-token".into(),
            pid: std::process::id(),
            proto: 14,
        };
        std::fs::write(&info_path, serde_json::to_vec(&old).unwrap()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let first: C2D = crate::protocol::read_frame(&mut s).unwrap();
            let ok = matches!(&first, C2D::Hello { token } if token == "old-token");
            let _ = tx.send(first);
            if ok {
                // An old service answers a valid Hello with its Snapshot.
                let _ = std::io::Write::write_all(&mut s, &legacy_empty_snapshot());
            }
            let mut buf = [0u8; 64];
            while std::io::Read::read(&mut s, &mut buf).is_ok_and(|n| n > 0) {}
        });
        let spawned = AtomicUsize::new(0);
        // The recorded pid is a live Pulse (the judgement is injected:
        // the test process is not pulse.exe).
        let res = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }, &owning(RecordedPid::Pulse));
        let err = res.err().expect("a live older service must be refused");
        // The notice App::new and the reconnect loop show.
        let notice = skew_notice(&err).expect("refused as a protocol skew, with a notice");
        assert!(notice.contains("protocol 14"), "{notice}");
        assert!(notice.contains("restart Pulse"), "{notice}");
        assert_eq!(spawned.load(Ordering::SeqCst), 0, "no service started over a live one");
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            C2D::Hello { .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- M4: an older record is judged by its pid, then by a VALID answer ----

    /// N8: a GENUINE older answer: the framed `D2C::Snapshot` of an empty
    /// state — byte-identical in protocol 14 (v0.1.22: `Snapshot { state }`
    /// is variant 0, `SharedState` is folders, terminals, next_order) and
    /// in this one.
    fn legacy_empty_snapshot() -> Vec<u8> {
        let body = bincode::serialize(&D2C::Snapshot { state: crate::state::SharedState::default() }).expect("encode");
        let mut v = (body.len() as u32).to_le_bytes().to_vec();
        v.extend_from_slice(&body);
        v
    }

    /// An older record on a port that answers like this listener (`reply`
    /// written after reading the client's first frame; None = accept and
    /// never answer — the wedged case).
    fn older_record_on(reply: Option<Vec<u8>>) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = k1_dir();
        let info_path = dir.join("daemon.json");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let rec = DaemonInfo { port: l.local_addr().unwrap().port(), token: "old-token".into(), pid: 4_000_000_000, proto: 14 };
        std::fs::write(&info_path, serde_json::to_vec(&rec).unwrap()).unwrap();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let Ok(mut s) = conn else { break };
                let reply = reply.clone();
                std::thread::spawn(move || {
                    let _ = crate::protocol::read_frame::<_, C2D>(&mut s);
                    if let Some(r) = reply {
                        let _ = std::io::Write::write_all(&mut s, &r);
                    }
                    let mut buf = [0u8; 64];
                    while std::io::Read::read(&mut s, &mut buf).is_ok_and(|n| n > 0) {}
                });
            }
        });
        (dir, info_path)
    }

    /// M4: a REUSED port whose server answers with bytes (an HTTP error, a
    /// banner) — the recorded pid is gone: a stale record, a new service
    /// starts at once (R7 took any 4 bytes for an older Pulse and never
    /// started one).
    #[test]
    fn a_squatter_answering_bytes_behind_a_dead_pid_starts_a_new_service() {
        let (dir, info_path) = older_record_on(Some(b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec()));
        let spawned = AtomicUsize::new(0);
        let mut seen = None;
        let client = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            seen = Some(fake_current_service(info_path.clone(), "new-token"));
            Ok(())
        }, &judge_record)
        .expect("a squatter's bytes behind a dead pid must not stop the GUI from starting");
        assert_eq!(spawned.load(Ordering::SeqCst), 1, "a new service was started");
        assert_eq!(client.proto, crate::protocol::PROTO);
        drop(seen);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M4: even when the recorded pid IS a live Pulse, only a VALID frame
    /// is its answer — an HTTP error and a truncated frame are not (it is
    /// then said as not responding, and nothing is spawned over it).
    #[test]
    fn only_a_valid_frame_is_an_older_pulses_answer() {
        let genuine = legacy_empty_snapshot();
        assert_eq!(genuine.len(), 4 + 28, "premise: the empty state's frame");
        // N8: R8's "valid" frame — a header declaring a body that never came.
        let mut header_only = 4u32.to_le_bytes().to_vec();
        header_only.extend_from_slice(&0u32.to_le_bytes());
        // N8: a complete header, its body cut short (the stream stays open).
        let body_truncated = genuine[..genuine.len() - 6].to_vec();
        // N8: a complete frame of another variant.
        let mut wrong_variant = genuine.clone();
        wrong_variant[4] = 5;
        let cases: Vec<(&str, Vec<u8>, bool)> = vec![
            ("http", b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec(), false),
            ("truncated", vec![8, 0], false),
            ("huge length", u32::MAX.to_le_bytes().to_vec().into_iter().chain([0, 0, 0, 0]).collect(), false),
            ("header only (R8's valid)", header_only, false),
            ("body truncated", body_truncated, false),
            ("another variant", wrong_variant, false),
            ("another variant, a longer body", { let mut v = 44u32.to_le_bytes().to_vec(); v.extend_from_slice(&5u32.to_le_bytes()); v.extend_from_slice(&[0u8; 40]); v }, false),
            // R10-E: R9's accepted shape, a COMPLETE tag-0 frame: no folders,
            // `len > 28`, the rest garbage.
            ("R9's malformed tag-0 Snapshot", framed(&{ let mut b = 0u32.to_le_bytes().to_vec(); b.extend_from_slice(&0u64.to_le_bytes()); b.extend_from_slice(&[0xAB; 40]); b }), false),
            // R10-E: the real v0.1.22 Snapshot with one byte flipped to an
            // impossible bool, complete and full-length.
            ("a real Snapshot with a bad bool", framed(&{ let mut b = REAL_V0122.to_vec(); let n = u64::from_le_bytes(b[36..44].try_into().unwrap()) as usize; b[44 + n] = 2; b }), false),
            ("a real Snapshot plus a byte", framed(&{ let mut b = REAL_V0122.to_vec(); b.push(0); b }), false),
            ("genuine older empty Snapshot", genuine, true),
            // R10-E: a genuine NON-EMPTY proto-14 Snapshot (captured from a
            // real v0.1.22 service).
            ("genuine v0.1.22 Snapshot, two folders and three terminals", framed(REAL_V0122), true),
        ];
        for (what, reply, is_pulse) in cases {
            let (dir, info_path) = older_record_on(Some(reply));
            let spawned = AtomicUsize::new(0);
            let err = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
                spawned.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }, &owning(RecordedPid::Pulse))
            .err()
            .unwrap_or_else(|| panic!("{what}: a live older Pulse is never connected to"));
            assert_eq!(spawned.load(Ordering::SeqCst), 0, "{what}: nothing spawned over a live Pulse");
            assert_eq!(err.is::<ProtoSkew>(), is_pulse, "{what}: the older-service notice only for a valid frame ({err})");
            assert_eq!(err.is::<StuckService>(), !is_pulse, "{what}: otherwise not responding ({err})");
            assert!(skew_notice(&err).is_some(), "{what}: either way the user is told");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// The body of one frame a real v0.1.22 service answered (see
    /// `legacy_snapshot::tests`).
    const REAL_V0122: &[u8] = include_bytes!("testdata/v0122-snapshot.bin");

    fn framed(body: &[u8]) -> Vec<u8> {
        let mut v = (body.len() as u32).to_le_bytes().to_vec();
        v.extend_from_slice(body);
        v
    }

    /// The judgement of a record whose pid is `image` and owns its port (by
    /// the listener table and by the connection it accepts).
    fn owning(image: RecordedPid) -> Owning {
        Owning(image)
    }

    struct Owning(RecordedPid);
    impl Judge for Owning {
        fn record(&self, i: &DaemonInfo) -> Judged {
            Judged { image: self.0, port: PortOwner::Pid(i.pid) }
        }
        fn served_by(&self, i: &DaemonInfo, _: &TcpStream) -> PortOwner {
            PortOwner::Pid(i.pid)
        }
    }

    /// A fixed judgement: `judged`, whose port evidence is also who accepted
    /// the connection.
    struct Fixed(Judged);
    impl Judge for Fixed {
        fn record(&self, _: &DaemonInfo) -> Judged {
            self.0
        }
        fn served_by(&self, _: &DaemonInfo, _: &TcpStream) -> PortOwner {
            self.0.port
        }
    }

    /// R10-E: a pid named `pulse.exe` whose record's port is LISTENED ON by
    /// another process is not that service: a stale record, a new service
    /// starts (R9 probed it and could tell the user to end the wrong
    /// process). Behind it, the real table: the test's own listener with the
    /// record naming this process as its pid is owned, and is probed.
    #[test]
    fn the_recorded_pid_must_own_the_port() {
        let (dir, info_path) = older_record_on(None);
        let spawned = AtomicUsize::new(0);
        let mut seen = None;
        let client = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            seen = Some(fake_current_service(info_path.clone(), "new-token"));
            Ok(())
        }, &|i: &DaemonInfo| Judged { image: RecordedPid::Pulse, port: crate::gui::portowner::listener_of(i.port) })
        .expect("a port another process listens on is not the record's service");
        assert_eq!(spawned.load(Ordering::SeqCst), 1);
        assert_eq!(client.proto, crate::protocol::PROTO);
        drop(seen);
        let _ = std::fs::remove_dir_all(&dir);
        // The record names THIS process, which owns the listener (the real
        // table): owned, probed, and its genuine Snapshot is the notice.
        let (dir, info_path) = older_record_on(Some(framed(REAL_V0122)));
        let mut rec: DaemonInfo = serde_json::from_slice(&std::fs::read(&info_path).unwrap()).unwrap();
        rec.pid = std::process::id();
        std::fs::write(&info_path, serde_json::to_vec(&rec).unwrap()).unwrap();
        let err = connect_or_spawn_with(egui::Context::default(), &info_path, |_| panic!("never spawned over"), &|i: &DaemonInfo| Judged {
            image: RecordedPid::Pulse,
            port: crate::gui::portowner::listener_of(i.port),
        })
        .err()
        .expect("refused");
        assert!(err.is::<ProtoSkew>(), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// r2-06 follow-up (integrated at round 2): a record of a NEWER service
    /// whose pid is a live Pulse owning its port is said as such (ProtoSkew)
    /// — never connected to (it refuses this window's Hello2, and the GUI
    /// reconnected every 2s forever), never spawned over. A newer record
    /// whose pid is gone is stale like any other: a service starts.
    #[test]
    fn a_newer_service_is_said_not_looped_on() {
        let (dir, info_path) = older_record_on(None);
        let mut rec: DaemonInfo = serde_json::from_slice(&std::fs::read(&info_path).unwrap()).unwrap();
        rec.proto = crate::protocol::PROTO + 1;
        std::fs::write(&info_path, serde_json::to_vec(&rec).unwrap()).unwrap();
        let err = connect_or_spawn_with(egui::Context::default(), &info_path, |_| panic!("never spawned over"), &owning(RecordedPid::Pulse))
            .err()
            .expect("refused");
        assert!(err.is::<ProtoSkew>(), "{err}");
        assert!(err.to_string().contains("newer"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
        // Control: the same newer record behind a dead pid is stale.
        let (dir, info_path) = older_record_on(None);
        let mut rec: DaemonInfo = serde_json::from_slice(&std::fs::read(&info_path).unwrap()).unwrap();
        rec.proto = crate::protocol::PROTO + 1;
        std::fs::write(&info_path, serde_json::to_vec(&rec).unwrap()).unwrap();
        let spawned = AtomicUsize::new(0);
        let mut seen = None;
        let client = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            seen = Some(fake_current_service(info_path.clone(), "new-token"));
            Ok(())
        }, &judge_record)
        .expect("a newer record behind a dead pid is stale");
        assert_eq!(spawned.load(Ordering::SeqCst), 1);
        assert_eq!(client.proto, crate::protocol::PROTO);
        drop(seen);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R10-E: "end it" names a pid only when it is proven to be pulse.exe AND
    /// to own the record's listening port; an unreadable answer is said as
    /// such, not as silence.
    #[test]
    fn only_a_proven_owner_is_named_as_the_process_to_end() {
        let bad = framed(&{ let mut b = 0u32.to_le_bytes().to_vec(); b.extend_from_slice(&0u64.to_le_bytes()); b.extend_from_slice(&[0xAB; 40]); b });
        let cases: Vec<(&str, Option<Vec<u8>>, Judged, &str)> = vec![
            ("owned, silent", None, Judged { image: RecordedPid::Pulse, port: PortOwner::Pid(4_000_000_000) }, "is not responding: end it in Task Manager (pulse.exe, pid 4000000000)"),
            ("owned, unreadable", Some(bad.clone()), Judged { image: RecordedPid::Pulse, port: PortOwner::Pid(4_000_000_000) }, "answered in a form this Pulse cannot read: end it in Task Manager"),
            ("ownership unknown, silent", None, Judged { image: RecordedPid::Pulse, port: PortOwner::Unknown }, "cannot confirm it owns the service's port, and it is not responding: check pid 4000000000"),
            ("ownership unknown, unreadable", Some(bad), Judged { image: RecordedPid::Pulse, port: PortOwner::Unknown }, "cannot confirm it owns the service's port, and it answered in a form"),
            ("image unknown", None, Judged { image: RecordedPid::Unknown, port: PortOwner::Pid(4_000_000_000) }, "which Pulse cannot inspect) and it is not responding: check pid"),
        ];
        for (what, reply, judged, want) in cases {
            let (dir, info_path) = older_record_on(reply);
            let err = connect_or_spawn_with(egui::Context::default(), &info_path, |_| panic!("{what}: never spawned over"), &Fixed(judged))
                .err()
                .unwrap_or_else(|| panic!("{what}: refused"));
            let notice = skew_notice(&err).unwrap_or_else(|| panic!("{what}: said"));
            assert!(err.is::<StuckService>(), "{what}: {err}");
            assert!(notice.contains(want), "{what}: {notice}");
            if judged.port == PortOwner::Unknown || judged.image != RecordedPid::Pulse {
                assert!(!notice.contains("end it"), "{what}: an unproven pid is never named to end: {notice}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
        // Nobody listening, by the table: stale at once (no probe).
        let (dir, info_path) = older_record_on(None);
        let mut seen = None;
        let t0 = Instant::now();
        connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            seen = Some(fake_current_service(info_path.clone(), "new-token"));
            Ok(())
        }, &|_: &DaemonInfo| Judged { image: RecordedPid::Pulse, port: PortOwner::Nobody })
        .expect("nobody listening is a stale record");
        assert!(t0.elapsed() < Duration::from_millis(1500), "no probe: {:?}", t0.elapsed());
        drop(seen);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M4: a WEDGED older Pulse (accepts, never answers — the frozen-daemon
    /// case) is said as not responding, by pid, within the bound, and
    /// nothing is spawned over it (R7: ~107 s per attempt on the GUI
    /// thread, then a doomed spawn, forever, no notice). Behind a dead pid
    /// the same silent listener is a stale record: a new service starts
    /// without waiting on it.
    #[test]
    fn a_wedged_older_pulse_is_said_and_never_spawned_over() {
        let (dir, info_path) = older_record_on(None);
        let spawned = AtomicUsize::new(0);
        let t0 = Instant::now();
        let err = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }, &owning(RecordedPid::Pulse))
        .err()
        .expect("a wedged older Pulse is never connected to");
        assert!(t0.elapsed() < Duration::from_secs(5), "bounded: {:?}", t0.elapsed());
        assert!(err.is::<StuckService>(), "{err}");
        let notice = skew_notice(&err).expect("said");
        assert!(notice.contains("not responding") && notice.contains("4000000000"), "{notice}");
        assert_eq!(spawned.load(Ordering::SeqCst), 0, "nothing spawned over a live Pulse");
        let _ = std::fs::remove_dir_all(&dir);
        // Behind a dead pid: stale, a new service at once (no probe).
        let (dir, info_path) = older_record_on(None);
        let spawned = AtomicUsize::new(0);
        let t0 = Instant::now();
        let mut seen = None;
        let client = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            seen = Some(fake_current_service(info_path.clone(), "new-token"));
            Ok(())
        }, &judge_record)
        .expect("a silent listener behind a dead pid is a stale record");
        assert_eq!(spawned.load(Ordering::SeqCst), 1);
        assert!(t0.elapsed() < Duration::from_millis(1500), "no probe of a stale record: {:?}", t0.elapsed());
        assert_eq!(client.proto, crate::protocol::PROTO);
        drop(seen);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// N8: the judgement — this very process is never the older service;
    /// a process that cannot be inspected, or whose image is unreadable,
    /// is UNKNOWN (never gone); only "no such process" is gone.
    #[test]
    fn a_pid_is_judged_by_what_can_be_proven() {
        use crate::daemon::procinfo::ProcImage;
        let pulse = || ProcImage::Running("pulse.exe".into());
        assert_eq!(judge_from(7, 7, pulse()), RecordedPid::NotPulse, "this very process (pid reuse after an upgrade)");
        assert_eq!(judge_from(7, 8, pulse()), RecordedPid::Pulse);
        assert_eq!(judge_from(7, 8, ProcImage::Unknown), RecordedPid::Unknown, "not inspectable is not gone");
        assert_eq!(judge_from(7, 8, ProcImage::Running(String::new())), RecordedPid::Unknown, "an unreadable image is not another program");
        assert_eq!(judge_from(7, 8, ProcImage::Running("notepad.exe".into())), RecordedPid::NotPulse);
        assert_eq!(judge_from(7, 8, ProcImage::Gone), RecordedPid::Gone);
        assert_eq!(judge_recorded_pid(std::process::id()), RecordedPid::NotPulse, "production: never this process");
    }

    /// N8: an UNKNOWN pid (a process Pulse cannot inspect) is never a stale
    /// record by itself: a wedged listener there is said, nothing spawned.
    /// Nobody listening on the record's port is no service at all, whoever
    /// the pid is (a live Pulse GUI that got the old pid): stale, a new
    /// service starts.
    #[test]
    fn an_unknown_pid_stays_unknown_and_an_unanswered_port_is_stale() {
        for judged in [RecordedPid::Unknown, RecordedPid::Pulse] {
            let (dir, info_path) = older_record_on(None);
            let spawned = AtomicUsize::new(0);
            let err = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
                spawned.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }, &owning(judged))
            .err()
            .unwrap_or_else(|| panic!("{judged:?}: a wedged listener is never connected to"));
            assert!(err.is::<StuckService>(), "{judged:?}: {err}");
            assert_eq!(spawned.load(Ordering::SeqCst), 0, "{judged:?}: nothing spawned");
            let _ = std::fs::remove_dir_all(&dir);
            // The same record, nobody listening: stale.
            let dir = k1_dir();
            let info_path = dir.join("daemon.json");
            let port = { let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); l.local_addr().unwrap().port() };
            let rec = DaemonInfo { port, token: "old-token".into(), pid: 4_000_000_000, proto: 14 };
            std::fs::write(&info_path, serde_json::to_vec(&rec).unwrap()).unwrap();
            let spawned = AtomicUsize::new(0);
            let mut seen = None;
            let client = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
                spawned.fetch_add(1, Ordering::SeqCst);
                seen = Some(fake_current_service(info_path.clone(), "new-token"));
                Ok(())
            }, &owning(judged))
            .unwrap_or_else(|e| panic!("{judged:?}: nobody listening is a stale record: {e}"));
            assert_eq!(spawned.load(Ordering::SeqCst), 1);
            assert_eq!(client.proto, crate::protocol::PROTO);
            drop(seen);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// N8: a typed refusal met AFTER our spawn (an older service took the
    /// record meanwhile) is said at once — never polled away into "could
    /// not reach the daemon".
    #[test]
    fn a_refusal_after_the_spawn_is_said_at_once() {
        let dir = k1_dir();
        let info_path = dir.join("daemon.json");
        std::fs::write(&info_path, b"{}").unwrap();
        let (_d2, older) = older_record_on(Some(legacy_empty_snapshot()));
        let t0 = Instant::now();
        let err = connect_or_spawn_with(egui::Context::default(), &info_path, |_| {
            std::fs::copy(&older, &info_path).map(|_| ()).map_err(Into::into)
        }, &owning(RecordedPid::Pulse))
        .err()
        .expect("refused");
        assert!(err.is::<ProtoSkew>(), "the typed refusal itself: {err}");
        assert!(t0.elapsed() < Duration::from_secs(4), "at once: {:?}", t0.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// L (update race): while an update apply blocks spawns, a connect
    /// starts no service — and blocking waits out a spawn already under way.
    #[test]
    fn no_service_is_started_while_an_update_applies() {
        let dir = k1_dir();
        let info_path = dir.join("daemon.json");
        let spawned = AtomicUsize::new(0);
        static GATE: SpawnGate = SpawnGate::new();
        {
            let _b = GATE.block();
            let err = connect_or_spawn_gated(egui::Context::default(), &info_path, |_| {
                spawned.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }, &judge_record, &GATE)
            .err()
            .expect("no service while blocked");
            assert!(err.to_string().contains("update"), "{err}");
            assert_eq!(spawned.load(Ordering::SeqCst), 0);
        }
        // R10-E: a connect that passed the first check and is WAITING for
        // the cross-process gate (held here, as a quiesce elsewhere holds
        // it) when the apply raises the block refuses once it gets the
        // gate: the check under the gate is the decisive one.
        let held = crate::gui::daemon_gate::acquire_with(&dir, crate::gui::daemon_gate::START_GATE_WAIT, &|| {}).unwrap();
        let (busy_tx, busy_rx) = std::sync::mpsc::channel();
        *GATE.1.lock().unwrap() = Some(busy_tx);
        let p = info_path.clone();
        let spawned2 = std::sync::Arc::new(AtomicUsize::new(0));
        let s2 = spawned2.clone();
        let connector = std::thread::spawn(move || {
            connect_or_spawn_gated(egui::Context::default(), &p, |_| {
                s2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }, &judge_record, &GATE)
            .err()
            .map(|e| e.to_string())
        });
        busy_rx.recv_timeout(Duration::from_secs(10)).expect("premise: the connect waits for the gate");
        let block = GATE.block();
        drop(held);
        let err = connector.join().unwrap().expect("refused under the gate");
        assert!(err.contains("update"), "{err}");
        assert_eq!(spawned2.load(Ordering::SeqCst), 0, "nothing started once the apply raised the block");
        drop(block);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M4: the production pid judgement — this test process is running but
    /// is not pulse.exe; a finished child is gone.
    #[test]
    fn the_recorded_pid_is_judged_by_its_process() {
        assert_eq!(judge_recorded_pid(std::process::id()), RecordedPid::NotPulse);
        let mut child = crate::hidden_command("cmd.exe").args(["/d", "/c", "exit 0"]).spawn().expect("child");
        let pid = child.id();
        let _ = child.wait();
        assert_eq!(judge_recorded_pid(pid), RecordedPid::Gone);
        assert_eq!(judge_recorded_pid(0), RecordedPid::Gone);
    }

    /// Accumulated small frames that add up to flood volume within one window
    /// DO trip the gate — the throttle is about volume, not frame count.
    #[test]
    fn accumulated_volume_trips_the_gate() {
        let mut gate = RepaintGate::new();
        let t0 = Instant::now();
        assert_eq!(gate.on_frame(t0, 20 * 1024), RepaintDecision::Immediate);
        assert_eq!(
            gate.on_frame(t0 + Duration::from_millis(2), 8 * 1024),
            RepaintDecision::Immediate
        );
        match gate.on_frame(t0 + Duration::from_millis(4), 8 * 1024) {
            RepaintDecision::Defer(_) => {}
            RepaintDecision::Immediate => panic!("36KiB within one window not throttled"),
        }
    }

    /// r2-06: a fake current-protocol service: it publishes its record,
    /// accepts ONE connection, reads its Hello2, then hands the socket to
    /// `then`. Returns the record's path.
    fn r2_06_service(then: impl FnOnce(TcpStream) + Send + 'static) -> std::path::PathBuf {
        let dir = k1_dir();
        let info_path = dir.join("daemon.json");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let info = DaemonInfo {
            port: l.local_addr().unwrap().port(),
            token: "tok".into(),
            pid: std::process::id(),
            proto: crate::protocol::PROTO,
        };
        std::fs::write(&info_path, serde_json::to_vec(&info).unwrap()).unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _hello: C2D = crate::protocol::read_frame(&mut s).unwrap();
            then(s);
        });
        info_path
    }

    /// r2-06: a send to a daemon that stopped reading gives up within
    /// SEND_TIMEOUT (the connection is declared lost and the reconnect path
    /// takes over) instead of blocking the UI thread for ever once the
    /// socket buffers fill.
    #[test]
    fn a_send_to_a_daemon_that_stopped_reading_gives_up() {
        let (held_tx, held_rx) = std::sync::mpsc::channel::<TcpStream>();
        let info_path = r2_06_service(move |s| {
            // Never reads again, never closes.
            let _ = held_tx.send(s);
        });
        let client = try_connect(egui::Context::default(), &info_path, &judge_record).expect("connect");
        let _held = held_rx.recv_timeout(Duration::from_secs(10)).expect("the service has the connection");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let paste = C2D::Input { id: Uuid::new_v4(), bytes: vec![b'x'; 1024 * 1024] };
            let mut sends = 0;
            while client.is_connected() && sends < 10_000 {
                client.send(&paste);
                sends += 1;
            }
            let _ = done_tx.send((client.is_connected(), sends));
        });
        let (connected, sends) = done_rx
            .recv_timeout(SEND_TIMEOUT * 4)
            .expect("a send into a stalled daemon must not block for ever");
        assert!(!connected, "the connection is given up ({sends} sends)");
    }

    /// r2-06: when the reader drops the connection (here: the receive byte
    /// cap, the app not draining), the socket CLOSES at once: the daemon
    /// sees its end. The writer half used to keep it open until the client
    /// was replaced, the daemon queueing frames into it meanwhile.
    #[test]
    fn a_connection_the_reader_drops_is_closed() {
        let (end_tx, end_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let info_path = r2_06_service(move |mut s| {
            // Floods past QUEUE_BYTE_CAP (the client drains nothing), then
            // reads until the client's end closes.
            let mut f = Vec::new();
            write_frame(&mut f, &D2C::Output { id: Uuid::new_v4(), bytes: vec![b'x'; 1024 * 1024] }).unwrap();
            let mut sent = 0usize;
            while sent <= QUEUE_BYTE_CAP + 2 * 1024 * 1024 {
                if std::io::Write::write_all(&mut s, &f).is_err() {
                    break;
                }
                sent += f.len();
            }
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut buf = [0u8; 64];
            let r = match std::io::Read::read(&mut s, &mut buf) {
                Ok(0) => Ok(()),
                Ok(n) => Err(format!("{n} unexpected bytes")),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    Err("the client's end is still open".into())
                }
                Err(_) => Ok(()), // reset: closed too
            };
            let _ = end_tx.send(r);
        });
        let client = try_connect(egui::Context::default(), &info_path, &judge_record).expect("connect");
        let r = end_rx.recv_timeout(Duration::from_secs(60)).expect("the service finished");
        let t0 = Instant::now();
        while client.is_connected() {
            assert!(t0.elapsed() < Duration::from_secs(10), "premise: the reader gave the connection up");
            std::thread::sleep(Duration::from_millis(10));
        }
        r.expect("the dropped connection is closed while the client still exists");
        drop(client);
    }
}
