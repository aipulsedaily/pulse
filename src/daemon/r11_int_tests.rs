//! Round 11, integration: what the merge of the five sections had to decide
//! itself. A child of `lockorder_tests`, whose fixtures it shares.
//! Interleavings are forced with testpoints; nothing sleeps.

use super::*;

fn hexit_of(core: &Core, id: Uuid, gen: u64, token: String) {
    core.on_holder_event(
        id,
        gen,
        persist::HolderAt { abs: 0, alt: false },
        &blocks::BlockEvent {
            token,
            verb: blocks::HookVerb::Holder { verb: "hexit".into(), json: br#"{"code":3}"#.to_vec() },
            offset_in_chunk: 0,
        },
    );
}

/// R11 (integration: B1-4's generation-bound stamp × the exit's drain
/// barrier). `on_exit` takes its session out of the map, THEN waits for the
/// drain — which is when a deliberate end's trailing `hexit` is processed.
/// B1-4 stamped only while the spawn was still in the map, so a `hexit`
/// delivered during the drain stamped nothing and the held session the
/// user ended on purpose was auto-reconnected (the merged suite caught it,
/// timing-dependently, in `a_pipe_spawn_that_ends_before_publication_…`).
/// Here, deterministically:
/// - "during": the exit is paused after the removal, before its drain; the
///   `hexit` is processed then — stamped, and no reconnect;
/// - "late": the exit is paused after it READ its stamp; a `hexit` then
///   stamps nothing (no stamp is left for a successor's exit);
/// - control "none": no verdict — the dropped link reconnects.
#[test]
fn a_deliberate_end_delivered_during_the_exits_drain_is_never_retried() {
    for leg in ["none", "during", "late"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        add_journal(&core, id);
        persist::test_install_held(&core, id, 3);
        let drain = session::exit_drain(id).expect("session");
        session::drain_settle(&drain, true);
        let token = persist::test_htok(&core, id);
        let point = if leg == "late" { "exit-dead-published" } else { "exit-before-drain" };
        let (at, go) = testpoint::pause_for(point, id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || c2.on_exit(id, 3, Some(255)));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the exit is past its session's removal");
        assert!(!core.sessions.lock().contains_key(&id), "{leg}: premise: the dying spawn is out of the map");
        if leg != "none" {
            hexit_of(&core, id, 3, token);
        }
        let stamped = core.expected_exits.lock().contains(&id);
        go.send(()).expect("go");
        join_within(job, 10, "exit");
        match leg {
            "during" => {
                assert!(stamped, "during: the verdict the drain delivered is stamped for this spawn's exit");
                assert!(!core.reconnects.lock().contains_key(&id), "during: a session ended on purpose is never auto-reconnected");
            }
            "late" => {
                assert!(!stamped, "late: a verdict processed after the exit read its stamp stamps nothing");
                assert!(!core.expected_exits.lock().contains(&id), "late: no stamp is left for a successor's exit");
            }
            _ => assert!(core.reconnects.lock().contains_key(&id), "control: a dropped held link reconnects"),
        }
        persist::PersistFile::delete(id);
    }
}
