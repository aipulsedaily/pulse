//! R16-E: every child process is built by one of the two windowless
//! constructors, and the audit rejects every other spelling (Rust and
//! PowerShell); `nowin.ps1` reaps a child it could not resume; equal files
//! with no readable identity are deployed (compared through held handles,
//! never recorded); the update hold is released only over BOTH executables,
//! whichever deployer and path calls `deployed()`; a Reset's effects wait
//! for the Replay of its accepted re-attach, and a Reset superseded by this
//! window's newer Attach has none.
//! Barriers are the synchronous return of the production call under test,
//! process handles, a test hook the production comparison calls while it
//! holds both files, the gate (held by the test, with the deployer's
//! `on_blocked`), and frames the GUI writes before a marker; never sleeps.

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use uuid::Uuid;

use crate::gui::daemon_gate::tests::{acquire, temp_dir};
use crate::gui::daemon_gate::{self, UpdateHeld, UpdatePending};
use crate::gui::ipc::{IpcClient, TestPeer};
use crate::gui::r11_e_tests::{fake_daemon_now, stop_fake};
use crate::protocol::{C2D, D2C};
use crate::spawn_audit::{hidden_window_lines, scan_rust};
use crate::state::{SharedState, TerminalMeta};

// ─────────────── E1: the windowless constructors and their audit ───────────────

/// Opus A / Astra 16a: the audit checks the constructed command, not a
/// nearby `creation_flags(`. A guarded spawn right next to an unguarded one
/// covers nothing (R15's 15-line window passed this), a flag call that
/// REPLACES the constructor's flags is caught, and so is every spelling of a
/// bare construction; comments and strings are not code.
#[test]
fn the_audit_rejects_every_unguarded_spelling() {
    let lines = |src: &str| -> Vec<usize> { scan_rust(src, false).0.iter().map(|b| b.split(':').next().unwrap().parse().unwrap()).collect() };
    // Adjacent: flagged (the R15 shape), then unflagged.
    let adjacent = "fn f() {\n    let a = std::process::Command::new(\"a.exe\").creation_flags(crate::NO_WINDOW).spawn();\n    let b = std::process::Command::new(\"b.exe\").spawn();\n}\n";
    assert_eq!(lines(adjacent), vec![2, 2, 3], "both bare constructions and the flag call: {:?}", scan_rust(adjacent, false).0);
    // The constructors, adjacent to a bare one: only the bare one.
    let mixed = "fn f() {\n    let a = crate::hidden_command(\"a.exe\").spawn();\n    let b = Command::new(\"b.exe\").spawn();\n    let c = crate::detached_command(\"c.exe\").spawn();\n}\n";
    assert_eq!(lines(mixed), vec![3]);
    // Every other spelling.
    for (src, line) in [
        ("let a = crate::hidden_command(\"a\").creation_flags(0).spawn();", 1),
        ("let a = Command\n    ::\n    new(\"a\");", 1),
        ("let a = <Command>::new(\"a\");", 1),
        ("let f = Command::new;", 1),
        ("use std::process::Command as Cmd;\nlet a = Cmd::new(\"a\");", 1),
        ("type Cmd = std::process::Command;", 1),
        ("unsafe { CreateProcessW(None, cmd, None, None, false, 0, None, None, &si, &mut pi) };", 1),
        ("fn g() { /* nested /* block */ */ let a = std::process::Command::new(\"a\"); }", 1),
    ] {
        assert_eq!(lines(src), vec![line], "{src}");
    }
    // Not code: comments, strings, raw strings, chars.
    let quiet = "// Command::new(\"x\")\n/* Command::new(\"y\") creation_flags(0) */\nlet s = \"Command::new(z)\";\nlet r = r#\"Command::new(\"w\") creation_flags\"#;\nlet c = '\"'; let l: &'static str = \"\";\nlet t = crate::hidden_command(\"ok\");\n";
    assert_eq!(scan_rust(quiet, false).0, Vec::<String>::new());
    // A constructor whose body is not the reviewed one.
    let changed = "fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {\n    use std::os::windows::process::CommandExt as _;\n    let mut c = std::process::Command::new(program);\n    c.creation_flags(0);\n    c\n}\n";
    let (bad, n) = scan_rust(changed, true);
    assert_eq!(n, 1);
    assert!(bad.len() == 1 && bad[0].contains("not the reviewed one"), "{bad:?}");
    // The real main.rs: both constructors, reviewed, nothing else.
    let main = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("main.rs")).unwrap();
    assert_eq!(scan_rust(&main, true), (Vec::new(), 2));
}

