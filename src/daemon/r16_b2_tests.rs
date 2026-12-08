//! Round 16, section B2: nested-hook held input — production-path tests.
//! Each drives the real entry points (the input path, the payload and
//! reader sends, the pump, the hook ingest, the deletion, the publication,
//! the runtime install, the VT responder) and forces its interleaving with
//! testpoint barriers, never a sleep. A negative assertion has a witness
//! that the competing worker reached the contested point. Each fails when
//! the fix it pins is reverted (the mutations are recorded in
//! `scratchpad/r16-b2.md`).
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

fn bytes(buf: &Arc<parking_lot::Mutex<Vec<u8>>>) -> Vec<u8> {
    buf.lock().clone()
}

fn text(buf: &Arc<parking_lot::Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock()).into_owned()
}

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn discard(core: &Core, id: Uuid) -> Option<crate::state::DiscardEvent> {
    core.state.lock().terminal(id).and_then(|t| t.persist.clone()).and_then(|p| p.discard)
}

fn note(core: &Core, id: Uuid) -> String {
    core.state.lock().terminal(id).and_then(|t| t.persist.clone()).map(|p| p.note).unwrap_or_default()
}

fn entry<T>(core: &Core, id: Uuid, f: impl FnOnce(&NestHook) -> T) -> Option<T> {
    core.nesthooks.lock().get(&id).map(f)
}

