//! Round 15, section B2: nested-hook held input — production-path tests.
//! Each drives the real entry points (the input path, the payload send,
//! the pump, the hook ingest, the deletion, the publication) and forces its
//! interleaving with testpoint barriers, never a sleep. A negative
//! assertion has a witness that the competing worker reached the contested
//! point. Each fails when the fix it pins is reverted (the mutations are
//! recorded in `scratchpad/r15-b2.md`).
//!
//! A child of `nesthook`: the injection's own state is read directly.

use super::*;
use crate::daemon::lockorder_tests::{add_journal, add_session, add_ssh_terminal, capture_writes, join_within, test_core};
use crate::daemon::{blocks, persist, testpoint, ClientConn};
use crate::protocol::{SCOPE_FULL, D2C};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;

// ───────────────────────────── rig ─────────────────────────────

const WAIT: Duration = Duration::from_secs(60);

fn text(buf: &Arc<parking_lot::Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock()).into_owned()
}

fn discard(core: &Core, id: Uuid) -> Option<crate::state::DiscardEvent> {
    core.state.lock().terminal(id).and_then(|t| t.persist.clone()).and_then(|p| p.discard)
}

fn phase(core: &Core, id: Uuid) -> Option<Phase> {
    core.nesthooks.lock().get(&id).map(|e| e.phase)
}

fn waiting(core: &Core, id: Uuid) -> Option<AckWait> {
    core.nesthooks.lock().get(&id).map(|e| e.waiting)
}

/// A Pulse ssh terminal (spawn 3) with the outer shell `OUT` hooked and the
/// nested opener `opener` witnessed: its hook injection armed at depth 1.
fn ssh_tab_with(core: &Arc<Core>, id: Uuid, opener: &str) {
    add_ssh_terminal(core, id);
    add_session(core, id, 3);
    add_journal(core, id);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec![], true);
    core.arm_nesthook(id, opener);
}

/// `sudo su` in a Pulse ssh terminal: the spawn is the evidence.
fn ssh_tab(core: &Arc<Core>, id: Uuid) {
    ssh_tab_with(core, id, "sudo su");
    let ev = core.test_injection_evidence(id);
    assert!(matches!(ev, Some(Evidence::Spawn(3))), "premise: armed, the spawn is the evidence ({ev:?})");
}

fn hook(core: &Core, id: Uuid, token: &str, verb: blocks::HookVerb) {
    core.on_block_event_of(id, Some(3), 0, blocks::BlockEvent { token: token.into(), verb, offset_in_chunk: 0 });
}

fn init() -> blocks::HookVerb {
    blocks::HookVerb::Init { pid: 42, shell: "bash".into(), home: "/root".into(), user: "root".into() }
}

fn pre() -> blocks::HookVerb {
    blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: "/root".into(), native: None }
}

/// A PTY writer that, on the FIRST write carrying `pat`, stops at testpoint
/// `at` (a write blocked by backpressure) — then fails it (`fail`) or
/// takes it. With `prefix`, that write instead takes its first `prefix`
/// bytes and the NEXT write fails (a writer that accepted part of it).
struct Paused {
    id: Uuid,
    buf: Arc<parking_lot::Mutex<Vec<u8>>>,
    pat: &'static [u8],
    at: Option<&'static str>,
    fail: bool,
    prefix: Option<usize>,
    armed: bool,
    broken: bool,
}

impl std::io::Write for Paused {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.broken {
            return Err(std::io::Error::other("injected: the PTY failed after taking a prefix"));
        }
        if self.armed && b.windows(self.pat.len()).any(|w| w == self.pat) {
            self.armed = false;
            if let Some(at) = self.at {
                testpoint::hit_for(at, self.id);
            }
            if let Some(n) = self.prefix {
                let n = n.min(b.len());
                self.buf.lock().extend_from_slice(&b[..n]);
                self.broken = true;
                return Ok(n);
            }
            if self.fail {
                return Err(std::io::Error::other("injected: the PTY write failed"));
            }
        }
        self.buf.lock().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn install_writer(core: &Core, id: Uuid, w: Paused) -> Arc<parking_lot::Mutex<Vec<u8>>> {
    let buf = w.buf.clone();
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.writer = Arc::new(parking_lot::Mutex::new(Box::new(w)));
    }
    buf
}

