//! Pulse — persistent terminal manager.
//!
//! One binary, several roles:
//!   pulse.exe            → GUI (spawns the daemon if needed)
//!   pulse.exe --daemon   → PTY broker daemon (owns all terminals)
//!   pulse.exe --install  → copy to a stable path + register autostart
//!   pulse.exe --probe    → end-to-end self test

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod claude_hooks;
mod codex_hooks;
mod ctl;
mod daemon;
mod gui;
mod palette;
mod probe;
mod protocol;
mod ssh_transport;
mod state;
mod strip;
mod win32_input;

use std::path::PathBuf;

/// Stable install location, independent of where the binary is first run from:
/// %LOCALAPPDATA%\Pulse\bin\pulse.exe. Autostart and daemon spawns prefer
/// this so a moved/deleted build directory can't orphan the daemon.
pub fn installed_exe_path() -> Option<PathBuf> {
    Some(state::data_dir().join("bin").join("pulse.exe"))
}

/// The HKCU Run value name that autostarts the daemon. The pre-rebrand value
/// name ("TerminalControlDaemon") is deleted by the one-time data-dir
/// migration below and by uninstall_cleanup.
pub const RUN_KEY_VALUE: &str = "Pulse";

/// `CREATE_NO_WINDOW`: a console child gets a console of its own that is
/// never shown. R15 integration: EVERY console program Pulse (or a test)
/// starts outside a pseudoconsole carries it (or `DETACHED_PROCESS`) — the
/// GUI and a detached daemon have no console, so a bare spawn opened a
/// visible window (Windows Terminal, where it is the default console host,
/// left "[process exited with code N]" behind each one). Pinned by
/// `spawn_audit::every_process_spawn_is_windowless`.
///
/// R16-E (Astra 16a, Opus A): the SDK's named constant, not a literal.
pub(crate) const NO_WINDOW: u32 = windows::Win32::System::Threading::CREATE_NO_WINDOW.0;
/// `DETACHED_PROCESS`: no console at all (the service and the lifecycle
/// helper outlive every console). NEVER with `CREATE_NEW_PROCESS_GROUP`
/// (see `gui::ipc::spawn_daemon`).
pub(crate) const DETACHED_PROCESS: u32 = windows::Win32::System::Threading::DETACHED_PROCESS.0;

/// R16-E (Astra 16a, Opus A): THE constructor of every child process Pulse
/// (or a test) starts outside a pseudoconsole: a console of its own that is
/// never shown (`NO_WINDOW`). The only other is `detached_command`.
/// `spawn_audit` rejects a `Command::new` anywhere else, any
/// `creation_flags` call outside these two bodies (it would REPLACE the
/// flags set here), an alias of `Command`, and the raw process-creation
/// APIs; it also pins both bodies token for token. Pseudoconsole spawns
/// (`portable_pty`'s `CommandBuilder`) have a console that is never shown
/// and do not come through here.
pub(crate) fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    use std::os::windows::process::CommandExt as _;
    let mut c = std::process::Command::new(program);
    c.creation_flags(NO_WINDOW);
    c
}

/// R16-E: the constructor of a process with NO console (`DETACHED_PROCESS`):
/// the service and the lifecycle helper. See `hidden_command`.
pub(crate) fn detached_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    use std::os::windows::process::CommandExt as _;
    let mut c = std::process::Command::new(program);
    c.creation_flags(DETACHED_PROCESS);
    c
}
const LEGACY_RUN_KEY_VALUE: &str = "TerminalControlDaemon";
/// Pre-rebrand data-dir name (%LOCALAPPDATA%\TerminalControl); referenced
/// only by the one-time migration.
const LEGACY_DATA_DIR_NAME: &str = "TerminalControl";

/// Set by Velopack's first-run hook (the very first launch after Setup —
/// signalled via the VELOPACK_FIRSTRUN env Update.exe/Setup set on the
/// process they launch). Consumed by the GUI to show the one-time branded
/// welcome card (#34 lifecycle UI). Never set for dev builds.
pub static FIRST_RUN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn main() -> anyhow::Result<()> {
    // Velopack hook handler (#34) — MUST be the first statement of main():
    // during install/update/uninstall, Update.exe invokes this exe with
    // `--veloapp-*` args and run() dispatches the matching hook then EXITS
    // the process. Every normal arg (--daemon / --install / --probe / ctl)
    // falls through unmolested; in a non-Velopack context (dev build,
    // bin\ daemon) run() fails to locate a manifest and returns immediately.
    // Auto-apply-on-startup is OFF: update-plan Axis 4 picked the persistent
    // "restart to update" affordance — updates apply only when the user asks.
    velopack::VelopackApp::build()
        .set_auto_apply_on_startup(false)
        .on_first_run(|_| FIRST_RUN.store(true, std::sync::atomic::Ordering::Relaxed))
        .on_before_uninstall_fast_callback(|_| uninstall_cleanup())
        .run();

    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--daemon") => {
            admit_daemon_start()?;
            daemon::run()
        }
        Some("--install") => install(),
        Some("--probe") => probe::run(args.get(2).map(String::as_str)),
        // Release check: the session holders this exe carries, one JSON
        // line (arch, sha256 of the embedded bytes, the compiled-in
        // manifest sha, length). release.yml compares it to the artifacts.
        Some("--holders") => {
            println!("{}", daemon::persist::holders_manifest_json());
            Ok(())
        }
        // #34 lifecycle UI: the branded uninstall / update-transition
        // windows, run from a %TEMP% copy of this exe (the install dir is
        // being deleted/swapped underneath — a process running from
        // `current\` would image-lock it against Update.exe).
        Some("--uninstall-ui") => gui::lifecycle_ui::run_uninstall(
            args.get(2).cloned().unwrap_or_default(),
        ),
        Some("--updating-ui") => gui::lifecycle_ui::run_updating(
            args.get(2).cloned().unwrap_or_default(),
            args.get(3).cloned().unwrap_or_default(),
            args.get(4).cloned().unwrap_or_default(),
        ),
        // Controller CLI through the main exe (debug/redirected-output use;
        // `pulse-ctl.exe` — a real console binary — is the documented interface).
        Some("ctl") => std::process::exit(ctl::run(args[2..].to_vec())),
        _ => gui::run(),
    }
}