/// A Pulse ssh terminal (spawn 3) of its OWN destination — its side lane a
/// stand-in, so a deletion's kill or listing never reaches a network —
/// with the outer shell `OUT` hooked and the nested opener `opener`
/// witnessed: its hook injection armed at depth 1.
fn ssh_tab_with(core: &Arc<Core>, id: Uuid, opener: &str) {
    add_ssh_terminal(core, id);
    let dest = format!("u@{}", id.simple());
    core.state.lock().terminal_mut(id).expect("meta").args = vec![dest.clone()];
    persist::test_side_lane(&dest, |body: &str| match body.find("kill --id ") {
        Some(i) => (0, format!("absent {}\n", body[i + 10..].split_whitespace().next().unwrap_or(""))),
        None => (0, format!("{}\n", persist::LS_MARK)),
    });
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

/// THE GUI's Enter in win32-input-mode (`term_view` ships exactly this:
/// `win32_input::encode_key`, a key-down/up record pair, no CR).
fn enter() -> Vec<u8> {
    crate::win32_input::encode_key(egui::Key::Enter, egui::Modifiers::NONE).expect("the GUI encodes Enter in win32-input-mode")
}

/// A line typed at the GUI in win32-input-mode: its text (a Text event:
/// UTF-8) and then Enter (the record pair).
fn gui_line(t: &str) -> Vec<u8> {
    let mut v = t.as_bytes().to_vec();
    v.extend_from_slice(&enter());
    v
}

/// A PTY writer that, on the FIRST write carrying `pat`, stops at testpoint
/// `at` (a write blocked by backpressure) and then takes it — or, with
/// `prefix`, takes only its first `prefix` bytes and fails every write
/// after (a writer that accepted part of it).
struct Paused {
    id: Uuid,
    buf: Arc<parking_lot::Mutex<Vec<u8>>>,
    pat: &'static [u8],
    at: Option<&'static str>,
    prefix: Option<usize>,
    armed: bool,
    broken: bool,
}

impl std::io::Write for Paused {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.broken {
            return Err(std::io::Error::other("injected: the PTY failed after taking a prefix"));
        }
        if self.armed && has(b, self.pat) {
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

fn paused_writer(core: &Core, id: Uuid, pat: &'static [u8], at: &'static str) -> Arc<parking_lot::Mutex<Vec<u8>>> {
    let buf = Arc::new(parking_lot::Mutex::new(Vec::new()));
    install_writer(core, id, Paused { id, buf, pat, at: Some(at), prefix: None, armed: true, broken: false })
}

fn prefix_writer(core: &Core, id: Uuid, pat: &'static [u8], prefix: usize) -> Arc<parking_lot::Mutex<Vec<u8>>> {
    let buf = Arc::new(parking_lot::Mutex::new(Vec::new()));
    install_writer(core, id, Paused { id, buf, pat, at: None, prefix: Some(prefix), armed: true, broken: false })
}

/// A GUI connection: every snapshot the daemon broadcasts reaches it.
fn gui(core: &Core) -> Receiver<Arc<[u8]>> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Arc<[u8]>>(4096);
    let c = Arc::new(ClientConn { tx, attached: parking_lot::Mutex::new(Default::default()), alive: AtomicBool::new(true), sock: None, token: None, scope: SCOPE_FULL, self_session: None, proto: 15 });
    core.clients.lock().push(c);
    rx
}

/// The discard events of terminal `id` in the snapshots broadcast so far,
/// in order, each once (`None` where a snapshot carried none after one).
fn broadcast_discards(rx: &Receiver<Arc<[u8]>>, id: Uuid) -> Vec<Option<crate::state::DiscardEvent>> {
    let mut out: Vec<Option<crate::state::DiscardEvent>> = Vec::new();
    for f in std::iter::from_fn(|| rx.try_recv().ok()) {
        let Ok(D2C::Snapshot { state }) = crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(&f[..])) else { continue };
        let Some(t) = state.terminal(id) else { continue };
        let ev = t.persist.clone().and_then(|p| p.discard);
        if out.last() != Some(&ev) && !(out.is_empty() && ev.is_none()) {
            out.push(ev);
        }
    }
    out
}

/// `ssh_tab`'s injection: the payload is out and the injected shell's
/// acknowledgement is awaited with input waiting for it (`held` typed in
/// the reads, `early` after the payload).
fn awaiting_ack(core: &Arc<Core>, id: Uuid, held: &[u8], early: &[u8]) -> Arc<parking_lot::Mutex<Vec<u8>>> {
    core.test_enter_reads(id);
    let out = capture_writes(core, id);
    if !held.is_empty() {
        assert_eq!(core.write_user_input(id, held, "test").expect("input"), Delivery::Held, "premise: held in the reads");
    }
    core.test_send_payload(id);
    assert!(text(&out).contains("#pe:"), "premise: the payload went out");
    assert_eq!(entry(core, id, |e| (matches!(e.phase, Phase::AwaitInit { .. }), e.waiting)), Some((true, AckWait::Hold)), "premise: the acknowledgement is awaited, input waits");
    if !early.is_empty() {
        assert_eq!(core.write_user_input(id, early, "test").expect("input"), Delivery::Held, "premise: typed before the acknowledgement: waits");
    }
    out
}

// ─────────────── item 1: one submitted line per piece, GUI-encoded ───────────────

/// B2-1 (Astra 1a HIGH; LEAD DECISION on Astra 1): the accepted bound —
/// "at most the ONE admitted line reaches the parent of `sudo su`" — with
/// the lines typed at the GUI in win32-input-mode (Enter = a key-down/up
/// record pair, NO CR anywhere: asserted). R15 cut held input on CR/LF
/// only: all three lines were one piece, written on one verdict, and the
/// parent got every one of them. Chunkings (the hold is judged as one
/// stream, however it arrived): `one` (a frame's worth in one Input),
/// `per-event` (text, then the Enter pair), `cut` (every 7 bytes, records
/// split mid-sequence). Legs:
///   * `in-writer`: the release's write of the FIRST line blocks; the shell
///     exits and its parent's prompt is processed meanwhile (witness: the
///     tokens popped while the write was paused): at most that line — and
///     the other two never;
///   * `before`: the parent's prompt is processed first: zero lines;
///   * `stays`: control — no exit: all three, intact and in order.
#[test]
fn the_one_admitted_line_holds_for_the_gui_encoder() {
    let lines = [gui_line("echo ONE"), gui_line("echo TWO"), gui_line("echo THREE")];
    let all = lines.concat();
    assert!(!all.contains(&b'\r') && !all.contains(&b'\n'), "premise: the GUI's win32-input-mode lines carry no CR/LF");
    let chunkings: Vec<(&str, Vec<Vec<u8>>)> = vec![
        ("one", vec![all.clone()]),
        ("per-event", ["echo ONE", "echo TWO", "echo THREE"].iter().flat_map(|t| [t.as_bytes().to_vec(), enter()]).collect()),
        ("cut", all.chunks(7).map(<[u8]>::to_vec).collect()),
    ];
    let mut legs: Vec<(&str, &str, Vec<Vec<u8>>)> = Vec::new();
    for (name, chunks) in &chunkings {
        legs.push(("in-writer", name, chunks.clone()));
        legs.push(("stays", name, chunks.clone()));
    }
    legs.push(("before", "one", vec![all.clone()]));
    for (leg, chunking, chunks) in legs {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let tok = core.test_ack_token(id).expect("premise: an injection");
        core.test_enter_reads(id);
        let out = paused_writer(&core, id, b"echo ONE", "r16-held-blocked");
        for c in &chunks {
            assert_eq!(core.write_user_input(id, c, "test").expect("input"), Delivery::Held, "{leg}/{chunking}: premise: held");
        }
        core.test_send_payload(id);
        hook(&core, id, &tok, init());
        assert_eq!(entry(&core, id, |e| e.ack), Some(Some(Ack::Hooks)), "{leg}/{chunking}: premise: acknowledged");
        match leg {
            "in-writer" => {
                let (blocked, go) = testpoint::pause_for("r16-held-blocked", id);
                let c = core.clone();
                let release = std::thread::spawn(move || c.pump_nesthook());
                blocked.recv_timeout(WAIT).expect("premise: the release's first write is blocked");
                let c = core.clone();
                let exit = std::thread::spawn(move || hook(&c, id, "OUT", pre()));
                join_within(exit, 60, "the parent prompt's ingest");
                assert!(core.blocks.lock().get(&id).is_some_and(|s| s.tokens().1.is_empty()), "witness: the exit was processed while the write was blocked");
                go.send(()).expect("go");
                join_within(release, 60, "the release");
            }
            "before" => {
                hook(&core, id, "OUT", pre());
                assert!(core.blocks.lock().get(&id).is_some_and(|s| s.tokens().1.is_empty()), "premise: the exit was processed first");
                core.pump_nesthook();
            }
            _ => core.pump_nesthook(),
        }
        for _ in 0..3 {
            core.pump_nesthook();
        }
        let o = bytes(&out);
        if leg == "stays" {
            assert!(o.ends_with(&all), "{chunking}: control — every line delivered intact, in order: {:?}", String::from_utf8_lossy(&o));
            assert!(discard(&core, id).is_none(), "{chunking}: nothing discarded");
            continue;
        }
        let delivered = lines.iter().filter(|l| has(&o, l)).count();
        let bound = usize::from(leg == "in-writer");
        assert!(delivered <= bound, "{leg}/{chunking}: at most {bound} held line(s) after the parent's prompt was processed, got {delivered}: {:?}", String::from_utf8_lossy(&o));
        assert!(!has(&o, b"echo TWO") && !has(&o, b"echo THREE"), "{leg}/{chunking}: nothing after the admitted line: {:?}", String::from_utf8_lossy(&o));
        if leg == "in-writer" {
            assert!(has(&o, &lines[0]), "{chunking}: the admitted line went whole (its Enter pair included)");
        }
        let d = discard(&core, id).expect("said");
        assert_eq!(d.reason, "owner-left", "{leg}/{chunking}");
        let unsent: &[Vec<u8>] = if leg == "in-writer" { &lines[1..] } else { &lines[..] };
        assert_eq!(d.total as usize, unsent.iter().map(|l| keystrokes(l)).sum::<usize>(), "{leg}/{chunking}: exactly the lines never handed over are said");
    }
}

/// B2-1: the submission cut itself, on the GUI's records: an Enter (and its
/// key-up with it), Ctrl+Enter, Ctrl+M and Ctrl+J are submissions; other
/// keys, a lone key-up and a record cut short are not.
#[test]
fn a_win32_submission_is_cut_after_its_key_pair() {
    let e = enter();
    let mut l = b"ls".to_vec();
    l.extend_from_slice(&e);
    l.extend_from_slice(b"pwd");
    assert_eq!(submission_end(&l), Some(2 + e.len()), "the line, its Enter pair included");
    for (key, mods) in [(egui::Key::Enter, egui::Modifiers::CTRL), (egui::Key::M, egui::Modifiers::CTRL), (egui::Key::J, egui::Modifiers::CTRL)] {
        let rec = crate::win32_input::encode_key(key, mods).expect("encoded");
        assert_eq!(submission_end(&rec), Some(rec.len()), "{key:?}+{mods:?} submits");
    }
    for (key, mods) in [(egui::Key::ArrowUp, egui::Modifiers::NONE), (egui::Key::C, egui::Modifiers::CTRL), (egui::Key::Tab, egui::Modifiers::NONE)] {
        let rec = crate::win32_input::encode_key(key, mods).expect("encoded");
        assert_eq!(submission_end(&rec), None, "{key:?}+{mods:?} does not submit");
    }
    let half = e.len() / 2;
    assert_eq!(submission_end(&e[half..]), None, "the key-up alone (or a record's tail) submits nothing");
    assert_eq!(submission_end(&e[..e.len() / 2 - 1]), None, "a key-down cut short is no submission yet");
    assert_eq!(submission_end(b"a\rb"), Some(2), "a literal CR still submits");
}

// ─────────────── item 2: INIT_TIMEOUT discards what waited, then reopens ───────────────

/// B2-2 (Astra 1b HIGH; LEAD DECISION R16 — never brick the terminal):
/// INIT_TIMEOUT WITH NO ACKNOWLEDGEMENT. Input waited for the injected
/// shell's acknowledgement (typed in the reads and/or after the payload)
/// and none came (the entry aged past INIT_TIMEOUT, the ack withheld):
///   * everything that waited is DISCARDED and said (`unowned`, counted) —
///     never written, not even on a late exact `init` afterwards (no
///     retro-release: the late ack finds no entry);
///   * the injection ENDS: a keystroke typed after the notice is delivered
///     as in any terminal — `exit\r`, and Ctrl+D.
///
/// Legs: nothing held in the reads (Astra's exact case: a chunk typed after
/// the payload) and bytes held in the reads too.
#[test]
fn init_timeout_discards_what_waited_and_reopens() {
    for held in [&b""[..], &b"echo HELD\r"[..]] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let tok = core.test_ack_token(id).expect("premise: an injection");
        let out = awaiting_ack(&core, id, held, b"echo EARLY\r");
        core.test_age_payload(id, INIT_TIMEOUT);
        core.pump_nesthook();
        assert!(core.nesthooks.lock().get(&id).is_none(), "the injection ended at INIT_TIMEOUT");
        let d = discard(&core, id).expect("said");
        assert_eq!((d.total as usize, d.reason.as_str()), (keystrokes(held) + keystrokes(b"echo EARLY\r"), "unowned"), "what waited is discarded and counted");
        assert_eq!(core.write_user_input(id, b"exit\r", "test").expect("input"), Delivery::Written, "a keystroke after the notice is delivered");
        assert_eq!(core.write_user_input(id, b"\x04", "test").expect("input"), Delivery::Written, "Ctrl+D too");
        hook(&core, id, &tok, init());
        core.pump_nesthook();
        let o = bytes(&out);
        assert!(has(&o, b"exit\r") && o.ends_with(b"exit\r\x04"), "exit and Ctrl+D reached the PTY, last: {:?}", String::from_utf8_lossy(&o));
        assert!(!has(&o, b"echo EARLY") && !has(&o, b"echo HELD"), "what waited is never written, a late exact ack included: {:?}", String::from_utf8_lossy(&o));
    }
}

