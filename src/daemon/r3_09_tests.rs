//! r3-09: an EXITED terminal stays exited across a service restart.
//!
//! The round-2 shots (banner-back) caught it: `scratch` ran `exit`, the
//! service was ended and restarted, and `scratch` came back as a fresh
//! "active" shell. Cause: `SharedState::load()` force-resets every status to
//! Dead (a fresh service has no live PTYs), so boot restore could not tell a
//! terminal that was running when the service died from one whose program
//! had already ended — it relaunched both. The fix persists the difference
//! (`stays_exited_ms`, stamped by on_exit when the exit ended by itself)
//! and boot restore skips it.

use super::lockorder_tests::{join_within, test_core};
use super::*;

/// A local terminal whose program ends at once with exit 7, as if the user
/// typed `exit` (launched before, auto-restore on: a boot-restore candidate).
fn exiting_terminal(core: &Core, id: Uuid) {
    super::lockorder_tests::add_ssh_terminal(core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = vec!["/d".into(), "/c".into(), "exit 7".into()];
        t.status = TermStatus::Dead;
        t.cwd = std::env::temp_dir();
    }
}

fn meta(core: &Core, id: Uuid) -> TerminalMeta {
    core.state.lock().terminal(id).cloned().expect("terminal")
}

/// The whole path: launch → the program ends by itself → on_exit stamps and
/// SAVES → a restarted service loads that file (status force-reset to Dead,
/// the premise that hid the difference) → boot restore skips it.
#[test]
fn a_terminal_that_ended_by_itself_stays_exited_after_a_service_restart() {
    let core = test_core();
    let id = Uuid::new_v4();
    exiting_terminal(&core, id);
    let done = testpoint::arm_for("on-exit-done", id);
    let c2 = core.clone();
    assert_eq!(join_within(std::thread::spawn(move || c2.launch(id)), 20, "launch"), LaunchOutcome::Spawned);
    done.recv_timeout(Duration::from_secs(20)).expect("premise: the program ended and its exit was finalized");
    let live = meta(&core, id);
    assert_eq!(live.status, TermStatus::Dead, "premise: exited");
    assert!(live.stays_exited_ms.is_some(), "an exit that ended by itself is remembered");

    // The restart: a new service reads what this one saved.
    let (loaded, healthy) = SharedState::load_from(&core.state_file);
    assert!(healthy, "premise: the saved state loads");
    let t = loaded.terminal(id).expect("the terminal is still there");
    assert_eq!(t.status, TermStatus::Dead, "premise: load force-resets status (why status alone could not tell)");
    assert!(t.stays_exited_ms.is_some(), "the stamp survives the restart");
    assert!(!should_boot_restore(t), "boot restore leaves an exited terminal exited");
}

/// Restore (launch) clears the stamp in the mutate that publishes Running:
/// a terminal the user brought back is restored by the next restart again.
/// Observed deterministically while the new spawn's own exit is held before
/// it can publish Dead.
#[test]
fn launching_again_clears_the_own_exit() {
    let core = test_core();
    let id = Uuid::new_v4();
    exiting_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.stays_exited_ms = Some(1);
    }
    assert!(!should_boot_restore(&meta(&core, id)), "premise: stamped, skipped");
    let (at, go) = testpoint::pause_for("exit-before-drain", id);
    let c2 = core.clone();
    let launcher = std::thread::spawn(move || c2.launch(id));
    at.recv_timeout(Duration::from_secs(20)).expect("premise: the relaunched program ran and is exiting");
    let t = meta(&core, id);
    assert_eq!(t.status, TermStatus::Running, "premise: published Running");
    assert_eq!(t.stays_exited_ms, None, "the relaunch cleared it");
    assert!(should_boot_restore(&t), "a running terminal restores at the next restart");
    go.send(()).expect("release");
    join_within(launcher, 20, "launch");
}

/// The user's Kill ends the terminal like `exit` does: through the real
/// Kill path (`kill_handle`, what C2D and ctl Kill both call), the killed
/// spawn's exit is stamped and the terminal stays exited across a restart.
#[test]
fn a_user_kill_stays_exited_after_a_service_restart() {
    let core = test_core();
    let id = Uuid::new_v4();
    exiting_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        // Long-running: it ends only because it is killed.
        t.args = vec!["/d".into(), "/c".into(), "ping -n 60 127.0.0.1 >nul".into()];
    }
    let done = testpoint::arm_for("on-exit-done", id);
    let c2 = core.clone();
    assert_eq!(join_within(std::thread::spawn(move || c2.launch(id)), 20, "launch"), LaunchOutcome::Spawned);
    assert_eq!(meta(&core, id).status, TermStatus::Running, "premise: running");
    let mut k = core.kill_handle(id).expect("premise: a live spawn to kill");
    let _ = k.kill();
    done.recv_timeout(Duration::from_secs(20)).expect("premise: the killed spawn's exit was finalized");
    let t = meta(&core, id);
    assert_eq!(t.status, TermStatus::Dead, "premise: killed");
    assert!(t.stays_exited_ms.is_some(), "a Kill is the user ending it");
    let (loaded, _) = SharedState::load_from(&core.state_file);
    assert!(!should_boot_restore(loaded.terminal(id).unwrap()), "stays exited across the restart");
}

