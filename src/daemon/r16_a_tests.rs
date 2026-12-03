//! Review round 16, section A (daemon side).
//!
//! A1 (Neon 1 F1, Astra 2a): the holder's listing of a creation paused
//! before its bind — the GOLDEN text the holder test
//! (`crates/pulse-hold/src/unix/r16_a_tests.rs`,
//! `a_creation_before_bind_is_listed_unknown_and_kept_by_gc`) checks its
//! real `ls` output against — fed through the daemon's own listing path
//! (`ls_lines` → `listed_sid`): an End of that unsettled creation is NEVER
//! settled as absent. R15's holder printed nothing there: the same path read
//! that as a complete, empty listing (`Listed::Absent`, no kill sent).
//!
//! A10 (r16-b's Astra 4 contract): the Pulse lane's ATTACH-ONLY held command
//! for a known session id — no `--create`, no plain-shell fallthrough. Its
//! behaviour against a real holder is the `held_attach_only` probe.

use uuid::Uuid;

use super::bootstrap::{self, HeldMode, HeldSpawn};
use super::persist::{self, Listed};

const GOLDEN_CREATING: &str = include_str!("../../crates/pulse-hold/testdata/r16a-ls-creating.jsonl");
const SID: &str = "c1600000-0000-0000-0000-00000000000a";

/// The side lane's stdout for a listing: its begin mark, then the holder's.
fn side_stdout(listing: &str) -> String {
    format!("{}\n{listing}", persist::LS_MARK)
}

/// A1: the real paused-creation listing fails closed — the session is not
/// absent (an End keeps its kill queued; nothing is settled). Control: R15's
/// listing of the same moment (nothing) WAS a complete absence, and a
/// complete listing of the session up and published names its instance.
#[test]
fn a_creation_before_bind_is_never_an_absence_to_the_daemon() {
    let sid = Uuid::parse_str(SID).unwrap();
    let lines = persist::ls_lines(&side_stdout(GOLDEN_CREATING)).expect("the side lane's listing parses");
    assert_eq!(lines.len(), 2, "premise: the golden listing: {lines:?}");
    assert!(persist::listing_incomplete(&lines).is_some(), "the listing says it is incomplete");
    assert!(matches!(persist::listed_sid(&lines, sid), Listed::Unknown(_)), "an End of a creation before its bind is uncertain, never absent");
    let r15 = persist::ls_lines(&side_stdout("")).unwrap();
    assert!(matches!(persist::listed_sid(&r15, sid), Listed::Absent), "control: R15's empty listing read as a complete absence (no kill)");
    let up = format!("{{\"id\":\"{SID}\",\"inst\":\"0a1b2c3d4e5f\",\"attached\":false}}");
    let up = persist::ls_lines(&side_stdout(&up)).unwrap();
    assert!(matches!(persist::listed_sid(&up, sid), Listed::Inst(i) if i == "0a1b2c3d4e5f"), "control: up and published, its instance");
}

fn held() -> HeldSpawn {
    HeldSpawn {
        id: Uuid::parse_str(SID).unwrap(),
        htok: "0123456789abcdef".into(),
        since: Some("0a1b2c3d4e5f:7".into()),
        hashes: vec!["abc123def456".into()],
        reap_days: 14,
    }
}

/// A10: the attach-only held commands (tty and pipe lanes) carry no
/// `--create` and the tty body never falls through to a shell (its rc holds
/// the session's hook token): no usable holder binary → the rc removed,
/// exit 8. The remote charset rule holds. Control: `Create` is today's body,
/// byte for byte.
#[test]
fn an_attach_only_held_command_can_start_nothing() {
    let rc = b"echo RC-RAN\n";
    let h = held();
    let tty = bootstrap::ssh_remote_command_held_as(rc, &h, HeldMode::AttachOnly);
    let pipe = bootstrap::ssh_pipe_command_held_as(rc, &h, HeldMode::AttachOnly);
    for (lane, cmd) in [("tty", &tty), ("pipe", &pipe)] {
        assert!(!cmd.contains("--create"), "{lane}: attach only: {cmd}");
        assert!(cmd.contains(&format!("attach{} --id {SID} --reap-days 14 --since 0a1b2c3d4e5f:7 -- ", if lane == "pipe" { " --pipe" } else { "" })), "{lane}: the attach line: {cmd}");
        let body = cmd.strip_prefix("sh -c '").and_then(|b| b.strip_suffix('\'')).expect("sh -c '<body>'");
        assert!(!body.contains('\'') && !body.contains('!') && !body.contains('\\'), "{lane}: the remote charset");
    }
    assert_eq!(tty.matches("exec ").count(), 1, "tty: the only exec is the attach client's: {tty}");
    assert!(tty.ends_with(&format!("rm -f -- \"$f\"; exit {}'", bootstrap::HELD_ATTACH_ONLY_NO_HOLDER_RC)), "tty: no holder → nothing started: {tty}");
    assert!(!tty.contains("exec sh -i") && !tty.contains("exec bash"), "tty: never a plain shell");
    assert_eq!(bootstrap::ssh_remote_command_held_as(rc, &h, HeldMode::Create), bootstrap::ssh_remote_command_held(rc, &h), "control: Create is the ordinary command");
    assert_eq!(bootstrap::ssh_pipe_command_held_as(rc, &h, HeldMode::Create), bootstrap::ssh_pipe_command_held(rc, &h));
    assert!(bootstrap::ssh_remote_command_held(rc, &h).contains(&format!("attach --id {SID} --create --reap-days 14")), "control: the creating line");
    assert_eq!(pulse_hold::verbs::ATTACH_ABSENT_RC, 10, "the contract's 'absent' exit");
    assert!(![2, 3, 4, 5, 6, 8, 127, 255].contains(&pulse_hold::verbs::ATTACH_ABSENT_RC), "distinct from every other attach end");
}