/// B2-2 (LEAD DECISION R16): a REAL shell that never acknowledges (a
/// csh-like shell: `cmd.exe` cannot run the reader, so no `init` and no
/// "no hooks here" note ever comes) behind an injection whose payload is
/// out. Its `exit` typed while the acknowledgement was awaited is held (and
/// then discarded); after INIT_TIMEOUT the user's `exit` reaches it and the
/// shell exits (witness: its exit is reported). The R16 draft's guard kept
/// discarding — the shell could never be left.
#[test]
fn a_shell_that_never_acknowledges_can_still_be_exited() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = crate::state::TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = vec!["/d".into(), "/k".into(), "echo R16CSH".into()];
        t.cwd = std::env::temp_dir();
    }
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    let s = crate::daemon::session::spawn(core.clone(), &meta, 80, 24, crate::daemon::serialize::Preface::default(), None, None).expect("spawn");
    let gen = s.gen;
    core.sessions.lock().insert(id, s);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
    core.test_unacked_injection(id, gen, "T1");
    assert_eq!(core.write_user_input(id, b"exit\r", "test").expect("input"), Delivery::Held, "premise: typed while the acknowledgement is awaited — held");
    core.test_age_payload(id, INIT_TIMEOUT);
    core.pump_nesthook();
    assert!(core.nesthooks.lock().get(&id).is_none(), "premise: the injection ended at INIT_TIMEOUT");
    assert_eq!(discard(&core, id).map(|d| (d.delta, d.reason)), Some((5, "unowned".to_string())), "the held `exit` was discarded and said");
    let exited = testpoint::arm_any(&["exit-reported", "exit-deferred"], id);
    assert_eq!(core.write_user_input(id, b"exit\r", "test").expect("input"), Delivery::Written, "the user's exit is written");
    exited.recv_timeout(WAIT).expect("the shell exited");
    let s = core.sessions.lock().remove(&id);
    if let Some(mut s) = s {
        let _ = s.killer.kill();
    }
}