/// R12-E (Astra 8): every `--daemon` process is ADMITTED before the daemon
/// takes its instance lock. A child its starter admitted (a GUI connect,
/// `--install`: `spawn_acked` under the gate) carries the starter's current
/// nonce; anything else (the HKCU Run key at logon, a hand start, a probe)
/// takes the service gate itself and is admitted by the SAME decision
/// (`GateHeld::admit`: no update handoff holds starts, no unended start is
/// alive or unverifiable), keeping the gate until its record is published.
/// The nonce is removed from this process's environment, so nothing the
/// daemon starts inherits it.
fn admit_daemon_start() -> anyhow::Result<()> {
    use gui::daemon_gate::{admit_daemon, ADMISSION_ENV, START_GATE_WAIT};
    let nonce = std::env::var(ADMISSION_ENV).ok();
    std::env::remove_var(ADMISSION_ENV);
    let dir = state::data_dir();
    match admit_daemon(&dir, nonce.as_deref(), START_GATE_WAIT) {
        Ok(_) => Ok(()),
        Err(e) => {
            // The daemon's logger is not up yet (it starts once the lock is
            // held): one appended line says why this start did nothing.
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("daemon.log")) {
                let _ = writeln!(f, "service start (pid {}) not admitted: {e:#}", std::process::id());
            }
            Err(e)
        }
    }
}

/// Ask the daemon of `dir` to exit and wait (bounded) until the
/// single-instance `daemon.lock` is releasable. Exists for the one-time
/// legacy-dir migration only, which must hand-shake the OLD daemon (whose
/// daemon.json / daemon.lock live in the old dir) while `state::data_dir()`
/// already resolves to the new location. Its gate (a file IN the old dir) is
/// released on return, before the dir is renamed; no current Pulse starts
/// a service of the pre-rebrand dir. Every deploy of the CURRENT dir holds
/// the gate across its copy or delete (`install_in`, `uninstall_bin_in`,
/// `bin_sync_in`).
fn quiesce_daemon_in(dir: &std::path::Path) -> bool {
    gui::daemon_gate::quiesce(dir).is_some()
}

/// Bounded-retry copy: a quiesced daemon's exe IMAGE lock outlives
/// daemon.lock by milliseconds (v0.1.2, fix f, and the staging finding).
fn copy_retry(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<u64> {
    let mut last = None;
    for _ in 0..30 {
        match std::fs::copy(src, dst) {
            Ok(n) => return Ok(n),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(last.expect("at least one attempt"))
}

/// One file a deploy supplies: source and target. R14-E (Astra 12): EVERY
/// supplied file is part of the deployment: a copy that fails fails the
/// deploy, and nothing is committed (R13 only warned for pulse-ctl.exe and
/// committed `.version` over a deployment missing it).
pub(crate) struct DeployCopy {
    pub src: PathBuf,
    pub dst: PathBuf,
}

fn deploy_copies(copies: &[DeployCopy]) -> std::io::Result<()> {
    for c in copies {
        if let Some(dir) = c.dst.parent() {
            std::fs::create_dir_all(dir)?;
        }
        if c.src == c.dst {
            continue;
        }
        copy_retry(&c.src, &c.dst).map_err(|e| std::io::Error::new(e.kind(), format!("{} not copied: {e}", c.dst.display())))?;
    }
    Ok(())
}

/// R14-E (Astra 12): THE deployed predicate (`daemon_gate::is_deployed`)
/// over exactly the files this deploy supplies: `bin\.version` names
/// `version` and every target holds its source's bytes.
pub(crate) fn deployed_as(dir: &std::path::Path, version: &str, copies: &[DeployCopy]) -> bool {
    gui::daemon_gate::is_deployed(&dir.join("bin"), version, &deploy_files(copies))
}

/// `(target, source)` of every file a deploy supplies.
fn deploy_files(copies: &[DeployCopy]) -> Vec<(&std::path::Path, Option<&std::path::Path>)> {
    copies.iter().map(|c| (c.dst.as_path(), Some(c.src.as_path()))).collect()
}

/// R15-E (Astra 14): after the copies, before the commit: every target
/// holds its source's bytes (a full comparison, recorded in bin's
/// deployment manifest so the next boot's check reads no content).
fn verify_deploy(dir: &std::path::Path, copies: &[DeployCopy]) -> Result<(), String> {
    gui::daemon_gate::verify_copies(&dir.join("bin"), &deploy_files(copies))
}

/// What `install_in` did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Installed {
    /// The files were replaced and the service started (its ack).
    Deployed(gui::daemon_gate::Ack),
    /// R14-E: bin\ already held exactly this deployment: nothing was
    /// stopped or replaced; a service was started only if none ran (its
    /// ack: `Exited` when one already holds the lock).
    AlreadyDeployed(gui::daemon_gate::Ack),
}

/// R11-E/R12-E: `--install`'s deploy of `version` into `dir`, under the
/// service gate from its quiesce through the copies AND the start: no Pulse
/// process starts the old `bin\pulse.exe` between the quiesce and the copy,
/// and the installed service is started through `spawn_acked` (the one
/// admission decision, then ready-or-exit) before the gate is released.
/// R12-E (Astra 8/9): a quiesce that did not stop the service (it still
/// holds its lock, or an unended start is alive or unverifiable) replaces
/// NOTHING; an update handed off to ANOTHER version holds this deploy too
/// (nothing copied, nothing started); only a deploy of the update's exact
/// target ends its hold. `mid` runs with the gate held, after the quiesce,
/// before the copies (tests).
///
/// R13-E (Astra 14, Neon 2 N12-7), in this order under one gate hold:
/// 1. whether this version may be deployed at all (`may_deploy`) is decided
///    BEFORE the service is stopped: a refused install stops nothing;
/// 2. the quiesce (`quiesce_held`);
/// 3. `bin\.version` is withdrawn before any executable is replaced (a
///    deploy that fails half-way never leaves the OLD version's claim over
///    new bytes);
/// 4. the copies;
/// 5. `bin\.version` committed (durably), then the update's hold ended, by
///    the generation step 1 saw: the deployment metadata LAST.
///
/// R14-E (Astra 12): between 1 and 2, THE deployed predicate over exactly
/// the files supplied (`deployed_as`): bin\ that already holds them is not
/// stopped or replaced (R13 quiesced a correct service for a second
/// install); and every supplied file must be copied before the commit.
pub(crate) fn install_in(
    dir: &std::path::Path,
    version: &str,
    copies: &[DeployCopy],
    daemon: &mut std::process::Command,
    mid: &dyn Fn(),
) -> anyhow::Result<Installed> {
    use gui::daemon_gate::{acquire_with, quiesce_held, spawn_acked, ACK_WAIT, QUIESCE_GATE_WAIT};
    let deadline = std::time::Instant::now() + QUIESCE_GATE_WAIT;
    let gate = acquire_with(dir, QUIESCE_GATE_WAIT, &|| {})?;
    let deploy = gate.may_deploy(version)?;
    if deployed_as(dir, version, copies) {
        log::info!("install: v{version} is already deployed in bin\\: nothing stopped or replaced");
        deploy.deployed();
        return Ok(Installed::AlreadyDeployed(spawn_acked(&gate, daemon, ACK_WAIT)?));
    }
    quiesce_held(&gate, deadline, &|| {})
        .map_err(|e| anyhow::anyhow!("the running service could not be stopped ({e:#}): nothing was replaced"))?;
    mid();
    let sidecar = dir.join("bin").join(".version");
    withdraw_sidecar(&sidecar).map_err(|e| anyhow::anyhow!("{e}: nothing was replaced"))?;
    deploy_copies(copies).map_err(|e| anyhow::anyhow!("{e}: the deployment is incomplete and not recorded; run --install again"))?;
    verify_deploy(dir, copies).map_err(|e| anyhow::anyhow!("{e}: the deployment is not recorded; run --install again"))?;
    commit_sidecar(&sidecar, version).map_err(|e| anyhow::anyhow!("{e}"))?;
    deploy.deployed();
    Ok(Installed::Deployed(spawn_acked(&gate, daemon, ACK_WAIT)?))
}

/// R13-E: before any executable in bin\ is replaced or removed, its
/// `.version` claim goes (absent is the truthful "unknown": the next
/// bin-sync redeploys). A claim that cannot be withdrawn stops the deploy.
fn withdraw_sidecar(sidecar: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_file(sidecar) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("the deployed version ({}) could not be withdrawn: {e}", sidecar.display())),
    }
}

