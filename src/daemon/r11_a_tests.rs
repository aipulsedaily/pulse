//! Review round 11, section A (daemon side): the generated scripts.
//! (Their execution in real shells, on a real host, is the
//! `generated_scripts` probe's; the holder side is in the pulse-hold crate.)

use super::bootstrap;

/// The longest promotion there is: a reattach (`--since` at its longest)
/// offering both builds, for a root login.
fn worst_spawn() -> bootstrap::HeldSpawn {
    bootstrap::HeldSpawn {
        id: uuid::Uuid::new_v4(),
        htok: "0123456789abcdef".into(),
        since: Some(format!("{}:{}", "f".repeat(12), u64::MAX)),
        hashes: vec!["eba6ee0c157d".into(), "0123456789ab".into()],
        reap_days: 14,
    }
}

/// R11 (for B1-2, Astra 2): an attach-only promotion can never CREATE a
/// shell — its attach line has no `--create` — while the ordinary one
/// still does.
#[test]
fn an_attach_only_promotion_never_creates() {
    let held = worst_spawn();
    let only = bootstrap::TypedExtras { attach_only: true, ..Default::default() };
    let s = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &held, &only);
    assert!(s.contains(&format!("attach --id {} --reap-days", held.id)), "{s}");
    assert!(!s.contains("--create"), "attach-only never creates");
    let s = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &held, &bootstrap::TypedExtras::default());
    assert!(s.contains(&format!("attach --id {} --create --reap-days", held.id)), "control: the ordinary promotion creates");
}