/// Astra 16a: every spelling of a hidden window style in a script.
#[test]
fn the_script_audit_catches_every_spelling_of_a_hidden_window() {
    for src in [
        "Start-Process wsl.exe -WindowStyle Hidden",
        "start-process wsl.exe -windowstyle hidden",
        "Start-Process wsl.exe -WindowStyle:Hidden",
        "Start-Process wsl.exe -WindowStyle 'Hidden'",
        "Start-Process wsl.exe -WindowStyle 1",
        "Start-Process wsl.exe -Win Normal",
        "Start-Process wsl.exe -Wi \"hidden\"",
        "powershell.exe -w hidden -File x.ps1",
        "powershell.exe -W:Hidden -File x.ps1",
        "$a = @{ FilePath = 'wsl.exe'; WindowStyle = 'Hidden' }",
        "$psi.WindowStyle = [System.Diagnostics.ProcessWindowStyle]::Hidden",
        "Start-Process wsl.exe -Window`Style Hidden",
        "Start-Process wsl.exe `\n    -WindowStyle `\n    Hidden",
        "& pwsh -NoProfile -w 1 -c x",
        "$x = 1; Start-Process cmd -WindowStyle Hidden # comment",
    ] {
        assert_eq!(hidden_window_lines(src), vec![1], "{src}");
    }
    for src in [
        "# Start-Process -WindowStyle Hidden is not enough",
        "<#\nStart-Process -WindowStyle Hidden\n#>",
        "Start-Process -FilePath $Exe -PassThru -NoNewWindow -Wait",
        "Get-Content x -Wait",
        "Format-Table -Width 80",
        "powershell.exe -w 0 -File x.ps1",
        "$p = Start-NoWindow 'wsl.exe -l -q'",
    ] {
        assert_eq!(hidden_window_lines(src), Vec::<usize>::new(), "{src}");
    }
}

