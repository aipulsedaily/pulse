//! Round 15, section CD: lifecycle, reconnect and history, through the
//! production paths. A child of `lockorder_tests`, whose fixtures it shares.
//! Every interleaving is forced with a testpoint barrier; every wait is
//! bounded and waits for an EVENT (a testpoint, a channel message, a
//! thread's completion), never a sleep standing in for one.

use super::*;
use std::sync::mpsc::{channel, Receiver, Sender};

const T: Duration = Duration::from_secs(20);

fn decode(f: &[u8]) -> Option<D2C> {
    crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(f)).ok()
}

/// A client connection of protocol `proto` (subscribed to nothing yet).
fn gui(core: &Core, proto: u32) -> (Arc<ClientConn>, Receiver<Arc<[u8]>>) {
    let (tx, rx) = sync_channel::<Arc<[u8]>>(4096);
    let c = Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::new()), alive: AtomicBool::new(true), sock: None, token: None, scope: SCOPE_FULL, self_session: None, proto });
    core.clients.lock().push(c.clone());
    (c, rx)
}

/// Every frame already queued to the client (drained), decoded.
fn drain(rx: &Receiver<Arc<[u8]>>) -> Vec<D2C> {
    std::iter::from_fn(|| rx.try_recv().ok()).filter_map(|f| decode(&f)).collect()
}

fn of_terminal(frames: Vec<D2C>, id: Uuid) -> Vec<D2C> {
    frames
        .into_iter()
        .filter(|m| match m {
            D2C::Output { id: x, .. }
            | D2C::Reset { id: x, .. }
            | D2C::Replay { id: x, .. }
            | D2C::StreamPos { id: x, .. }
            | D2C::Blocks { id: x, .. }
            | D2C::PromptState { id: x, .. }
            | D2C::ReplayAnchors { id: x, .. } => *x == id,
            _ => false,
        })
        .collect()
}

fn kinds(frames: &[D2C]) -> Vec<&'static str> {
    frames
        .iter()
        .map(|m| match m {
            D2C::Output { .. } => "Output",
            D2C::Reset { .. } => "Reset",
            D2C::Replay { .. } => "Replay",
            D2C::StreamPos { .. } => "StreamPos",
            D2C::Blocks { .. } => "Blocks",
            D2C::PromptState { .. } => "PromptState",
            D2C::ReplayAnchors { .. } => "ReplayAnchors",
            D2C::Ctl { .. } => "Ctl",
            _ => "other",
        })
        .collect()
}

/// A dead `cmd.exe` terminal (a real local spawn on launch) with a journal.
fn dead_cmd_terminal(core: &Core, id: Uuid, mark: &str) {
    add_ssh_terminal(core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = vec!["/d".into(), "/k".into(), format!("echo {mark}")];
        t.status = TermStatus::Dead;
        t.cwd = std::env::temp_dir();
    }
    add_journal(core, id);
}

/// End the launch's spawn (expected), waiting for its exit to finish.
fn end_spawn(core: &Core, id: Uuid) {
    let killer = core.sessions.lock().get(&id).map(|s| s.killer.clone_killer());
    if let Some(mut k) = killer {
        let done = testpoint::arm_for("on-exit-done", id);
        core.mark_expected_exit(id);
        let _ = k.kill();
        done.recv_timeout(T).expect("the launch's spawn was ended");
    }
}

// ─────────── CD-1: a plain Attach during a launch's suspension ───────────

