//! Round 11, section B2: held input, transport evidence, uploads and the
//! nested-hook injection — production-path tests. Each forces its
//! interleaving with testpoints (never a sleep), asserts its premise, and
//! fails when the fix it pins is reverted (the mutations are recorded in
//! `scratchpad/r11-b2.md`).
//!
//! Real processes stand in for ssh.exe: a copy of the system's `PING.EXE`
//! named `ssh.exe`, run as `ssh.exe -t <loopback address>` (a valid typed
//! ssh argv; ping runs until killed). Each test uses its own addresses and
//! kills only the children it spawned, by handle.
//!
//! A child of `persist` (registered there): the upload table is reached
//! directly where a test needs a state only a live host produces.

use super::*;
use crate::daemon::lockorder_tests::{add_journal, add_session, add_ssh_terminal, add_typed_tab, capture_writes, join_within, require_embedded_holders, test_core};
use crate::daemon::{blocks, nesthook, procinfo, testpoint, Core};

// ───────────────────────────── rig ─────────────────────────────

/// The stand-in ssh.exe (one copy under the temp dir, reused by later runs).
fn fake_ssh() -> std::path::PathBuf {
    static PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let dir = std::env::temp_dir().join("pulse-r11b2-ssh");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let exe = dir.join("ssh.exe");
        if !exe.exists() {
            let sys = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
            // (A concurrent run may have copied it meanwhile — then it is there.)
            let copied = std::fs::copy(std::path::Path::new(&sys).join("System32").join("PING.EXE"), &exe);
            assert!(copied.is_ok() || exe.exists(), "copy ping as ssh.exe: {copied:?}");
        }
        exe
    })
    .clone()
}

/// A running stand-in `ssh.exe -t <addr>` (a child of this process),
/// killed by its own handle when dropped.
pub(super) struct FakeSsh(pub(super) std::process::Child);

impl FakeSsh {
    pub(super) fn spawn(addr: &str) -> FakeSsh {
        use std::os::windows::process::CommandExt;
        let child = std::process::Command::new(fake_ssh())
            .args(["-t", addr])
            .creation_flags(crate::NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn the stand-in ssh.exe");
        FakeSsh(child)
    }

    /// End it (by its handle) and wait for it.
    pub(super) fn end(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for FakeSsh {
    fn drop(&mut self) {
        self.end();
    }
}

/// A loopback address of this test's own (`n` tells several apart).
pub(super) fn addr(id: Uuid, n: u8) -> String {
    let b = id.as_bytes();
    format!("127.{}.{}.{}", 1 + b[0] % 250, b[1], 1 + n)
}

pub(super) fn wall_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// A pwsh tab (spawn 5) whose shell is THIS process (its children are the
/// tab's subtree), with the typed episode `opener` just witnessed, the
/// nested world open and `nested` registered below the tab's own `OUT`.
///
/// R12: the sighting is stamped a second ahead of the wall clock, so every
/// stand-in spawned by the test lands inside the episode's creation window
/// however slowly it starts; the episode clock is pinned just past the
/// window's close, so the first look binds for good (no wall-clock wait).
pub(super) fn pwsh_rig(core: &Arc<Core>, id: Uuid, opener: &str, nested: &[&str]) {
    add_typed_tab(core, id, opener);
    let since = wall_ms() + 1_000;
    if let Some(c) = core.state.lock().terminal_mut(id).and_then(|t| t.nested_chain.as_mut()) {
        c.opened_ms = since;
    }
    TEST_EPISODE_NOW.lock().get_or_insert_with(HashMap::new).insert(id, since + EPISODE_SSH_AFTER_MS + 50);
    add_session(core, id, 5);
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.root_pid = Some(std::process::id());
    }
    add_journal(core, id);
    core.nested_open.lock().insert(id);
    let nested: Vec<String> = nested.iter().map(|s| s.to_string()).collect();
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), nested, true);
}

pub(super) fn text(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock()).into_owned()
}

/// The watches of a `Watched` evidence (None: another kind).
pub(super) fn watched(ev: &nesthook::Evidence) -> Option<usize> {
    match ev {
        nesthook::Evidence::Watched(_, w) => Some(w.len()),
        _ => None,
    }
}

