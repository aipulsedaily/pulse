//! Round 13, integration: what the merge of the five sections had to
//! decide itself. A child of `lockorder_tests`, whose fixtures it shares.
//! Interleavings are forced with testpoints; nothing sleeps.

use super::*;

fn cli(adapter: &str) -> crate::state::InnerCli {
    crate::state::InnerCli {
        adapter: adapter.into(),
        resume_token: None,
        confidence: crate::state::CliConfidence::Explicit,
        cwd: "/".into(),
        nested: false,
        token_self_reported: false,
    }
}

fn sidecar(key: (u32, u64)) -> remote_probe::ProbeSidecar {
    remote_probe::ProbeSidecar { adapter: "claude".into(), cwd: "/".into(), block_key: key, taken_ms: 0, listings: Vec::new(), overflow: false, holder: String::new() }
}

/// R13 (integration: CD-2's marked restore × B3's owner-versioned CLI
/// follow-ons). The marked reattach closes the older of two R10-era open
/// records — the one the checkpoint's CLI key names — and removes that key
/// in its persist hold; its follow-ons (the terminal's `inner_cli`, the
/// resume sidecar) run after the hold. A successor CLI that took the tab in
/// between (its key inserted, its `inner_cli` set, its sidecar saved) is
/// never erased by them: they are `cli_block_ended(id, key)`, judged by the
/// key the restore removed (CD's branch ran them by id). Control: nobody
/// took the tab — the closed CLI's `inner_cli` and sidecar go.
#[test]
fn a_marked_restores_cli_follow_ons_never_erase_a_successors_cli() {
    for replaced in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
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
        // The closed CLI's own visible state and resume sidecar.
        core.state.lock().terminal_mut(id).expect("meta").inner_cli = Some(cli("claude"));
        remote_probe::save_sidecar(id, &sidecar(claude_key)).expect("premise: the closed CLI's sidecar");
        let (at, go) = testpoint::pause_for("restore-cli-closed", id);
        let c2 = core.clone();
        let token = persist::test_htok(&core, id);
        let job = std::thread::spawn(move || {
            let json = br#"{"v":2,"created":false,"pid":1,"inst":"i1","since_found":true,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
            c2.on_holder_event(id, 6, persist::HolderAt { abs: 40, alt: false }, &blocks::BlockEvent {
                token,
                verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
                offset_in_chunk: 0,
            });
        });
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the restore removed the closed record's CLI key");
        assert_eq!(core.cli_blocks.lock().get(&id), None, "premise: the key is gone, in the restore's hold");
        let b_key = (claude_key.0, claude_key.1 + 1000);
        if replaced {
            core.cli_blocks.lock().insert(id, b_key);
            core.state.lock().terminal_mut(id).expect("meta").inner_cli = Some(cli("codex"));
            remote_probe::save_sidecar(id, &sidecar(b_key)).expect("premise: the successor's sidecar");
        }
        go.send(()).expect("go");
        join_within(job, 10, "the reattach");
        let inner = core.state.lock().terminal(id).and_then(|t| t.inner_cli.clone());
        if replaced {
            assert_eq!(inner.map(|c| c.adapter), Some("codex".to_string()), "the successor's visible CLI stays");
            assert_eq!(remote_probe::load_sidecar(id).map(|s| s.block_key), Some(b_key), "the successor's resume sidecar stays");
            assert_eq!(core.cli_blocks.lock().get(&id).copied(), Some(b_key), "the successor's key stays");
        } else {
            assert_eq!(inner, None, "control: the closed CLI's visible state goes");
            assert!(remote_probe::load_sidecar(id).is_none(), "control: the closed CLI's sidecar goes");
        }
        remote_probe::delete_sidecar(id);
        persist::PersistFile::delete(id);
        blocks::BlockStore::delete_sidecar(id);
    }
}