/// What console program `pid` was given, seen by attaching to it: Ok — it
/// has a console, with `Some(visible)` its console window's visibility
/// (`None`: no window at all); Err — it has no console (AttachConsole's
/// error, after `settle` of retries: a process still initializing is not
/// yet attachable). Only a CONSOLE-LESS caller can attach (the probe child).
fn console_of_pid(pid: u32, settle: Duration) -> Result<Option<bool>, u32> {
    use windows::Win32::System::Console::{AttachConsole, FreeConsole, GetConsoleWindow};
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    let end = std::time::Instant::now() + settle;
    loop {
        // SAFETY: attach, read the window handle, detach — this process's
        // own console state only (it has none before and after).
        match unsafe { AttachConsole(pid) } {
            Ok(()) => {
                let hwnd = unsafe { GetConsoleWindow() };
                let visible = (!hwnd.is_invalid()).then(|| unsafe { IsWindowVisible(hwnd) }.as_bool());
                unsafe {
                    let _ = FreeConsole();
                }
                return Ok(visible);
            }
            Err(e) if std::time::Instant::now() >= end => return Err((e.code().0 as u32) & 0xFFFF),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// The probe (a child of the constructor test, not a test), started by
/// `detached_command`: a process with NO console in every build (the
/// release test binary is even a GUI-subsystem program) — the GUI's own
/// situation. It starts a real console program, `ping.exe` (bounded, it
/// starts nothing itself), through each constructor and looks at what that
/// program got. The report goes to a file: the std handles are not to be
/// trusted around AttachConsole/FreeConsole.
#[test]
#[ignore = "a child process of the r16 constructor test"]
fn constructor_probe_child() {
    let Some(out) = std::env::var_os("PULSE_R16E_PROBE_OUT") else { return };
    let mut report = Vec::new();
    let mut mine = [0u32; 8];
    // SAFETY: a buffer this frame owns, sized by the slice.
    let n = unsafe { windows::Win32::System::Console::GetConsoleProcessList(&mut mine) };
    report.push(format!("PROBE-CONSOLE={n}"));
    for (label, mut cmd, settle) in [
        ("HIDDEN", crate::hidden_command("ping.exe"), Duration::from_secs(10)),
        ("DETACHED", crate::detached_command("ping.exe"), Duration::from_secs(2)),
    ] {
        let mut child = cmd.args(["-n", "10", "127.0.0.1"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("ping.exe");
        let seen = console_of_pid(child.id(), settle);
        let alive = matches!(child.try_wait(), Ok(None));
        let _ = child.kill();
        let _ = child.wait();
        report.push(match seen {
            Ok(None) => format!("{label} console=yes window=none alive={alive}"),
            Ok(Some(v)) => format!("{label} console=yes window=visible:{v} alive={alive}"),
            Err(code) => format!("{label} console=no err={code} alive={alive}"),
        });
    }
    std::fs::write(out, report.join("\n")).expect("report");
}

/// Astra 16a ("check the constructed command itself"): what the two
/// constructors build, observed on a real CONSOLE program (what production
/// starts: ssh.exe, cmd.exe, wsl.exe) from a console-less starter (the GUI's
/// situation). `hidden_command`'s child HAS a console — of its own, and no
/// visible window (none, or a hidden one); `detached_command`'s child has
/// none. Witnesses: the probe really has no console (so its attaches are
/// meaningful) and both children were still running when looked at.
///
/// R16 CI: the release test binary is a GUI-subsystem program (the
/// crate's `windows_subsystem`), for which CREATE_NO_WINDOW means nothing,
/// and a runner may give the test no console: the observation therefore
/// never uses the test binary as the observed child, and runs in a probe
/// started console-less on purpose — the same in debug and release, with or
/// without a console here. The control "a bare Command from a console-less
/// parent opens a visible window" is not run: it would show a window.
#[test]
fn the_constructors_build_windowless_children() {
    let out = std::env::temp_dir().join(format!("pulse-r16e-probe-{}.txt", Uuid::new_v4()));
    let mut probe = crate::detached_command(std::env::current_exe().expect("exe"))
        .args(["gui::r16_e_tests::constructor_probe_child", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
        .env("PULSE_R16E_PROBE_OUT", &out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the probe");
    let end = std::time::Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(s) = probe.try_wait().expect("probe status") {
            break s;
        }
        assert!(std::time::Instant::now() < end, "the probe did not finish in 90 s");
        std::thread::sleep(Duration::from_millis(100));
    };
    let report = std::fs::read_to_string(&out).unwrap_or_default();
    let _ = std::fs::remove_file(&out);
    assert!(status.success(), "the probe failed: {report}");
    let lines: Vec<&str> = report.lines().collect();
    assert_eq!(lines.first().copied(), Some("PROBE-CONSOLE=0"), "premise: the probe has no console of its own: {report}");
    let hidden = lines.iter().find(|l| l.starts_with("HIDDEN ")).unwrap_or_else(|| panic!("{report}"));
    assert!(
        hidden.ends_with("alive=true") && (hidden.contains("console=yes window=none") || hidden.contains("console=yes window=visible:false")),
        "hidden_command: a console of its own, never a visible window: {report}"
    );
    let detached = lines.iter().find(|l| l.starts_with("DETACHED ")).unwrap_or_else(|| panic!("{report}"));
    assert!(detached.contains("console=no") && detached.ends_with("alive=true"), "detached_command: no console at all: {report}");
}

/// Is `pid` a running process? Ends it (by its own handle) if it is.
fn alive_then_end(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE};
    // SAFETY: a handle opened here and closed here.
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid) else {
            return false;
        };
        let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
        if alive {
            let _ = TerminateProcess(h, 1);
        }
        let _ = CloseHandle(h);
        alive
    }
}

/// Astra 16b: `Start-NoWindow` CHECKS the resume, and a child it could not
/// resume is ended before the error is thrown (no suspended child left
/// behind). Control: a normal start runs and its exit code is read.
#[test]
fn nowin_reaps_a_child_it_could_not_resume() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts").join("persist-rig").join("nowin.ps1");
    let cmd = format!(
        "$ErrorActionPreference = 'Stop'; . '{}'; \
         $p = Start-NoWindow 'cmd.exe /d /c exit 3'; if ($p.WaitForExit(30000)) {{ 'CONTROL=' + $p.ExitCode }} else {{ 'CONTROL=timeout' }}; \
         [PulseNoWin.Spawn]::FailResumeForTest = $true; \
         try {{ $q = Start-NoWindow 'cmd.exe /d /c exit 0'; 'RESULT=started pid ' + $q.Id + ' ' }} catch {{ 'RESULT=threw ' + $_.Exception.Message }}",
        script.display()
    );
    let out = crate::hidden_command("powershell.exe").args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &cmd]).stdin(Stdio::null()).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("CONTROL=3"), "control: a normal start runs and exits 3: {text}");
    let pid: u32 = text
        .split("pid ")
        .nth(1)
        .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|d| d.parse().ok())
        .unwrap_or_else(|| panic!("witness: the failed start names its child: {text}"));
    let alive = alive_then_end(pid);
    assert!(text.contains("RESULT=threw") && text.contains("ResumeThread failed"), "a resume that failed is an error: {text}");
    assert!(!alive, "the child that was not resumed was ended (pid {pid}): {text}");
}

