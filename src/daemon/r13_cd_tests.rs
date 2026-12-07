//! Round 13, section CD: lifecycle, reconnect and history, through the
//! production paths. A child of `lockorder_tests`, whose fixtures it shares
//! (the core, sessions over real pseudoconsoles, held-runtime fixtures).
//! Every interleaving is forced with a testpoint barrier; every wait is
//! bounded and waits for an EVENT, never a sleep standing in for one.

use super::*;
use std::io::Write as _;
use std::sync::mpsc::Receiver;

const T: Duration = Duration::from_secs(20);

/// A Dead local terminal whose every spawn is `cmd.exe /d <args>`.
fn cmd_terminal(core: &Core, id: Uuid, args: &[&str]) {
    add_ssh_terminal(core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = std::iter::once("/d").chain(args.iter().copied()).map(String::from).collect();
        t.status = TermStatus::Dead;
        t.cwd = std::env::temp_dir();
    }
}

/// End the spawn running now (by its own process handle) and wait until
/// its exit was finalized.
fn end_running(core: &Arc<Core>, id: Uuid) {
    let killer = core.sessions.lock().get(&id).map(|s| s.killer.clone_killer());
    if let Some(mut k) = killer {
        let done = testpoint::arm_for("on-exit-done", id);
        core.mark_expected_exit(id);
        let _ = k.kill();
        done.recv_timeout(T).expect("the killed spawn's exit was finalized");
    }
}

/// A GUI client of protocol `proto`, attached to `id`, with its queue.
fn attached_client(core: &Core, id: Uuid, proto: u32) -> (Arc<ClientConn>, Receiver<Arc<[u8]>>) {
    let (tx, rx) = sync_channel::<Arc<[u8]>>(4096);
    let c = Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::from([id])), alive: AtomicBool::new(true), sock: None, token: None, scope: SCOPE_FULL, self_session: None, proto });
    core.clients.lock().push(c.clone());
    (c, rx)
}

fn decode(f: &[u8]) -> Option<D2C> {
    crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(f)).ok()
}

/// Wait (bounded) for a frame that `pick` accepts.
fn wait_frame(rx: &Receiver<Arc<[u8]>>, what: &str, mut pick: impl FnMut(&D2C) -> bool) {
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let f = rx.recv_timeout(left).unwrap_or_else(|_| panic!("{what}"));
        if decode(&f).is_some_and(|m| pick(&m)) {
            return;
        }
    }
}

/// The frames of terminal `id` already in `rx` (drained), by kind.
fn frames_of(rx: &Receiver<Arc<[u8]>>, id: Uuid) -> Vec<String> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|f| decode(&f))
        .filter_map(|m| match m {
            D2C::Output { id: x, .. } if x == id => Some("Output".to_string()),
            D2C::Reset { id: x, .. } if x == id => Some("Reset".to_string()),
            D2C::Replay { id: x, .. } if x == id => Some("Replay".to_string()),
            D2C::StreamPos { id: x, .. } if x == id => Some("StreamPos".to_string()),
            D2C::Blocks { id: x, .. } if x == id => Some("Blocks".to_string()),
            _ => None,
        })
        .collect()
}

// ─────────────── CD-1: a client's own Detach during a suspension ───────────────

