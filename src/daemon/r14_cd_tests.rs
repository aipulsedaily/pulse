//! Round 14, section CD: client publication and attach, through the
//! production paths. A child of `lockorder_tests`, whose fixtures it shares
//! (the core, sessions over real pseudoconsoles, held-runtime fixtures).
//! Every interleaving is forced with a testpoint barrier; every wait is
//! bounded and waits for an EVENT, never a sleep standing in for one.

use super::*;
use std::sync::mpsc::Receiver;

const T: Duration = Duration::from_secs(20);

fn decode(f: &[u8]) -> Option<D2C> {
    crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(f)).ok()
}

/// A GUI connection of protocol `proto` (subscribed to nothing yet).
fn gui(core: &Core, proto: u32) -> (Arc<ClientConn>, Receiver<Arc<[u8]>>) {
    let (tx, rx) = sync_channel::<Arc<[u8]>>(4096);
    let c = Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::new()), alive: AtomicBool::new(true), sock: None, token: None, scope: SCOPE_FULL, self_session: None, proto });
    core.clients.lock().push(c.clone());
    (c, rx)
}

/// Every frame of terminal `id` already queued to the client (drained).
fn drain_of(rx: &Receiver<Arc<[u8]>>, id: Uuid) -> Vec<D2C> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|f| decode(&f))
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
            _ => "other",
        })
        .collect()
}

/// What a proto >= 12 GUI does with its queue (gui/mod.rs's `D2C::Reset`
/// arm): on each `Reset { sub }` of `id` it re-attaches with
/// `C2D::Reattach { sub }`. Returns every frame it read, and what the
/// re-attach brought after it.
fn act_as_gui(core: &Arc<Core>, c: &Arc<ClientConn>, rx: &Receiver<Arc<[u8]>>, id: Uuid) -> (Vec<D2C>, Vec<D2C>) {
    let read = drain_of(rx, id);
    for m in &read {
        if let D2C::Reset { id: x, sub } = m {
            core.handle_message(c, C2D::Reattach { id: *x, cols: 80, rows: 24, sub: *sub });
        }
    }
    (read, drain_of(rx, id))
}

/// A GUI's view of the terminal's blocks, folded from its Blocks frames
/// exactly as gui/mod.rs folds them (a full sync replaces, an incremental
/// upserts by start_off): (cmd, end_off) per record.
fn gui_blocks(frames: &[D2C]) -> Vec<(String, Option<u64>)> {
    let mut recs: Vec<crate::state::BlockRec> = Vec::new();
    for m in frames {
        if let D2C::Blocks { full, recs: got, .. } = m {
            if *full {
                recs = got.clone();
            } else {
                for r in got {
                    match recs.binary_search_by_key(&r.start_off, |x| x.start_off) {
                        Ok(i) => recs[i] = r.clone(),
                        Err(i) => recs.insert(i, r.clone()),
                    }
                }
            }
        }
    }
    recs.into_iter().map(|r| (r.cmd, r.end_off)).collect()
}

// ─────────────── CD-1: a splice's Reset vs a client's Detach ───────────────

/// A held terminal whose holder is about to report a MARKED reattach of
/// instance i1 (the splice runs on it).
fn held_terminal(core: &Arc<Core>, id: Uuid) {
    add_ssh_terminal(core, id);
    add_session(core, id, 6);
    let j = add_journal(core, id);
    let _ = j.lock().append(&[b'x'; 33]);
    persist::test_install_held(core, id, 6);
    persist::test_set_launch_off(core, id, 10);
    persist::test_edit_file(core, id, |f| {
        f.inst = "i1".into();
        f.outer_token = "TOKOLD".into();
    });
    persist::test_expect_reattach(core, id);
}