/// An upload of spawn `gen` for the depth-1 shell `T1` of `opener`, in
/// `phase`, holding `held`, with transport evidence `pids`.
pub(super) fn put_upload(id: Uuid, gen: u64, tok: &str, opener: &str, phase: UpPhase, held: &[u8], pids: Vec<Arc<procinfo::ProcWatch>>) {
    let (program, args) = tracker::typed_ssh_argv(opener).expect("a typed ssh opener");
    let ep = Episode {
        id,
        gen,
        depth: 1,
        token: "T1".into(),
        opener: opener.into(),
        key: host_key(&program, &args),
        program,
        args,
        login_root: false,
    };
    uploads().insert(id, Upload { tok: tok.into(), ep, phase, held: held.to_vec(), started: Instant::now(), acked: 0, sent: 0, ssh_pids: pids });
}

pub(super) fn holder_note(core: &Core, id: Uuid, gen: u64, tok: &str, json: &str) {
    core.on_holder_event(id, gen, HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
        token: tok.into(),
        verb: blocks::HookVerb::Holder { verb: "hnote".into(), json: json.as_bytes().to_vec() },
        offset_in_chunk: 0,
    });
}

// ─────────────── item 1: evidence bound to the episode's own ssh ───────────────

/// B2-1 (Astra 4), pure: the episode's ssh is the one its opener spawned —
/// same arguments, not older than the episode; a background tunnel never
/// is; a shim's own ssh.exe child is one transport; two candidates, or an
/// ssh.exe that could be it but cannot be read, are ambiguous. And positive
/// evidence is ONE watched process (R10 took any of several alive).
#[test]
fn the_episode_ssh_is_the_one_its_opener_spawned() {
    let want: Vec<String> = vec!["-t".into(), "h".into()];
    let row = |pid: u32, ppid: u32, args: Option<&[&str]>, created: Option<u64>| SshRow {
        pid,
        ppid,
        argv: args.map(|a| std::iter::once("ssh.exe").chain(a.iter().copied()).map(String::from).collect()),
        created_ms: created,
    };
    let since = 100_000;
    let fg = row(10, 1, Some(&["-t", "h"]), Some(since + 50));
    let tunnel = row(11, 1, Some(&["-N", "-L", "1:x:2", "h"]), Some(since + 60));
    let old_same = row(12, 1, Some(&["-t", "h"]), Some(since - 60_000));
    let new_same = row(13, 1, Some(&["-t", "h"]), Some(since + 70));
    let unreadable = row(14, 1, None, Some(since + 80));
    let unreadable_old = row(15, 1, None, Some(since - 60_000));
    let shim_child = row(16, 10, Some(&["-t", "h"]), Some(since + 55));
    for (rows, pick) in [
        (vec![fg.clone()], SshPick::One(10, since + 50)),
        (vec![tunnel.clone()], SshPick::Pending),
        (vec![fg.clone(), tunnel.clone()], SshPick::One(10, since + 50)),
        (vec![fg.clone(), old_same], SshPick::One(10, since + 50)),
        (vec![fg.clone(), new_same], SshPick::Ambiguous),
        (vec![fg.clone(), unreadable], SshPick::Ambiguous),
        (vec![fg.clone(), unreadable_old], SshPick::One(10, since + 50)),
        (vec![fg.clone(), shim_child], SshPick::One(10, since + 50)),
        (vec![], SshPick::Pending),
    ] {
        assert_eq!(pick_episode_ssh(&rows, &want, since), pick, "{rows:?}");
    }
    let me = || Arc::new(procinfo::ProcWatch::new(std::process::id()));
    assert!(transport_proven(&[me()]), "one watched process, running");
    assert!(!transport_proven(&[me(), me()]), "several are not attributable to one hop");
    assert!(!transport_proven(&[]), "none is no evidence");
}