/// CD-1 (Astra 12a): a reconnect attempt's launch suspends the GUIs
/// subscribed to its terminal (their grids are stale until the resync). Two
/// of them — a legacy one (proto 11, re-subscribed by the daemon's resync)
/// and a modern one (re-attaches itself on Reset) — send `Detach` while the
/// launch is paused at `launch-spawned`. A third, legacy GUI stays.
///
/// - Leg `revoked`: the reservation is revoked and the launch gives its
///   spawn up; its suspension rolls back. Then a user Restore.
/// - Leg `published`: the launch publishes and resyncs its suspended GUIs.
///
/// Either way the GUIs that detached are never subscribed again and
/// receive nothing more of the terminal — no Reset, no Replay, no block
/// sync and none of its output — while the GUI that stayed is given back
/// and receives the restored terminal's output. R12 re-inserted every
/// suspended client (`Suspension`'s rollback, and the legacy resync): the
/// detached GUIs were subscribed again behind their back.
#[test]
fn a_client_that_detached_during_a_launch_is_never_given_back() {
    for revoked in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        cmd_terminal(&core, id, &["/k", "echo R13MARK"]);
        add_journal(&core, id);
        let (stay, srx) = attached_client(&core, id, 11);
        let (gone_legacy, glrx) = attached_client(&core, id, 11);
        let (gone_modern, gmrx) = attached_client(&core, id, crate::protocol::PROTO);
        let rung = reconnect::test_watch(&core, id);
        let (spawned, go) = testpoint::pause_for("launch-spawned", id);
        let c2 = core.clone();
        let launch = std::thread::spawn(move || c2.launch_with(id, Some(rung), true));
        spawned.recv_timeout(T).expect("premise: the attempt's process exists, not yet published");
        assert!(
            !stay.attached.lock().contains(&id) && !gone_legacy.attached.lock().contains(&id) && !gone_modern.attached.lock().contains(&id),
            "leg revoked={revoked}: premise: the launch suspended every attached GUI"
        );
        // Whatever reached them before they left is theirs; from the Detach
        // on, nothing of this terminal may.
        let _ = frames_of(&glrx, id);
        let _ = frames_of(&gmrx, id);
        core.handle_message(&gone_legacy, C2D::Detach { id });
        core.handle_message(&gone_modern, C2D::Detach { id });
        if revoked {
            assert!(core.cancel_reconnect(id), "premise: the reservation is revoked");
        }
        go.send(()).expect("go");
        let outcome = join_within(launch, 20, "the launch");
        if revoked {
            assert_eq!(outcome, LaunchOutcome::NotLaunched, "premise: the revoked launch gave its spawn up");
            assert!(stay.attached.lock().contains(&id), "the GUI that stayed is subscribed again");
            // A user Restore (the GUI that stayed is suspended and resynced
            // again; the detached ones are not the launch's to touch).
            assert_eq!(core.launch_with(id, None, true), LaunchOutcome::Spawned, "the restore spawned");
        } else {
            assert_eq!(outcome, LaunchOutcome::Spawned, "premise: the attempt was published");
        }
        assert!(!gone_legacy.attached.lock().contains(&id), "leg revoked={revoked}: the legacy GUI that detached is not subscribed again");
        assert!(!gone_modern.attached.lock().contains(&id), "leg revoked={revoked}: the modern GUI that detached is not subscribed again");
        // The GUI that stayed follows the terminal: its resync, then the
        // output typed into the running spawn. Every client's frames of
        // the terminal are enqueued in one fan-out, so once it has the
        // output, a detached GUI that was given back would have it too.
        wait_frame(&srx, "the GUI that stayed is resynced onto the terminal", |m| matches!(m, D2C::Replay { id: x, .. } if *x == id));
        let writer = core.sessions.lock().get(&id).map(|s| s.writer.clone()).expect("writer");
        {
            let mut w = writer.lock();
            w.write_all(b"echo R13AFTER\r").expect("type");
            let _ = w.flush();
        }
        wait_frame(&srx, "the GUI that stayed receives the terminal's output", |m| {
            matches!(m, D2C::Output { id: x, bytes } if *x == id && bytes.windows(8).any(|w| w == b"R13AFTER"))
        });
        assert_eq!(frames_of(&glrx, id), Vec::<String>::new(), "leg revoked={revoked}: nothing of the terminal reaches the legacy GUI after its Detach");
        assert_eq!(frames_of(&gmrx, id), Vec::<String>::new(), "leg revoked={revoked}: nothing of the terminal reaches the modern GUI after its Detach");
        end_running(&core, id);
    }
}

// ─────────────── CD-2: a marked restore of an R10 two-open sidecar ───────────────