/// B2-2 (LEAD DECISION R16, the reader-parked case): a reader whose write
/// failed part-way is QUARANTINED — nothing more is written to it, input is
/// discarded and said — and it stays so while its endpoint is open (later
/// ticks: still quarantined, witnessed). R13-R15 kept it until the endpoint
/// was known closed, which a shell that stays never is. Now the quarantine
/// is bounded (`QUARANTINE_MAX`): past it the entry ends and the user's
/// `exit` is delivered; what was typed during it never is.
#[test]
fn a_quarantined_reader_keeps_input_out_for_a_bounded_time() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    let _failed = prefix_writer(&core, id, b"__pulse_b", 10);
    core.test_send_reader(id);
    assert_eq!(entry(&core, id, |e| matches!(e.phase, Phase::Quarantined)), Some(true), "premise: the reader's write failed part-way");
    let out = capture_writes(&core, id);
    assert_eq!(core.write_user_input(id, b"echo IN\r", "test").expect("input"), Delivery::Held, "quarantined: discarded");
    core.pump_nesthook();
    core.pump_nesthook();
    assert_eq!(entry(&core, id, |e| matches!(e.phase, Phase::Quarantined)), Some(true), "witness: its endpoint is open — the quarantine holds within its bound");
    core.test_age_quarantine(id, QUARANTINE_MAX);
    core.pump_nesthook();
    assert!(core.nesthooks.lock().get(&id).is_none(), "past the bound the quarantine ends");
    assert_eq!(core.write_user_input(id, b"exit\r", "test").expect("input"), Delivery::Written, "the user's exit is delivered");
    let o = bytes(&out);
    assert!(o.ends_with(b"exit\r") && !has(&o, b"echo IN"), "{:?}", String::from_utf8_lossy(&o));
    assert_eq!(discard(&core, id).map(|d| d.reason), Some("quarantined".to_string()), "what was typed during it is said");
}

