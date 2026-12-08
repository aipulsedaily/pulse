//! final-c: chrome, restore honesty, terminal view.

use super::tests::{shell_meta, two_attached};
use super::*;

fn rec(cmd: &str, start_off: u64, end_off: Option<u64>) -> BlockRec {
    BlockRec {
        epoch: 1,
        n: 0,
        cmd: cmd.into(),
        cwd: None,
        exit: end_off.map(|_| 0),
        started_ms: 0,
        ended_ms: end_off.map(|_| 1),
        start_off,
        end_off,
        truncated: false,
        shell: 0,
    }
}

/// The restart notice names what it stopped instead of claiming every
/// terminal came back as it was.
#[test]
fn the_restart_notice_names_the_stopped_programs() {
    assert_eq!(stopped_line(&[]), None, "nothing stopped: the plain line stands");
    let one = stopped_line(&["deploy"]).unwrap();
    assert_eq!(one, "Reconnected \u{2014} 1 program was stopped by the restart: deploy");
    let two = stopped_line(&["watch-health", "deploy"]).unwrap();
    assert!(two.contains("2 programs were stopped by the restart: watch-health, deploy"), "{two}");
    assert!(!two.contains("restored"), "no 'restored' claim: {two}");
    let many = stopped_line(&["a", "b", "c", "d", "e"]).unwrap();
    assert!(many.ends_with("a, b, c and 2 more"), "{many}");
}

/// Only a RUNNING command counts, and only where the restart really stops
/// it: not asleep, not a held remote session, not a resumed agent CLI. The
/// name never carries env assignments or arguments (secrets).
#[test]
fn restart_casualty_is_an_open_record_the_restart_kills() {
    let t = shell_meta(Uuid::new_v4(), 0);
    let open = [rec("ls", 0, Some(5)), rec("API_KEY=hunter2 .\\scripts\\deploy.ps1 -Force", 10, None)];
    let c = restart_casualty(&t, &open).expect("an open record is stopped");
    assert_eq!(c, StoppedByRestart { name: "deploy".into(), start_off: 10 });
    assert_eq!(restart_casualty(&t, &open[..1]), None, "all closed: nothing stopped");
    assert_eq!(restart_casualty(&t, &[]), None);

    let asleep = TerminalMeta { asleep: true, ..t.clone() };
    assert_eq!(restart_casualty(&asleep, &open), None);
    let held = TerminalMeta {
        persist: Some(crate::state::PersistStatus { held: true, ..Default::default() }),
        ..t.clone()
    };
    assert_eq!(restart_casualty(&held, &open), None, "the holder keeps it running");
}

/// End to end on the reducer: a restart while y runs a command marks y
/// "stopped by restart" and names it; x (idle) is not marked; a newer
/// command in y clears the mark, and a restored copy of the SAME stopped
/// record does not.
#[test]
fn a_restart_marks_the_stopped_tab_until_its_next_command() {
    let (mut app, peer, ctx, x, y) = two_attached();
    peer.deliver(D2C::Blocks { id: y, epoch: 1, full: true, recs: vec![rec(".\\watch-health.ps1", 40, None)] });
    peer.deliver(D2C::Blocks { id: x, epoch: 1, full: true, recs: vec![rec("ls", 0, Some(5))] });
    app.drain_ipc(&ctx);

    let line = app.mark_restart_casualties();
    assert_eq!(line, "Reconnected \u{2014} 1 program was stopped by the restart: watch-health");
    assert_eq!(app.stopped_by_restart(y), Some("watch-health"));
    assert_eq!(app.stopped_by_restart(x), None);

    // The restored journal still lists the stopped record: the mark stays.
    peer.deliver(D2C::Blocks { id: y, epoch: 2, full: true, recs: vec![rec(".\\watch-health.ps1", 40, None)] });
    app.drain_ipc(&ctx);
    assert_eq!(app.stopped_by_restart(y), Some("watch-health"), "same record: still stopped");

    // A newer command starts in y: the mark is history.
    peer.deliver(D2C::Blocks { id: y, epoch: 2, full: false, recs: vec![rec("git status", 90, None)] });
    app.drain_ipc(&ctx);
    assert_eq!(app.stopped_by_restart(y), None, "a new command clears the mark");
}

/// Nothing running: the restart line keeps the plain copy.
#[test]
fn a_quiet_restart_keeps_the_plain_line() {
    let (mut app, _peer, _ctx, _x, _y) = two_attached();
    assert_eq!(app.mark_restart_casualties(), BACK_LINE);
}