fn paused_writer(core: &Core, id: Uuid, pat: &'static [u8], at: &'static str, fail: bool) -> Arc<parking_lot::Mutex<Vec<u8>>> {
    let buf = Arc::new(parking_lot::Mutex::new(Vec::new()));
    install_writer(core, id, Paused { id, buf, pat, at: Some(at), fail, prefix: None, armed: true, broken: false })
}

fn prefix_writer(core: &Core, id: Uuid, pat: &'static [u8], prefix: usize) -> Arc<parking_lot::Mutex<Vec<u8>>> {
    let buf = Arc::new(parking_lot::Mutex::new(Vec::new()));
    install_writer(core, id, Paused { id, buf, pat, at: None, fail: false, prefix: Some(prefix), armed: true, broken: false })
}

/// A GUI connection: every snapshot the daemon broadcasts reaches it.
fn gui(core: &Core) -> Receiver<Arc<[u8]>> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Arc<[u8]>>(4096);
    let c = Arc::new(ClientConn { tx, attached: parking_lot::Mutex::new(Default::default()), alive: AtomicBool::new(true), scope: SCOPE_FULL, self_session: None, proto: 15 });
    core.clients.lock().push(c);
    rx
}

/// The discard events of terminal `id` in the snapshots broadcast so far,
/// in order, each event once (consecutive repeats collapsed).
fn broadcast_discards(rx: &Receiver<Arc<[u8]>>, id: Uuid) -> Vec<crate::state::DiscardEvent> {
    let mut out: Vec<crate::state::DiscardEvent> = Vec::new();
    for f in std::iter::from_fn(|| rx.try_recv().ok()) {
        let Ok(D2C::Snapshot { state }) = crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(&f[..])) else { continue };
        let ev = state.terminal(id).and_then(|t| t.persist.clone()).and_then(|p| p.discard);
        if let Some(ev) = ev {
            if out.last() != Some(&ev) {
                out.push(ev);
            }
        }
    }
    out
}

// ─────────────── item 1: unknown evidence never opens input before the ack ───────────────

/// B2-1 (Astra 2a HIGH): UNKNOWN EVIDENCE — a SECOND ssh hop inside a Pulse
/// ssh terminal (Pulse cannot observe its transport). The payload is out,
/// nothing was held, and the user types before the injected shell
/// acknowledged. R14 asked whether the evidence COULD release input, and
/// when it could not ended the wait: `AwaitInit` is `Open`, so the chunk
/// went raw — to whatever shell had taken the no-op lines. Now the wait
/// stays (discarding: nothing could ever release it to that shell) until
/// the acknowledgement and the delivery decision that follows it.
/// Control: the spawn's evidence (`sudo su`) — held, delivered after the ack.
#[test]
fn unknown_evidence_never_opens_input_before_the_acknowledgement() {
    for leg in ["unknown", "spawn"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab_with(&core, id, if leg == "unknown" { "ssh h2" } else { "sudo su" });
        let ev = core.test_injection_evidence(id);
        match leg {
            "unknown" => assert!(matches!(ev, Some(Evidence::Unknown)), "premise: a second hop is unknown evidence ({ev:?})"),
            _ => assert!(matches!(ev, Some(Evidence::Spawn(3))), "premise: the spawn ({ev:?})"),
        }
        let tok = core.test_ack_token(id).expect("premise: an injection");
        core.test_enter_reads(id);
        let out = capture_writes(&core, id);
        core.test_send_payload(id);
        assert!(text(&out).contains("#pe:"), "{leg}: premise: the payload went out");
        assert!(matches!(phase(&core, id), Some(Phase::AwaitInit { .. })), "{leg}: premise: after the payload, before any acknowledgement");
        assert_ne!(waiting(&core, id), Some(AckWait::No), "{leg}: the wait is still open after the payload");
        assert_eq!(core.write_user_input(id, b"rm -rf X\r", "test").expect("input"), Delivery::Held, "{leg}: the first chunk waits");
        assert!(!text(&out).contains("rm -rf X"), "{leg}: never written before the acknowledgement: {:?}", text(&out));
        hook(&core, id, &tok, init());
        core.pump_nesthook();
        let o = text(&out);
        if leg == "unknown" {
            assert!(!o.contains("rm -rf X"), "unknown: never released on evidence that cannot vouch: {o:?}");
            let d = discard(&core, id).expect("unknown: said");
            assert_eq!((d.delta, d.reason.as_str()), (9, "unowned"), "unknown: said once, as unowned");
            assert_eq!(waiting(&core, id), Some(AckWait::No), "unknown: the wait ends with the acknowledgement's delivery decision");
        } else {
            assert!(o.find("rm -rf X\r").expect("spawn: delivered once acknowledged") > o.find("#pe:").expect("the payload"));
        }
    }
}