// ─────────────── item 3: the closing contract, everywhere ───────────────

/// The terminal's writer is held by the test while `producer` runs until it
/// reached `waits` (it then waits for the writer); with `delete`, the
/// deletion is started and paused right after its closing mark
/// (`end-remote-loaded`, the first point of `persist_end_remote`) — BEFORE
/// it removes the injection or the runtime (witnessed) — then the writer is
/// let go. `check` runs once the producer is done and before the deletion
/// resumes. Returns what the PTY received and the two results.
fn race<R: Send + 'static, C>(
    core: &Arc<Core>,
    id: Uuid,
    waits: &'static str,
    delete: bool,
    producer: impl FnOnce(Arc<Core>) -> R + Send + 'static,
    check: impl FnOnce(&Core) -> C,
) -> (Vec<u8>, R, C) {
    let out = capture_writes(core, id);
    let writer = core.sessions.lock().get(&id).map(|s| s.writer.clone()).expect("writer");
    let at = testpoint::arm_for(waits, id);
    let held = writer.lock();
    let c = core.clone();
    let job = std::thread::spawn(move || producer(c));
    at.recv_timeout(WAIT).unwrap_or_else(|_| panic!("premise: the producer reached {waits}"));
    let deletion = delete.then(|| {
        let (marked, resume) = testpoint::pause_for("end-remote-loaded", id);
        let c = core.clone();
        let job = std::thread::spawn(move || c.delete_terminal_inner(id));
        marked.recv_timeout(WAIT).expect("witness: the deletion marked the terminal and is paused before removing anything");
        assert!(closing(id), "premise: marked closing");
        assert!(core.sessions.lock().contains_key(&id), "witness: the session is still there");
        (job, resume)
    });
    drop(held);
    let r = join_within(job, 60, "the producer");
    let checked = check(core);
    if let Some((job, resume)) = deletion {
        resume.send(()).expect("resume the deletion");
        join_within(job, 60, "the deletion");
    }
    (bytes(&out), r, checked)
}

/// B2-3 (Neon 1 F4, Astra 1c): the READER send (`send_nesthook_reader`),
/// waiting for the writer while the deletion marks the terminal — with the
/// injection still in the map (witnessed) — types nothing. R15 never asked
/// `closing` on this path: the reader went into the deleted terminal's
/// shell. Control: typed.
#[test]
fn a_deleted_terminal_gets_no_reader() {
    for delete in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let (out, (), present) = race(&core, id, "reader-writer", delete, move |c| c.test_send_reader(id), |c| c.nesthooks.lock().contains_key(&id));
        assert!(present, "delete={delete}: witness: the injection was still in the map when the reader got the writer");
        assert_eq!(has(&out, b"__pulse_b"), !delete, "delete={delete}: {:?}", String::from_utf8_lossy(&out));
    }
}

/// B2-3 (Neon 1 F4, Astra 1c): the PAYLOAD send (`write_nesthook_payload_as`
/// through `send_nesthook_payload`), waiting for the writer while the
/// deletion marks the terminal — the reader typed, the injection still in
/// the map — writes no payload line (and not what was held). Control:
/// written.
#[test]
fn a_deleted_terminal_gets_no_payload() {
    for delete in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        core.test_enter_reads(id);
        assert_eq!(core.write_user_input(id, b"echo HELD\r", "test").expect("input"), Delivery::Held, "premise: held in the reads");
        let (out, (), present) = race(&core, id, "payload-writer", delete, move |c| c.test_send_payload(id), |c| c.nesthooks.lock().contains_key(&id));
        assert!(present, "delete={delete}: witness: the injection was still in the map when the payload got the writer");
        assert_eq!(has(&out, b"#pb:"), !delete, "delete={delete}: {:?}", String::from_utf8_lossy(&out));
        assert!(!has(&out, b"echo HELD"), "delete={delete}: held input waits for the acknowledgement either way");
    }
}