/// B2-1 (Astra 4): a tab with a background ssh tunnel AND a foreground
/// typed ssh. The injection's evidence binds the foreground's OWN process
/// (not at arm time — when the reader is due); once that one ends, the
/// still-running tunnel vouches for nothing: what the user typed for the
/// remote shell is discarded (R10 watched every ssh.exe below the shell and
/// took any alive — it typed the bytes into local pwsh). Control: the
/// foreground ssh still runs — delivered.
#[test]
fn a_background_tunnel_never_vouches_for_an_ended_foreground_ssh() {
    for fg_alive in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        let _tunnel = FakeSsh::spawn(&addr(id, 9));
        let opener = format!("ssh -t {}", addr(id, 1));
        pwsh_rig(&core, id, &opener, &[]);
        let mut fg = FakeSsh::spawn(&addr(id, 1));
        core.arm_nesthook(id, &opener);
        let ev = core.test_injection_evidence(id).expect("premise: armed");
        assert_eq!(watched(&ev), Some(0), "premise: nothing bound at arm time");
        core.test_resolve_evidence(id);
        let ev = core.test_injection_evidence(id).expect("premise: armed");
        assert_eq!(watched(&ev), Some(1), "the foreground's own ssh is bound ({ev:?})");
        core.test_enter_reads(id);
        let written = capture_writes(&core, id);
        let d = core.write_user_input(id, b"rm -rf build\r", "test").expect("input");
        assert_eq!(d, nesthook::Delivery::Held, "premise: held in the injection's reads");
        if !fg_alive {
            fg.end();
        }
        core.cancel_nesthook(id, "test stand-down");
        assert_eq!(text(&written).contains("rm -rf build"), fg_alive, "fg_alive={fg_alive}: only the hop's own ssh vouches");
    }
}

/// B2-1 (Astra 4): a second ssh.exe with the SAME arguments, started since
/// the episode opened (a background job, a second window's copy): which one
/// is the hop's is ambiguous — the evidence is Unknown and nothing held is
/// released, even with both running (R10 accepted either).
#[test]
fn a_second_ssh_with_the_same_arguments_makes_the_evidence_unknown() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = format!("ssh -t {}", addr(id, 1));
    pwsh_rig(&core, id, &opener, &[]);
    let _fg = FakeSsh::spawn(&addr(id, 1));
    let _twin = FakeSsh::spawn(&addr(id, 1));
    core.arm_nesthook(id, &opener);
    core.test_resolve_evidence(id);
    let ev = core.test_injection_evidence(id).expect("premise: armed");
    assert!(matches!(ev, nesthook::Evidence::Unknown), "ambiguous attribution is no evidence: {ev:?}");
    core.test_enter_reads(id);
    let written = capture_writes(&core, id);
    assert_eq!(core.write_user_input(id, b"rm -rf build\r", "test").expect("input"), nesthook::Delivery::Held, "premise: held");
    core.cancel_nesthook(id, "test stand-down");
    assert!(!text(&written).contains("rm -rf build"), "discarded");
}

/// B2-1 (Astra 4): the typed lane's other evidence takers bind the same
/// way — the typed runtime's transport (`typed_transport_evidence`), an
/// upload's (`inband_start`) and a late payload's guard (`payload_guard`):
/// with the foreground ssh ended and a background tunnel running, none of
/// them proves the transport (R10: all three took any ssh.exe alive).
/// Control: the foreground still runs.
#[test]
fn every_evidence_taker_binds_the_episode_ssh() {
    for fg_alive in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        let _tunnel = FakeSsh::spawn(&addr(id, 9));
        let opener = format!("ssh -t {}", addr(id, 1));
        let args: Vec<String> = vec!["-t".into(), addr(id, 1)];
        require_embedded_holders(&args);
        pwsh_rig(&core, id, &opener, &["T1"]);
        consent_set(&host_key("ssh", &args), true);
        let mut fg = FakeSsh::spawn(&addr(id, 1));
        // The typed runtime's transport.
        let ev = core.typed_transport_evidence(id, 5);
        assert_eq!(watched(&ev), Some(1), "premise: the foreground's own ssh");
        // The upload's.
        let ep = core.typed_episode(id, 1).expect("premise: the typed episode is in front");
        core.inband_start(ep);
        let tok = test_upload_tok(id).expect("premise: the upload started");
        test_hold_input(id, b"rm -rf build\r");
        if !fg_alive {
            fg.end();
        }
        assert_eq!(ev.proves(Some(5)), fg_alive, "fg_alive={fg_alive}: the typed transport");
        assert_eq!(core.test_send_guarded_payload(id, &opener, b""), fg_alive, "fg_alive={fg_alive}: a late payload's guard");
        // The upload's end, as its timer ends it.
        core.inband_finish(id, &tok, "the upload took too long", true, true);
        let last = test_last_finish(id).expect("premise: the upload ended here");
        assert_eq!(last.1, 13, "premise: it ended holding the bytes");
        assert_eq!(last.2, fg_alive, "fg_alive={fg_alive}: the upload's held input");
        core.remove_nesthook(id, None);
    }
}

