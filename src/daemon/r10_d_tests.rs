//! Round 10, section D: verification and history, through the production
//! paths (the hook ingest, the checkpoint and sidecar on disk, a new core
//! reattaching from them, the markless replay and its adoption). A child of
//! `lockorder_tests`, whose fixtures it shares. Single-threaded and
//! deterministic: no step waits on another thread, so nothing sleeps.

use super::*;

fn hook(core: &Core, id: Uuid, token: &str, at: u64, verb: blocks::HookVerb) {
    core.on_block_event(id, at, blocks::BlockEvent { token: token.into(), verb, offset_in_chunk: 0 });
}

fn prompt_start(core: &Core, id: Uuid, at: u64) {
    hook(core, id, "", at, blocks::HookVerb::PromptStart);
}

fn store_recs(core: &Core, id: Uuid) -> Vec<crate::state::BlockRec> {
    core.blocks.lock().get(&id).map(|s| s.recs.clone()).unwrap_or_default()
}

/// D1 (Astra 8, Neon 1 R9-5), the inverse case, loaded from the actual
/// file: the outer shell never spoke; only the nested shell in front did,
/// through the production hook path. The checkpoint the sync writes to
/// disk credits exactly that nested token, and a NEW core reattaching from
/// that file (read back from disk, not copied in memory) verifies the
/// nested shell and not the outer one. R9 set the outer shell's flag on
/// every accepted hook: the file named the outer token too, and the restore
/// credited a shell that never spoke.
#[test]
fn a_nested_hook_never_verifies_the_outer_shell_across_a_restart() {
    let core = test_core();
    let id = Uuid::new_v4();
    idle_held(&core, id, false);
    idle_reattach(&core, id);
    {
        let mut map = core.blocks.lock();
        let s = map.get_mut(&id).expect("store");
        assert!(!s.subtree_verified(0), "premise: the outer shell never spoke");
        assert_eq!(s.push_nested_token("T2".into()), Some(1), "premise: the nested shell's token is registered");
    }
    hook(&core, id, "T2", 41, pre_n("/", 1));
    let (outer, front) = core.blocks.lock().get(&id).map(|s| (s.subtree_verified(0), s.front_verified())).expect("store");
    assert!(front, "the nested shell verified itself");
    assert!(!outer, "the outer shell is not verified by its nested shell's hook");
    assert!(core.persist_sync_held(id), "premise: the checkpoint is written");
    let on_disk = persist::PersistFile::load(id);
    assert_eq!(on_disk.nested_tokens, vec!["T2".to_string()], "premise: the nested token is durable");
    assert_eq!(on_disk.verified_tokens, vec!["T2".to_string()], "the file on disk credits exactly the nested shell");
    // The daemon dies; a new one reattaches from the file on disk.
    let core2 = test_core();
    idle_held(&core2, id, false);
    persist::test_edit_file(&core2, id, |f| *f = persist::PersistFile::load(id));
    idle_reattach(&core2, id);
    let (outer, front, verified) = core2
        .blocks
        .lock()
        .get(&id)
        .map(|s| (s.subtree_verified(0), s.front_verified(), s.verified_tokens()))
        .expect("store");
    assert!(!outer, "after the restart the outer shell is still unverified");
    assert!(front, "the nested shell in front stays verified");
    assert_eq!(verified, vec!["T2".to_string()]);
    persist::PersistFile::delete(id);
}

/// D1: a checkpoint from before per-token verification — the one sticky
/// `hooks_verified`, no token list — read back from disk credits NO token:
/// its producer set that bool for any shell's hook (a nested one's
/// included), so it never proved the top shell's. The reattach stays
/// unautomated until a hook of its own (R9's `verified_for` credited the
/// top shell). Control: the same file with its token recorded is verified.
#[test]
fn a_legacy_verified_flag_credits_no_token() {
    for recorded in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        idle_held(&core, id, false);
        let mut f = persist::test_file(&core, id);
        f.hooks_verified = true;
        f.verified_tokens = if recorded { vec!["TOKOLD".into()] } else { Vec::new() };
        f.save(id);
        persist::test_edit_file(&core, id, |f| *f = persist::PersistFile::load(id));
        let premise = persist::test_file(&core, id);
        assert!(premise.hooks_verified && premise.verified_tokens.is_empty() != recorded, "premise: the file as written");
        idle_reattach(&core, id);
        let outer = core.blocks.lock().get(&id).is_some_and(|s| s.subtree_verified(0));
        assert_eq!(outer, recorded, "{recorded}: only a recorded token is credited");
        let refused = matches!(ctl_run(&core, id), CtlBody::Err { ref code, .. } if code == "hooks_unverified");
        assert_eq!(refused, !recorded, "{recorded}: run");
        persist::PersistFile::delete(id);
    }
}