/// B2-3 (Astra 1c): INPUT while a reattach window holds input
/// (`write_user_input`'s early `persist_hold_locked` return), waiting for
/// the writer while the deletion marks the terminal — the runtime still
/// installed (witnessed): not held, not written, `NoSession`. R15 asked
/// `closing` only in the router, which that hold returns ahead of: the
/// bytes joined the hold and the producer was told `Held`. Control: held.
#[test]
fn a_deleted_terminal_takes_no_input_into_a_reattach_hold() {
    for delete in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        core.nesthooks.lock().remove(&id);
        persist::test_install_held(&core, id, 3);
        persist::test_hold_replaying(&core, id, b"", Duration::ZERO);
        let (out, delivered, (installed, held)) = race(
            &core,
            id,
            "input-writer",
            delete,
            move |c| c.write_user_input(id, b"echo EVIL\r", "test").expect("input"),
            |c| {
                let installed = c.persist.lock().contains_key(&id);
                (installed, persist::test_held(c, id))
            },
        );
        assert!(installed, "delete={delete}: witness: the runtime was still installed when the input got the writer");
        assert!(!has(&out, b"echo EVIL"), "delete={delete}: never written");
        if delete {
            assert_eq!(delivered, Delivery::NoSession, "the producer is told the terminal is gone");
            assert!(!has(&held, b"echo EVIL"), "nothing joined the hold of a terminal being deleted");
        } else {
            assert_eq!(delivered, Delivery::Held, "control: held for the reattach");
            assert!(has(&held, b"echo EVIL"), "control: in the hold");
            core.persist.lock().remove(&id);
        }
        persist::PersistFile::delete(id);
    }
}

/// B2-3 (Astra 1c): an ordinary VT REPLY (`session::respond_to_queries`,
/// the ingest's answer to a CPR) for a terminal the deletion has marked —
/// paused before it removes anything (the session still there) — is not
/// written. R15 wrote it. Control: written. (The cancelled drain's startup
/// cursor answer is the one write exempt; it is not this path.)
#[test]
fn a_deleted_terminal_gets_no_vt_reply() {
    for delete in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let out = capture_writes(&core, id);
        let (term, writer) = core.sessions.lock().get(&id).map(|s| (s.term.clone(), s.writer.clone())).expect("session");
        let deletion = delete.then(|| {
            let (marked, resume) = testpoint::pause_for("end-remote-loaded", id);
            let c = core.clone();
            let job = std::thread::spawn(move || c.delete_terminal_inner(id));
            marked.recv_timeout(WAIT).expect("witness: the deletion marked the terminal and is paused before removing anything");
            assert!(core.sessions.lock().contains_key(&id), "witness: the session is still there");
            (job, resume)
        });
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(alacritty_terminal::event::Event::PtyWrite("\x1b[5;1R".into())).expect("queued");
        crate::daemon::session::respond_to_queries(id, &rx, &term, &writer);
        let o = bytes(&out);
        if let Some((job, resume)) = deletion {
            resume.send(()).expect("resume");
            join_within(job, 60, "the deletion");
        }
        assert_eq!(has(&o, b"\x1b[5;1R"), !delete, "delete={delete}: {:?}", String::from_utf8_lossy(&o));
    }
}

// ─────────────── item 4: unknown evidence holds for the acknowledgement ───────────────

/// B2-4 (Opus A R15-1, the jump-host case): a SECOND ssh hop inside a
/// Pulse ssh terminal (`Evidence::Unknown`). Input typed in the reads and
/// between the payload and the acknowledgement is HELD (R15 discarded it,
/// even once the acknowledgement came): nothing is written before the
/// EXACT, LIVE acknowledgement — not on later ticks, not on a replayed
/// `init` (witnesses) — and then it is delivered after the payload, in
/// order, on the per-line verdict. Leg `hop-died` (control): the first
/// hop's prompt is processed before the release — discarded (owner-left).
#[test]
fn a_second_hop_holds_its_type_ahead_until_the_acknowledgement() {
    for leg in ["ack", "hop-died"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab_with(&core, id, "ssh h2");
        assert!(matches!(core.test_injection_evidence(id), Some(Evidence::Unknown)), "{leg}: premise: a second hop is unknown evidence");
        let tok = core.test_ack_token(id).expect("premise: an injection");
        core.test_enter_reads(id);
        let out = capture_writes(&core, id);
        assert_eq!(core.write_user_input(id, b"echo R\r", "test").expect("input"), Delivery::Held, "{leg}: premise: held in the reads");
        core.test_send_payload(id);
        assert!(text(&out).contains("#pe:"), "{leg}: premise: the payload went out");
        assert_eq!(entry(&core, id, |e| e.waiting), Some(AckWait::Hold), "{leg}: held for the acknowledgement (R15: discarding)");
        assert_eq!(core.write_user_input(id, b"echo TA\r", "test").expect("input"), Delivery::Held, "{leg}: typed before the acknowledgement: waits");
        core.pump_nesthook();
        core.nesthook_init_ack(id, 1, &tok, Some(3), true);
        core.pump_nesthook();
        let o = text(&out);
        assert!(!o.contains("echo R") && !o.contains("echo TA"), "{leg}: nothing written before the exact, live acknowledgement (ticks, a replayed init): {o:?}");
        assert_eq!(entry(&core, id, |e| (e.ack, e.waiting)), Some((None, AckWait::Hold)), "{leg}: witness: still waiting, unacknowledged");
        hook(&core, id, &tok, init());
        if leg == "hop-died" {
            hook(&core, id, "OUT", pre());
            assert!(core.blocks.lock().get(&id).is_some_and(|s| s.tokens().1.is_empty()), "premise: the first hop's prompt was processed first");
        }
        core.pump_nesthook();
        let o = text(&out);
        if leg == "ack" {
            let (r, ta, pe) = (o.find("echo R\r").expect("delivered"), o.find("echo TA\r").expect("delivered"), o.find("#pe:").expect("the payload"));
            assert!(pe < r && r < ta, "after the payload, in order: {o:?}");
            assert!(discard(&core, id).is_none(), "nothing discarded");
            assert_eq!(entry(&core, id, |e| e.waiting), Some(AckWait::No), "the wait ended");
        } else {
            assert!(!o.contains("echo R") && !o.contains("echo TA"), "hop-died: never typed to the first hop's shell: {o:?}");
            let d = discard(&core, id).expect("said");
            assert_eq!((d.total as usize, d.reason.as_str()), (keystrokes(b"echo R\recho TA\r"), "owner-left"), "hop-died");
        }
    }
}

