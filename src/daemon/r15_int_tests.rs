//! Round 15, integration: the cross-section contracts the merge of the five
//! sections had to apply itself. A child of `lockorder_tests`, whose
//! fixtures it shares.
//!
//! B2's closing contract (`nesthook::closing`, Astra 2b): every producer
//! that captured a terminal's PTY writer asks it AFTER taking the writer
//! and writes nothing once the deletion has marked the terminal. B2's own
//! producers ask it in the router's map hold; these are the others — the
//! holder auth answer, the upload stream and its finisher, the chain
//! re-establish's step and resume, and the line writer the completion's
//! reader and payload lines go through. Each test: the producer is already
//! waiting on (or holding) the writer, the deletion marks the terminal and
//! is paused BEFORE it removes that producer's own state (the runtime, the
//! upload, the chain entry: `end-remote-loaded`, the first point inside
//! `persist_end_remote`, right after the mark), then the producer gets the
//! writer: nothing is written. Control: the same producer with no deletion
//! writes.

use super::*;
use crate::daemon::persist::{self, KillAck, KillErr};

const T: Duration = Duration::from_secs(20);

/// A Pulse ssh terminal of its own destination, whose side lane is a
/// stand-in (a deletion's kill or listing never reaches a network): every
/// kill is answered `absent`, every listing is complete and empty.
fn tab(core: &Arc<Core>, id: Uuid, gen: u64) {
    add_ssh_terminal(core, id);
    let dest = format!("u@{}", id.simple());
    core.state.lock().terminal_mut(id).expect("meta").args = vec![dest.clone()];
    persist::test_side_lane(&dest, |body: &str| match body.find("kill --id ") {
        Some(i) => (0, format!("absent {}\n", body[i + 10..].split_whitespace().next().unwrap_or(""))),
        None => (0, format!("{}\n", persist::LS_MARK)),
    });
    add_session(core, id, gen);
    add_journal(core, id);
}

/// Runs `producer` with the terminal's writer held by the test until the
/// producer reached `waits` (it waits on, or holds, the writer); with
/// `delete`, the deletion is started and paused right after its closing
/// mark (`end-remote-loaded`) before the writer is let go. Returns what the
/// PTY received.
fn race<R: Send + 'static>(
    core: &Arc<Core>,
    id: Uuid,
    waits: &'static str,
    hold_writer: bool,
    delete: bool,
    producer: impl FnOnce(Arc<Core>) -> R + Send + 'static,
) -> (String, R) {
    let out = capture_writes(core, id);
    let writer = core.sessions.lock().get(&id).map(|s| s.writer.clone()).expect("writer");
    let (at, go) = if hold_writer {
        (testpoint::arm_for(waits, id), None)
    } else {
        let (at, go) = testpoint::pause_for(waits, id);
        (at, Some(go))
    };
    let held = hold_writer.then(|| writer.lock());
    let c = core.clone();
    let job = std::thread::spawn(move || producer(c));
    at.recv_timeout(T).unwrap_or_else(|_| panic!("premise: the producer reached {waits}"));
    let deletion = delete.then(|| {
        let (marked, resume) = testpoint::pause_for("end-remote-loaded", id);
        let c = core.clone();
        let job = std::thread::spawn(move || c.delete_terminal_inner(id));
        marked.recv_timeout(T).expect("witness: the deletion marked the terminal and is paused before removing anything");
        assert!(crate::daemon::nesthook::closing(id), "premise: marked closing");
        (job, resume)
    });
    drop(held);
    if let Some(go) = go {
        go.send(()).expect("go");
    }
    let r = join_within(job, 30, "the producer");
    if let Some((job, resume)) = deletion {
        resume.send(()).expect("resume the deletion");
        join_within(job, 30, "the deletion");
    }
    let s = String::from_utf8_lossy(&out.lock()).into_owned();
    (s, r)
}