fn hattach(core: &Core, id: Uuid) {
    let json = br#"{"v":2,"created":false,"pid":1,"inst":"i1","since_found":true,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
    core.on_holder_event(id, 6, persist::HolderAt { abs: 40, alt: false }, &blocks::BlockEvent {
        token: persist::test_htok(core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    });
}

/// CD-1 (Astra 10a): a reattach's splice resets every GUI subscribed to
/// its terminal (discard-and-replace; a proto >= 12 GUI re-attaches itself
/// on the Reset). One GUI stays; another sends `Detach`:
///
/// - leg `before`: while the splice is about to reset its clients
///   (`splice-reset`, its publication judged, the journal held);
/// - leg `after`: after its Reset was queued — the GUI read the Reset
///   only after it had detached.
///
/// Either way the GUI that detached is never subscribed again and receives
/// nothing more of the terminal (its re-attach, when the protocol has it
/// send one, is refused); the GUI that stayed is reset and re-attached.
/// R13 collected the clients and enqueued the Reset later from a private
/// list, and the GUI re-attached on any Reset with a plain `Attach`: the
/// detached GUI was subscribed again.
#[test]
fn a_detach_withdraws_the_splice_resets_reattach() {
    for leg in ["before", "after"] {
        let core = test_core();
        let id = Uuid::new_v4();
        held_terminal(&core, id);
        let (stay, srx) = gui(&core, crate::protocol::PROTO);
        let (gone, grx) = gui(&core, crate::protocol::PROTO);
        core.handle_message(&stay, C2D::Attach { id, cols: 80, rows: 24 });
        core.handle_message(&gone, C2D::Attach { id, cols: 80, rows: 24 });
        assert!(stay.attached.lock().contains(&id) && gone.attached.lock().contains(&id), "leg {leg}: premise: both GUIs are subscribed");
        let _ = drain_of(&srx, id);
        let _ = drain_of(&grx, id);
        let after_detach: Vec<D2C> = if leg == "before" {
            let (at, go) = testpoint::pause_for("splice-reset", id);
            let c2 = core.clone();
            let splice = std::thread::spawn(move || hattach(&c2, id));
            at.recv_timeout(T).expect("premise: the splice is about to reset its clients");
            core.handle_message(&gone, C2D::Detach { id });
            go.send(()).expect("go");
            join_within(splice, 20, "the splice");
            let (read, brought) = act_as_gui(&core, &gone, &grx, id);
            read.into_iter().chain(brought).collect()
        } else {
            hattach(&core, id);
            let read = drain_of(&grx, id);
            let sub = read
                .iter()
                .find_map(|m| match m {
                    D2C::Reset { sub, .. } => Some(*sub),
                    _ => None,
                })
                .expect("premise: the splice reset the GUI");
            // The GUI detached before it read that Reset; its re-attach
            // on the Reset follows.
            core.handle_message(&gone, C2D::Detach { id });
            core.handle_message(&gone, C2D::Reattach { id, cols: 80, rows: 24, sub });
            drain_of(&grx, id)
        };
        assert_eq!(persist::test_attached(&core, id), Some(false), "leg {leg}: premise: the reattach was processed");
        // The witness: the GUI that stayed was reset by this splice and
        // its re-attach on that Reset is served.
        let (read, brought) = act_as_gui(&core, &stay, &srx, id);
        assert!(read.iter().any(|m| matches!(m, D2C::Reset { .. })), "leg {leg}: premise: the splice reset the GUI that stayed");
        assert!(kinds(&brought).contains(&"Replay") && stay.attached.lock().contains(&id), "leg {leg}: the GUI that stayed is re-attached (got {:?})", kinds(&brought));
        assert!(!gone.attached.lock().contains(&id), "leg {leg}: the GUI that detached is not subscribed again");
        let leaked: Vec<&str> = kinds(&after_detach).into_iter().filter(|k| *k != "Reset").collect();
        assert_eq!(leaked, Vec::<&str>::new(), "leg {leg}: nothing of the terminal is served to the GUI after its Detach");
        if leg == "before" {
            assert_eq!(kinds(&after_detach), Vec::<&str>::new(), "leg before: no Reset is queued to a GUI that detached first");
        }
        persist::PersistFile::delete(id);
        blocks::BlockStore::delete_sidecar(id);
    }
}

// ─────────────── CD-2: one publication boundary for a subscription's sync ───────────────

/// A dead terminal with a journal and one command whose close is armed
/// (its 133;A pending): `resolve_pre_close(id, Some(6))` lands it.
fn armed_close(core: &Core, id: Uuid) {
    add_ssh_terminal(core, id);
    add_journal(core, id);
    let sh = blocks::shell_id("TOK");
    let mut st = blocks::BlockStore::empty();
    st.rotate("TOK".into());
    st.open_block_from(sh, "one".into(), 2, 1);
    assert_eq!(st.on_pre_from(sh, Some(0), 2, "/".into(), 5, 1), None, "premise: the close is armed, not landed");
    core.blocks.lock().insert(id, st);
}

/// CD-2 (Astra 10b): a GUI attaches to a terminal whose last command's
/// close is about to land. The close (`resolve_pre_close`: no journal
/// lock) lands and publishes
///
/// - leg `gap`: while the attach has serialized its replay and is about to
///   sync the block state (`attach-sync`) — the publication completes
///   there, before the GUI is subscribed;
/// - leg `late`: with its publisher stalled before it enqueues
///   (`blocks-publish`) until the attach is done.
///
/// Either way the GUI's block state ends with the command closed. R13 read
/// the state, subscribed, and enqueued what it had read: a close published
/// in between reached no one, and the GUI kept the open record (its Re-run
/// disabled for good).
#[test]
fn an_attach_never_publishes_an_older_block_state_than_a_close_it_missed() {
    for leg in ["gap", "late"] {
        let core = test_core();
        let id = Uuid::new_v4();
        armed_close(&core, id);
        let (c, rx) = gui(&core, crate::protocol::PROTO);
        if leg == "gap" {
            let (at, go) = testpoint::pause_for("attach-sync", id);
            let (c2, cl) = (core.clone(), c.clone());
            let attach = std::thread::spawn(move || c2.handle_message(&cl, C2D::Attach { id, cols: 0, rows: 0 }));
            at.recv_timeout(T).expect("premise: the attach serialized its replay, its block sync next");
            let published = testpoint::arm_for("blocks-publish", id);
            core.resolve_pre_close(id, Some(6));
            published.recv_timeout(T).expect("premise: the close reached its publication");
            go.send(()).expect("go");
            join_within(attach, 20, "the attach");
        } else {
            let (stalled, go) = testpoint::pause_for("blocks-publish", id);
            let c2 = core.clone();
            let closer = std::thread::spawn(move || c2.resolve_pre_close(id, Some(6)));
            stalled.recv_timeout(T).expect("premise: the close landed, its publisher stalled before enqueueing");
            core.handle_message(&c, C2D::Attach { id, cols: 0, rows: 0 });
            go.send(()).expect("go");
            join_within(closer, 20, "the stalled publisher");
        }
        assert_eq!(core.blocks.lock().get(&id).map(|s| s.recs[0].end_off), Some(Some(6)), "leg {leg}: premise: the command closed");
        let frames = drain_of(&rx, id);
        let k = kinds(&frames);
        assert!(k.starts_with(&["Replay", "StreamPos", "Blocks"]), "leg {leg}: premise: the attach's sync, in order (got {k:?})");
        assert!(c.attached.lock().contains(&id), "leg {leg}: premise: the GUI is subscribed");
        assert_eq!(gui_blocks(&frames), vec![("one".to_string(), Some(6))], "leg {leg}: the GUI's blocks end with the command closed (frames {k:?})");
        blocks::BlockStore::delete_sidecar(id);
    }
}

/// CD-2, the legacy resync (Astra 10b, "legacy resync has the same
/// split"): a restore re-subscribes a legacy GUI (proto 11) and then
/// syncs its block state. A command opens and is published (the ingest's
/// open path) between the two (`resync-sync`): the GUI's block state ends
/// with that command. R13 read the state and enqueued it later, outside
/// any publication boundary: the open published in between landed BEFORE
/// the older full state, which then replaced it.
#[test]
fn a_resync_never_publishes_an_older_block_state_than_an_open_it_missed() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = vec!["/d".into(), "/k".into(), "echo R14MARK".into()];
        t.status = TermStatus::Dead;
        t.cwd = std::env::temp_dir();
    }
    add_journal(&core, id);
    // The terminal's block history (one finished command) — the restore's
    // full sync publishes it.
    let mut st = blocks::BlockStore::empty();
    st.rotate("TOKR14".into());
    let sh = blocks::shell_id("TOKR14");
    st.open_block_from(sh, "one".into(), 2, 1);
    let _ = st.on_pre_from(sh, Some(0), 2, "/".into(), 5, 1);
    core.blocks.lock().insert(id, st);
    let (legacy, rx) = gui(&core, 11);
    legacy.attached.lock().insert(id);
    let (at, go) = testpoint::pause_for("resync-sync", id);
    let c2 = core.clone();
    let launch = std::thread::spawn(move || c2.launch_with(id, None, true));
    at.recv_timeout(T).expect("premise: the restore re-subscribed the GUI, its block sync next");
    assert!(legacy.attached.lock().contains(&id), "premise: the legacy GUI was given back");
    // The ingest's open path: the record opens in the live store and is
    // published (incremental) — in the restore's gap.
    let rec = {
        let mut map = core.blocks.lock();
        let s = map.get_mut(&id).expect("premise: the terminal's store survived the restore's rewrite");
        let at = s.recs.len();
        s.open_block_from(blocks::shell_id("TOKR14"), "two".into(), 1_000_000, 1);
        s.recs.get(at).cloned().expect("opened")
    };
    core.notify_blocks(id, false, vec![rec]);
    go.send(()).expect("go");
    assert_eq!(join_within(launch, 30, "the restore"), LaunchOutcome::Spawned, "premise: the restore spawned");
    let frames = drain_of(&rx, id);
    let k = kinds(&frames);
    assert!(k.contains(&"Replay"), "premise: the legacy GUI was resynced (got {k:?})");
    assert!(
        frames.iter().any(|m| matches!(m, D2C::Blocks { full: true, .. })),
        "premise: the restore published a full block sync (got {k:?})"
    );
    assert!(
        gui_blocks(&frames).iter().any(|(cmd, end)| cmd == "two" && end.is_none()),
        "the GUI's blocks end with the command that opened in the gap (frames {k:?}, blocks {:?})",
        gui_blocks(&frames)
    );
    let killer = core.sessions.lock().get(&id).map(|s| s.killer.clone_killer());
    if let Some(mut k) = killer {
        let done = testpoint::arm_for("on-exit-done", id);
        core.mark_expected_exit(id);
        let _ = k.kill();
        done.recv_timeout(T).expect("the restore's spawn was ended");
    }
    blocks::BlockStore::delete_sidecar(id);
}