/// D1, the advisory beacon: "are this session's hooks genuine" is any
/// verified shell — a session whose nested shell alone spoke (its outer
/// shell restored unverified) still hears its CLI's beacon (the gate read
/// the outer shell's flag, which a nested hook no longer sets). Control:
/// with no shell verified, the beacon is dropped.
#[test]
fn a_nested_shells_own_hook_admits_its_beacons() {
    for spoke in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 7);
        add_journal(&core, id);
        {
            let mut map = core.blocks.lock();
            let s = map.entry(id).or_insert_with(|| blocks::BlockStore::load(id));
            s.rotate("OUT".into());
            s.restore_tokens("OUT".into(), vec!["IN1".into()], &[]);
        }
        core.nested_open.lock().insert(id);
        if spoke {
            hook(&core, id, "IN1", 10, pre_n("/", 1));
        }
        let outer = core.blocks.lock().get(&id).is_some_and(|s| s.subtree_verified(0));
        assert!(!outer, "premise: the outer shell is not verified");
        let sid = Uuid::new_v4();
        hook(
            &core,
            id,
            "",
            20,
            blocks::HookVerb::Beacon {
                adapter: "claude".into(),
                event: "SessionStart".into(),
                source: "startup".into(),
                sid: sid.to_string(),
                cwd: None,
            },
        );
        let cli = core.state.lock().terminal(id).and_then(|t| t.inner_cli.clone());
        assert_eq!(cli.is_some_and(|c| c.nested && c.resume_token == Some(sid.to_string())), spoke, "{spoke}: the beacon");
    }
}

/// D2 (Neon 1 R9-4), across a daemon restart: the live hooks of shell
/// TOKOLD — prompt 1, `ls`, prompt 2, a bare Enter (3), a Ctrl-C at the
/// prompt (4), then `claude` typed at prompt 4 — through the production
/// hook path, and the sidecar as the daemon writes it. A NEW core loads
/// that sidecar, and a markless reattach replays the session's past, where
/// claude was interrupted (exit 130, prompt 5). The identity of claude's
/// open survived the restart on disk: claude is closed as its own shell
/// reported it, never duplicated, and its CLI block is cleared. (R9 refused
/// the close: 5 is not "the counter after ls's 2".)
#[test]
fn a_commands_identity_survives_a_restart_and_a_bare_enter() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 6);
    add_journal(&core, id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).rotate("TOKOLD".into());
    hook(&core, id, "TOKOLD", 1, pre_n("/", 1));
    hook(&core, id, "TOKOLD", 2, exec("ls"));
    hook(&core, id, "TOKOLD", 4, pre_n("/", 2));
    prompt_start(&core, id, 5);
    hook(&core, id, "TOKOLD", 6, pre_n("/", 3));
    hook(&core, id, "TOKOLD", 7, pre_xn(130, 4));
    // (R14 integration: the bare `claude` exec in an ssh terminal starts the
    // M0 resume-listing leg — its listing is primed, so it never goes to the
    // fixtures' placeholder host over sftp.)
    remote_probe::test_prime_listing(&core.probe_rt, id, "claude", std::path::Path::new("/"));
    hook(&core, id, "TOKOLD", 8, exec("claude"));
    let snap = core.blocks.lock().get(&id).map(blocks::BlockStore::snapshot).expect("store");
    let epoch = snap.epoch;
    snap.save(id);
    let side: serde_json::Value =
        serde_json::from_slice(&std::fs::read(crate::state::journals_dir().join(format!("{id}.blocks.json"))).expect("sidecar")).expect("json");
    assert!(
        side["opened"].as_array().is_some_and(|a| a.contains(&serde_json::json!([epoch, 8, 4]))),
        "premise: claude's open (typed at prompt 4) is on disk: {side}"
    );
    // The daemon dies; a new one loads the sidecar and reattaches markless.
    let core2 = test_core();
    markless_held(&core2, id, &[]);
    assert_eq!(cmds_of(&core2, id), vec!["ls", "claude"], "premise: the records came from disk");
    core2.cli_blocks.lock().insert(id, (epoch, 8));
    markless_attach(&core2, id);
    let past = [
        (50, pre_n("/", 1)),
        (52, exec("ls")),
        (54, pre_n("/", 2)),
        (56, pre_n("/", 3)),
        (57, pre_xn(130, 4)),
        (58, exec("claude")),
        (60, pre_xn(130, 5)),
    ];
    for (at, verb) in past {
        replay(&core2, id, at, verb);
        replay(&core2, id, at, blocks::HookVerb::PromptStart);
    }
    replay(&core2, id, 62, pre_n("/", 6));
    core2.persist_end_replay(id, persist::test_epoch(&core2, id), "complete");
    let recs = store_recs(&core2, id);
    assert_eq!(recs.iter().map(|r| r.cmd.as_str()).collect::<Vec<_>>(), vec!["ls", "claude"], "nothing duplicated");
    assert_eq!((recs[1].exit, recs[1].n, recs[1].end_off), (Some(130), 5, Some(60)), "claude closed as its own shell reported it");
    assert_eq!(core2.cli_blocks.lock().get(&id), None, "the CLI that ended while detached is not running");
    persist::PersistFile::delete(id);
    blocks::BlockStore::delete_sidecar(id);
}