// ─────────────── item 2: delete marks the terminal closing first ───────────────

/// B2-2 (Astra 2b HIGH): A BLOCKED PAYLOAD, THEN DELETE, WITH AN INPUT
/// PRODUCER ALREADY WAITING ON THE WRITER. The payload's write blocks
/// inside its second line (and will fail part-way); a keystroke producer
/// captured the writer and waits for it (witness: it reached the writer);
/// the terminal is deleted meanwhile (witness: the deletion removed the
/// injection). R14 removed the injection first: the failed payload had no
/// entry to quarantine, and the waiting producer found no entry and wrote
/// straight into the reader still parked in its reads. Now the deletion
/// marks the terminal closing first: the producer writes nothing.
#[test]
fn a_delete_during_a_blocked_payload_never_lets_a_waiting_producer_write() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    core.test_enter_reads(id);
    assert_eq!(core.write_user_input(id, b"echo MARK\r", "test").expect("input"), Delivery::Held, "premise: held in the reads");
    let out = paused_writer(&core, id, b"#pc:", "r15-payload-blocked", true);
    let (blocked, resume) = testpoint::pause_for("r15-payload-blocked", id);
    let c = core.clone();
    let payload = std::thread::spawn(move || c.test_send_payload(id));
    blocked.recv_timeout(WAIT).expect("premise: the payload write is blocked inside its second line");
    let at_writer = testpoint::arm_for("input-writer", id);
    let c = core.clone();
    let producer = std::thread::spawn(move || c.write_user_input(id, b"echo EVIL\r", "test"));
    at_writer.recv_timeout(WAIT).expect("witness: the producer captured the writer and waits for it");
    let unprotected = testpoint::arm_for("delete-unprotected", id);
    let c = core.clone();
    let delete = std::thread::spawn(move || c.delete_terminal_inner(id));
    unprotected.recv_timeout(WAIT).expect("witness: the deletion removed the injection while the producer waited");
    assert!(core.nesthooks.lock().get(&id).is_none(), "premise: the injection is gone");
    resume.send(()).expect("resume");
    join_within(payload, 60, "the payload send");
    let delivered = join_within(producer, 60, "the producer").expect("input");
    join_within(delete, 60, "the deletion");
    let o = text(&out);
    assert!(o.contains("#pb:"), "premise: the payload was written part-way: {o:?}");
    assert!(!o.contains("echo EVIL"), "the waiting producer never writes into the unfinished reads: {o:?}");
    assert!(!o.contains("echo MARK"), "nor does what was held");
    assert_eq!(delivered, Delivery::NoSession, "the producer is told the terminal is gone");
}

// ─────────────── item 3: the Astra 1 bound — at most the one admitted line ───────────────