// ─────────────── CD-3: a terminal deleted mid-spawn ───────────────

/// CD-3 (Neon 1 R13-7): a restore suspends the GUIs subscribed to its
/// terminal (a legacy and a modern one); the terminal is DELETED while the
/// spawn is paused at `launch-spawned`. The launch gives its spawn up
/// (`launch-gave-up`) — and no GUI is subscribed to the deleted terminal
/// again, nor can one subscribe to it later. R13's suspension rollback
/// re-inserted the deleted id into every suspended GUI's `attached`.
#[test]
fn a_terminal_deleted_mid_spawn_is_never_subscribed_again() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = vec!["/d".into(), "/k".into(), "echo R14DEL".into()];
        t.status = TermStatus::Dead;
        t.cwd = std::env::temp_dir();
    }
    add_journal(&core, id);
    let (legacy, _lrx) = gui(&core, 11);
    let (modern, _mrx) = gui(&core, crate::protocol::PROTO);
    legacy.attached.lock().insert(id);
    core.handle_message(&modern, C2D::Attach { id, cols: 0, rows: 0 });
    assert!(modern.attached.lock().contains(&id), "premise: the modern GUI is subscribed");
    let (spawned, go) = testpoint::pause_for("launch-spawned", id);
    let gave_up = testpoint::arm_for("launch-gave-up", id);
    let c2 = core.clone();
    let launch = std::thread::spawn(move || c2.launch_with(id, None, true));
    spawned.recv_timeout(T).expect("premise: the spawn exists, not yet published");
    assert!(!legacy.attached.lock().contains(&id) && !modern.attached.lock().contains(&id), "premise: the launch suspended both GUIs");
    core.delete_terminal_inner(id);
    go.send(()).expect("go");
    assert_eq!(join_within(launch, 30, "the launch"), LaunchOutcome::NotLaunched, "premise: the launch gave its spawn up");
    gave_up.recv_timeout(T).expect("premise: the launch reached its give-up (its suspension rolled back)");
    assert!(!legacy.attached.lock().contains(&id), "the legacy GUI is not subscribed to the deleted terminal again");
    assert!(!modern.attached.lock().contains(&id), "the modern GUI is not subscribed to the deleted terminal again");
    core.handle_message(&modern, C2D::Attach { id, cols: 0, rows: 0 });
    assert!(!modern.attached.lock().contains(&id), "nor does an Attach subscribe a client to a deleted terminal");
}