/// B2-1 (Astra 4): `Evidence::Spawn` — a `sudo su` in a Pulse ssh tab — and
/// an enclosing hop's ssh — a `sudo su` inside a typed ssh — say nothing
/// about the nested shell itself: its exit leaves both running. They vouch
/// only for the bytes that follow the injection's OWN payload (the shell
/// then parked in its reads); a stand-down discards (R10 released on the
/// spawn alone). Control: right after the payload — delivered.
#[test]
fn an_enclosing_transport_vouches_only_after_the_injections_own_payload() {
    for (kind, after_payload) in [("spawn", false), ("spawn", true), ("enclosing", false), ("enclosing", true)] {
        let core = test_core();
        let id = Uuid::new_v4();
        let _fg;
        if kind == "spawn" {
            add_ssh_terminal(&core, id);
            add_session(&core, id, 3);
            add_journal(&core, id);
            core.nested_open.lock().insert(id);
            core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec![], true);
            core.arm_nesthook(id, "sudo su");
            let ev = core.test_injection_evidence(id).expect("premise: armed");
            assert!(matches!(ev, nesthook::Evidence::Spawn(3)), "premise: {ev:?}");
        } else {
            let opener = format!("ssh -t {}", addr(id, 1));
            pwsh_rig(&core, id, &opener, &["T1"]);
            _fg = FakeSsh::spawn(&addr(id, 1));
            core.track_hook_exec(id, 0, 0, "sudo su", None, blocks::HookScope::Nested { depth: 1 });
            core.test_resolve_evidence(id);
            let ev = core.test_injection_evidence(id).expect("premise: armed at depth 2");
            assert_eq!(watched(&ev), Some(1), "premise: the enclosing hop's own ssh, running ({ev:?})");
        }
        core.test_enter_reads(id);
        let written = capture_writes(&core, id);
        assert_eq!(core.write_user_input(id, b"rm -rf build\r", "test").expect("input"), nesthook::Delivery::Held, "premise: held");
        if after_payload {
            // R12: the payload alone is not enough — the injected shell's
            // own acknowledgement (its `init`) releases the bytes.
            core.test_send_payload(id);
            // R13: its EXACT, LIVE acknowledgement (its token, its depth).
            core.test_ack_init(id);
            core.test_release_acknowledged(id);
        } else {
            core.cancel_nesthook(id, "test stand-down");
        }
        assert_eq!(text(&written).contains("rm -rf build"), after_payload, "{kind}, after_payload={after_payload}");
    }
}

/// B2-1 (Astra 4): a persist release whose write (or flush) fails is never
/// counted as delivered (R10 ignored both results and logged "delivered").
/// Control: a writer that takes the bytes.
#[test]
fn a_failed_release_write_is_never_counted_as_delivered() {
    struct FailAll;
    impl std::io::Write for FailAll {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("injected: the PTY is gone"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("injected: the PTY is gone"))
        }
    }
    for fail in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 7);
        test_install_held(&core, id, 7);
        test_hold_replaying(&core, id, b"ls\r", Duration::ZERO);
        let out = if fail {
            if let Some(s) = core.sessions.lock().get_mut(&id) {
                s.writer = Arc::new(Mutex::new(Box::new(FailAll)));
            }
            None
        } else {
            Some(capture_writes(&core, id))
        };
        core.persist_end_replay(id, test_epoch(&core, id), "complete");
        let written = TEST_RELEASE_WRITTEN.lock().as_ref().and_then(|m| m.get(&id).copied());
        assert_eq!(written, Some(!fail), "fail={fail}: the release reports its write's outcome");
        if let Some(out) = out {
            assert_eq!(text(&out), "ls\r", "control: delivered");
        }
        PersistFile::delete(id);
    }
}