/// B2-3 (LEAD DECISION on Astra 1): the accepted residual, BOUNDED. Three
/// lines waited for the injected shell; it acknowledged. Legs:
///   * `in-writer`: the release's write of the FIRST line blocks; the shell
///     exits and its parent's prompt is processed meanwhile (witness: the
///     tokens popped while the write was paused). That one line was
///     already admitted under the writer — at most it is delivered; the
///     other two never are;
///   * `before`: the parent's prompt is processed before the release:
///     zero lines.
///
/// Then later ticks deliver nothing more.
#[test]
fn at_most_the_one_admitted_line() {
    const LINES: [&str; 3] = ["echo ONE\r", "echo TWO\r", "echo THREE\r"];
    for leg in ["in-writer", "before"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let tok = core.test_ack_token(id).expect("premise: an injection");
        core.test_enter_reads(id);
        let out = paused_writer(&core, id, b"echo ONE", "r15-held-blocked", false);
        assert_eq!(core.write_user_input(id, LINES.concat().as_bytes(), "test").expect("input"), Delivery::Held, "{leg}: premise: held");
        core.test_send_payload(id);
        hook(&core, id, &tok, init());
        assert_eq!(core.nesthooks.lock().get(&id).and_then(|e| e.ack), Some(Ack::Hooks), "{leg}: premise: acknowledged");
        if leg == "in-writer" {
            let (blocked, go) = testpoint::pause_for("r15-held-blocked", id);
            let c = core.clone();
            let release = std::thread::spawn(move || c.pump_nesthook());
            blocked.recv_timeout(WAIT).expect("premise: the release's first write is blocked");
            let c = core.clone();
            let exit = std::thread::spawn(move || hook(&c, id, "OUT", pre()));
            join_within(exit, 60, "the parent prompt's ingest");
            assert!(core.blocks.lock().get(&id).is_some_and(|s| s.tokens().1.is_empty()), "witness: the exit was processed while the write was blocked");
            go.send(()).expect("go");
            join_within(release, 60, "the release");
        } else {
            hook(&core, id, "OUT", pre());
            assert!(core.blocks.lock().get(&id).is_some_and(|s| s.tokens().1.is_empty()), "premise: the exit was processed first");
            core.pump_nesthook();
        }
        for _ in 0..3 {
            core.pump_nesthook();
        }
        let o = text(&out);
        let delivered = LINES.iter().filter(|l| o.contains(*l)).count();
        let bound = if leg == "in-writer" { 1 } else { 0 };
        assert!(delivered <= bound, "{leg}: at most {bound} held line(s) after the parent's prompt was processed, got {delivered}: {o:?}");
        assert!(!o.contains("echo TWO") && !o.contains("echo THREE"), "{leg}: nothing after the admitted line: {o:?}");
        let d = discard(&core, id).expect("said");
        assert_eq!(d.reason, "owner-left", "{leg}");
        let unsent = if leg == "in-writer" { &LINES[1..] } else { &LINES[..] };
        assert_eq!(d.total as usize, unsent.iter().map(|l| keystrokes(l.as_bytes())).sum::<usize>(), "{leg}: exactly the lines never handed over are said");
    }
}

// ─────────────── item 4: the ingest watermark ───────────────

/// B2-4 (Opus A L2): SUSTAINED OUTPUT DOES NOT STARVE THE RELEASE. Two
/// lines waited for the acknowledged shell; the PTY keeps producing (at
/// every tick the reader has read more than the ingest has processed —
/// asserted). R14 required `in_flight == 0`, which never happens here: the
/// lines waited out `RELEASE_DRAIN_MAX` and were discarded. Now each piece
/// waits for the watermark taken at its verdict: one tick behind, then
/// delivered, in order, with nothing discarded.
#[test]
fn sustained_output_never_starves_the_release() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    let tok = core.test_ack_token(id).expect("premise: an injection");
    core.test_enter_reads(id);
    let out = capture_writes(&core, id);
    assert_eq!(core.write_user_input(id, b"echo A\recho B\r", "test").expect("input"), Delivery::Held);
    core.test_send_payload(id);
    hook(&core, id, &tok, init());
    let marks = ingest_marks(id, 3);
    let tick = |processed: u64| {
        // The stream: the ingest processes `processed` more, the reader
        // reads 100 more — always ahead.
        marks.note_done(processed);
        marks.note_read(100);
        let (read, done) = marks.now();
        assert!(done < read, "premise: output is still streaming at this tick ({done} < {read})");
        core.pump_nesthook();
        text(&out)
    };
    let o = tick(0);
    assert!(!o.contains("echo A"), "the first verdict finds the ingest behind: {o:?}");
    let o = tick(100);
    assert!(o.contains("echo A\r") && !o.contains("echo B"), "the first line once the ingest passed its watermark: {o:?}");
    let o = tick(100);
    assert!(o.contains("echo B\r"), "then the second: {o:?}");
    assert!(o.find("echo A\r") < o.find("echo B\r"), "in order");
    assert!(discard(&core, id).is_none(), "nothing discarded");
    assert_eq!(waiting(&core, id), Some(AckWait::No), "the wait ended");
}