/// An exit the service caused (restart/delete/sleep/takeover stamp it
/// expected, no Kill) does not stay ended: the terminal restores, as before.
#[test]
fn an_expected_exit_is_not_remembered_as_its_own() {
    let core = test_core();
    let id = Uuid::new_v4();
    exiting_terminal(&core, id);
    core.mark_expected_exit(id);
    let done = testpoint::arm_for("on-exit-done", id);
    let c2 = core.clone();
    assert_eq!(join_within(std::thread::spawn(move || c2.launch(id)), 20, "launch"), LaunchOutcome::Spawned);
    done.recv_timeout(Duration::from_secs(20)).expect("premise: exit finalized");
    let t = meta(&core, id);
    assert_eq!(t.status, TermStatus::Dead, "premise: exited");
    assert_eq!(t.stays_exited_ms, None, "an expected exit is never its own");
    assert!(should_boot_restore(&t), "it restores at the next start, as before");
}

/// The classification, case by case.
#[test]
fn which_exits_ended_by_themselves() {
    use persist::HeldExit::*;
    let own = |expected, held: &persist::HeldExit, reconnecting, ssh, code, ending| {
        exit_stays_ended(false, expected, held, reconnecting, ssh, code, ending)
    };
    // The user's Kill (also stamped expected): stays ended, whatever the
    // code or family — except at the session's end.
    assert!(exit_stays_ended(true, true, &Ordinary, false, false, Some(1), false));
    assert!(exit_stays_ended(true, true, &Ended, false, true, Some(255), false));
    assert!(exit_stays_ended(true, true, &Ordinary, false, false, None, false));
    assert!(!exit_stays_ended(true, true, &Ordinary, false, false, Some(1), true));
    // The user's `exit` in a local shell, any code.
    assert!(own(false, &Ordinary, false, false, Some(0), false));
    assert!(own(false, &Ordinary, false, false, Some(7), false));
    // A remote shell ended on purpose: through ssh (its exit status), or a
    // held session's `hexit`.
    assert!(own(false, &Ordinary, false, true, Some(0), false));
    assert!(own(false, &Ended, false, true, Some(0), false));
    // ssh's own failure (255) is the LINK, not the user: restore reconnects.
    assert!(!own(false, &Ordinary, false, true, Some(255), false));
    // A local program may well exit 255 by itself.
    assert!(own(false, &Ordinary, false, false, Some(255), false));
    // The service caused it (kill/delete/sleep/restart, unconfirmed held).
    assert!(!own(true, &Ordinary, false, false, Some(0), false));
    // Still supervised: a reconnect ladder runs.
    assert!(!own(false, &Ordinary, true, true, Some(0), false));
    // A held remote session lives on (link died / taken elsewhere).
    assert!(!own(false, &Alive, false, true, Some(255), false));
    assert!(!own(false, &Elsewhere, false, true, Some(0), false));
    // The user's session is ending (logoff/reboot kills the shells).
    assert!(!own(false, &Ordinary, false, false, Some(0), true));
    // No code: not known to have ended by itself.
    assert!(!own(false, &Ordinary, false, false, None, false));
}

/// Boot restore: the stamp wins like `asleep`; everything else unchanged.
#[test]
fn boot_restore_skips_an_own_exit_only() {
    let core = test_core();
    let id = Uuid::new_v4();
    exiting_terminal(&core, id);
    let mut t = meta(&core, id);
    assert!(should_boot_restore(&t), "premise: a restorable terminal");
    t.stays_exited_ms = Some(5);
    assert!(!should_boot_restore(&t));
    t.stays_exited_ms = None;
    t.auto_restore = false;
    assert!(!should_boot_restore(&t), "auto_restore still decides");
}

/// The session-end top-up forgets own exits stamped within the grace (a
/// shell the logoff killed before the service heard WM_QUERYENDSESSION),
/// and keeps older ones (the user's `exit` an hour ago stays exited).
#[test]
fn a_session_end_forgets_only_recent_own_exits() {
    let core = test_core();
    let (recent, old, none) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for id in [recent, old, none] {
        exiting_terminal(&core, id);
    }
    let now = 10_000_000u64;
    {
        let mut st = core.state.lock();
        st.terminal_mut(recent).unwrap().stays_exited_ms = Some(now - 2_000);
        st.terminal_mut(old).unwrap().stays_exited_ms = Some(now - 3_600_000);
    }
    let mut st = core.state.lock();
    assert!(forget_recent_ends(&mut st, now), "something changed");
    assert_eq!(st.terminal(recent).unwrap().stays_exited_ms, None, "recent: the session end's doing");
    assert_eq!(st.terminal(old).unwrap().stays_exited_ms, Some(now - 3_600_000), "old: the user's own exit");
    assert_eq!(st.terminal(none).unwrap().stays_exited_ms, None);
    assert!(!forget_recent_ends(&mut st, now), "idempotent");
}