// ─────────────── E2: equal files with no readable identity ───────────────

fn pkg(dir: &Path, exe: &[u8], ctl: Option<&[u8]>) -> std::path::PathBuf {
    let src = dir.join("pkg");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("pulse.exe"), exe).unwrap();
    if let Some(ctl) = ctl {
        std::fs::write(src.join("pulse-ctl.exe"), ctl).unwrap();
    }
    src.join("pulse.exe")
}

/// Astra 14a: on a volume without `FileIdInfo` (the production `file_key`
/// cannot read the target's identity), a correct copy is deployed: compared
/// through handles that hold both files still (a writer and a rename over
/// the target are refused DURING the comparison, seen from the production
/// comparison's own hook), never recorded in the manifest, and still
/// deployed on the next check. Other bytes are not.
#[test]
fn equal_files_without_identity_are_deployed_uncached_and_held_still() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let dir = temp_dir("r16-noid");
    let current = pkg(&dir, b"exe-v4", Some(b"ctl-v4"));
    let bin = dir.join("bin");
    let exe = bin.join("pulse.exe");
    daemon_gate::tests::NO_IDENTITY.lock().push(exe.clone());
    let ran = Arc::new(AtomicBool::new(false));
    let (write_err, rename_err) = (Arc::new(AtomicI32::new(0)), Arc::new(AtomicI32::new(0)));
    {
        let (ran, write_err, rename_err, exe2) = (ran.clone(), write_err.clone(), rename_err.clone(), exe.clone());
        let hook = move || {
            ran.store(true, Ordering::SeqCst);
            let w = std::fs::OpenOptions::new().write(true).share_mode(0x1 | 0x2 | 0x4).open(&exe2);
            write_err.store(w.err().and_then(|e| e.raw_os_error()).unwrap_or(0), Ordering::SeqCst);
            let other = exe2.with_file_name("other.tmp");
            std::fs::write(&other, b"EXE-V4").unwrap();
            let r = std::fs::rename(&other, &exe2);
            rename_err.store(r.err().and_then(|e| e.raw_os_error()).unwrap_or(0), Ordering::SeqCst);
            let _ = std::fs::remove_file(&other);
        };
        daemon_gate::tests::HELD_HOOKS.lock().push((exe.clone(), Box::new(hook)));
    }
    assert_eq!(crate::bin_sync_in(&dir, &current, "4.0.0"), Ok(true), "the copy is verified without an identity");
    assert!(ran.load(Ordering::SeqCst), "witness: the comparison without identity ran (its hook)");
    assert_eq!(write_err.load(Ordering::SeqCst), 32, "a writer is refused while the files are compared (sharing violation)");
    assert_ne!(rename_err.load(Ordering::SeqCst), 0, "a rename over the target is refused while the files are compared");
    assert_eq!(std::fs::read(&exe).unwrap(), b"exe-v4");
    let recorded = || -> Vec<String> {
        let m: serde_json::Value = serde_json::from_slice(&std::fs::read(bin.join(daemon_gate::DEPLOY_MANIFEST)).unwrap()).unwrap();
        m["pairs"].as_array().unwrap().iter().map(|p| p["dst"].as_str().unwrap().to_string()).collect()
    };
    let ctl = bin.join("pulse-ctl.exe").to_string_lossy().into_owned();
    let exe_s = exe.to_string_lossy().into_owned();
    assert!(recorded().contains(&ctl), "premise: the identity-capable pair is recorded: {:?}", recorded());
    assert!(!recorded().contains(&exe_s), "the pair without identity is not recorded: {:?}", recorded());
    assert_eq!(crate::bin_sync_in(&dir, &current, "4.0.0"), Ok(false), "and it stays deployed (compared again)");
    // Other bytes of the same length, no identity: not deployed.
    std::fs::write(&exe, b"EXE-V4").unwrap();
    let files = [(exe.as_path(), Some(current.as_path()))];
    assert!(!daemon_gate::is_deployed(&bin, "4.0.0", &files), "other bytes are not deployed");
    assert_eq!(crate::bin_sync_in(&dir, &current, "4.0.0"), Ok(true), "repaired");
    daemon_gate::tests::NO_IDENTITY.lock().retain(|p| *p != exe);
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── E3: the handoff's two-file set at marker clearing ───────────────