/// B2-1 (Astra 4): an upload reply's proof that its shell is in front
/// EXPIRES when the writer had to be waited for — someone else wrote to the
/// tty since the reply was read. With no process evidence (a WSL-like tab)
/// the held input is then discarded (R10 carried `proven` through any
/// wait). Control: the writer free — delivered on the reply's proof.
#[test]
fn an_upload_reply_proves_nothing_after_a_writer_wait() {
    for contended in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 7);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
        let tok = "dddddddddddddddd";
        put_upload(id, 7, tok, "ssh u@h", UpPhase::Sending("x86_64"), b"rm -rf build\r", Vec::new());
        let out = capture_writes(&core, id);
        let writer = core.sessions.lock().get(&id).map(|s| s.writer.clone()).expect("writer");
        let (at, go) = testpoint::pause_for("finish-writer-contended", id);
        let w = contended.then(|| writer.lock());
        let c2 = core.clone();
        let job = std::thread::spawn(move || holder_note(&c2, id, 7, "dddddddddddddddd", r#"{"kind":"up","text":"bad"}"#));
        if contended {
            at.recv_timeout(Duration::from_secs(10)).expect("premise: the reply's finish waits for the writer");
            drop(w);
            go.send(()).expect("go");
        }
        join_within(job, 10, "the reply's finish");
        let last = test_last_finish(id).expect("premise: the reply ended the upload");
        assert_eq!((last.0, last.1), (UpOwner::Owns, 13), "premise: its shell in front, holding the bytes");
        assert_eq!(last.2, !contended, "contended={contended}: the proof stands only without a writer wait");
        assert_eq!(text(&out).contains("rm -rf build"), !contended);
    }
}

// ─────────────── item 2: a stale step ends its callback ───────────────

/// A typed pwsh tab for an upload: `T1` in front at depth 1, consent given.
pub(super) fn upload_tab(core: &Arc<Core>, id: Uuid) -> String {
    let opener = format!("ssh -t {}", addr(id, 1));
    let args: Vec<String> = vec!["-t".into(), addr(id, 1)];
    require_embedded_holders(&args);
    pwsh_rig(core, id, &opener, &["T1"]);
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.root_pid = None; // no process evidence: not what these test
    }
    consent_set(&host_key("ssh", &args), true);
    opener
}

/// B2-2 (Astra 6): the platform reply of an upload that ENDED meanwhile (a
/// timeout, a cancellation — between the note's check and its step) arms
/// nothing and leaves the injection in flight alone (R10 fell through to
/// the arm: it removed a successor's injection — releasing what it held —
/// and installed a reader no streamer feeds).
#[test]
fn a_stale_platform_reply_arms_nothing_and_leaves_the_successor() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = upload_tab(&core, id);
    let tok = "eeeeeeeeeeeeeeee";
    put_upload(id, 5, tok, &opener, UpPhase::Arch, b"", Vec::new());
    core.test_injection_holding(id, 1, b"succ\r");
    let (serial, _) = core.test_injection(id).expect("premise: a successor in flight");
    let written = capture_writes(&core, id);
    let (at, go) = testpoint::pause_for("note-checked", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || holder_note(&c2, id, 5, "eeeeeeeeeeeeeeee", r#"{"kind":"arch","text":"Linux x86_64|tools|uid1000"}"#));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the reply was checked against its upload");
    test_end_upload(id);
    go.send(()).expect("go");
    join_within(job, 10, "the reply");
    assert_eq!(core.test_injection(id), Some((serial, b"succ\r".to_vec())), "the successor and what it holds stay");
    assert!(!core.test_injection_is_step(id), "no install step armed");
    assert!(written.lock().is_empty(), "nothing typed");
    assert!(
        !testpoint::trace_for(id).contains(&"step-arming"),
        "the callback ENDED at its own check — it never went on to arm (the installation's re-check is a second line, not the first)"
    );
}

/// B2-2 (Astra 6): an install step whose upload ends AFTER the callback's
/// own check, before its installation, never supersedes the injection in
/// flight (the check is repeated before anything is removed).
#[test]
fn a_step_whose_upload_ended_before_installation_supersedes_nothing() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = upload_tab(&core, id);
    put_upload(id, 5, "ffffffffffffffff", &opener, UpPhase::Arch, b"", Vec::new());
    core.test_injection_holding(id, 1, b"succ\r");
    let (serial, _) = core.test_injection(id).expect("premise: a successor in flight");
    let (at, go) = testpoint::pause_for("step-arming", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.inband_inject(id, 1, "true", "T1".into()));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the step passed its callback's check");
    test_end_upload(id);
    go.send(()).expect("go");
    join_within(job, 10, "the step");
    assert_eq!(core.test_injection(id), Some((serial, b"succ\r".to_vec())), "the successor and what it holds stay");
}