/// D2 (Neon 2 N9-4), the eviction with no anchor, through the markless
/// replay: the ring kept only a LATER run of claude (typed at prompt 49,
/// exit 4). Its close is never transferred to the retained claude (typed
/// at prompt 2): the later run is kept with its own close, and the retained
/// one — provably ended, its shell typed a later command — is closed where
/// that command began, exit unknown, its CLI block cleared (it is not
/// running). R9 closed the retained claude with exit 4 and dropped the
/// later run.
#[test]
fn an_evicted_history_never_lends_a_later_close() {
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5)), ("claude", 6, None)]);
    let epoch = core.blocks.lock().get(&id).map(|s| s.epoch).expect("store");
    core.cli_blocks.lock().insert(id, (epoch, 6));
    markless_attach(&core, id);
    replay(&core, id, 60, exec("claude"));
    replay(&core, id, 65, pre_xn(4, 50));
    replay(&core, id, 66, blocks::HookVerb::PromptStart);
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    let recs = store_recs(&core, id);
    assert_eq!(recs.iter().map(|r| r.cmd.as_str()).collect::<Vec<_>>(), vec!["ls", "claude", "claude"], "the later run is kept");
    assert_eq!((recs[1].exit, recs[1].n, recs[1].end_off), (None, 0, Some(60)), "the retained one: nothing of the later run's close");
    assert_eq!((recs[2].exit, recs[2].n, recs[2].end_off), (Some(4), 50, Some(66)), "the later run keeps its own close");
    assert_eq!(core.cli_blocks.lock().get(&id), None, "the retained claude ended: its CLI is not running");
    persist::PersistFile::delete(id);
}

/// D2 (Astra, Opus A R8-3), the foreign closer, through the markless
/// replay: the remote claude (typed at prompt 2) was closed by the LOCAL
/// prompt when the link died (exit 255, no counter of its own). The
/// history's claude typed at prompt 2 is that command: not duplicated, and
/// it takes the close its own shell reported (exit 0, prompt 3), never
/// keeping the local 255; its journal geometry stays as it was; `deploy`
/// is kept. (R9 matched it on command text and kept the 255.)
#[test]
fn a_foreign_close_is_replaced_by_its_own_shells() {
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5))]);
    {
        let mut map = core.blocks.lock();
        let s = map.get_mut(&id).expect("store");
        s.open_block_from(blocks::shell_id("TOKOLD"), "claude".into(), 6, 1);
        s.on_pre_from(blocks::shell_id("LOCAL"), Some(255), 57, "C:\\".into(), 8, 1);
        s.on_prompt_start(8, 1);
    }
    let premise = store_recs(&core, id);
    assert_eq!((premise[1].exit, premise[1].n, premise[1].end_off), (Some(255), 0, Some(8)), "premise: closed by the local prompt");
    markless_attach(&core, id);
    replay(&core, id, 50, exec("ls"));
    replay(&core, id, 55, pre_n("/", 2));
    replay(&core, id, 56, blocks::HookVerb::PromptStart);
    replay(&core, id, 60, exec("claude"));
    replay(&core, id, 65, pre_xn(0, 3));
    replay(&core, id, 66, blocks::HookVerb::PromptStart);
    replay(&core, id, 70, exec("deploy"));
    replay(&core, id, 75, pre_n("/", 4));
    replay(&core, id, 76, blocks::HookVerb::PromptStart);
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    let recs = store_recs(&core, id);
    assert_eq!(recs.iter().map(|r| r.cmd.as_str()).collect::<Vec<_>>(), vec!["ls", "claude", "deploy"], "claude not duplicated, deploy kept");
    assert_eq!((recs[1].exit, recs[1].n), (Some(0), 3), "its own shell's close, not the local 255");
    assert_eq!(recs[1].end_off, Some(8), "its journal geometry is unchanged");
    persist::PersistFile::delete(id);
}