/// CD-1 (Neon 2 R14-4): a launch suspends a modern GUI (proto >= 12) from
/// its terminal; DURING the launch (the spawn exists, not yet published)
/// the GUI sends a plain `Attach` — no `Detach` first — and is subscribed
/// again while the suspension still holds it. When the launch resyncs, the
/// GUI's `Reset` unsubscribes it, in the hold that sends it: between the
/// Reset and its re-attach no live Output reaches it (the Reset cleared
/// its grid), and the re-attach is served. R14 sent the Reset with the GUI
/// still subscribed: the daemon-authored Output below landed on the
/// cleared grid ahead of the re-attach's Replay.
#[test]
fn a_mid_launch_attach_is_unsubscribed_by_its_reset() {
    let core = test_core();
    let id = Uuid::new_v4();
    dead_cmd_terminal(&core, id, "R15ATT");
    let (modern, rx) = gui(&core, crate::protocol::PROTO);
    core.handle_message(&modern, C2D::Attach { id, cols: 0, rows: 0 });
    assert!(modern.attached.lock().contains(&id), "premise: the GUI is subscribed");
    let (spawned, go) = testpoint::pause_for("launch-spawned", id);
    let c2 = core.clone();
    let launch = std::thread::spawn(move || c2.launch_with(id, None, true));
    spawned.recv_timeout(T).expect("premise: the spawn exists, not yet published");
    assert!(!modern.attached.lock().contains(&id), "premise: the launch suspended the GUI");
    // The plain mid-launch Attach.
    let _ = drain(&rx);
    core.handle_message(&modern, C2D::Attach { id, cols: 0, rows: 0 });
    assert!(modern.attached.lock().contains(&id), "premise: the plain Attach subscribed the GUI again mid-launch");
    let attach_frames = kinds(&of_terminal(drain(&rx), id));
    assert!(attach_frames.contains(&"Replay"), "premise: the mid-launch Attach was served (got {attach_frames:?})");
    go.send(()).expect("go");
    assert_eq!(join_within(launch, 30, "the launch"), LaunchOutcome::Spawned, "premise: the launch spawned");
    // Live output after the launch's resync (daemon-authored: the journal
    // and the fan-out, as any session output).
    core.emit_output(id, b"R15LIVE");
    let read = of_terminal(drain(&rx), id);
    let k = kinds(&read);
    let reset_at = k.iter().position(|x| *x == "Reset").expect("the launch's resync sent the GUI its Reset");
    assert!(!modern.attached.lock().contains(&id), "the GUI is not subscribed between its Reset and its re-attach (frames {k:?})");
    assert!(!k[reset_at..].contains(&"Output"), "no live Output follows the Reset before the re-attach (frames {k:?})");
    // The GUI re-attaches on its Reset (gui/mod.rs's D2C::Reset arm).
    let Some(D2C::Reset { sub, .. }) = read.get(reset_at) else { unreachable!() };
    core.handle_message(&modern, C2D::Reattach { id, cols: 80, rows: 24, sub: *sub });
    let brought = kinds(&of_terminal(drain(&rx), id));
    assert!(brought.contains(&"Replay") && modern.attached.lock().contains(&id), "the re-attach is served (got {brought:?})");
    end_spawn(&core, id);
    blocks::BlockStore::delete_sidecar(id);
}

// ─────────── CD-2: an attach's diagnostics, after its journal hold ───────────

/// CD-2 (Astra lock audit, mod.rs:5449): an attach's diagnostics — the
/// serialization's perf line, a refused subscription's line — are emitted
/// with the terminal's journal released (the logger writes a file; the
/// terminal's ingest waits on its `Journal`). Leg `served`: a live terminal;
/// leg `refused`: a deleted terminal (its subscription refused). R14 logged
/// both under the journal lock.
#[test]
fn an_attachs_diagnostics_are_emitted_with_its_journal_released() {
    for leg in ["served", "refused"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        let journal = add_journal(&core, id);
        if leg == "refused" {
            core.forget_terminal_subs(id);
        }
        let (c, rx) = gui(&core, crate::protocol::PROTO);
        let (at, go) = testpoint::pause_for("attach-diag", id);
        let (c2, cl) = (core.clone(), c.clone());
        let attach = std::thread::spawn(move || c2.handle_message(&cl, C2D::Attach { id, cols: 0, rows: 0 }));
        at.recv_timeout(T).expect("premise: the attach reached its diagnostics");
        let free = journal.try_lock().is_some();
        go.send(()).expect("go");
        join_within(attach, 20, "the attach");
        let k = kinds(&of_terminal(drain(&rx), id));
        if leg == "served" {
            assert!(k.contains(&"Replay") && c.attached.lock().contains(&id), "leg {leg}: premise: the attach was served (got {k:?})");
        } else {
            assert!(!c.attached.lock().contains(&id) && !k.contains(&"Replay"), "leg {leg}: premise: the subscription was refused (got {k:?})");
        }
        assert!(free, "leg {leg}: the diagnostics are emitted with the journal released");
    }
}