/// B2-4: a REAL spawn feeds its watermark — the reader counts what it read
/// before the ingest sees it, the ingest what it processed after its
/// effects (`session.rs`, the three counter sites).
#[test]
fn a_real_spawn_feeds_its_ingest_watermark() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = crate::state::TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = vec!["/d".into(), "/k".into(), "echo R15MARK".into()];
        t.cwd = std::env::temp_dir();
    }
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    let batch = testpoint::arm_for("ingest-batch-done", id);
    let mut s = crate::daemon::session::spawn(core.clone(), &meta, 80, 24, crate::daemon::serialize::Preface::default(), None, None).expect("spawn");
    batch.recv_timeout(WAIT).expect("the ingest processed a batch");
    let marks = ingest_marks(id, s.gen);
    let (read, done) = marks.now();
    let _ = s.killer.kill();
    drop(s);
    assert!(done > 0, "the ingest counts what it processed ({done})");
    assert!(read >= done, "the reader counted it first ({read} >= {done})");
}

// ─────────────── item 5: discard accounting ───────────────

/// B2-5 (Astra 11): A WRITER THAT ACCEPTS A PREFIX. Legs:
///   * `nested`: an acknowledged shell's delayed line, `echo ONE\r` — the
///     PTY takes `echo` and then fails;
///   * `reattach`: a reattach window's `echo RW\r` — takes `echo`, fails.
///
/// R14 counted the whole chunk as undelivered (`write_all` lost the count),
/// although `echo` reached the shell. Only the known-unsent rest is said.
#[test]
fn a_writer_that_accepts_a_prefix_counts_only_the_unsent_rest() {
    for leg in ["nested", "reattach"] {
        let core = test_core();
        let id = Uuid::new_v4();
        if leg == "nested" {
            ssh_tab(&core, id);
            let tok = core.test_ack_token(id).expect("premise: an injection");
            core.test_enter_reads(id);
            let out = prefix_writer(&core, id, b"echo ONE", 4);
            assert_eq!(core.write_user_input(id, b"echo ONE\r", "test").expect("input"), Delivery::Held);
            core.test_send_payload(id);
            hook(&core, id, &tok, init());
            core.pump_nesthook();
            assert!(text(&out).ends_with("echo"), "premise: the PTY took the prefix: {:?}", text(&out));
        } else {
            add_ssh_terminal(&core, id);
            add_session(&core, id, 3);
            add_journal(&core, id);
            let out = prefix_writer(&core, id, b"echo RW", 4);
            persist::test_install_held(&core, id, 3);
            persist::test_hold_replaying(&core, id, b"echo RW\r", Duration::ZERO);
            let epoch = persist::test_epoch(&core, id);
            assert!(core.persist_release_window(id, epoch, "test", true, None), "premise: the window closed");
            assert_eq!(text(&out), "echo", "premise: the PTY took the prefix");
            core.persist.lock().remove(&id);
            persist::PersistFile::delete(id);
        }
        let d = discard(&core, id).expect("said");
        let unsent = if leg == "nested" { &b" ONE\r"[..] } else { &b" RW\r"[..] };
        assert_eq!((d.delta, d.reason.as_str()), (keystrokes(unsent) as u64, "write-failed"), "{leg}: only the known-unsent rest");
    }
}

