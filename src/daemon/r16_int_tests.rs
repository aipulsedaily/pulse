//! Round 16, integration: A's attach-only Pulse lane (item 10) wired to B's
//! plan (B3, Astra 4) — a known, settled session id is reached ATTACH-ONLY
//! (its command line can create nothing), and a proven absence leads to a
//! NEW creation by a separate, separately authorized launch. A child of
//! `persist`, like `r16_b_tests`.

use super::*;
use crate::daemon::lockorder_tests::{add_journal, add_ssh_terminal, test_core};
use crate::daemon::{blocks, testpoint, Core, LaunchOutcome};

fn live_file(sid: Uuid, inst: &str) -> PersistFile {
    PersistFile { v: 1, hold_id: Some(sid), session_live: true, inst: inst.into(), secret: "ab".repeat(32), ..Default::default() }
}

/// A Pulse ssh terminal of its own destination, the current holder build
/// verified for that host (no delivery is due).
fn ssh_tab(core: &Core, id: Uuid) -> Vec<String> {
    add_ssh_terminal(core, id);
    let args = vec![format!("u@{}", id.simple())];
    core.state.lock().terminal_mut(id).expect("meta").args = args.clone();
    assert!(test_host_ok("ssh", &args), "no embedded holder in this test build: run scripts/build-holder.ps1");
    args
}

fn meta_of(core: &Core, id: Uuid) -> TerminalMeta {
    core.state.lock().terminal(id).cloned().expect("meta")
}

/// The argument lines every spawn of remote session `sid` would have run
/// (the test build refuses ssh: `TEST_REFUSED_ARGS` keeps what it refused).
fn refused_for(sid: Uuid) -> Vec<String> {
    let needle = format!("--id {sid}");
    crate::ssh_transport::TEST_REFUSED_ARGS.lock().iter().filter(|a| a.contains(&needle)).cloned().collect()
}

fn hnote_absent(core: &Core, id: Uuid, gen: u64, token: &str) {
    let json = format!(r#"{{"kind":"{}","text":"no session on this host"}}"#, pulse_hold::verbs::NOTE_ABSENT);
    core.on_holder_event(id, gen, HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
        token: token.into(),
        verb: blocks::HookVerb::Holder { verb: pulse_hold::verbs::HNOTE.into(), json: json.into_bytes() },
        offset_in_chunk: 0,
    });
}

/// A10 x B3 through the REAL launch: a terminal whose record names a live,
/// settled session is spawned with ATTACH-ONLY commands (tty and pipe lane:
/// `attach --id S1`, never `--create`); a first launch (no record) creates.
/// What the launch would run is read from the test build's network guard,
/// which refuses the ssh spawns (nothing reaches a network).
#[test]
fn a_known_session_is_reached_attach_only_and_a_first_launch_creates() {
    for known in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        add_journal(&core, id);
        let s1 = Uuid::new_v4();
        if known {
            live_file(s1, "a1").save(id);
        }
        core.state.lock().terminal_mut(id).expect("meta").status = crate::state::TermStatus::Dead;
        let out = core.launch(id);
        assert_eq!(out, LaunchOutcome::SpawnFailed, "known={known}: premise: the ssh spawn was refused (no network)");
        let sid = PersistFile::load(id).hold_id.expect("premise: the plan recorded the remote id");
        assert_eq!(sid == s1, known, "known={known}: premise: a known session keeps its id; a first launch mints one");
        let ran = refused_for(sid);
        assert!(!ran.is_empty(), "known={known}: premise: the held command was built for {sid}");
        let created = ran.iter().any(|a| a.contains("--create"));
        assert_eq!(created, !known, "known={known}: {ran:#?}");
        if known {
            assert!(ran.iter().all(|a| a.contains(" attach ") && !a.contains("--create")), "every lane attach-only: {ran:#?}");
        }
        // The (opt-in) pipe lane's command for the same plan, through the
        // spawn's own builder: attach-only too for a known session.
        PersistFile::test_reset(id);
        if known {
            live_file(s1, "a1").save(id);
        }
        let plan = core.persist_plan(id, &meta_of(&core, id)).expect("held");
        let (tty, pipe) = crate::daemon::session::held_commands(b"echo rc\n", &plan.spawn, held_mode_of(&plan));
        assert!(tty.contains(" attach ") && pipe.contains("attach --pipe"), "premise: both lanes built: {pipe}");
        assert_eq!((tty.contains("--create"), pipe.contains("--create")), (!known, !known), "known={known}: tty and pipe lane: {pipe}");
        PersistFile::delete(id);
    }
}