// ─────────── CD-3: a terminal-io lane that cannot start ───────────

/// A PTY writer that is genuinely stuck: its `write` blocks (the input
/// buffer of a console that stopped reading) until released.
struct StalledPty {
    entered: Sender<()>,
    release: Receiver<()>,
}

impl std::io::Write for StalledPty {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let _ = self.entered.send(());
        let _ = self.release.recv();
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A PTY writer that reports every write.
struct Recorder(Sender<Vec<u8>>);

impl std::io::Write for Recorder {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let _ = self.0.send(b.to_vec());
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn set_writer(core: &Core, id: Uuid, w: Box<dyn std::io::Write + Send>) {
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.writer = Arc::new(Mutex::new(w));
    }
}

/// A running terminal whose chain re-establish has step `cmd` due.
fn step_due(core: &Core, id: Uuid, cmd: &str) {
    core.arm_reestablish(id, vec![cmd.into()], None);
    assert!(core.reestablish_on_pre(id), "premise: the hooked prompt makes the step due");
}

fn wait_typed(rx: &Receiver<Vec<u8>>, needle: &[u8], what: &str) {
    let deadline = Instant::now() + T;
    let mut got = Vec::new();
    while !got.windows(needle.len()).any(|w| w == needle) {
        let left = deadline.saturating_duration_since(Instant::now());
        got.extend(rx.recv_timeout(left).unwrap_or_else(|_| panic!("{what}: typed so far {:?}", String::from_utf8_lossy(&got))));
    }
}

fn io_terminal(core: &Core, id: Uuid, gen: u64) {
    add_ssh_terminal(core, id);
    add_session(core, id, gen);
    add_journal(core, id);
}

/// CD-3 (Astra lock audit, mod.rs:6267): terminal A's lane cannot start on
/// this tick, and A's step is due into a writer that is genuinely stuck.
/// The dispatcher's tick returns (B's step is typed on B's lane) and A's
/// writer is never entered from the shared dispatcher; on the next tick A's
/// lane starts and A's step runs THERE. R14 ran A's tick inline on the
/// shared dispatcher: the tick blocked inside A's write, and every other
/// terminal's io waited behind it.
#[test]
fn a_lane_that_cannot_start_is_retried_never_run_on_the_dispatcher() {
    let core = test_core();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    io_terminal(&core, a, 1);
    io_terminal(&core, b, 2);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    set_writer(&core, a, Box::new(StalledPty { entered: entered_tx, release: release_rx }));
    let (b_tx, b_rx) = channel();
    set_writer(&core, b, Box::new(Recorder(b_tx)));
    step_due(&core, a, "echo A");
    step_due(&core, b, "echo B");
    // The production dispatcher at pump-io's cadence (faster). While
    // `refuse_a`, every tick's start of A's lane is refused (counted).
    let refuse_a = Arc::new(AtomicBool::new(true));
    let refusals = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (c2, r2, n2, s2) = (core.clone(), refuse_a.clone(), refusals.clone(), stop.clone());
    let dispatcher = std::thread::spawn(move || {
        let mut lanes = IoLanes::default();
        while !s2.load(Ordering::SeqCst) {
            let refusing = r2.load(Ordering::SeqCst);
            if refusing {
                TEST_IO_LANE_REFUSED.with(|r| r.borrow_mut().insert(a));
            }
            c2.io_dispatch(&mut lanes);
            if refusing && TEST_IO_LANE_REFUSED.with(|r| !r.borrow().contains(&a)) {
                n2.fetch_add(1, Ordering::SeqCst);
            }
            TEST_IO_LANE_REFUSED.with(|r| r.borrow_mut().clear());
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    wait_typed(&b_rx, b"echo B", "B's step is typed on its lane while A's lane cannot start");
    // The witness: the dispatcher reached A (its lane start refused) — and
    // A's writer was never entered from it.
    let deadline = Instant::now() + T;
    while refusals.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < deadline, "premise: the dispatcher kept ticking past A's refused lane start");
        std::thread::yield_now();
    }
    assert!(entered_rx.try_recv().is_err(), "A's writer was never entered from the dispatcher");
    assert!(core.reestablish.lock().contains_key(&a), "A's step still waits (for its lane)");
    // Its lane can start now: a later tick starts it, and A's step runs there.
    refuse_a.store(false, Ordering::SeqCst);
    entered_rx.recv_timeout(T).expect("a later tick started A's lane, and A's step is typed there");
    let _ = release_tx.send(());
    stop.store(true, Ordering::SeqCst);
    join_within(dispatcher, 20, "the dispatcher");
}

// ─────────── CD-4: no test reaches a network, at every spawn point ───────────

/// A local ssh-named stand-in (a copy of `cmd.exe` named `ssh.exe`) and an
/// otherwise identical `rec.exe`, in a fresh directory: whichever runs
/// writes the file its arguments name. Nothing here is a network client.
struct StandIn {
    dir: std::path::PathBuf,
}

impl StandIn {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("pulse-r15cd-standin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("stand-in dir");
        assert!(!dir.to_string_lossy().contains(' '), "premise: a stand-in path without spaces (its record argument is unquoted)");
        let cmd = std::path::Path::new(&std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into())).join("System32").join("cmd.exe");
        for name in ["ssh.exe", "rec.exe"] {
            std::fs::copy(&cmd, dir.join(name)).expect("stand-in copy");
        }
        StandIn { dir }
    }
    fn exe(&self, name: &str) -> String {
        self.dir.join(name).to_string_lossy().into_owned()
    }
    fn record(&self, leg: &str) -> std::path::PathBuf {
        self.dir.join(format!("{leg}.ran"))
    }
    /// The arguments that make the stand-in record that it ran.
    fn args(&self, leg: &str) -> Vec<String> {
        vec!["/d".into(), "/c".into(), "echo".into(), format!("ran>{}", self.record(leg).display())]
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// CD-4 (Astra integration), the tty lane (`session::spawn_with`, the
/// ConPTY `CommandBuilder`): a terminal whose program is an ssh-named
/// stand-in is refused in a test build — the launch reports its spawn
/// failed, the refusal is counted, and the stand-in never ran. Control:
/// the same bytes named `rec.exe`, launched the same way, run and record.
/// R14 guarded only the side lanes: this spawn point ran any ssh.
#[test]
fn the_tty_lane_never_spawns_an_ssh_client_in_a_test_build() {
    let s = StandIn::new();
    for (exe, leg) in [("ssh.exe", "tty-ssh"), ("rec.exe", "tty-rec")] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        if let Some(t) = core.state.lock().terminal_mut(id) {
            t.kind = TermKind::Custom;
            t.program = s.exe(exe);
            t.args = s.args(leg);
            t.status = TermStatus::Dead;
            t.cwd = std::env::temp_dir();
        }
        add_journal(&core, id);
        let before = crate::ssh_transport::TEST_NETWORK_REFUSED.load(Ordering::SeqCst);
        let exited = testpoint::arm_for("on-exit-done", id);
        let outcome = core.launch_with(id, None, true);
        if outcome == LaunchOutcome::Spawned {
            // Whatever ran has finished (and recorded) before this.
            exited.recv_timeout(T).expect("the spawned stand-in exited");
        }
        if exe == "ssh.exe" {
            assert!(!s.record(leg).exists(), "the ssh-named stand-in never ran (outcome {outcome:?})");
            assert_eq!(outcome, LaunchOutcome::SpawnFailed, "the spawn is refused as an unreachable host would be");
            assert!(crate::ssh_transport::TEST_NETWORK_REFUSED.load(Ordering::SeqCst) > before, "the refusal is counted");
        } else {
            assert_eq!(outcome, LaunchOutcome::Spawned, "control: a local program spawns");
            assert!(s.record(leg).exists(), "control: the stand-in records when it runs");
        }
        blocks::BlockStore::delete_sidecar(id);
    }
}

/// CD-4 (Astra integration), the pipe lane (`pipelane::connect`, its
/// `ssh -T` child): an ssh-named program is refused in a test build — the
/// lane falls back, the refusal is counted, and the stand-in never ran.
/// Control: `rec.exe` through the same connect runs (and records) — it
/// speaks no pipe framing, so the lane falls back after it exited.
#[test]
fn the_pipe_lane_never_spawns_an_ssh_client_in_a_test_build() {
    let s = StandIn::new();
    let size = portable_pty::PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 };
    let hello = pulse_hold::wire::pipe::PipeHello::default();
    let before = crate::ssh_transport::TEST_NETWORK_REFUSED.load(Ordering::SeqCst);
    let refused = pipelane::connect(&s.exe("ssh.exe"), &s.args("pipe-ssh"), &hello, size, T);
    assert!(
        matches!(&refused, Err(pipelane::PipeFail::Fallback { why, hello_sent: false }) if why.contains("never reach a network")),
        "the ssh-named stand-in is refused before any spawn (got {:?})",
        refused.as_ref().err()
    );
    assert!(crate::ssh_transport::TEST_NETWORK_REFUSED.load(Ordering::SeqCst) > before, "the refusal is counted");
    assert!(!s.record("pipe-ssh").exists(), "the ssh-named stand-in never ran");
    // Control: connect returns only after the child's stdout closed (it
    // exited, its record written).
    let control = pipelane::connect(&s.exe("rec.exe"), &s.args("pipe-rec"), &hello, size, T);
    assert!(control.is_err(), "control: no pipe framing, the lane falls back");
    assert!(s.record("pipe-rec").exists(), "control: the stand-in records when it runs");
}

// ─────────── CD-5: P5 block events in the publication boundary ───────────

/// A controller subscribed to `id`'s block events.
fn controller(core: &Core, id: Uuid, req_id: u64) -> (Arc<ClientConn>, Receiver<Arc<[u8]>>) {
    let (c, rx) = gui(core, crate::protocol::PROTO);
    core.push_sub(waiters::Sub { client: Arc::downgrade(&c), req_id, ids: Some(vec![id]), kinds: EV_BLOCKS });
    (c, rx)
}

/// The P5 events (and Blocks replies) the controller read, in order:
/// ("Opened" | "Closed" | "Reply", start_off, closed?).
fn ctl_stream(frames: Vec<D2C>) -> Vec<(&'static str, u64, bool)> {
    let mut out = Vec::new();
    for m in frames {
        if let D2C::Ctl { body, .. } = m {
            match body {
                CtlBody::Event { ev: CtlEvent::BlockOpened { rec, .. } } => out.push(("Opened", rec.start_off, rec.end_off.is_some())),
                CtlBody::Event { ev: CtlEvent::BlockClosed { rec, .. } } => out.push(("Closed", rec.start_off, rec.end_off.is_some())),
                CtlBody::Blocks { recs } => {
                    for r in recs {
                        out.push(("Reply", r.start_off, r.end_off.is_some()));
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// A terminal with a store and an empty history (token TOK).
fn block_terminal(core: &Core, id: Uuid) {
    add_ssh_terminal(core, id);
    add_journal(core, id);
    let mut st = blocks::BlockStore::empty();
    st.rotate("TOK".into());
    core.blocks.lock().insert(id, st);
}

/// CD-5 (Astra residual): a command opens and its publisher (the ingest's
/// open path) stalls before its publication; the command's close lands
/// and is published meanwhile; then the opener publishes. A controller
/// subscribed to the terminal's block events never sees the record go
/// back: no `BlockOpened` follows its `BlockClosed`, and its last event
/// shows the record closed. R14 emitted the opener's event from its own
/// snapshot, outside every hold: `BlockOpened` landed after `BlockClosed`.
#[test]
fn a_controllers_block_events_never_show_an_older_record() {
    let core = test_core();
    let id = Uuid::new_v4();
    block_terminal(&core, id);
    let (_ctl, rx) = controller(&core, id, 77);
    let sh = blocks::shell_id("TOK");
    let rec = {
        let mut map = core.blocks.lock();
        let s = map.get_mut(&id).expect("store");
        s.open_block_from(sh, "one".into(), 2, 1);
        s.recs.last().cloned().expect("opened")
    };
    // The opener's publication, stalled before it publishes.
    let (stalled, go) = testpoint::pause_for("blocks-publish", id);
    let c2 = core.clone();
    let opener = std::thread::spawn(move || c2.notify_blocks(id, false, vec![rec]));
    stalled.recv_timeout(T).expect("premise: the opener stalled before its publication");
    // The close lands and is published (the pre-close resolution).
    assert_eq!(core.blocks.lock().get_mut(&id).expect("store").on_pre_from(sh, Some(0), 2, "/".into(), 5, 1), None, "premise: the close is armed");
    core.resolve_pre_close(id, Some(6));
    assert_eq!(core.blocks.lock().get(&id).map(|s| s.recs[0].end_off), Some(Some(6)), "premise: the command closed");
    go.send(()).expect("go");
    join_within(opener, 20, "the stalled opener");
    let events = ctl_stream(drain(&rx));
    let closed_at = events.iter().position(|e| e.0 == "Closed").expect("premise: the close was published to the controller");
    assert!(
        !events[closed_at..].iter().any(|e| e.0 == "Opened" || !e.2),
        "no event after the BlockClosed shows the record open (events {events:?})"
    );
    assert_eq!(events.last().map(|e| e.2), Some(true), "the controller's last event shows the record closed (events {events:?})");
    blocks::BlockStore::delete_sidecar(id);
}

/// CD-5 (Astra residual), a controller's point read (`ReadBlocks`): its
/// read and its reply share the block publication boundary — while a
/// `ReadBlocks` holds the records it read, unreplied, no publication can
/// enqueue (the boundary is held), so every event a subscribed controller
/// receives is before the reply (and in it) or after it (and newer).
/// Behaviourally: a close published while the read is paused follows the
/// reply. R14 read and replied outside the boundary.
#[test]
fn a_controllers_block_read_is_ordered_against_its_events() {
    let core = test_core();
    let id = Uuid::new_v4();
    block_terminal(&core, id);
    let (ctl, rx) = controller(&core, id, 78);
    let sh = blocks::shell_id("TOK");
    {
        let mut map = core.blocks.lock();
        let s = map.get_mut(&id).expect("store");
        s.open_block_from(sh, "one".into(), 2, 1);
        assert_eq!(s.on_pre_from(sh, Some(0), 2, "/".into(), 5, 1), None, "premise: the close is armed");
    }
    let (read, go) = testpoint::pause_for("ctl-read-blocks", id);
    let (c2, cl) = (core.clone(), ctl.clone());
    let reader = std::thread::spawn(move || c2.ctl_read_blocks(&cl, 5, id, 10));
    read.recv_timeout(T).expect("premise: the read holds its records, unreplied");
    let boundary_held = core.clients.try_lock().is_none();
    // The close, on another thread: it reaches its publication (witness)
    // while the read is unreplied.
    let reached = testpoint::arm_for("blocks-publish", id);
    let c3 = core.clone();
    let closer = std::thread::spawn(move || c3.resolve_pre_close(id, Some(6)));
    reached.recv_timeout(T).expect("premise: the close reached its publication");
    go.send(()).expect("go");
    join_within(reader, 20, "the read");
    join_within(closer, 20, "the close");
    assert!(boundary_held, "the read holds the publication boundary until it replied");
    let stream = ctl_stream(drain(&rx));
    let reply = stream.iter().position(|e| e.0 == "Reply").expect("premise: the read replied");
    assert!(!stream[reply].2, "premise: the read saw the command open");
    let closed = stream.iter().position(|e| e.0 == "Closed").expect("premise: the close was published");
    assert!(reply < closed, "the close published during the read follows its reply (stream {stream:?})");
    blocks::BlockStore::delete_sidecar(id);
}