/// B2-2 (Astra 6): the step's upload ends while the slot is empty, between
/// the supersede and the insert: it is not installed (compared in the
/// insert's own hold).
#[test]
fn a_step_whose_upload_ended_at_the_insert_is_not_installed() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = upload_tab(&core, id);
    put_upload(id, 5, "gggggggggggggggg", &opener, UpPhase::Arch, b"", Vec::new());
    let (at, go) = testpoint::pause_for("install-vacated", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.inband_inject(id, 1, "true", "T1".into()));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the slot was vacated for the step");
    test_end_upload(id);
    go.send(()).expect("go");
    join_within(job, 10, "the step");
    assert!(core.test_injection(id).is_none(), "nothing installed for an ended upload");
}

/// B2-2 (Astra 6): an installed step whose upload ended before its reader
/// was due types nothing (checked under the writer, right before).
#[test]
fn a_step_whose_upload_ended_types_no_reader() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = upload_tab(&core, id);
    put_upload(id, 5, "hhhhhhhhhhhhhhhh", &opener, UpPhase::Arch, b"", Vec::new());
    core.inband_inject(id, 1, "true", "T1".into());
    assert!(core.test_injection_is_step(id), "premise: the step is armed");
    test_end_upload(id);
    let written = capture_writes(&core, id);
    core.test_send_reader(id);
    assert!(written.lock().is_empty(), "nothing typed: {:?}", text(&written));
    assert!(core.test_injection(id).is_none(), "the stale step is gone");
}

/// B2-2 (Astra 6): a step whose reader is already typed (the shell parked
/// in its reads) and whose upload MOVED ON meanwhile gets an empty body —
/// the reads are released, the step's script never runs (it would start a
/// reader no streamer feeds).
#[test]
fn a_step_whose_upload_moved_on_gets_an_empty_payload() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = upload_tab(&core, id);
    let tok = "iiiiiiiiiiiiiiii";
    put_upload(id, 5, tok, &opener, UpPhase::Arch, b"", Vec::new());
    let script = bootstrap::inband_arch_script(tok);
    core.inband_inject(id, 1, &script, "T1".into());
    assert!(core.test_injection_is_step(id), "premise: the step is armed");
    core.test_enter_reads(id);
    if let Some(u) = uploads().get_mut(&id) {
        u.phase = UpPhase::Ready("x86_64");
    }
    let written = capture_writes(&core, id);
    core.test_send_payload(id);
    let out = text(&written);
    let step_line = bootstrap::nested_payload_for("T1", &script).expect("payload").payload_lines()[0].clone();
    assert!(out.contains(&bootstrap::nested_injection_with("").payload_lines()[2]), "premise: the reads were answered: {out:?}");
    assert!(!out.contains(&step_line), "the moved-on step's script was not typed");
    assert!(core.test_injection(id).is_none(), "the step is gone");
    test_end_upload(id);
}

/// R10-4 (Neon 1): an installation that gives up (eight re-arms raced it)
/// reports it — the upload step was never armed, so the upload (and its
/// input hold) ends NOW (R10 returned true: stranded to the 150 s timeout).
#[test]
fn an_installation_that_gives_up_ends_its_upload() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = upload_tab(&core, id);
    put_upload(id, 5, "jjjjjjjjjjjjjjjj", &opener, UpPhase::Arch, b"", Vec::new());
    let (mut at, mut go) = testpoint::pause_for("install-vacated", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.inband_inject(id, 1, "true", "T1".into()));
    for i in 0..8 {
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the slot was vacated");
        core.test_squat(id);
        let next = (i < 7).then(|| testpoint::pause_for("install-vacated", id));
        go.send(()).expect("go");
        if let Some((a, g)) = next {
            at = a;
            go = g;
        }
    }
    join_within(job, 10, "the step");
    assert!(!core.test_injection_is_step(id), "premise: the step never went in");
    assert!(!test_upload_present(id), "the upload ended with its unarmed step");
    core.remove_nesthook(id, None);
}