/// CD-2 (Astra 12b): an R10-era sidecar carries TWO open records (`claude`
/// at 2, then `vim` at 6) and the checkpoint's CLI key names `claude`'s. A
/// daemon restart loads it (from disk, through the reattach's own preload)
/// and the holder reports a MARKED reattach of the same instance (no
/// history is adopted). The restore leaves one command in front: `claude`
/// ends where `vim` began (exit unknown, no counter), `vim` is `open`, the
/// CLI key of the record it closed is gone — and the repair is on disk.
/// R12's marked restore picked the newest open record and left `claude`
/// open for good (only a history adoption normalized).
#[test]
fn a_marked_restore_leaves_one_command_in_front_and_persists_it() {
    let core = test_core();
    let id = Uuid::new_v4();
    // A real R10-era sidecar: two open records.
    let sh = blocks::shell_id("TOKOLD");
    let mut st = blocks::BlockStore::empty();
    st.open_block_from(sh, "claude".into(), 2, 1);
    st.open_block_from(sh, "vim".into(), 6, 1);
    let mut recs = st.recs.clone();
    recs[0].end_off = None;
    recs[0].ended_ms = None;
    recs[0].exit = None;
    let claude_key = (recs[0].epoch, recs[0].start_off);
    let side = serde_json::json!({ "epoch": st.epoch, "base": 0, "recs": recs, "opened": [] });
    std::fs::create_dir_all(crate::state::journals_dir()).expect("dir");
    std::fs::write(crate::state::journals_dir().join(format!("{id}.blocks.json")), serde_json::to_vec(&side).expect("json")).expect("sidecar");
    let opens = |s: &blocks::BlockStore| s.recs.iter().filter(|r| r.end_off.is_none()).count();
    assert_eq!(opens(&blocks::BlockStore::load(id)), 2, "premise: the R10 sidecar holds two open records");
    // The held terminal after a daemon restart: no store loaded yet, the
    // checkpoint names instance i1 and the CLI key of `claude`'s record;
    // the splice point (the launch offset, 10) keeps both records.
    add_ssh_terminal(&core, id);
    add_session(&core, id, 6);
    let j = add_journal(&core, id);
    let _ = j.lock().append(&[b'x'; 33]);
    persist::test_install_held(&core, id, 6);
    persist::test_set_launch_off(&core, id, 10);
    persist::test_edit_file(&core, id, |f| {
        f.inst = "i1".into();
        f.outer_token = "TOKOLD".into();
        f.cli_block = Some(claude_key);
    });
    persist::test_expect_reattach(&core, id);
    assert!(!core.blocks.lock().contains_key(&id), "premise: the store is loaded by the reattach itself");
    // A MARKED reattach: the holder found the mark (`since_found`).
    let json = br#"{"v":2,"created":false,"pid":1,"inst":"i1","since_found":true,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
    core.on_holder_event(id, 6, persist::HolderAt { abs: 40, alt: false }, &blocks::BlockEvent {
        token: persist::test_htok(&core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    });
    assert_eq!(persist::test_attached(&core, id), Some(false), "premise: the reattach was processed");
    assert!(!core.persist_history_hook(id), "premise: a marked reattach adopts no history");
    let (recs, open) = {
        let map = core.blocks.lock();
        let s = map.get(&id).expect("store");
        (s.recs.clone(), s.open)
    };
    assert_eq!(recs.iter().map(|r| r.cmd.as_str()).collect::<Vec<_>>(), vec!["claude", "vim"], "premise: the splice kept both records");
    assert_eq!(recs.iter().filter(|r| r.end_off.is_none()).count(), 1, "one command runs in front");
    assert_eq!((recs[0].end_off, recs[0].exit, recs[0].n), (Some(6), None, 0), "the older command ended where the next began — nothing invented");
    assert_eq!((recs[1].end_off, open), (None, Some(1)), "the newer one is the one in front");
    assert_eq!(core.cli_blocks.lock().get(&id), None, "the CLI key of the record the restore closed is gone");
    let disk = blocks::BlockStore::load(id);
    assert_eq!(opens(&disk), 1, "the repair is persisted");
    assert_eq!(disk.recs[0].end_off, Some(6), "the persisted repair is the restore's");
    persist::PersistFile::delete(id);
    blocks::BlockStore::delete_sidecar(id);
}

// ─────────────── CD-3: a snapshot's serial is fixed when it is taken ───────────────

/// CD-3 (Astra 12c): a terminal's live store is snapshotted (in the `blocks`
/// hold, as every saver does), mutated, snapshotted again and that newer
/// snapshot saved. A COPY of the older snapshot is then saved: it is the
/// older state and keeps the older serial, so it never replaces the newer
/// sidecar; and after the terminal's sidecar is deleted, a copy of a
/// snapshot taken before the deletion never writes it back. R12 minted a
/// new serial on every `clone()`: the copy outranked the newer save and
/// the deletion's fence.
#[test]
fn a_copied_snapshot_keeps_its_place_in_the_sequence() {
    let core = test_core();
    let id = Uuid::new_v4();
    let mut st = blocks::BlockStore::empty();
    st.open_block_from(1, "one".into(), 2, 1);
    core.blocks.lock().insert(id, st);
    let snap = |core: &Core| core.blocks.lock().get(&id).map(blocks::BlockStore::snapshot).expect("store");
    let older = snap(&core);
    if let Some(s) = core.blocks.lock().get_mut(&id) {
        s.open_block_from(1, "two".into(), 9, 1);
    }
    let newer = snap(&core);
    assert!(newer.seq() > older.seq(), "premise: snapshots are sequenced when they are taken");
    newer.save(id);
    let cmds = |s: &blocks::BlockStore| s.recs.iter().map(|r| r.cmd.clone()).collect::<Vec<_>>();
    assert_eq!(cmds(&blocks::BlockStore::load(id)), vec!["one", "two"], "premise: the newer snapshot is the sidecar");
    let copy = older.clone();
    assert_eq!(copy.seq(), older.seq(), "a copy of a snapshot keeps its serial");
    copy.save(id);
    assert_eq!(cmds(&blocks::BlockStore::load(id)), vec!["one", "two"], "a copy of an older snapshot never replaces a newer sidecar");
    // A deletion fences off every snapshot taken before it — copies too.
    blocks::BlockStore::delete_sidecar(id);
    newer.clone().save(id);
    assert!(!crate::state::journals_dir().join(format!("{id}.blocks.json")).exists(), "a copy of a pre-deletion snapshot never writes a deleted sidecar back");
}

// ─────────────── CD-4: block publications only move forward ───────────────

/// CD-4 (Astra 5, its publication part, handed over by r13-b): a command's
/// deferred close lands (`resolve_pre_close`: the record closes, the
/// sidecar is saved) and its publisher stalls just before it enqueues the
/// update. Meanwhile a compaction evicts that record and publishes the
/// store's full state (no records). The stalled publisher then resumes: it
/// must not enqueue the evicted record after the newer full state — the GUI
/// would hold a ghost record whose Copy-output the daemon drops. Every
/// publication carries the store's state read in its `clients` hold. R12
/// enqueued each publisher's own snapshot after its locks were gone.
#[test]
fn a_stalled_block_publication_never_lands_after_a_newer_one() {
    let core = test_core();
    let id = Uuid::new_v4();
    let sh = blocks::shell_id("TOK");
    let mut st = blocks::BlockStore::empty();
    st.rotate("TOK".into());
    st.open_block_from(sh, "one".into(), 2, 1);
    assert_eq!(st.on_pre_from(sh, Some(0), 2, "/".into(), 5, 1), None, "premise: the close is armed, not landed");
    core.blocks.lock().insert(id, st);
    let (_gui, rx) = attached_client(&core, id, crate::protocol::PROTO);
    let (stalled, go) = testpoint::pause_for("blocks-publish", id);
    let c2 = core.clone();
    let closer = std::thread::spawn(move || c2.resolve_pre_close(id, Some(6)));
    stalled.recv_timeout(T).expect("premise: the close landed and its publisher stalled before enqueueing");
    assert_eq!(core.blocks.lock().get(&id).map(|s| s.recs[0].end_off), Some(Some(6)), "premise: the record closed");
    // The newer publication: a compaction past the record.
    core.on_journal_compact(id, 100);
    assert_eq!(core.blocks.lock().get(&id).map(|s| s.recs.len()), Some(0), "premise: the record was evicted");
    go.send(()).expect("go");
    join_within(closer, 20, "the stalled publisher");
    let blocks: Vec<(bool, Vec<String>)> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|f| decode(&f))
        .filter_map(|m| match m {
            D2C::Blocks { id: x, full, recs, .. } if x == id => Some((full, recs.into_iter().map(|r| r.cmd).collect())),
            _ => None,
        })
        .collect();
    assert_eq!(blocks.last(), Some(&(true, Vec::<String>::new())), "the last block state the GUI receives is the newest — no record (got {blocks:?})");
    blocks::BlockStore::delete_sidecar(id);
}