/// R13-E: the deployment's commit, after every copy succeeded: written,
/// flushed and renamed into place.
fn commit_sidecar(sidecar: &std::path::Path, version: &str) -> Result<(), String> {
    daemon::privfile::write_durable(sidecar, version.as_bytes(), false).map_err(|e| format!("the deployed version could not be recorded ({}): {e}", sidecar.display()))
}

/// R11-E/R12-E: the uninstall hook's removal of `dir\bin`, under the
/// service gate from its quiesce through the delete. Without the gate (it
/// stayed busy past the hook's bound), or when the quiesce did not stop the
/// service (R12-E: a live image would fail the delete half-way, after other
/// files had gone; an unended start could still take the lock), bin\ is
/// left in place. `mid` as in `install_in`. True when bin\ is gone.
pub(crate) fn uninstall_bin_in(dir: &std::path::Path, mid: &dyn Fn()) -> bool {
    use gui::daemon_gate::{quiesce_with, UNINSTALL_GATE_WAIT};
    let gate = match quiesce_with(dir, UNINSTALL_GATE_WAIT, &|| {}) {
        Ok(gate) => gate,
        Err(e) => {
            log::error!("uninstall: {e:#}: bin\\ left in place");
            return false;
        }
    };
    mid();
    // Bounded retry (staging-proof finding): the daemon's exe IMAGE lock
    // lives until the process fully terminates — a single remove_dir_all
    // fired in that window deletes pulse-ctl.exe/.version and then fails on
    // pulse.exe, stranding a half-deleted bin\.
    let bin = dir.join("bin");
    let mut gone = false;
    for _ in 0..30 {
        if std::fs::remove_dir_all(&bin).is_ok() || !bin.exists() {
            gone = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    drop(gate);
    gone
}

/// R11-E/R12-E: bin-sync's deploy of `version` (from `current`, plus its
/// sibling pulse-ctl.exe) into `dir\bin`, under the service gate from the
/// quiesce through the copies and the sidecar; a successful deploy of an
/// update's exact target ends its hold on starts (`GateHeld::deployed`).
/// Without the gate, or when the quiesce did not stop the service, or while
/// an update to ANOTHER version holds, nothing is copied (the next boot
/// retries). The sidecar is read again UNDER the gate (another deployer may
/// have finished while this one waited). Ok(true): deployed now; Ok(false):
/// already deployed.
pub(crate) fn bin_sync_in(dir: &std::path::Path, current: &std::path::Path, version: &str) -> Result<bool, String> {
    bin_sync_in_with(dir, current, version, &|| {})
}

/// `bin_sync_in` with the gate's `on_blocked` (tests).
pub(crate) fn bin_sync_in_with(
    dir: &std::path::Path,
    current: &std::path::Path,
    version: &str,
    on_blocked: &dyn Fn(),
) -> Result<bool, String> {
    use gui::daemon_gate::{acquire_with, quiesce_held, QUIESCE_GATE_WAIT};
    let target = dir.join("bin").join("pulse.exe");
    let sidecar = target.with_file_name(".version");
    // R14-E (Astra 12): the files this deploy supplies, decided once: the
    // same set is checked (THE deployed predicate, before and under the
    // gate) and copied.
    let ctl_source = current.with_file_name("pulse-ctl.exe");
    let mut copies = vec![DeployCopy { src: current.to_path_buf(), dst: target.clone() }];
    if ctl_source.exists() {
        copies.push(DeployCopy { src: ctl_source, dst: target.with_file_name("pulse-ctl.exe") });
    } else {
        log::warn!("bin-sync: no sibling pulse-ctl.exe; controller CLI not deployed");
    }
    if deployed_as(dir, version, &copies) {
        return Ok(false);
    }
    let deployed = std::fs::read_to_string(&sidecar).unwrap_or_default();
    log::info!("bin-sync: deployed '{}' != packaged '{version}' — deploying into {}", deployed.trim(), target.display());
    let deadline = std::time::Instant::now() + QUIESCE_GATE_WAIT;
    let gate = acquire_with(dir, QUIESCE_GATE_WAIT, on_blocked).map_err(|e| format!("bin-sync: {e:#}; nothing copied, will retry next boot"))?;
    // R13-E (N12-7): under the gate, and BEFORE anything is stopped: may
    // this version go in at all, and is it there already (another deployer
    // finished, and maybe started its service, while this one waited)?
    let deploy = gate.may_deploy(version).map_err(|e| format!("bin-sync: {e:#}; nothing copied, will retry next boot"))?;
    if deployed_as(dir, version, &copies) {
        log::info!("bin-sync: v{version} was deployed while this one waited for the gate");
        deploy.deployed();
        return Ok(false);
    }
    quiesce_held(&gate, deadline, on_blocked).map_err(|e| format!("bin-sync: {e:#}; nothing copied, will retry next boot"))?;
    withdraw_sidecar(&sidecar).map_err(|e| format!("bin-sync: {e}; nothing copied, will retry next boot"))?;
    deploy_copies(&copies).map_err(|e| format!("bin-sync: copy failed ({e}); will retry next boot"))?;
    verify_deploy(dir, &copies).map_err(|e| format!("bin-sync: {e}; not recorded, will retry next boot"))?;
    // Sidecar written LAST, only after a successful copy — a failed sync
    // must retry next boot, never lie about the deployed version.
    commit_sidecar(&sidecar, version).map_err(|e| format!("bin-sync: {e}"))?;
    deploy.deployed();
    log::info!("bin-sync: deployed v{version}");
    Ok(true)
}

/// One-time rebrand migration: move the ENTIRE pre-rebrand data dir
/// (`<parent>\TerminalControl` — journals, state.json, gui.json, backups,
/// probes, ctl-tokens, logs) to the new location (`state::data_dir()`,
/// `<parent>\Pulse`), preserving every byte via a same-volume rename.
///
/// Invariants:
/// - Runs ONLY when the old dir exists, looks like ours (state.json /
///   journals\ / bin\ marker), and the new dir does not exist yet — a second
///   run is a provable no-op, and a fresh install (no old dir) never enters.
/// - The OLD daemon is quiesced first via its own daemon.json/daemon.lock
///   (the existing shutdown handshake), so the move never races live journal
///   writes; its sessions relaunch from journals under the new dir exactly
///   like a reboot restore.
/// - Old-named binaries (terminal-control.exe / tc.exe) and the bin-sync
///   `.version` sidecar are removed from the moved `bin\` (bounded retry —
///   the old daemon's exe image lock outlives the lock file by milliseconds);
///   the caller then deploys pulse.exe / pulse-ctl.exe into the same bin\.
/// - The legacy HKCU Run value is deleted (real profile only, never from a
///   TC_DATA_DIR sandbox); the caller registers the new "Pulse" value.
///
/// The old dir is derived as a SIBLING of the new one, so a TC_DATA_DIR
/// sandbox exercises the whole path (old = `<sandbox-parent>\TerminalControl`)
/// without ever touching %LOCALAPPDATA%.
///
/// Returns true when a migration happened.
pub fn migrate_legacy_data_dir() -> bool {
    let new = state::data_dir();
    let Some(parent) = new.parent().map(std::path::Path::to_path_buf) else {
        return false;
    };
    let old = parent.join(LEGACY_DATA_DIR_NAME);
    if !old.is_dir() || new.exists() {
        return false;
    }
    // Only migrate a dir that is provably ours — never relocate a stranger's
    // directory that merely shares the old name.
    let looks_like_ours = old.join("state.json").is_file()
        || old.join("journals").is_dir()
        || old.join("bin").is_dir();
    if !looks_like_ours {
        log::warn!(
            "legacy dir {} exists but has no state.json/journals/bin — not migrating it",
            old.display()
        );
        return false;
    }
    log::info!("migrating data dir {} -> {}", old.display(), new.display());
    println!("Migrating data from {} to {} ...", old.display(), new.display());
    if !quiesce_daemon_in(&old) {
        // The rename below fails on any open handle; warn-and-try matches the
        // install() copy discipline (the rename is the honest failure point).
        println!("warning: old daemon still holds daemon.lock; move may fail");
    }
    // Same-volume rename: atomic for the tree, byte-identical journals, no
    // copy window. Bounded retry — the old daemon's handles (gui.log via a
    // lingering GUI, the exe image in bin\) can outlive the lock release.
    let mut moved = false;
    for _ in 0..50 {
        match std::fs::rename(&old, &new) {
            Ok(()) => {
                moved = true;
                break;
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
    if !moved {
        // Nothing was harmed: rename either fully succeeds or leaves the old
        // tree in place. Say so and let the caller proceed as a fresh
        // install; the next --install retries the migration.
        println!(
            "ERROR: could not move {} (files in use?). Close anything using it and re-run --install.",
            old.display()
        );
        log::error!("data-dir migration rename failed; old dir left untouched");
        return false;
    }
    // The moved bin\ still holds the old-named binaries and the bin-sync
    // sidecar. Drop them: the sidecar would otherwise tell a same-version
    // bin-sync "already deployed" while pulse.exe does not exist yet, and
    // the old exes are dead weight the moment the Run key flips.
    for stale in ["terminal-control.exe", "tc.exe", ".version"] {
        let p = new.join("bin").join(stale);
        if !p.exists() {
            continue;
        }
        for _ in 0..30 {
            if std::fs::remove_file(&p).is_ok() || !p.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    // Retire the legacy autostart value (real profile only — a sandbox never
    // wrote one). The caller writes the new "Pulse" value.
    if !state::data_dir_overridden() {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        if let Ok(key) = hkcu.open_subkey_with_flags(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
            winreg::enums::KEY_SET_VALUE,
        ) {
            let _ = key.delete_value(LEGACY_RUN_KEY_VALUE);
        }
    }
    println!("Migrated. Sessions and journals moved to {}", new.display());
    log::info!("data-dir migration complete");
    true
}

/// Bin-sync (#34, update-plan Axis 0-C: "Velopack delivers, --install
/// deploys"). Velopack owns `%LOCALAPPDATA%\AIPulseDaily.Pulse\current\`;
/// the load-bearing runtime path stays `installed_exe_path()` (bin\) — the
/// GUI's daemon-spawn preference, the daemon's Run-key self-heal, and the
/// ~/.codex hook entries all point there, and the daemon never
/// runs from Velopack's dir (so an update apply never contends with the
/// daemon's image lock).
///
/// Called at the top of every GUI boot in a Velopack-installed context:
/// when the `bin\.version` sidecar differs from this build, quiesce the
/// daemon, copy pulse.exe + pulse-ctl.exe from `current\` into `bin\`,
/// and write the sidecar. First install, updates and repairs all funnel
/// through this ONE deploy path — the proven `--install` dance.
///
/// Under `TC_DATA_DIR` the whole operation is contained by construction:
/// data_dir()/bin, daemon.json and daemon.lock all resolve inside the
/// override, and no Run key is written here (the daemon's own
/// install_autostart carries the TC_DATA_DIR gate). The staging proof
/// depends on that containment.
pub fn sync_bin_install() {
    use velopack::locator::{auto_locate_app_manifest, LocationContext};
    if auto_locate_app_manifest(LocationContext::FromCurrentExe).is_err() {
        return; // not a Velopack install (dev/portable build) — bin\ is not ours to manage
    }
    // Rebrand migration first (no-op unless the legacy TerminalControl dir
    // exists and the new one doesn't): a Velopack Setup.exe run on a machine
    // with a pre-rebrand --install must inherit its sessions, not orphan
    // them. The Velopack-context gate above keeps dev/portable runs inert.
    let migrated = migrate_legacy_data_dir();
    let current = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            log::error!("bin-sync: no current exe ({e}); will retry next boot");
            return;
        }
    };
    // R10-E/R11-E: the service gate is held from the quiesce through the
    // copies and the sidecar (`bin_sync_in`), so no Pulse process starts the
    // OLD bin\pulse.exe in between; a deploy after an update ends the
    // update's hold on starts.
    match bin_sync_in(&state::data_dir(), &current, env!("CARGO_PKG_VERSION")) {
        Ok(true) if migrated => {
            // A migration just retired <old>\bin\tc.exe — the user's
            // consented ~/.codex hook entry (if any) still names it.
            // Point it at the freshly deployed pulse-ctl.exe.
            if let Some(target) = installed_exe_path() {
                repair_codex_hook_command(&target.with_file_name("pulse-ctl.exe"));
            }
        }
        Ok(_) => {}
        Err(e) => log::error!("{e}"),
    }
}

/// Rebrand follow-up: the native-Windows codex hook entry the user consented
/// to (task #30) PERSISTS the controller-CLI path inside `~/.codex/hooks.json`
/// (plus a trust hash over that command in config.toml). After the data-dir
/// migration that path names the retired `...\TerminalControl\bin\tc.exe`, so
/// the hook would silently die. Re-run the existing never-clobber merge with
/// the new pulse-ctl.exe path — it updates OUR group in place and re-derives
/// the trust hash, leaving every user entry untouched.
///
/// Strictly repair-only: if hooks.json is absent or carries no `__codex-hook`
/// entry, consent was never given and NOTHING is written. WSL/ssh codex lanes
/// and the claude lanes embed no Windows exe path (POSIX `~/.tc` scripts /
/// per-launch argv injection) — nothing to repair there.
///
/// `TC_HOOK_HOME` overrides the home dir for sandboxed staging proofs (same
/// spirit as TC_DATA_DIR; dirs::home_dir ignores USERPROFILE on Windows).
fn repair_codex_hook_command(ctl_exe: &std::path::Path) {
    let home = std::env::var_os("TC_HOOK_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir);
    let Some(home) = home else { return };
    let codex_home = home.join(".codex");
    let hooks_file = codex_home.join("hooks.json");
    let Ok(body) = std::fs::read_to_string(&hooks_file) else {
        return; // no codex hooks installed — nothing to repair
    };
    if !body.contains(codex_hooks::TC_HOOK_SUBCOMMAND) {
        return; // no entry of ours — consent was never given; never install unasked
    }
    if !ctl_exe.is_file() {
        return;
    }
    let Some(command) = codex_hooks::windows_hook_command_for_exe(ctl_exe) else {
        return; // path not expressible for cmd /C — leave the old entry; the
                // GUI's consent lane reports install problems interactively
    };
    let target = codex_hooks::LocalTarget {
        access_home: codex_home,
        codex_hooks_path: hooks_file.to_string_lossy().into_owned(),
        command,
        script: None,
    };
    match codex_hooks::install_local(&target) {
        Ok(outcome) => log::info!("codex hook path repair: {outcome:?}"),
        Err(e) => log::warn!("codex hook path repair failed: {e}"),
    }
}

/// Velopack `--veloapp-uninstall` fast hook (#34): remove the artifacts this
/// app manages OUTSIDE Velopack's own directory — the bin\ deploy target and
/// the HKCU Run key — after quiescing the daemon. The DATA DIR (state.json,
/// journals\, gui.json, backups\) is deliberately KEPT: a reinstall restores
/// every session; full purge is documented as "delete
/// %LOCALAPPDATA%\Pulse". Hook entries in ~/.codex are
/// left in place (inert without pulse-ctl.exe; user-owned files). Velopack
/// terminates the hook after 30s — quiesce is bounded well under that.
fn uninstall_cleanup() {
    // Branded "Uninstalling… → Uninstalled" window (#34 lifecycle UI),
    // spawned FIRST so it covers the quiesce; it runs from a %TEMP% copy so
    // it survives (and never image-locks) the install-dir deletion.
    // v0.1.2: the REAL install root rides argv — the hook exe runs from
    // `<root>\current\`, the %TEMP% helper can't self-locate, and the old
    // hardcoded `AIPulseDaily.Pulse` check watched the wrong dir for any
    // packId-isolated install (and lied "Uninstalled" at its 30s cap).
    let root = velopack::locator::auto_locate_app_manifest(
        velopack::locator::LocationContext::FromCurrentExe,
    )
    .map(|l| l.get_root_dir().to_string_lossy().into_owned())
    .unwrap_or_default();
    spawn_lifecycle_helper(&["--uninstall-ui", &root]);
    // The Run key is a real-profile global: a TC_DATA_DIR sandbox never
    // wrote one (install_autostart is gated), so never delete it from one.
    if !state::data_dir_overridden() {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        if let Ok(key) = hkcu.open_subkey_with_flags(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
            winreg::enums::KEY_SET_VALUE,
        ) {
            let _ = key.delete_value(RUN_KEY_VALUE);
            // Pre-rebrand value, in case an ancient install never migrated.
            let _ = key.delete_value(LEGACY_RUN_KEY_VALUE);
        }
    }
    // R11-E (N10-5): quiesce, then delete bin\ with the service gate held
    // throughout (an open GUI's reconnect cannot start bin\pulse.exe in
    // between).
    let _ = uninstall_bin_in(&state::data_dir(), &|| {});
}

/// Copy this exe to %TEMP% and run it detached with `args` (#34 lifecycle
/// UI). The copy is what lets the window outlive — and never image-lock —
/// the Velopack install dir while Update.exe swaps or deletes it; the helper
/// self-deletes its temp copy on exit (lifecycle_ui). Best-effort: lifecycle
/// chrome must never block the actual install/update/uninstall work.
pub fn spawn_lifecycle_helper(args: &[&str]) {
    let run = || -> std::io::Result<()> {
        let me = std::env::current_exe()?;
        let dst = std::env::temp_dir().join(format!("pulse-lifecycle-{}.exe", std::process::id()));
        std::fs::copy(&me, &dst)?;
        crate::detached_command(&dst)
            .args(args)
            // v0.1.2 field bug A: the spawner usually runs from `current\`
            // (Start-Menu shortcut and Update.exe relaunches both set
            // WorkingDirectory=<root>\current), and an inherited CWD is an
            // open directory handle that blocks Update.exe's `current\`
            // rename (update) and the root rmdir (uninstall) — the helper's
            // exe lives in %TEMP%, so Update.exe's process sweep never kills
            // it and its CWD wins. Pin it to %TEMP% (proven unblocker).
            .current_dir(std::env::temp_dir())
            .spawn()?;
        Ok(())
    };
    if let Err(e) = run() {
        log::warn!("lifecycle helper spawn failed: {e}");
    }
}

/// Copy this binary to the stable path, point autostart at it, and start the
/// daemon from there. Any daemon already running from an old path is asked to
/// shut down first so the single-instance lock is released.
fn install() -> anyhow::Result<()> {
    let Some(target) = installed_exe_path() else {
        anyhow::bail!("could not resolve install path");
    };
    let current = std::env::current_exe()?;

    // One-time rebrand migration (no-op unless the legacy TerminalControl
    // data dir exists and the new one doesn't). Runs BEFORE the quiesce
    // below: the old daemon lives in the old dir and must be hand-shaken
    // there; everything after this line operates on the new layout.
    let migrated = migrate_legacy_data_dir();

    // The controller CLI ships alongside: copy a sibling pulse-ctl.exe when
    // the build produced one (missing = a single-bin `cargo run` build — warn
    // and continue, the main exe still works).
    let ctl_target = target.with_file_name("pulse-ctl.exe");
    let ctl_source = current.with_file_name("pulse-ctl.exe");
    let mut copies = vec![DeployCopy { src: current.clone(), dst: target.clone() }];
    if ctl_source.exists() {
        copies.push(DeployCopy { src: ctl_source, dst: ctl_target.clone() });
    } else {
        println!(
            "warning: no sibling pulse-ctl.exe next to this binary; controller CLI not installed"
        );
    }

    // Launch the daemon from the installed path. DETACHED_PROCESS only —
    // CREATE_NEW_PROCESS_GROUP would start the daemon with Ctrl+C disabled,
    // and ConPTY children inherit that: native commands in every terminal
    // would ignore Ctrl+C (see gui::ipc::spawn_daemon).
    let mut daemon = crate::detached_command(&target);
    {
        daemon
            .arg("--daemon")
            // v0.1.2 field bug A (hygiene): never let the long-lived daemon
            // inherit a CWD inside the Velopack `current\` dir — an open CWD
            // handle there blocks the update swap / uninstall rmdir. The
            // data dir exists (created above) and outlives every install.
            .current_dir(state::data_dir());
    }

    // R11-E/R12-E: ask a running daemon to exit, replace the binaries and
    // start the installed daemon (admitted, then acked: ready-or-exit) all
    // under the service gate — no Pulse GUI's reconnect starts the old
    // bin\pulse.exe in between. A service that did not stop, or an update to
    // another version in progress, replaces nothing (an error).
    let (ack, kept) = match install_in(&state::data_dir(), env!("CARGO_PKG_VERSION"), &copies, &mut daemon, &|| {})? {
        Installed::Deployed(ack) => (ack, false),
        Installed::AlreadyDeployed(ack) => (ack, true),
    };
    if kept {
        println!("bin\\ already holds this build: nothing was stopped or replaced");
    }
    if ctl_target.exists() {
        println!("Installed controller CLI to {}", ctl_target.display());
    }

    // A migration retired the old-named controller the user's consented
    // ~/.codex hook entry points at — repoint it at the CLI just deployed.
    if migrated {
        repair_codex_hook_command(&ctl_target);
    }

    // Register autostart pointing at the installed copy. The Run key is a
    // real-profile global: a TC_DATA_DIR sandbox install must never repoint
    // the machine's actual autostart at a scratch binary (matches the
    // daemon's gated self-heal and uninstall_cleanup's assumption above).
    if !state::data_dir_overridden() {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        if let Ok((key, _)) =
            hkcu.create_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run")
        {
            key.set_value(
                RUN_KEY_VALUE,
                &format!("\"{}\" --daemon", target.display()),
            )?;
        }
    } else {
        println!("sandbox (TC_DATA_DIR): autostart not registered");
    }

    println!("Installed to {}", target.display());
    let launched = match ack {
        gui::daemon_gate::Ack::Ready => "daemon launched".to_string(),
        gui::daemon_gate::Ack::Exited if kept => "the daemon already running was kept".to_string(),
        gui::daemon_gate::Ack::Exited => "the daemon exited at once (another instance holds its lock? see daemon.log)".to_string(),
        gui::daemon_gate::Ack::Killed(why) | gui::daemon_gate::Ack::Unended(why) => format!("the daemon did not start: {why}"),
    };
    if state::data_dir_overridden() {
        println!("{launched}.");
    } else {
        println!("Autostart registered; {launched}.");
    }
    Ok(())
}

/// R15 integration, R16-E (Astra 16a, Opus A): a SOURCE audit, run with the
/// tests, so no process spawn can come back without a window guard. It
/// checks the constructed command itself: every child process is built by
/// one of the two constructors in this file (`hidden_command`: `NO_WINDOW`;
/// `detached_command`: `DETACHED_PROCESS`), whose bodies are pinned token for
/// token. Outside those two bodies, in every Rust source that runs on
/// Windows (`src/`, and `crates/` except the Linux holder's `unix/`), the
/// audit rejects:
/// - any `Command::new` (any spelling: a path, spaces, `<Command>::new`, a
///   function pointer);
/// - any `creation_flags` (it REPLACES the constructor's flags, so
///   `hidden_command(..).creation_flags(0)` would open a window);
/// - an alias of `Command` (`use .. Command as X`, `type X = ..Command`);
/// - the raw process-creation APIs (`CreateProcess*`, `ShellExecute*`,
///   `WinExec`).
///
/// Comments and string literals are not code: a tokenizer drops them, so
/// neither hides a spawn nor fakes a guard. Pseudoconsole spawns
/// (`portable_pty`'s `CommandBuilder`, ConPTY) have a console that is never
/// shown and are not this rule's.
///
/// The repo's PowerShell scripts may not ask for a hidden window style in
/// any spelling (Windows Terminal ignores it): they use
/// `scripts/persist-rig/nowin.ps1`'s `Start-NoWindow`.
#[cfg(test)]
pub(crate) mod spawn_audit {
    use std::path::{Path, PathBuf};

    /// The constructors and their reviewed bodies, as `tokens` spells them.
    pub(crate) const CONSTRUCTORS: [(&str, &str); 2] = [
        (
            "hidden_command",
            "{ use std : : os : : windows : : process : : CommandExt as _ ; let mut c = std : : process : : Command : : new ( program ) ; c . creation_flags ( NO_WINDOW ) ; c }",
        ),
        (
            "detached_command",
            "{ use std : : os : : windows : : process : : CommandExt as _ ; let mut c = std : : process : : Command : : new ( program ) ; c . creation_flags ( DETACHED_PROCESS ) ; c }",
        ),
    ];

    const RAW_SPAWNS: [&str; 10] = [
        "CreateProcessW",
        "CreateProcessA",
        "CreateProcessAsUserW",
        "CreateProcessAsUserA",
        "CreateProcessWithTokenW",
        "CreateProcessWithLogonW",
        "ShellExecuteW",
        "ShellExecuteA",
        "ShellExecuteExW",
        "WinExec",
    ];

    /// One token of Rust code (identifier, number or punctuation char) and
    /// its line. Comments (nested block comments too), string, raw-string,
    /// byte-string and char literals, and whitespace are dropped.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Tok {
        pub text: String,
        pub line: usize,
    }

    pub(crate) fn tokens(src: &str) -> Vec<Tok> {
        let c: Vec<char> = src.chars().collect();
        let (mut i, mut line, mut out) = (0, 1, Vec::new());
        let at = |k: usize| c.get(k).copied().unwrap_or('\0');
        let ident = |ch: char| ch == '_' || ch.is_alphanumeric();
        while i < c.len() {
            let ch = c[i];
            if ch == '\n' {
                line += 1;
                i += 1;
            } else if ch.is_whitespace() {
                i += 1;
            } else if ch == '/' && at(i + 1) == '/' {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            } else if ch == '/' && at(i + 1) == '*' {
                let mut depth = 0;
                while i < c.len() {
                    if c[i] == '/' && at(i + 1) == '*' {
                        depth += 1;
                        i += 2;
                    } else if c[i] == '*' && at(i + 1) == '/' {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        line += usize::from(c[i] == '\n');
                        i += 1;
                    }
                }
            } else if let Some(hashes) = raw_string_at(&c, i) {
                // r"..", r#".."#, br#".."#: up to `"` and the same hashes.
                let mut k = i;
                while c[k] != '"' {
                    k += 1;
                }
                k += 1;
                while k < c.len() {
                    if c[k] == '"' && (1..=hashes).all(|h| at(k + h) == '#') {
                        k += 1 + hashes;
                        break;
                    }
                    line += usize::from(c[k] == '\n');
                    k += 1;
                }
                i = k;
            } else if ch == '"' || (ch == 'b' && at(i + 1) == '"' && !(i > 0 && ident(c[i - 1]))) {
                i += if ch == 'b' { 2 } else { 1 };
                while i < c.len() && c[i] != '"' {
                    if c[i] == '\\' {
                        line += usize::from(at(i + 1) == '\n');
                        i += 1;
                    } else if c[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
                i += 1;
            } else if ch == '\'' || (ch == 'b' && at(i + 1) == '\'' && !(i > 0 && ident(c[i - 1]))) {
                // A char literal ('x', '\n', '\u{..}', b'x'), else a lifetime.
                let q = if ch == 'b' { i + 1 } else { i };
                if at(q + 1) == '\\' {
                    let mut k = q + 2;
                    while k < c.len() && c[k] != '\'' {
                        k += 1;
                    }
                    i = k + 1;
                } else if at(q + 2) == '\'' {
                    i = q + 3;
                } else {
                    // A lifetime or label: the quote alone; its name follows
                    // as an identifier.
                    out.push(Tok { text: "'".into(), line });
                    i = q + 1;
                }
            } else if ident(ch) {
                let s = i;
                while i < c.len() && ident(c[i]) {
                    i += 1;
                }
                out.push(Tok { text: c[s..i].iter().collect(), line });
            } else {
                out.push(Tok { text: ch.to_string(), line });
                i += 1;
            }
        }
        out
    }

    /// At `i`, a raw (byte) string literal's start: its number of hashes.
    fn raw_string_at(c: &[char], i: usize) -> Option<usize> {
        if i > 0 && (c[i - 1] == '_' || c[i - 1].is_alphanumeric()) {
            return None;
        }
        let mut k = i;
        if c.get(k) == Some(&'b') {
            k += 1;
        }
        if c.get(k) != Some(&'r') {
            return None;
        }
        k += 1;
        let h = c[k..].iter().take_while(|&&x| x == '#').count();
        (c.get(k + h) == Some(&'"')).then_some(h)
    }

    /// What one Rust source does wrong ("line: why"), and how many of the
    /// constructors it defines (`constructors_here`: the one file that may).
    pub(crate) fn scan_rust(src: &str, constructors_here: bool) -> (Vec<String>, usize) {
        let t = tokens(src);
        let is = |k: usize, s: &str| t.get(k).is_some_and(|x| x.text == s);
        let mut allowed: Vec<(usize, usize)> = Vec::new();
        let mut bad = Vec::new();
        if constructors_here {
            for k in 0..t.len() {
                let Some(&(name, body)) = CONSTRUCTORS.iter().find(|(n, _)| is(k, "fn") && is(k + 1, n)) else {
                    continue;
                };
                let Some(open) = (k..t.len()).find(|&j| is(j, "{")) else { continue };
                let mut depth = 0usize;
                let mut close = t.len() - 1;
                for (j, x) in t.iter().enumerate().skip(open) {
                    match x.text.as_str() {
                        "{" => depth += 1,
                        "}" => {
                            depth -= 1;
                            if depth == 0 {
                                close = j;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                let got: Vec<&str> = t[open..=close].iter().map(|x| x.text.as_str()).collect();
                if got.join(" ") != body {
                    bad.push(format!("{}: the constructor `{name}` is not the reviewed one: {}", t[k].line, got.join(" ")));
                }
                allowed.push((open, close));
            }
        }
        for (k, x) in t.iter().enumerate() {
            if allowed.iter().any(|&(a, b)| (a..=b).contains(&k)) {
                continue;
            }
            let why = match x.text.as_str() {
                "Command" => {
                    let n = k + 1 + usize::from(is(k + 1, ">"));
                    if is(n, ":") && is(n + 1, ":") && is(n + 2, "new") {
                        Some("a process built outside `crate::hidden_command`/`crate::detached_command`")
                    } else if is(k + 1, "as") {
                        Some("an alias of `Command` (its `new` would escape this audit)")
                    } else {
                        None
                    }
                }
                "type" if (k..t.len()).take_while(|&j| !is(j, ";")).any(|j| is(j, "Command")) => {
                    Some("a type alias of `Command` (its `new` would escape this audit)")
                }
                "creation_flags" => Some("`creation_flags` outside the constructors replaces their window guard"),
                s if RAW_SPAWNS.contains(&s) => Some("a raw process-creation API (no window guard of Pulse's)"),
                _ => None,
            };
            if let Some(why) = why {
                bad.push(format!("{}: {why}", x.line));
            }
        }
        (bad, allowed.len())
    }

    /// The lines of a PowerShell script that ask for a hidden window style,
    /// in any spelling: `WindowStyle` anywhere in code (a parameter, a
    /// splatted key, `ProcessWindowStyle`, a `ProcessStartInfo` property, an
    /// argument to `powershell.exe`), and any abbreviation of
    /// `-WindowStyle` (`-w`, `-wi`, `:`-joined or not) given `Hidden` or
    /// `1`, quoted or not; from `-win` on, with any value. Case is ignored,
    /// backticks (escapes and line continuations) are removed and continued
    /// lines joined. Whole-line `#` comments and `<# .. #>` blocks are
    /// skipped; a trailing comment is checked (fails closed).
    pub(crate) fn hidden_window_lines(src: &str) -> Vec<usize> {
        let mut bad = Vec::new();
        let mut in_block = false;
        let mut joined = String::new();
        let mut first = 0;
        for (n, raw) in src.lines().enumerate() {
            let t = raw.trim();
            if in_block {
                in_block = !t.contains("#>");
                continue;
            }
            if joined.is_empty() {
                if t.starts_with("<#") {
                    in_block = !t.contains("#>");
                    continue;
                }
                if t.starts_with('#') {
                    continue;
                }
                first = n + 1;
            }
            let cont = t.ends_with('`');
            joined.push_str(t.trim_end_matches('`'));
            joined.push(' ');
            if cont {
                continue;
            }
            let code = std::mem::take(&mut joined).replace('`', "").to_lowercase();
            if asks_hidden(&code) {
                bad.push(first);
            }
        }
        bad
    }

    fn asks_hidden(code: &str) -> bool {
        if code.contains("windowstyle") {
            return true;
        }
        let words: Vec<&str> = code.split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ';' | '(' | ')' | '@' | '{' | '}')).filter(|w| !w.is_empty()).collect();
        let hidden = |v: &str| matches!(v.trim_matches(|ch| ch == '\'' || ch == '"'), "hidden" | "1");
        words.iter().enumerate().any(|(k, w)| {
            let (name, joined_value) = match w.split_once(':') {
                Some((a, b)) => (a, Some(b)),
                None => (*w, None),
            };
            let Some(p) = name.strip_prefix('-') else { return false };
            if p.is_empty() || !"windowstyle".starts_with(p) {
                return false;
            }
            p.len() >= 3 || joined_value.or_else(|| words.get(k + 1).copied()).is_some_and(hidden)
        })
    }

    fn sources(dir: &Path, exts: &[&str], skip: &[&str], out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).expect("read a source dir").flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                if !skip.contains(&name.as_str()) {
                    sources(&p, exts, skip, out);
                }
            } else if p.extension().is_some_and(|x| exts.iter().any(|e| x.eq_ignore_ascii_case(e))) {
                out.push(p);
            }
        }
    }

    #[test]
    fn every_process_spawn_is_windowless() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        sources(&root.join("src"), &["rs"], &[], &mut files);
        // The Linux holder's `unix/` never runs on Windows.
        sources(&root.join("crates"), &["rs"], &["unix", "target"], &mut files);
        let main = root.join("src").join("main.rs");
        let (mut bad, mut constructors, mut calls) = (Vec::new(), 0, 0);
        for f in &files {
            let text = std::fs::read_to_string(f).expect("read a source");
            let (b, n) = scan_rust(&text, *f == main);
            constructors += n;
            calls += tokens(&text).iter().filter(|x| x.text == "hidden_command" || x.text == "detached_command").count();
            let shown = f.strip_prefix(root).unwrap_or(f).display().to_string();
            bad.extend(b.into_iter().map(|b| format!("{shown}:{b}")));
        }
        assert_eq!(constructors, CONSTRUCTORS.len(), "premise: both constructors are found in src/main.rs");
        assert!(calls >= 30, "premise: the audit sees the crate's spawns through the constructors ({calls})");
        assert!(bad.is_empty(), "process spawns without the window guard:\n{}", bad.join("\n"));
        assert_eq!(crate::NO_WINDOW, 0x0800_0000, "CREATE_NO_WINDOW");
        assert_eq!(crate::DETACHED_PROCESS, 0x0000_0008, "DETACHED_PROCESS");
        let mut scripts = Vec::new();
        sources(root, &["ps1", "psm1", "psd1"], &["target", ".git", ".claude", "node_modules"], &mut scripts);
        assert!(scripts.iter().any(|s| s.ends_with("nowin.ps1")), "premise: the scripts are scanned");
        let hidden: Vec<String> = scripts
            .iter()
            .flat_map(|f| {
                let lines = hidden_window_lines(&std::fs::read_to_string(f).unwrap_or_default());
                lines.into_iter().map(move |l| format!("{}:{l}", f.display()))
            })
            .collect();
        assert!(hidden.is_empty(), "scripts that ask for a hidden window style (Windows Terminal shows it; use nowin.ps1's Start-NoWindow): {hidden:?}");
    }
}