// ─────────────── item 3: a repeated identical crossing hop ───────────────

/// B2-3 (Neon 2 N10-4): `ssh dev` typed inside `ssh dev` (pwsh) is a SECOND
/// crossing hop — the chain collapses it into one, so the depth-2
/// injection cannot account for its hops: Unknown (R10 found one crossing
/// and watched hop #1's ssh for hop #2). Control: `sudo su` inside — the
/// chain accounts for both depths: Watched (hop #1's ssh, enclosing).
#[test]
fn a_repeated_identical_crossing_hop_has_no_evidence() {
    for (inner, watched_kind) in [("same", false), ("sudo su", true)] {
        let core = test_core();
        let id = Uuid::new_v4();
        let opener = format!("ssh -t {}", addr(id, 1));
        pwsh_rig(&core, id, &opener, &["T1"]);
        let cmd = if inner == "same" { opener.clone() } else { inner.to_string() };
        core.track_hook_exec(id, 0, 0, &cmd, None, blocks::HookScope::Nested { depth: 1 });
        let depth = core.blocks.lock().get(&id).map_or(0, |s| s.nested_depth());
        assert_eq!(depth, 2, "premise ({inner}): armed at depth 2");
        let ev = core.test_injection_evidence(id).expect("premise: armed");
        assert_eq!(matches!(ev, nesthook::Evidence::Watched(..)), watched_kind, "{inner}: {ev:?}");
        assert_eq!(matches!(ev, nesthook::Evidence::Unknown), !watched_kind, "{inner}: {ev:?}");
    }
}

/// B2-3, pure: an injection's hops — depth 1 its own opener; deeper, the
/// chain only when it accounts for every depth.
#[test]
fn injection_hops_account_for_every_depth() {
    use nesthook::injection_hops;
    let c = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(injection_hops(&c(&["ssh a", "sudo su", "ssh b"]), 1, "ssh a"), Some(c(&["ssh a"])), "a re-witnessed opener's stale hops are not its");
    assert_eq!(injection_hops(&c(&["ssh a", "sudo su"]), 2, "sudo su"), Some(c(&["ssh a", "sudo su"])));
    assert_eq!(injection_hops(&c(&["ssh a"]), 2, "ssh a"), None, "a collapsed repeat");
    assert_eq!(injection_hops(&c(&["ssh a", "sudo su"]), 3, "sudo su"), None, "a collapsed retry");
    assert_eq!(injection_hops(&c(&["ssh a", "sudo su"]), 2, "su - x"), None, "not this opener");
    assert_eq!(injection_hops(&c(&[]), 0, "x"), None);
}

// ─────────────── item 4: no disk under the writer ───────────────

/// B2-4 (Astra lock row): a guarded send judges consent under the
/// terminal's writer from MEMORY: a consent change whose disk write is in
/// progress (held at the save) neither blocks the send nor hides the new
/// verdict (R10 read through `consent_get` — a disk read on first use, and
/// a wait on `CONSENT`, held across the write).
#[test]
fn a_guarded_send_never_waits_on_the_consent_disk_write() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = upload_tab(&core, id);
    let args: Vec<String> = vec!["-t".into(), addr(id, 1)];
    let key = host_key("ssh", &args);
    assert!(core.test_send_guarded_payload(id, &opener, b""), "premise: consent given — the payload is typed");
    core.remove_nesthook(id, None);
    let (at, go) = testpoint::pause_for("consent-saving", consent_tp(&key));
    let k2 = key.clone();
    let saver = std::thread::spawn(move || consent_set(&k2, false));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the consent change is at its disk write");
    let c2 = core.clone();
    let o2 = opener.clone();
    let send = std::thread::spawn(move || c2.test_send_guarded_payload(id, &o2, b""));
    let typed = join_within(send, 10, "the guarded send waited on the consent disk write");
    go.send(()).expect("go");
    join_within(saver, 10, "the consent save");
    assert!(!typed, "the withdrawn consent is seen from memory");
    assert_eq!(consent_cached(&key), Some(false));
}