/// The holder's auth answer (`persist_answer_auth`): paused holding the
/// writer while the deletion marks the terminal — neither the credential
/// nor the refusal is typed. Control: answered.
#[test]
fn a_deleted_terminal_gets_no_auth_answer() {
    for delete in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        tab(&core, id, 4);
        persist::test_install_held(&core, id, 4);
        let htok = persist::test_htok(&core, id);
        let (out, ()) = race(&core, id, "auth-writer", false, delete, move |c| {
            c.on_holder_event(id, 4, persist::HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
                token: htok,
                verb: blocks::HookVerb::Holder { verb: "hauth".into(), json: br#"{"ack":1}"#.to_vec() },
                offset_in_chunk: 0,
            });
        });
        assert_eq!(out.is_empty(), delete, "delete={delete}: typed {out:?}");
        core.persist.lock().remove(&id);
        persist::PersistFile::delete(id);
    }
}

/// The upload stream (`inband_write_owned`): parked on the writer while
/// the deletion marks the terminal — the batch is not written.
#[test]
fn a_deleted_terminal_gets_no_upload_batch() {
    for delete in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        tab(&core, id, 7);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
        let tok = persist::test_start_upload(id, 7, "T1");
        let (out, wrote) = race(&core, id, "writer", true, delete, move |c| c.inband_write_owned(id, 7, &tok, b"#AAAA\r"));
        assert_eq!((wrote, out.contains("#AAAA")), (!delete, !delete), "delete={delete}: {out:?}");
        persist::test_end_upload(id);
    }
}

/// The upload's finisher (`inband_finish_as`, the reply that ends it):
/// waiting for the writer while the deletion marks the terminal — neither
/// the end line nor the held bytes are written.
#[test]
fn a_deleted_terminal_gets_no_upload_end_line_nor_held_bytes() {
    for delete in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        tab(&core, id, 7);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
        let tok = persist::test_start_upload(id, 7, "T1");
        persist::test_hold_input(id, b"rm -rf build\r");
        // Its ssh alive: the held bytes are delivered after the writer wait
        // (the reply's own proof expired with it).
        persist::test_set_upload_alive(id);
        let (out, ()) = race(&core, id, "finish-writer-contended", true, delete, move |c| persist::test_upload_verified(&c, id, &tok));
        assert!(persist::test_last_finish(id).is_some(), "premise: the reply ended the upload");
        assert_eq!(out.contains("rm -rf build"), !delete, "delete={delete}: {out:?}");
        assert_eq!(out.is_empty(), delete, "delete={delete}: nothing at all: {out:?}");
        persist::test_end_upload(id);
        core.persist.lock().remove(&id);
    }
}

/// The chain re-establish's step (`send_reestablish_step`) and its resume
/// (`finish_resume`): waiting for the writer while the deletion marks the
/// terminal (its chain entry still there) — nothing typed.
#[test]
fn a_deleted_terminal_gets_no_chain_step_nor_resume() {
    for resume in [false, true] {
        for delete in [false, true] {
            let core = test_core();
            let id = Uuid::new_v4();
            tab(&core, id, 1);
            let e = crate::daemon::reestablish::reestablish_entry(id, vec!["sudo su".into()], Some(("claude --resume X".into(), "HINT".into())), 1).expect("entry");
            core.reestablish.lock().insert(id, e);
            let (out, ()) = race(&core, id, "wants-writer", true, delete, move |c| {
                if resume {
                    c.test_finish_resume(id)
                } else {
                    c.test_send_reestablish_step(id, 0)
                }
            });
            let want = if resume { "claude --resume X" } else { "sudo su" };
            assert_eq!(out.contains(want), !delete, "resume={resume} delete={delete}: {out:?}");
            assert!(!delete || out.is_empty(), "resume={resume}: nothing at all: {out:?}");
        }
    }
}

/// The line writer the completion's reader and payload lines are sent
/// through (`type_reestablish_line`): waiting for the writer while the
/// deletion marks the terminal — not sent, and the caller is told.
#[test]
fn a_deleted_terminal_gets_no_completion_line() {
    for delete in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        tab(&core, id, 1);
        let (out, sent) = race(&core, id, "wants-writer", true, delete, move |c| c.type_reestablish_line(id, bootstrap::COMP_READER));
        assert_eq!((sent, out.is_empty()), (!delete, delete), "delete={delete}: {out:?}");
    }
}

// ─────────────── B2 x E: one reason per discard event ───────────────