// ─────────────── item 5: discard publication vs install, counting, the note ───────────────

fn plan(id: Uuid) -> persist::PersistPlan {
    persist::PersistPlan {
        spawn: bootstrap::HeldSpawn { id, htok: "0123456789abcdef".into(), since: None, hashes: vec![], reap_days: 0 },
        secret: [7u8; 32],
        file: persist::PersistFile::default(),
        program: "ssh".into(),
        args: vec![format!("u@{}", id.simple())],
        expect_reattach: false,
        staged: persist::Staged::default(),
        rc_token: "0123456789abcdef".into(),
        reused_pending: false,
        attach_tokens: vec![],
        auth: None,
    }
}

/// B2-5 (Astra 13): THE REVERSE SCHEDULE. A flush allocated the old
/// runtime's event and is paused at `discard-allocated` (holding the
/// publication slot); a NEW runtime is installed meanwhile. R15 cleared the
/// status at once, and the paused flush then published the old event into
/// the new runtime's status. Now the install waits for the publication
/// (witness: `discard-reset-waits`, reached before the install returned):
/// the event is published — every client sees it — and then cleared with
/// its runtime; the new runtime's status carries none.
///
/// Leg `before-slot`: the flush is paused BEFORE its slot (at
/// `discard-publish-enter`) — the install takes the slot first, publishes
/// what was recorded and clears it; the flush then finds nothing (R15
/// drained before the slot: it would publish the old event afterwards).
#[test]
fn an_install_never_inherits_a_paused_publication() {
    for (at, expect_first) in [("discard-allocated", "discard-reset-waits"), ("discard-publish-enter", "r16-install-returned")] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        let rx = gui(&core);
        note_discard(id, b"abc", DiscardEp::Inject(u64::MAX - 3), reason::UNOWNED);
        let (paused, publish) = testpoint::pause_for(at, id);
        let c = core.clone();
        let flush = std::thread::spawn(move || c.flush_undelivered_notice(id));
        paused.recv_timeout(WAIT).unwrap_or_else(|_| panic!("premise: the flush is paused at {at}"));
        let first = testpoint::arm_any(&["discard-reset-waits", "r16-install-returned"], id);
        let c = core.clone();
        let install = std::thread::spawn(move || {
            c.persist_install(id, 3, plan(id), 0);
            testpoint::hit_for("r16-install-returned", id);
        });
        let first = first.recv_timeout(WAIT).expect("witness: the install reached the slot (or returned)");
        publish.send(()).expect("publish");
        join_within(flush, 60, "the flush");
        join_within(install, 60, "the install");
        assert_eq!(first, expect_first, "{at}: the install is ordered against the publication");
        assert!(discard(&core, id).is_none(), "{at}: the new runtime's status carries no event of the old one");
        let seen = broadcast_discards(&rx, id);
        let delta: Vec<Option<u64>> = seen.iter().map(|e| e.as_ref().map(|e| e.delta)).collect();
        assert_eq!(delta, [Some(3), None], "{at}: said to every client, then cleared with its runtime: {seen:?}");
        core.persist.lock().remove(&id);
        persist::PersistFile::delete(id);
    }
}