/// A10 x B3: the attach-only launch's holder proves the known session
/// absent (`hnote` kind absent, stamped with the launch NONCE, then exit
/// 10). The record no longer names a live session (on disk), the tab says
/// a new one starts, and the exit qualifies for the reconnect ladder (the
/// holder answered over this link); the NEXT plan — the separately
/// authorized creation — mints a new remote id and creates. Negatives: a
/// note under another token, a creating launch's runtime, and a launch an
/// End revoked meanwhile settle nothing (the note is consumed either way:
/// never shown as "server: …").
#[test]
fn a_proven_absence_is_settled_and_the_creation_is_a_separate_launch() {
    for leg in ["absent", "wrong-token", "creating-launch", "ended", "revoked"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        add_journal(&core, id);
        let s1 = Uuid::new_v4();
        if leg == "creating-launch" {
            PersistFile { v: 1, hold_id: Some(s1), pending: true, pending_token: "P1".into(), secret: "ab".repeat(32), ..Default::default() }.save(id);
        } else {
            live_file(s1, "a1").save(id);
        }
        let plan = core.persist_plan(id, &meta_of(&core, id)).expect("held");
        let mode = held_mode_of(&plan);
        assert_eq!(mode == bootstrap::HeldMode::AttachOnly, leg != "creating-launch", "({leg}) premise: the mode");
        core.persist_install(id, 4, plan, 0);
        let (nonce, htok) = core.persist.lock().get(&id).map(|r| (r.nonce.clone(), r.htok.clone())).expect("installed");
        if leg == "ended" {
            let ids = core.remote_end_identities(s1);
            core.persist_remote_ended(s1, &ids);
        }
        if leg == "revoked" {
            // Only the authorization: an End or Kill whose revocation
            // committed (its record step) before it reached this runtime.
            revoke_launches(id);
            assert!(core.persist.lock().get(&id).is_some_and(|r| r.hexit.is_none() && r.launch_auth.is_some_and(|a| !a.valid())), "premise: revoked, the runtime itself untouched");
        }
        if leg == "absent" {
            // The user typed while the link was down (this connection took
            // that mark): the replacement's connection must inherit it.
            core.persist.lock().get_mut(&id).expect("rt").typed_ahead = true;
        }
        let settled = testpoint::arm_for("attach-absent-settled", id);
        hnote_absent(&core, id, 4, if leg == "wrong-token" { &htok } else { &nonce });
        let note = core.state.lock().terminal(id).and_then(|t| t.persist.clone()).map(|p| p.note).unwrap_or_default();
        assert!(!note.contains("server:"), "({leg}) the absence note is never shown as server text: {note:?}");
        let disk = PersistFile::load(id);
        if leg == "absent" {
            settled.try_recv().expect("witness: settled");
            assert!(!disk.session_live && !disk.pending && disk.inst.is_empty(), "the record names no live session: {disk:?}");
            assert!(note.contains("a new one starts"), "said: {note:?}");
            assert!(core.persist_attached_spawn(id, 4), "the exit qualifies for the ladder (the holder answered over this link)");
            core.persist_on_exit(id, 4);
            let next = core.persist_plan(id, &meta_of(&core, id)).expect("held");
            assert!(!next.expect_reattach && next.spawn.id != s1, "the next launch is a NEW incarnation: {:?}", next.spawn.id);
            assert_eq!(held_mode_of(&next), bootstrap::HeldMode::Create, "which creates");
            assert!(next.auth.is_some_and(|a| a.valid()), "under its own authorization");
            assert!(absent_recreate_take(id), "the creation that follows is marked as the absent session's replacement");
            assert!(take_typed_while_down(id), "the type-ahead carries over to the replacement's connection (no chain typed behind it)");
        } else {
            assert!(settled.try_recv().is_err(), "({leg}) nothing settled");
            assert!(!core.persist_attached_spawn(id, 4), "({leg}) no ladder qualification from it");
            if leg != "ended" {
                assert_eq!(disk.hold_id, Some(s1), "({leg}) the record is untouched");
                assert!(disk.session_live || disk.pending, "({leg}) the record is untouched: {disk:?}");
            }
        }
        core.persist.lock().remove(&id);
        PersistFile::delete(id);
    }
}