/// B2 x E: every reason the daemon publishes (one per event) has its own
/// toast text in the GUI — never the neutral line an unknown reason gets,
/// and no two reasons share one.
#[test]
fn every_discard_reason_has_its_own_toast_text() {
    use crate::daemon::nesthook::reason;
    let all = [reason::UNOWNED, reason::OWNER_LEFT, reason::OVERFLOW, reason::QUARANTINED, reason::WRITE_FAILED, reason::NO_WRITER, reason::REATTACH];
    let neutral = crate::gui::discard_reason_text("no-such-reason");
    let mut seen = std::collections::HashSet::new();
    for r in all {
        let t = crate::gui::discard_reason_text(r);
        assert_ne!(t, neutral, "{r}: its own text");
        assert!(seen.insert(t), "{r}: a text of its own ({t})");
        assert_eq!(crate::gui::discard_reasons(r), vec![r], "{r}: one reason, as sent");
    }
}

// ─────────────── A x B: the holder's kill answers ───────────────

/// A5 x B1: a qualified kill whose session runs another holder build
/// without the instance check is answered `unsupported <id> <inst> (…)`,
/// exit 7 (`ctl::KILL_UNSUPPORTED_RC`): nothing ended — Pulse's "older
/// build" (kept queued, backed off), never a success, never "replaced".
/// A2 x B1: `error <id>: a holder may be starting under this id` (exit 3)
/// is uncertain: a plain failure (kept queued), never an absence. Control:
/// the holder's own word that it ended the instance.
#[test]
fn the_holders_unsupported_and_uncertain_kill_answers_end_nothing() {
    let id = Uuid::new_v4();
    let dest = format!("u@{}", id.simple());
    let args = vec![dest.clone()];
    let hashes = vec!["ab12".to_string()];
    let answer = std::sync::Arc::new(parking_lot::Mutex::new((0, String::new())));
    let a = answer.clone();
    let kills = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let k = kills.clone();
    persist::test_side_lane(&dest, move |body: &str| {
        assert!(body.contains(&format!("kill --id {id} --inst a1")), "a qualified kill: {body}");
        k.fetch_add(1, Ordering::SeqCst);
        a.lock().clone()
    });
    let run = |code: i32, out: String| {
        *answer.lock() = (code, out);
        persist::remote_kill_for("ssh", &args, id, &hashes, "a1")
    };
    let r = run(7, format!("unsupported {id} a1 (the session's build 0123456789ab does not advertise kill-inst)\n"));
    assert_eq!(r, Err(KillErr::OldBuild), "unsupported: an older build, nothing ended");
    let r = run(3, format!("error {id}: a holder may be starting under this id (its creation reservation is busy) — not known absent\n"));
    assert!(matches!(r, Err(KillErr::Failed(_))), "a busy reservation is uncertain: {r:?}");
    // `unsupported` for ANOTHER id, or without exit 7, is no such answer.
    let other = Uuid::new_v4();
    let r = run(7, format!("unsupported {other} a1 (…)\n"));
    assert!(matches!(r, Err(KillErr::Failed(_))), "another id's word: {r:?}");
    let r = run(0, format!("ended {id} a1\nkilled {id}\n"));
    assert_eq!(r, Ok(KillAck::Ended(Some("a1".into()))), "control");
    assert_eq!(kills.load(Ordering::SeqCst), 4, "witness: every answer came from the host's holder");
}

/// A2 x B1: the holder's `ls` lists a session whose reservation is busy as
/// `{"id":…, "unknown":true}` and ends the listing with an `incomplete`
/// record ("a holder may be starting under this id"): never an absence —
/// an End with no instance fails closed; neither the session nor any other
/// id of that listing is taken for absent. Control: the complete listing.
#[test]
fn an_unknown_listing_record_is_never_an_absence() {
    let sid = Uuid::new_v4();
    let other = Uuid::new_v4();
    let incomplete = vec![
        format!(r#"{{"id":"{sid}","unknown":true}}"#),
        format!(r#"{{"incomplete":"{sid}: a holder may be starting under this id"}}"#),
    ];
    assert!(matches!(persist::listed_sid(&incomplete, sid), persist::Listed::Unknown(_)));
    assert!(matches!(persist::listed_sid(&incomplete, other), persist::Listed::Unknown(_)), "an incomplete listing proves no absence");
    assert!(persist::listing_incomplete(&incomplete).is_some());
    assert_eq!(persist::listed_sid(&[], other), persist::Listed::Absent, "control: a complete listing without it");
}
