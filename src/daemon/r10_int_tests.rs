//! Round 10, integration: what the merge of the five sections had to decide
//! itself — R-C1 (a link proof resolves only its own spawn's reconnect
//! supervision) and the reconnect qualification under R10-D's narrower
//! `hooks_live`. A child of `lockorder_tests`, whose fixtures it shares.
//! Interleavings are forced with testpoints; nothing sleeps.

use super::*;

fn hook_of(core: &Core, id: Uuid, gen: u64, token: &str, verb: blocks::HookVerb) {
    core.on_block_event_of(id, Some(gen), 10, blocks::BlockEvent { token: token.into(), verb, offset_in_chunk: 0 });
}

fn hattach_of(core: &Core, id: Uuid, gen: u64, token: String) {
    core.on_holder_event(
        id,
        gen,
        persist::HolderAt { abs: 0, alt: false },
        &blocks::BlockEvent {
            token,
            verb: blocks::HookVerb::Holder {
                verb: "hattach".into(),
                json: br#"{"v":2,"created":false,"pid":1,"inst":"i1","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#.to_vec(),
            },
            offset_in_chunk: 0,
        },
    );
}

/// An ssh terminal whose held spawn `gen` runs, its exit drain settled
/// (a dropped link: everything it sent was seen).
fn held_ssh(core: &Arc<Core>, id: Uuid, gen: u64) {
    add_ssh_terminal(core, id);
    add_session(core, id, gen);
    add_journal(core, id);
    persist::test_install_held(core, id, gen);
    let drain = session::exit_drain(id).expect("session");
    session::drain_settle(&drain, true);
}

/// R-C1 (Section B's request): spawn A's holder attach settles A's runtime
/// (epoch-checked), and A's link falls before the attach reaches the
/// ladder. Leg 1: A's death started a NEW supervision — the late attach of
/// the spawn that died must not resolve it (R9/R10-B resolved it by id: the
/// terminal stayed Dead with no ladder). Leg 2: a successor spawn B already
/// runs as that supervision's rung (bound to B) — A's late attach must not
/// resolve B's rung either.
#[test]
fn a_late_attach_never_resolves_another_spawns_supervision() {
    for successor in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        held_ssh(&core, id, 3);
        let token = persist::test_htok(&core, id);
        let (at, go) = testpoint::pause_for("attach-settled", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || hattach_of(&c2, id, 3, token));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: A's attach settled its own runtime");
        core.on_exit(id, 3, Some(255));
        assert_eq!(reconnect::test_rung(&core, id), Some((0, false)), "premise: A's death started a supervision");
        if successor {
            // The supervision's rung fired and its launch spawned B (gen 4).
            core.reconnects.lock().clear();
            let rung = reconnect::test_watch(&core, id);
            add_session(&core, id, 4);
            assert!(core.bind_reconnect_spawn(id, rung, 4), "premise: B is the rung's spawn");
        }
        go.send(()).expect("go");
        join_within(job, 10, "A's attach");
        assert!(
            core.reconnects.lock().contains_key(&id),
            "successor={successor}: a late proof of the spawn that died never resolves another spawn's supervision"
        );
        if successor {
            assert_eq!(reconnect::test_bound(&core, id), Some(4), "B's rung is untouched");
        }
        persist::PersistFile::delete(id);
    }
}

/// R-C1, the control (the test above does not pass because an attach never
/// resolves): the attach of the spawn running now resolves a rung bound to
/// it, and an unbound supervision while it is the session running (a manual
/// restore adopted).
#[test]
fn an_attach_resolves_its_own_spawns_supervision() {
    for bound in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        held_ssh(&core, id, 3);
        if bound {
            let rung = reconnect::test_watch(&core, id);
            assert!(core.bind_reconnect_spawn(id, rung, 3), "premise: the rung is spawn 3's");
        } else {
            reconnect::test_wait_due(&core, id);
        }
        hattach_of(&core, id, 3, persist::test_htok(&core, id));
        assert!(!core.reconnects.lock().contains_key(&id), "bound={bound}: the spawn's own attach resolves its supervision");
        persist::PersistFile::delete(id);
    }
}

/// R-C1 on the hook path: a token-checked hook carries the spawn its
/// output came from. A drained hook of spawn 3, processed after spawn 4
/// replaced it, never resolves the supervision waiting for spawn 4's proof;
/// spawn 4's own hook does.
#[test]
fn a_hook_resolves_only_its_own_spawns_supervision() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).rotate("OUT".into());
    reconnect::test_wait_due(&core, id);
    hook_of(&core, id, 3, "OUT", pre_n("/", 1));
    assert!(core.reconnects.lock().contains_key(&id), "spawn 3's late hook leaves spawn 4's supervision alone");
    hook_of(&core, id, 4, "OUT", pre_n("/", 2));
    assert!(!core.reconnects.lock().contains_key(&id), "control: spawn 4's own hook resolves it");
}

/// The reconnect qualification after R10-D: `hooks_live` now means only
/// "the outer shell's token is verified". A plain (not held) ssh spawn whose
/// NESTED shell spoke over the link while its outer shell had not dies with
/// 255 — the link had hooked, so it reconnects (as R9 did). Control: no
/// shell spoke — no reconnect.
#[test]
fn a_link_whose_nested_shell_hooked_qualifies_for_reconnect() {
    for spoke in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        add_journal(&core, id);
        let drain = session::exit_drain(id).expect("session");
        session::drain_settle(&drain, true);
        {
            let mut map = core.blocks.lock();
            let s = map.entry(id).or_insert_with(|| blocks::BlockStore::load(id));
            s.rotate("OUT".into());
            s.restore_tokens("OUT".into(), vec!["IN1".into()], &[]);
        }
        core.nested_open.lock().insert(id);
        if spoke {
            hook_of(&core, id, 3, "IN1", pre_n("/", 1));
        }
        let (outer, any) = core.blocks.lock().get(&id).map(|s| (s.hooks_live, s.any_verified())).unwrap_or_default();
        assert!(!outer, "premise: the outer shell never spoke");
        assert_eq!(any, spoke, "premise: only the nested shell's own hook verified anything");
        assert!(!core.persist.lock().contains_key(&id), "premise: not a held spawn");
        core.on_exit(id, 3, Some(255));
        assert_eq!(core.reconnects.lock().contains_key(&id), spoke, "spoke={spoke}: the link had hooked");
    }
}