/// B2-5 (Astra 11): TWO FLUSHES PUBLISHED IN REVERSE ORDER. Flush A
/// (episode 1) allocated its serial and is paused before publishing; flush
/// B (episode 2) arrives (witness: it reached the publication). R14
/// published B first, and A's older serial was then never published (a
/// late flush never publishes over a newer one): the GUI never heard of
/// episode 1. Now B waits for A's publication: every client sees both
/// events, in serial order, each in a snapshot of its own.
#[test]
fn two_flushes_published_in_reverse_order_are_both_seen_in_order() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let rx = gui(&core);
    note_discard(id, b"abc", DiscardEp::Inject(u64::MAX - 1), reason::UNOWNED);
    let (allocated, publish_a) = testpoint::pause_for("discard-allocated", id);
    let c = core.clone();
    let a = std::thread::spawn(move || c.flush_undelivered_notice(id));
    allocated.recv_timeout(WAIT).expect("premise: flush A allocated its serial");
    note_discard(id, b"de", DiscardEp::Inject(u64::MAX), reason::UNOWNED);
    let reached = testpoint::arm_any(&["discard-publish-waits", "discard-published"], id);
    let c = core.clone();
    let b = std::thread::spawn(move || c.flush_undelivered_notice(id));
    let first = reached.recv_timeout(WAIT).expect("witness: flush B reached the publication");
    publish_a.send(()).expect("publish A");
    join_within(a, 60, "flush A");
    join_within(b, 60, "flush B");
    assert_eq!(first, "discard-publish-waits", "flush B waits for A's publication — never publishes first");
    let seen = broadcast_discards(&rx, id);
    let got: Vec<(u64, u64)> = seen.iter().map(|e| (e.delta, e.total)).collect();
    assert_eq!(got, [(3, 3), (2, 2)], "both episodes reach the clients, in order: {seen:?}");
    assert_eq!(seen[1].serial, seen[0].serial + 1, "consecutive serials");
    assert_ne!(seen[0].episode, seen[1].episode, "two episodes");
}

/// B2-5 (Astra 11): two REASONS in one episode (an overflow, then a write
/// failure) are two events, each with its own reason — R14 merged them
/// under the first ("overflow", 4 keystrokes).
#[test]
fn each_reason_is_its_own_event() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let rx = gui(&core);
    note_discard(id, b"ab\r", DiscardEp::Inject(u64::MAX - 2), reason::OVERFLOW);
    note_discard(id, b"c", DiscardEp::Inject(u64::MAX - 2), reason::WRITE_FAILED);
    core.flush_undelivered_notice(id);
    let seen = broadcast_discards(&rx, id);
    let got: Vec<(u64, u64, &str)> = seen.iter().map(|e| (e.delta, e.total, e.reason.as_str())).collect();
    assert_eq!(got, [(3, 3, "overflow"), (1, 4, "write-failed")], "{seen:?}");
    assert_eq!(seen[0].episode, seen[1].episode, "one episode");
}

/// B2-5 (Neon 1 F6): a NEW held runtime's status carries no discard event
/// of the last episode (its note's segment was already cleared; R14 left
/// the event up for `DISCARD_TTL`).
#[test]
fn a_new_runtime_install_clears_the_discard_event() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    note_discard(id, b"ls\r", DiscardEp::Other, reason::UNOWNED);
    core.flush_undelivered_notice(id);
    assert!(discard(&core, id).is_some(), "premise: said");
    let plan = persist::PersistPlan {
        spawn: bootstrap::HeldSpawn { id, htok: "0123456789abcdef".into(), since: None, hashes: vec![], reap_days: 0 },
        secret: [7u8; 32],
        file: persist::PersistFile::default(),
        program: "ssh".into(),
        args: vec!["u@h".into()],
        expect_reattach: false,
        staged: persist::Staged::default(),
        rc_token: "0123456789abcdef".into(),
        reused_pending: false,
        attach_tokens: vec![],
        auth: None,
    };
    core.persist_install(id, 3, plan, 0);
    assert!(discard(&core, id).is_none(), "the event went with the episode");
    core.persist.lock().remove(&id);
    persist::PersistFile::delete(id);
}

// ─────────────── item 6: the writer never spans a cold journal open ───────────────

/// B2-6 (Astra, writer table): input to a terminal whose journal is COLD
/// (not open yet) opens it BEFORE taking the writer: paused at the open,
/// the writer is free. R14 opened it in the router, under the writer
/// (`journal_len`): a slow open blocked every producer of that terminal.
#[test]
fn a_cold_journal_is_opened_before_the_writer() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    core.journals.lock().remove(&id);
    let writer = core.sessions.lock().get(&id).map(|s| s.writer.clone()).expect("session");
    let (opening, go) = testpoint::pause_for("journal", id);
    let c = core.clone();
    let input = std::thread::spawn(move || c.write_user_input(id, b"x", "test"));
    opening.recv_timeout(WAIT).expect("the input path opens the cold journal");
    let free = writer.try_lock().is_some();
    go.send(()).expect("go");
    join_within(input, 60, "the input").expect("input");
    assert!(free, "the writer is free while the cold journal is opened");
    assert!(core.journals.lock().contains_key(&id), "and it is open after");
}