fn marker(dir: &Path, to: &str) {
    let m = UpdatePending { gen: "g16".into(), from: "1.0.0".into(), to: to.into(), pid: 1, until: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 120 };
    std::fs::write(dir.join(daemon_gate::UPDATE_MARKER), serde_json::to_vec(&m).unwrap()).unwrap();
}

/// Astra 14b: a package missing its sibling `pulse-ctl.exe`, deployed over
/// a bin\ with no installed controller, does NOT release the update's hold,
/// through each deployer path that calls `deployed()`: bin-sync's deploy,
/// `--install`'s already-deployed fast path, and bin-sync's "deployed while
/// it waited for the gate" fast path. Control: the complete package
/// releases it.
#[test]
fn a_deploy_without_the_controller_keeps_the_update_hold() {
    let dir = temp_dir("r16-handoff");
    marker(&dir, "5.0.0");
    let bin = dir.join("bin");
    let current = pkg(&dir, b"exe-v5", None);
    assert!(!bin.join("pulse-ctl.exe").exists() && !current.with_file_name("pulse-ctl.exe").exists(), "premise: no controller packaged or installed");

    // 1. bin-sync's deploy.
    assert_eq!(crate::bin_sync_in(&dir, &current, "5.0.0"), Ok(true));
    assert_eq!(std::fs::read_to_string(bin.join(".version")).unwrap(), "5.0.0", "witness: the deploy committed (deployed() was reached)");
    assert!(dir.join(daemon_gate::UPDATE_MARKER).exists(), "bin-sync without the controller keeps the hold");

    // 2. --install's fast path (already deployed: nothing stopped).
    let copies = vec![crate::DeployCopy { src: current.clone(), dst: bin.join("pulse.exe") }];
    assert!(crate::deployed_as(&dir, "5.0.0", &copies), "premise: the fast path is taken");
    let r = crate::install_in(&dir, "5.0.0", &copies, &mut fake_daemon_now(&dir), &|| {});
    let held = dir.join(daemon_gate::UPDATE_MARKER).exists();
    if dir.join("daemon.json").exists() {
        stop_fake(&dir);
    }
    assert!(held, "the install fast path keeps the hold ({r:?})");
    let err = r.expect_err("and the start it then asks for is held");
    assert!(err.is::<UpdateHeld>(), "{err:#}");

    // 3. bin-sync's fast path under the gate (another deployer finished
    //    while it waited).
    std::fs::remove_file(bin.join(".version")).unwrap();
    let g = acquire(&dir, Duration::from_secs(5)).unwrap();
    let (blocked_tx, blocked_rx) = mpsc::channel();
    let (d, s) = (dir.clone(), current.clone());
    let sync = std::thread::spawn(move || {
        crate::bin_sync_in_with(&d, &s, "5.0.0", &move || {
            let _ = blocked_tx.send(());
        })
    });
    blocked_rx.recv_timeout(Duration::from_secs(20)).expect("bin-sync waits for the gate");
    std::fs::write(bin.join(".version"), "5.0.0").unwrap();
    drop(g);
    assert_eq!(sync.join().unwrap(), Ok(false), "premise: the under-gate fast path");
    assert!(dir.join(daemon_gate::UPDATE_MARKER).exists(), "the under-gate fast path keeps the hold");

    // Control: the complete package ends it.
    let current = pkg(&dir, b"exe-v5", Some(b"ctl-v5"));
    assert_eq!(crate::bin_sync_in(&dir, &current, "5.0.0"), Ok(true));
    assert!(!dir.join(daemon_gate::UPDATE_MARKER).exists(), "control: both executables there, the hold is over");
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── Update safety: an update never ends a session ───────────────

/// The user's rule: updating Pulse never ends a remote session; it only
/// restarts the service, and held sessions reattach afterwards. The whole
/// production update path, against a real (fake) service process that logs
/// every request it is sent: the old GUI's handoff (`hand_off_update`), the
/// new GUI's bin-sync deploy (which ends the hold), the next connect's
/// start, and an `--install` over a running service. The service is told
/// NOTHING but `Hello` and `Shutdown` (no delete, end, sleep or kill of any
/// terminal), and nothing the sessions live on (state, journals, the
/// persistence records) is touched.
#[test]
fn an_update_tells_the_service_nothing_but_shutdown_and_forgets_nothing() {
    use crate::gui::daemon_gate::{spawn_acked, Ack, ACK_WAIT};
    let dir = temp_dir("r16-update-safety");
    let v1 = pkg(&dir, b"exe-v1", Some(b"ctl-v1"));
    assert_eq!(crate::bin_sync_in(&dir, &v1, "1.0.0"), Ok(true), "premise: v1 deployed");
    let data = [
        dir.join("state.json"),
        dir.join("journals").join("0b8f.log"),
        dir.join("persist").join("0b8f.json"),
        dir.join("persist").join("secrets").join("0b8f.key"),
    ];
    for (k, p) in data.iter().enumerate() {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, format!("session record {k}")).unwrap();
    }
    let start = |dir: &Path| {
        let g = acquire(dir, Duration::from_secs(10)).unwrap();
        assert_eq!(spawn_acked(&g, &mut fake_daemon_now(dir), ACK_WAIT).unwrap(), Ack::Ready, "the service starts");
    };
    start(&dir);

    // The old GUI hands off to the updater (the service is stopped).
    let handoff = daemon_gate::hand_off_update(&dir, "1.0.0", "2.0.0").expect("handoff");
    assert!(dir.join("shutdown-received").exists(), "witness: the handoff reached the service");
    // The GUI exits for the updater and its marker stays (dropping the
    // handoff here removes it: written back as the exit leaves it).
    drop(handoff);
    marker(&dir, "2.0.0");
    // The new GUI's bin-sync deploys v2 and ends the hold; its connect
    // starts the service again.
    let v2 = pkg(&dir, b"exe-v2", Some(b"ctl-v2"));
    assert_eq!(crate::bin_sync_in(&dir, &v2, "2.0.0"), Ok(true));
    assert!(!dir.join(daemon_gate::UPDATE_MARKER).exists(), "premise: the hold is over");
    start(&dir);
    // `--install` of v3 over the running service.
    let v3 = pkg(&dir, b"exe-v3", Some(b"ctl-v3"));
    let bin = dir.join("bin");
    let copies = vec![
        crate::DeployCopy { src: v3.clone(), dst: bin.join("pulse.exe") },
        crate::DeployCopy { src: v3.with_file_name("pulse-ctl.exe"), dst: bin.join("pulse-ctl.exe") },
    ];
    let installed = crate::install_in(&dir, "3.0.0", &copies, &mut fake_daemon_now(&dir), &|| {}).unwrap();
    assert_eq!(installed, crate::Installed::Deployed(Ack::Ready));
    stop_fake(&dir);

    let log = std::fs::read_to_string(dir.join(daemon_gate::tests::RECEIVED_LOG)).unwrap();
    let kinds: Vec<&str> = log.lines().collect();
    assert!(kinds.iter().filter(|k| **k == "Shutdown").count() >= 3, "witness: every service in the path was asked to stop: {kinds:?}");
    assert!(kinds.iter().all(|k| matches!(*k, "Hello" | "Shutdown")), "the update path told the service only to stop: {kinds:?}");
    for (k, p) in data.iter().enumerate() {
        assert_eq!(std::fs::read_to_string(p).ok(), Some(format!("session record {k}")), "{} is untouched", p.display());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The user's rule, in what the GUI shows during an update: sessions
/// reconnect; nothing says they close, end or are lost.
#[test]
fn the_update_copy_says_sessions_reconnect() {
    for text in [crate::gui::update::UPDATE_CONFIRM_COPY.to_string(), crate::gui::lifecycle_ui::updating_line("1.0.0", "2.0.0")] {
        let lower = text.to_lowercase();
        assert!(lower.contains("reconnect"), "{text}");
        let words: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).collect();
        for bad in ["close", "closed", "closes", "end", "ends", "ended", "kill", "killed", "lost", "lose", "terminate", "terminated", "stop", "stopped", "quit"] {
            assert!(!words.contains(&bad), "{text:?} says {bad:?}");
        }
    }
}

// ─────────────── E4: a Reset's effects wait for its accepted Replay ───────────────

fn app() -> (crate::gui::App, TestPeer, egui::Context) {
    let ctx = egui::Context::default();
    let (tx, _rx) = std::sync::mpsc::channel();
    let updates = Box::new(crate::gui::VelopackUpdateProvider::for_restore_test(temp_dir("r16-app-updates"), tx));
    let mut app = crate::gui::App::assemble(&ctx, crate::gui::Prefs::default(), None, None, updates);
    let (client, peer) = IpcClient::for_test(4242, crate::protocol::PROTO);
    app.ipc = Some(client);
    (app, peer, ctx)
}

fn drain(app: &mut crate::gui::App, ctx: &egui::Context, frames: usize) {
    for _ in 0..frames {
        app.drain_ipc(ctx);
    }
}

fn sent(app: &crate::gui::App, peer: &mut TestPeer) -> Vec<C2D> {
    app.send(C2D::Ping);
    peer.sent_before_ping()
}

fn term(id: Uuid, asleep: bool) -> TerminalMeta {
    let mut t: TerminalMeta =
        serde_json::from_value(serde_json::json!({"id": id, "name": "box", "folder": null, "kind": "Shell", "program": "ssh", "args": ["deploy@box"], "cwd": "C:\\", "last_cols": 80, "last_rows": 24}))
            .unwrap();
    t.asleep = asleep;
    t
}

fn state(terms: Vec<TerminalMeta>) -> SharedState {
    SharedState { terminals: terms, ..Default::default() }
}

/// The daemon's answer to one Attach/Reattach: its Replay, then StreamPos.
fn answer(peer: &TestPeer, id: Uuid, text: &str) {
    peer.deliver(D2C::Replay { id, bytes: format!("{text}\r\n").into_bytes() });
    peer.deliver(D2C::StreamPos { id, off: 0 });
}

fn shows(app: &crate::gui::App, id: Uuid, text: &str) -> bool {
    app.terms.get(&id).is_some_and(|b| b.row_has_text_at(0, 0, text))
}

/// Astra 15 (E:236 extended, through the real `drain_ipc` reducer), on a
/// terminal this window still wants:
/// - ACCEPTED: the Reset changes nothing until the Replay of its re-attach;
///   then the grid is the new world alone (a fresh grid: not the old rows
///   plus the new), the search is dropped, the composer's latches cleared;
/// - SUPERSEDED: this window sent a newer plain Attach (the sleep path)
///   before the Reset reached it, so the daemon refuses the Reset's
///   re-attach (its `sub` is older than that Attach's). The Reset changes
///   nothing: not the search, not the latches, not the grid, neither at once
///   nor when the newer Attach's Replay brings the new world.
#[test]
fn a_reset_applies_at_its_accepted_replay_and_a_superseded_one_never() {
    use crate::gui::composer::{ComposerMode, ComposerState};
    let (mut app, mut peer, ctx) = app();
    let t = Uuid::new_v4();
    peer.deliver(D2C::Snapshot { state: state(vec![term(t, false)]) });
    drain(&mut app, &ctx, 2);
    assert!(sent(&app, &mut peer).iter().any(|m| matches!(m, C2D::Attach { id, .. } if *id == t)), "premise: attached");
    answer(&peer, t, "HELLO GRID");
    drain(&mut app, &ctx, 3);
    assert!(shows(&app, t, "HELLO GRID"), "premise: the first world");
    app.selected = Some(t);
    app.composers.insert(t, ComposerState::default());

    // ACCEPTED.
    app.search = Some(crate::gui::SearchState::new());
    app.composers.get_mut(&t).unwrap().mode = ComposerMode::Compose;
    peer.deliver(D2C::Reset { id: t, sub: 7 });
    drain(&mut app, &ctx, 2);
    let msgs = sent(&app, &mut peer);
    assert!(msgs.iter().any(|m| matches!(m, C2D::Reattach { id, sub: 7, .. } if *id == t)), "re-attached with sub 7: {msgs:?}");
    assert!(shows(&app, t, "HELLO GRID"), "nothing replaced before the re-attach is answered");
    assert!(app.search.is_some(), "the search is kept until then");
    assert_eq!(app.composers[&t].mode, ComposerMode::Compose, "the latches too");
    answer(&peer, t, "WORLD TWO");
    drain(&mut app, &ctx, 3);
    assert!(shows(&app, t, "WORLD TWO"), "the accepted Replay is the new world, alone in a fresh grid");
    assert!(app.search.is_none(), "the search over the replaced grid is dropped");
    assert_ne!(app.composers[&t].mode, ComposerMode::Compose, "the latches are cleared");

    // SUPERSEDED: the sleep path sends a newer plain Attach.
    peer.deliver(D2C::Snapshot { state: state(vec![term(t, true)]) });
    peer.deliver(D2C::Exited { id: t, code: None });
    drain(&mut app, &ctx, 3);
    let msgs = sent(&app, &mut peer);
    assert!(msgs.iter().any(|m| matches!(m, C2D::Attach { id, .. } if *id == t)), "premise: a newer plain Attach: {msgs:?}");
    // The user searches the fresh grid; the composer is latched.
    app.search = Some(crate::gui::SearchState::new());
    app.composers.get_mut(&t).unwrap().mode = ComposerMode::Compose;
    let blank = app.terms[&t].grid_digest();
    // A Reset built before the daemon served that Attach.
    peer.deliver(D2C::Reset { id: t, sub: 8 });
    drain(&mut app, &ctx, 2);
    assert!(app.search.is_some(), "a superseded Reset keeps the search");
    assert_eq!(app.composers[&t].mode, ComposerMode::Compose, "and the latches");
    assert_eq!(app.terms[&t].grid_digest(), blank, "and the grid");
    // Its re-attach is refused (nothing comes for it); the Attach's own
    // answer brings the new world.
    answer(&peer, t, "WORLD THREE");
    drain(&mut app, &ctx, 3);
    assert!(shows(&app, t, "WORLD THREE"), "the newer Attach's world");
    assert!(app.search.is_some(), "still no Reset effect: the search is kept");
    assert_eq!(app.composers[&t].mode, ComposerMode::Compose, "and the latches");

    // Nor later: the superseded Reset left nothing waiting that a later
    // answer would apply. The next sleep wake's Attach is answered with no
    // Reset effect either.
    peer.deliver(D2C::Exited { id: t, code: None });
    drain(&mut app, &ctx, 2);
    let msgs = sent(&app, &mut peer);
    assert!(msgs.iter().any(|m| matches!(m, C2D::Attach { id, .. } if *id == t)), "premise: another plain Attach: {msgs:?}");
    app.search = Some(crate::gui::SearchState::new());
    app.composers.get_mut(&t).unwrap().mode = ComposerMode::Compose;
    answer(&peer, t, "WORLD FOUR");
    drain(&mut app, &ctx, 3);
    assert!(shows(&app, t, "WORLD FOUR"), "premise: the later Attach's world");
    assert!(app.search.is_some(), "no Reset effect at a later answer: the search is kept");
    assert_eq!(app.composers[&t].mode, ComposerMode::Compose, "and the latches");
}

/// Astra 15: an accepted re-attach whose Replay was too large to send is
/// answered by its StreamPos alone: the Reset's effects apply then (a blank
/// grid, as R15 had at once), not never.
#[test]
fn a_reset_whose_replay_never_came_applies_at_its_stream_pos() {
    let (mut app, mut peer, ctx) = app();
    let t = Uuid::new_v4();
    peer.deliver(D2C::Snapshot { state: state(vec![term(t, false)]) });
    drain(&mut app, &ctx, 2);
    answer(&peer, t, "HELLO GRID");
    drain(&mut app, &ctx, 3);
    assert!(shows(&app, t, "HELLO GRID"), "premise: the first world");
    app.selected = Some(t);
    app.search = Some(crate::gui::SearchState::new());
    peer.deliver(D2C::Reset { id: t, sub: 3 });
    drain(&mut app, &ctx, 2);
    let msgs = sent(&app, &mut peer);
    assert!(msgs.iter().any(|m| matches!(m, C2D::Reattach { id, sub: 3, .. } if *id == t)), "premise: re-attached: {msgs:?}");
    assert!(shows(&app, t, "HELLO GRID") && app.search.is_some(), "premise: nothing yet");
    peer.deliver(D2C::StreamPos { id: t, off: 0 });
    drain(&mut app, &ctx, 2);
    assert!(!shows(&app, t, "HELLO GRID"), "the old world is gone");
    assert!(app.search.is_none(), "the Reset's effects applied");
}