/// B2-5 (Astra 13): keystrokes, counted on the production paths:
///   * a DISCARDING wait (an overflowed hold): `QZ` + the GUI's Enter
///     pair is 3 keystrokes (R15: 4 — the key-up counted); a line whose
///     Enter-down record is CUT between two chunks is counted once
///     (R15 read the cut record's tail as a dozen characters);
///   * a delayed write the PTY took 4 bytes of (`QZ` and half the Enter
///     record): ONE keystroke known undelivered — the Enter (R15 counted
///     the unsent bytes as characters) — and the hover note says the write
///     failed (R15: "could not confirm the shell").
#[test]
fn a_win32_key_pair_is_one_keystroke() {
    let e = enter();
    let mut qz = b"QZ".to_vec();
    qz.extend_from_slice(&e);
    {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let _out = awaiting_ack(&core, id, b"", b"");
        assert_eq!(core.write_user_input(id, &vec![b'a'; HOLD_CAP + 1], "test").expect("input"), Delivery::Held, "premise: the hold overflowed");
        assert_eq!(entry(&core, id, |e| e.waiting), Some(AckWait::Discard), "premise: discarding");
        let t0 = discard(&core, id).map_or(0, |d| d.total);
        assert_eq!(core.write_user_input(id, &qz, "test").expect("input"), Delivery::Held);
        assert_eq!(discard(&core, id).map(|d| d.total - t0), Some(3), "a down/up pair is one keystroke");
        let mut cut = b"ab".to_vec();
        cut.extend_from_slice(&e[..5]);
        assert_eq!(core.write_user_input(id, &cut, "test").expect("input"), Delivery::Held);
        assert_eq!(core.write_user_input(id, &e[5..], "test").expect("input"), Delivery::Held);
        assert_eq!(discard(&core, id).map(|d| d.total - t0), Some(6), "a record cut between chunks is one keystroke");
    }
    {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let tok = core.test_ack_token(id).expect("premise: an injection");
        core.test_enter_reads(id);
        let out = prefix_writer(&core, id, b"QZ", 4);
        assert_eq!(core.write_user_input(id, &qz, "test").expect("input"), Delivery::Held);
        core.test_send_payload(id);
        hook(&core, id, &tok, init());
        core.pump_nesthook();
        assert!(bytes(&out).ends_with(b"QZ\x1b["), "premise: the PTY took `QZ` and half the Enter record");
        let d = discard(&core, id).expect("said");
        assert_eq!((d.delta, d.reason.as_str()), (1, "write-failed"), "only the Enter is known undelivered");
        let n = note(&core, id);
        assert!(n.contains("writing to the terminal failed") && !n.contains("could not confirm"), "the hover note says why: {n:?}");
    }
}

/// B2-5 (Neon 2 N15-5): the publication's log line is written once the
/// publication slot is released (R15 wrote the file log under it — every
/// flush and the shared expiry of that terminal waited for the logger).
#[test]
fn the_discard_log_is_written_after_the_slot() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let slot = pub_slot(id);
    LOG_PROBE.with(|p| *p.borrow_mut() = Some(Box::new(move || if slot.is_locked() { vec!["slot"] } else { vec![] })));
    LOG_SEEN.with(|s| s.borrow_mut().clear());
    note_discard(id, b"ls\r", DiscardEp::Inject(u64::MAX - 4), reason::UNOWNED);
    core.flush_undelivered_notice(id);
    LOG_PROBE.with(|p| *p.borrow_mut() = None);
    let seen = LOG_SEEN.with(|s| s.borrow().clone());
    let line = seen.iter().find(|(m, _)| m.contains("typed keystroke(s) were not delivered")).unwrap_or_else(|| panic!("the line was logged: {seen:?}"));
    assert!(line.1.is_empty(), "logged with the slot released: {line:?}");
}

/// B2-5 (Astra lock table): the shared expiry never WAITS for a slot a
/// paused publication holds (terminal A, at `discard-allocated`): it
/// finishes (joined) and ages out terminal B's note meanwhile. R15 locked
/// every slot in turn: the shared io tick stalled behind A.
#[test]
fn discard_expiry_never_waits_for_a_busy_slot() {
    let core = test_core();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    for id in [a, b] {
        add_ssh_terminal(&core, id);
    }
    note_discard(b, b"ls\r", DiscardEp::Inject(u64::MAX - 5), reason::UNOWNED);
    core.flush_undelivered_notice(b);
    assert!(discard(&core, b).is_some(), "premise: B's event is up");
    // (Aged: from here any expiry — another test's pump included — may
    // take it; the assertion below is that THIS one is not held up.)
    core.test_age_discard(b, DISCARD_TTL);
    note_discard(a, b"x", DiscardEp::Inject(u64::MAX - 6), reason::UNOWNED);
    let (allocated, publish) = testpoint::pause_for("discard-allocated", a);
    let c = core.clone();
    let flush = std::thread::spawn(move || c.flush_undelivered_notice(a));
    allocated.recv_timeout(WAIT).expect("premise: A's publication holds its slot");
    let c = core.clone();
    let expiry = std::thread::spawn(move || c.expire_discards(Instant::now()));
    join_within(expiry, 60, "the expiry waited for A's slot");
    assert!(discard(&core, b).is_none(), "B's note aged out meanwhile");
    publish.send(()).expect("publish");
    join_within(flush, 60, "A's flush");
    assert!(discard(&core, a).is_some(), "A's event published after all");
}
