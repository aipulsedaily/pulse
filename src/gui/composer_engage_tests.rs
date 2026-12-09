//! Composer ENGAGEMENT (r2-01): when the permanent editor must hand the
//! keyboard to the program it is sitting above, and when it must keep it.
//!
//! The permanent editor keeps Compose through an ordinary busy span: typing
//! lands in the draft and Enter queues for the next prompt. That is right for
//! `cargo build` and wrong for anything that READS THE KEYBOARD. Each test
//! here drives a real backend through a real hook stream and asserts where
//! the next keystroke goes. In Compose it goes to the draft (and Enter
//! queues). In Raw it goes to the grid, which is the program.

use super::*;
use crate::gui::term_backend::GridSize;

/// Hex-encode a hook payload the way the bootstrap does (token "0").
fn hook(verb: &str, json: &str) -> Vec<u8> {
    let hex: String = json.bytes().map(|b| format!("{b:02x}")).collect();
    format!("\x1b]7717;0;{verb};{hex}\x07").into_bytes()
}

/// A 60x8 terminal with a hooked prompt on the bottom row, cursor clean.
fn prompt_backend() -> TermBackend {
    let mut b = TermBackend::new(GridSize {
        cols: 60,
        rows: 8,
        cell_width: 8.0,
        cell_height: 16.0,
    });
    b.set_stream_pos(0);
    b.enable_block_scan();
    b.advance_live(b"l0\r\nl1\r\nl2\r\nl3\r\nl4\r\nl5\r\nl6\r\n");
    let mut d = hook("pre", r#"{"e":0,"n":1,"d":"/home/u"}"#);
    d.extend_from_slice(b"u@box:~$ ");
    d.extend_from_slice(b"\x1b]133;B\x07");
    b.advance_live(&d);
    assert!(b.cursor_at_prompt_end());
    b
}

fn open(cmd: &str) -> BlockRec {
    BlockRec {
        epoch: 1,
        n: 0,
        cmd: cmd.into(),
        cwd: None,
        exit: None,
        started_ms: 0,
        ended_ms: None,
        start_off: 0,
        end_off: None,
        truncated: false,
        shell: 0,
    }
}

/// An armed composer over a clean hooked prompt.
fn armed() -> (TermBackend, ComposerState) {
    let b = prompt_backend();
    let mut st = ComposerState::default();
    let t = Instant::now();
    st.on_stream_events(b.hook_counters(), t);
    st.tick(&b, &[], true, true, false, t);
    assert_eq!(st.mode, ComposerMode::Compose, "armed at the clean prompt");
    st.has_focus = true;
    (b, st)
}

/// Submit `cmd` from the composer and let the shell exec it (exec hook +
/// the echo's line break). Returns the instant of the exec output.
fn run(st: &mut ComposerState, b: &mut TermBackend, cmd: &str) -> Instant {
    st.draft = cmd.into();
    let row = b.cursor_line();
    let _ = st.submit(b, Some(row), Some("~"));
    let mut d = cmd.as_bytes().to_vec();
    d.extend(hook("exec", &format!(r#"{{"c":"{cmd}"}}"#)));
    d.extend_from_slice(b"\r\n");
    b.advance_live(&d);
    let t = b.last_output_at().expect("live output stamps the clock");
    st.on_stream_events(b.hook_counters(), t);
    t
}

/// Output from the running program; returns the output's own instant.
fn out(st: &mut ComposerState, b: &mut TermBackend, bytes: &[u8]) -> Instant {
    b.advance_live(bytes);
    let t = b.last_output_at().expect("live output stamps the clock");
    st.on_stream_events(b.hook_counters(), t);
    t
}

/// Past the post-submit window AND the output-quiet window.
fn settled(t: Instant) -> Instant {
    t + HEUR_QUIET + POST_SUBMIT_FLUSH + Duration::from_millis(50)
}

fn yielded(st: &ComposerState) -> bool {
    matches!(st.mode, ComposerMode::Raw(_)) && !st.want_focus && !st.has_focus
}

// ── The bugs: a program reads the keyboard, the editor kept it ──────────

/// `python` (no script) is a REPL. The editor used to hold Compose for the
/// whole session: `print(1)` + Enter went into the QUEUE for the shell's next
/// prompt, and python never saw a key. Now the editor yields as soon as the
/// shell has exec'd the REPL. That is the first frame of the busy span, so no
/// prompt-shape wait and no typed key lands in the draft first.
#[test]
fn a_repl_started_from_the_composer_gets_the_keyboard() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "python3");
    let recs = [open("python3")];
    st.tick(&b, &recs, true, false, false, t);
    assert!(yielded(&st), "python's REPL owns the keys: {:?}", st.mode);
    // ...and it STAYS yielded while python runs (the Raw arm's gate says
    // Busy every frame — it never re-arms into the running REPL).
    let t2 = out(&mut st, &mut b, b"Python 3.12.3\r\n>>> ");
    st.tick(&b, &recs, true, true, false, settled(t2));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    // The REPL exits: the fresh hooked prompt re-arms the editor at once.
    let mut d = b"\r\n".to_vec();
    d.extend(hook("pre", r#"{"e":0,"n":2,"d":"/home/u"}"#));
    d.extend_from_slice(b"u@box:~$ \x1b]133;B\x07");
    let t3 = out(&mut st, &mut b, &d);
    st.tick(&b, &[], true, true, false, t3);
    assert_eq!(st.mode, ComposerMode::Compose, "editor back at the prompt");
}

/// Type-ahead typed in the post-submit window after `python⏎` belongs to the
/// REPL, exactly as in any terminal (the alt/mouse flip rule): it is
/// flushed to the PTY in order, never queued for the shell.
#[test]
fn repl_typeahead_in_the_submit_window_goes_to_the_repl() {
    let (mut b, mut st) = armed();
    st.draft = "python3".into();
    let row = b.cursor_line();
    let _ = st.submit(&b, Some(row), Some("~"));
    // The user keeps typing before the shell has even exec'd python.
    st.draft = "1+1".into();
    st.queue_draft();
    st.draft = "x".into();
    let mut d = b"python3".to_vec();
    d.extend(hook("exec", r#"{"c":"python3"}"#));
    d.extend_from_slice(b"\r\n");
    b.advance_live(&d);
    let t = b.last_output_at().unwrap();
    st.on_stream_events(b.hook_counters(), t);
    st.tick(&b, &[open("python3")], true, false, false, t);
    assert!(yielded(&st));
    assert_eq!(
        st.take_pending_clear().as_deref(),
        Some(&b"1+1\rx"[..]),
        "type-ahead reaches python byte-for-byte, in order"
    );
}

/// A repl started by something OTHER than the composer (Re-run, a ctl
/// write, a queued history Run) is caught from the open record alone.
#[test]
fn a_repl_from_the_open_record_alone_gets_the_keyboard() {
    let (mut b, mut st) = armed();
    let mut d = hook("exec", r#"{"c":"node"}"#);
    d.extend_from_slice(b"node\r\n");
    let t = out(&mut st, &mut b, &d);
    assert_eq!(st.mode, ComposerMode::Compose, "exec never demotes by itself");
    st.tick(&b, &[open("node")], true, false, false, t);
    assert!(yielded(&st), "node's REPL owns the keys: {:?}", st.mode);
}

/// A REPL nobody could classify by name — here started from a script — is
/// caught by its PROMPT once the output has been quiet for HEUR_QUIET.
#[test]
fn a_repl_prompt_at_the_cursor_gets_the_keyboard() {
    for prompt in [
        &b">>> "[..],
        b"mysql> ",
        b"postgres=# ",
        b"sqlite> ",
        b"irb(main):001:0> ",
        b"(Pdb) ",
        b"In [1]: ",
    ] {
        let (mut b, mut st) = armed();
        let t = run(&mut st, &mut b, "./dev.sh");
        let recs = [open("./dev.sh")];
        st.tick(&b, &recs, true, false, false, t);
        assert_eq!(st.mode, ComposerMode::Compose, "an unknown script keeps the editor");
        let t2 = out(&mut st, &mut b, prompt);
        // Not yet quiet: the prompt may still be streaming output.
        let wake = st.tick(&b, &recs, true, false, false, t2 + Duration::from_millis(10));
        assert_eq!(st.mode, ComposerMode::Compose);
        assert!(
            wake.is_some_and(|w| w <= t2 + HEUR_QUIET),
            "the quiet deadline schedules its own repaint"
        );
        st.tick(&b, &recs, true, false, false, settled(t2));
        assert!(
            yielded(&st),
            "{:?} reads the keyboard: {:?}",
            String::from_utf8_lossy(prompt),
            st.mode
        );
    }
}

/// `git log` / `journalctl` / `systemctl status` page through `less -X` (or
/// `-FRSXMK`): no alternate screen, so nothing used to yield, and `q` landed
/// in the composer's draft. The pager prompt sits on the LAST row.
#[test]
fn a_pager_on_the_primary_screen_gets_the_keyboard() {
    for (cmd, prompt) in [
        ("git log", &b":"[..]),
        ("journalctl -u bot", b"lines 1-7/120 5%"),
        ("git diff", b"(END)"),
    ] {
        let (mut b, mut st) = armed();
        let t = run(&mut st, &mut b, cmd);
        let recs = [open(cmd)];
        st.tick(&b, &recs, true, false, false, t);
        let mut page = Vec::new();
        for i in 0..7 {
            page.extend_from_slice(format!("commit {i}\r\n").as_bytes());
        }
        page.extend_from_slice(prompt);
        let t2 = out(&mut st, &mut b, &page);
        assert_eq!(b.cursor_line(), 7, "the pager prompt is on the last row");
        st.tick(&b, &recs, true, false, false, settled(t2));
        assert!(yielded(&st), "{cmd}: the pager owns the keys: {:?}", st.mode);
    }
}

/// A line editor started under the busy span turns bracketed paste (or
/// DECCKM) ON after the shell turned it OFF to run the command. That edge is
/// a program reading the keyboard, whatever its name or prompt.
#[test]
fn a_line_editor_mode_edge_gets_the_keyboard() {
    let (mut b, mut st) = armed();
    b.advance_live(b"\x1b[?2004h"); // the outer readline at its prompt
    let t = run(&mut st, &mut b, "mytool");
    let recs = [open("mytool")];
    let t1 = out(&mut st, &mut b, b"\x1b[?2004l"); // readline: accept-line
    st.tick(&b, &recs, true, false, false, t1);
    assert_eq!(st.mode, ComposerMode::Compose);
    let t2 = out(&mut st, &mut b, b"connected\r\n\x1b[?2004h\xc2\xbb ");
    st.tick(&b, &recs, true, false, false, t2);
    assert_eq!(st.mode, ComposerMode::Compose, "a mode edge must persist a moment");
    st.tick(&b, &recs, true, false, false, t2 + MODE_EDGE_HOLD + Duration::from_millis(5));
    assert!(yielded(&st), "the line editor owns the keys: {:?}", st.mode);
    let _ = t;
}

/// The same mode set from the START of the span (a shell that never turns
/// bracketed paste off before running commands) is not an edge and never
/// yields: only an OFF→ON transition inside the span counts.
#[test]
fn a_mode_that_was_never_off_is_not_an_edge() {
    let (mut b, mut st) = armed();
    b.advance_live(b"\x1b[?2004h\x1b[?1h");
    let t = run(&mut st, &mut b, "cargo build");
    let recs = [open("cargo build")];
    let t2 = out(&mut st, &mut b, b"   Compiling pulse v0.1.23\r\n");
    st.tick(&b, &recs, true, false, false, t);
    st.tick(&b, &recs, true, false, false, settled(t2) + Duration::from_secs(2));
    assert_eq!(st.mode, ComposerMode::Compose);
}

/// MOUSE_MODE turned on mid-span (fzf --height, an inline prompt_toolkit app
/// with mouse support) used to be honoured only inside the 300ms submit
/// window. Past it the editor kept the keys while the app wanted them.
#[test]
fn mouse_mode_mid_span_gets_the_keyboard() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "./pick.sh");
    let recs = [open("./pick.sh")];
    let late = settled(t);
    st.tick(&b, &recs, true, false, false, late);
    assert_eq!(st.mode, ComposerMode::Compose);
    b.advance_live(b"\x1b[?1000h\x1b[?1006h");
    st.tick(&b, &recs, true, false, false, late + Duration::from_millis(5));
    assert!(yielded(&st), "the mouse app owns the keys: {:?}", st.mode);
}

/// A nested shell the classifier does not know (`poetry shell`, `nix-shell`,
/// `docker run -it`, `exec bash`) has no hooks and no D2 episode. Its prompt
/// at the cursor means the keys belong to it. The editor used to swallow
/// every command typed there into the queue for a prompt that never came.
#[test]
fn an_unclassified_nested_shell_prompt_gets_the_keyboard() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "poetry shell");
    let recs = [open("poetry shell")];
    st.tick(&b, &recs, true, false, false, t);
    assert_eq!(st.mode, ComposerMode::Compose);
    let t2 = out(&mut st, &mut b, b"Spawning shell\r\n(venv) u@box:~/proj$ ");
    st.tick(&b, &recs, true, false, false, settled(t2));
    assert!(yielded(&st), "the nested shell owns the keys: {:?}", st.mode);
}

// ── The other direction: ordinary busy work keeps the editor ──────────

/// Long-running work never yields: newline-terminated logs (cursor at col
/// 0), a stalled progress bar, a spinner tail, a percentage — all quiet for
/// seconds with the editor still owning the keyboard (Enter queues).
#[test]
fn ordinary_busy_output_keeps_the_editor() {
    for tail in [
        &b"[bot] tick 42 ok\r\n"[..],
        b"    Building [=======>        ] 120/345: pulse(bin)",
        b"Downloading model... ",
        b"Receiving objects:  45% (450/1000)",
        b"Waiting for 10 seconds, press CTRL+C to quit ...",
        b"</html>",
    ] {
        let (mut b, mut st) = armed();
        let t = run(&mut st, &mut b, "python3 bot.py");
        let recs = [open("python3 bot.py")];
        let t2 = out(&mut st, &mut b, tail);
        st.tick(&b, &recs, true, false, false, t);
        st.tick(&b, &recs, true, false, false, settled(t2) + Duration::from_secs(3));
        assert_eq!(
            st.mode,
            ComposerMode::Compose,
            "{:?} must keep the editor",
            String::from_utf8_lossy(tail)
        );
    }
}

/// The D2 nested-shell episode keeps its own detector: a `sudo su` root
/// prompt is armed by the heuristic latch, never yielded by the
/// unclassified-shell rule.
#[test]
fn a_classified_nested_shell_stays_with_the_heuristic_latch() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "sudo su");
    let recs = [open("sudo su")];
    let t2 = out(&mut st, &mut b, b"root@box:/home/u# ");
    st.tick(&b, &recs, true, true, false, t);
    st.tick(&b, &recs, true, true, false, settled(t2));
    assert_eq!(st.mode, ComposerMode::Compose, "armed at the nested prompt");
    assert!(st.heur_live(&b), "by the D2 latch");
}

/// Inside a D2 episode an inner REPL is still a REPL: `python3` typed at a
/// `sudo su` prompt yields, and its `>>>` never mints a heuristic latch.
/// `mysql>` / `postgres=#` used to classify as SHELL prompts, so D2 armed the
/// composer over them and submitted SQL through the shell-command ledger.
#[test]
fn a_repl_inside_a_nested_shell_episode_gets_the_keyboard() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "sudo su");
    let mut recs = vec![open("sudo su")];
    let t2 = out(&mut st, &mut b, b"root@box:/home/u# ");
    st.tick(&b, &recs, true, true, false, t);
    st.tick(&b, &recs, true, true, false, settled(t2));
    assert!(st.heur_live(&b));
    // The inner command rides the synthetic ledger (one open rec at a time:
    // the daemon closes `sudo su`'s and opens the inner one).
    let cover = cover_line_for(&st, &b, true, settled(t2));
    let _ = st.dispatch_submission(&b, cover, None, "mysql", settled(t2));
    assert_eq!(st.take_submit_cmd().as_deref(), Some("mysql"));
    recs = vec![open("mysql")];
    let t3 = out(&mut st, &mut b, b"mysql\r\nWelcome to the MySQL monitor.\r\nmysql> ");
    st.tick(&b, &recs, true, true, false, t3);
    assert!(yielded(&st), "mysql owns the keys: {:?}", st.mode);
    st.tick(&b, &recs, true, true, false, settled(t3) + Duration::from_secs(1));
    assert!(!st.heur_live(&b), "mysql> is never a shell prompt");
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    // `exit` → back at the root prompt: D2 re-mints and re-arms.
    let t4 = out(&mut st, &mut b, b"exit\r\nBye\r\nroot@box:/home/u# ");
    st.tick(&b, &recs, true, true, false, settled(t4));
    assert!(st.heur_live(&b));
    assert_eq!(st.mode, ComposerMode::Compose, "editor back at the nested prompt");
    // A STALE inner rec (the daemon keeps `mysql` open until the next
    // submission) must not yield the next ordinary inner command.
    let cover = cover_line_for(&st, &b, true, settled(t4));
    let _ = st.dispatch_submission(&b, cover, None, "ls", settled(t4));
    let t5 = out(&mut st, &mut b, b"ls\r\n");
    st.tick(&b, &recs, true, true, false, t5);
    assert_eq!(st.mode, ComposerMode::Compose, "a stale mysql rec is not this command");
}

/// The manual override outranks every automatic yield: ⌨ "take the keyboard
/// back" over a REPL stages lines for it (Enter sends to the program).
#[test]
fn the_editor_override_outranks_the_repl_yield() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "python3");
    let recs = [open("python3")];
    st.tick(&b, &recs, true, false, false, t);
    assert!(yielded(&st));
    st.toggle_keyboard_owner();
    st.tick(&b, &recs, true, false, false, t + Duration::from_millis(16));
    assert_eq!(st.mode, ComposerMode::Compose);
    assert!(st.sends_to_program(&st.gate_inputs(&b, &recs, true, t)));
}

// ── cmd.exe: no exec hook, so the submission itself opens the span ─────

fn cmd_prompt_backend() -> TermBackend {
    let mut b = TermBackend::new(GridSize {
        cols: 60,
        rows: 8,
        cell_width: 8.0,
        cell_height: 16.0,
    });
    b.set_stream_pos(0);
    b.enable_block_scan();
    b.advance_live(b"l0\r\nl1\r\nl2\r\nl3\r\nl4\r\nl5\r\nl6\r\n");
    let mut d = hook("pre", r#"{"e":0,"n":1,"d":"C:\\"}"#);
    d.extend_from_slice(b"C:\\> ");
    d.extend_from_slice(b"\x1b]133;B\x07");
    b.advance_live(&d);
    assert!(b.cursor_at_prompt_end());
    b
}

/// cmd.exe has no exec hook, so the prompt latch used to survive the whole
/// run of a composer-submitted command. That had two effects:
/// - `open_block` stayed masked, so Enter typed during `ping -t` passed
///   `can_submit` and was written INTO the running program;
/// - the DEMOTE clock dropped the editor after 750ms anyway.
///
/// Now the submission opens the busy span itself, as pwsh's exec hook does:
/// Enter queues, the editor holds, and the next prompt re-latches.
#[test]
fn a_cmd_submission_opens_the_busy_span() {
    let mut b = cmd_prompt_backend();
    let mut st = ComposerState {
        is_cmd: true,
        ..Default::default()
    };
    let t = Instant::now();
    st.on_stream_events(b.hook_counters(), t);
    st.tick(&b, &[], true, true, false, t);
    assert_eq!(st.mode, ComposerMode::Compose);
    st.draft = "ping -t 1.1.1.1".into();
    let row = b.cursor_line();
    let _ = st.submit(&b, Some(row), Some("C:\\"));
    assert_eq!(st.take_submit_cmd().as_deref(), Some("ping -t 1.1.1.1"));
    assert!(!st.at_prompt_latched(), "the submission ends the prompt episode");
    let t1 = out(&mut st, &mut b, b"ping -t 1.1.1.1\r\n\r\nPinging 1.1.1.1:\r\n");
    let recs = [open("ping -t 1.1.1.1")];
    let late = t1 + DEMOTE + POST_SUBMIT_FLUSH + Duration::from_millis(100);
    st.tick(&b, &recs, true, false, false, t1);
    st.tick(&b, &recs, true, false, false, late);
    assert_eq!(st.mode, ComposerMode::Compose, "the busy editor holds (no DEMOTE)");
    let i = st.gate_inputs(&b, &recs, true, late);
    assert!(
        !i.at_prompt && i.exec_busy,
        "Enter must queue, never submit into ping"
    );
    // The next prompt re-latches and the queued line fires there.
    st.draft = "dir".into();
    st.queue_draft();
    let mut d = b"\r\n".to_vec();
    d.extend(hook("pre", r#"{"e":0,"n":2,"d":"C:\\"}"#));
    d.extend_from_slice(b"C:\\> \x1b]133;B\x07");
    let t2 = out(&mut st, &mut b, &d);
    st.tick(&b, &recs, true, true, false, t2);
    assert!(st.at_prompt_latched());
    assert!(st.pump_pending(&b, None, Some("C:\\"), t2).is_some());
    assert_eq!(st.take_submit_cmd().as_deref(), Some("dir"));
}

/// A cmd spacer (bare Enter) is not a command: no busy span, cmd re-prompts.
#[test]
fn a_cmd_spacer_opens_no_busy_span() {
    let b = cmd_prompt_backend();
    let mut st = ComposerState {
        is_cmd: true,
        ..Default::default()
    };
    let t = Instant::now();
    st.on_stream_events(b.hook_counters(), t);
    st.tick(&b, &[], true, true, false, t);
    let (bytes, spacer) = st.submit(&b, None, None);
    assert!(spacer && bytes == b"\r");
    assert!(st.at_prompt_latched());
    assert!(st.busy_since.is_none());
}

// ── Pure classifiers ─────────────────────────────────────────────────

#[test]
fn repl_cmd_table() {
    for c in [
        "python",
        "python3",
        "python3.12",
        "py",
        "py -3",
        "C:\\Python312\\python.exe",
        "/usr/bin/python3 -q",
        "python3 -i script.py",
        "python -X dev",
        "python manage.py shell",
        "ipython",
        "node",
        "node --inspect",
        "node -i -e 'x=1'",
        "deno",
        "deno repl",
        "bun repl",
        "irb",
        "ghci",
        "psql",
        "psql -h db -U app appdb",
        "sudo -u postgres psql",
        "mysql -u root -p",
        "mariadb",
        "sqlite3 app.db",
        "redis-cli",
        "redis-cli -h cache -p 6380",
        "mongosh",
        "lua",
        "julia",
        "R",
        "iex -S mix",
        "gdb ./a.out",
        "sftp user@host",
        "php -a",
        "php artisan tinker",
        "rails c",
        "bin/rails console",
        "flask shell",
        "IS_SANDBOX=1 python3",
        "env FOO=1 node",
        "cd /srv/app && python3",
        "docker exec -it pg psql -U postgres",
        "kubectl exec -it web-0 -- python",
        "uv run python",
        "nslookup",
        "bc -l",
    ] {
        assert!(repl_cmd(c), "{c:?} is an interactive REPL");
    }
    for c in [
        "",
        "python bot.py",
        "python3 -m http.server",
        "python -c 'print(1)'",
        "python --version",
        "python3 -",
        "node server.js",
        "node -e 'console.log(1)'",
        "deno run main.ts",
        "bun install",
        "psql -c 'select 1'",
        "psql -f schema.sql",
        "mysql -e 'show databases'",
        "sqlite3 app.db 'select 1'",
        "redis-cli ping",
        "redis-cli -h cache get k",
        "mongosh --eval 'db.x.find()'",
        "Rscript x.R",
        "R CMD build .",
        "echo 'print(1)' | python3",
        "python3 < job.py",
        "sftp -b batch.txt host",
        "php index.php",
        "nslookup example.com",
        "cargo build",
        "ls -la",
        "sudo -i",
        "sudo su",
        "pythonista",
        "rails server",
    ] {
        assert!(!repl_cmd(c), "{c:?} is not a REPL");
    }
}

#[test]
fn repl_prompt_shape_table() {
    for (p, gap) in [
        (">>>", 1),
        ("...", 1),
        (">", 1),
        ("mysql>", 1),
        ("MariaDB [(none)]>", 1),
        ("->", 1),
        ("postgres=#", 1),
        ("appdb=>", 1),
        ("postgres-#", 1),
        ("sqlite>", 1),
        ("irb(main):001:0>", 1),
        ("pry(main)>", 1),
        ("iex(1)>", 1),
        ("ghci>", 1),
        ("julia>", 1),
        ("127.0.0.1:6379>", 1),
        ("test>", 1),
        ("sftp>", 1),
        ("php >", 1),
        ("(Pdb)", 1),
        ("(gdb)", 1),
        ("(lldb)", 1),
        ("In [12]:", 1),
        ("   ...:", 1),
        ("ipdb>", 1),
    ] {
        assert!(repl_prompt_shape(p, gap), "{p:?} is a REPL prompt");
    }
    for (p, gap) in [
        ("", 0),
        ("root@box:/#", 1),
        ("u@box:~$", 1),
        ("C:\\Users\\alice>", 1),
        ("PS C:\\>", 1),
        ("tcp@host />", 1),
        ("~/src>", 1),
        ("bash-5.2#", 1),
        ("0b0dbe2a869c#", 1),
        ("[root@rocky9 ~]#", 1),
        ("</html>", 0),
        ("...", 0),
        (">>>", 9),
        ("Loading...", 0),
        ("Enter name:", 1),
        ("Password:", 1),
        ("Building [====>   ] 12/40: pulse(bin)", 0),
    ] {
        assert!(!repl_prompt_shape(p, gap), "{p:?} is not a REPL prompt");
    }
}

#[test]
fn pager_prompt_shape_table() {
    for p in [":", "(END)", "lines 1-40/120 30%", "lines 1-40", "--More--(45%)", "file.txt (END)"] {
        assert!(pager_prompt_shape(p, 0, true), "{p:?} is a pager prompt");
    }
    for p in ["(END)", "--More--(45%)", "-- More (3%) --", "Press any key to continue . . ."] {
        assert!(pager_prompt_shape(p, 0, false), "{p:?} is a pager prompt on any row");
    }
    for p in [":", "lines 1-40/120 30%"] {
        assert!(!pager_prompt_shape(p, 0, false), "{p:?} is a pager's only on the last row");
    }
    for p in ["", "::", "lines of code: 40", "Compiling", "(END) extra", "ok:"] {
        assert!(!pager_prompt_shape(p, 0, true), "{p:?} is not a pager prompt");
    }
    assert!(!pager_prompt_shape(":", 5, true), "the cursor sits right after the prompt");
}

/// The D2 shell-prompt classifier (also the daemon's hook-injection gate)
/// refuses REPL prompts: arming the composer over `mysql>`, or typing the
/// hook body into `postgres=#`, is never right.
#[test]
fn shell_prompt_classifier_refuses_repl_prompts() {
    for p in ["mysql>", "postgres=#", "appdb=>", "sqlite>", "irb(main):001:0>", "ghci>"] {
        assert!(!looks_like_shell_prompt(p, 1), "{p:?} is a REPL, not a shell");
    }
    for p in ["</html>", "<br>", "<div class=\"x\">"] {
        assert!(!looks_like_shell_prompt(p, 0), "{p:?} is markup, not a shell");
    }
}

// ── Neon / corpus findings adopted (r2-01) ──────────────────────────────

/// A hooked ssh spawn whose remote bootstrap fell back to a hookless
/// `sh -i` never produces a hook: it used to sit pre-shell (raw, "ssh is
/// asking") for its whole life. The auth phase still never arms (every
/// credential shape refuses), the shell's prompt does (heuristic latch), and
/// the episode survives ticks with no opener rec to keep it alive.
#[test]
fn a_hookless_login_shell_arms_after_auth() {
    let mut b = TermBackend::new(GridSize {
        cols: 60,
        rows: 8,
        cell_width: 8.0,
        cell_height: 16.0,
    });
    b.set_stream_pos(0);
    b.enable_block_scan();
    let mut st = ComposerState {
        is_ssh: true,
        ..Default::default()
    };
    let t = out(&mut st, &mut b, b"u@vps's password: ");
    st.tick(&b, &[], true, true, false, settled(t) + Duration::from_secs(2));
    assert!(matches!(st.mode, ComposerMode::Raw(_)), "never over a password");
    assert!(!st.heur_live(&b));
    let t2 = out(&mut st, &mut b, b"\r\nWelcome to Alpine!\r\n~ $ ");
    st.tick(&b, &[], true, true, false, settled(t2));
    assert!(st.heur_live(&b), "the hookless prompt mints");
    assert_eq!(st.mode, ComposerMode::Compose);
    assert!(st.heur_episode);
    // A blur consumes the episode and STAYS consumed across ticks (no
    // re-mint loop resetting `episode_used` every frame).
    st.blur_to_grid();
    for i in 1..5 {
        st.tick(&b, &[], true, true, false, settled(t2) + Duration::from_millis(16 * i));
    }
    assert!(matches!(st.mode, ComposerMode::Raw(_)), "the user's blur holds");
}

/// Leading-glyph prompts: only the theme's own words after `➜`/`❯`.
#[test]
fn leading_glyph_prompts_refuse_typed_text_and_menus() {
    for p in [
        "\u{279c}  ~",
        "\u{279c}  pulse git:(main)",
        "\u{279c}  pulse git:(main) \u{2717}",
        "(venv) \u{279c}  ~",
        "\u{276f}",
        "\u{276f}\u{fe0f}",
    ] {
        assert!(looks_like_shell_prompt(p, 1), "{p:?} is a prompt");
    }
    for p in [
        "\u{279c}  ~ rm -rf /tmp/foo",
        "\u{279c}  ~ ls",
        "\u{279c}  pulse git:(main) \u{2717} ls",
        "\u{279c}  Local:   http://localhost:5173/",
        "\u{276f} 1. Yes",
        "\u{276f} fix the trading bot",
        "######",
        "Uploading model.bin  100 %",
        "Password >",
        "Enter PIN for 'yubikey' >",
    ] {
        assert!(!looks_like_shell_prompt(p, 0), "{p:?} is not a clean prompt");
    }
}

/// ⌨ "send keyboard to the terminal" folds the queue back into the visible
/// draft: a line queued for a program the editor did not recognise must
/// never auto-run as a shell command at the next prompt.
#[test]
fn handing_the_keyboard_to_the_terminal_folds_the_queue() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "./ask.sh");
    let recs = [open("./ask.sh")];
    st.tick(&b, &recs, true, false, false, settled(t));
    assert_eq!(st.mode, ComposerMode::Compose);
    st.draft = "yes".into();
    st.queue_draft();
    st.toggle_keyboard_owner();
    assert!(matches!(st.mode, ComposerMode::Raw(_)));
    assert!(!st.buffering(), "nothing left queued for the shell");
    assert_eq!(st.draft, "yes", "the line is visible, waiting for a deliberate Enter");
    // The script ends; the fresh prompt re-arms and fires NOTHING.
    let mut d = b"\r\n".to_vec();
    d.extend(hook("pre", r#"{"e":0,"n":2,"d":"/home/u"}"#));
    d.extend_from_slice(b"u@box:~$ \x1b]133;B\x07");
    let t2 = out(&mut st, &mut b, &d);
    st.tick(&b, &[], true, true, false, t2);
    assert_eq!(st.mode, ComposerMode::Compose);
    assert!(st.pump_pending(&b, None, Some("~"), t2).is_none());
}

/// Esc (or a grid key) out of an Editor override must stay out: the
/// override used to survive `blur_to_grid`, and the next tick's Raw arm
/// snapped straight back to Compose.
#[test]
fn leaving_an_editor_override_stays_left() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "python3");
    let recs = [open("python3")];
    st.tick(&b, &recs, true, false, false, t);
    st.toggle_keyboard_owner();
    assert_eq!(st.mode, ComposerMode::Compose);
    st.blur_to_grid(); // Esc
    st.tick(&b, &recs, true, true, false, t + Duration::from_millis(16));
    assert!(matches!(st.mode, ComposerMode::Raw(_)), "Esc left the editor: {:?}", st.mode);
    // Same through a raw key from the grid.
    st.toggle_keyboard_owner();
    st.on_raw_input(t);
    st.tick(&b, &recs, true, true, false, t + Duration::from_millis(32));
    assert!(matches!(st.mode, ComposerMode::Raw(_)), "a grid key left it: {:?}", st.mode);
}

/// A live D2 latch is a prompt for the CLI gate too: the nested opener's
/// exec span must not hold the root prompt in Raw(CliSession) when a stale
/// `inner_cli` survived a crashed claude.
#[test]
fn a_heuristic_prompt_is_not_an_execution() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "sudo su");
    let recs = [open("sudo su")];
    let t2 = out(&mut st, &mut b, b"root@box:/home/u# ");
    st.tick(&b, &recs, true, true, true, t);
    st.tick(&b, &recs, true, true, true, settled(t2));
    assert!(st.heur_live(&b));
    let i = st.gate_inputs(&b, &recs, true, settled(t2));
    assert!(!i.exec_busy, "the latch ends the execution span");
    assert_ne!(st.mode, ComposerMode::Raw(RawReason::CliSession));
}

/// ⌨ never offers a plaintext editor over a password prompt, even inside a
/// live (hooked) shell where pre-shell no longer applies.
#[test]
fn the_keyboard_toggle_refuses_over_a_password() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "sudo systemctl restart bot");
    let recs = [open("sudo systemctl restart bot")];
    out(&mut st, &mut b, b"[sudo] password for u: ");
    st.mode = ComposerMode::Raw(RawReason::Busy);
    st.tick(&b, &recs, true, true, false, t);
    assert!(!kbd_toggle_available(&st, &b, true));
    // An ordinary busy row keeps the escape hatch.
    out(&mut st, &mut b, b"\r\nrestarted\r\n");
    assert!(kbd_toggle_available(&st, &b, true));
}

/// cmd.exe, raw-typed command (no composer dispatch, no exec hook): the new
/// open record under the old latch reads as busy, so the strip never offers
/// `❯ Compose` (+ an ESC chord) over the running program and an attributed
/// CLI owns the keys.
#[test]
fn a_raw_typed_cmd_command_reads_busy() {
    let b = cmd_prompt_backend();
    let mut st = ComposerState {
        is_cmd: true,
        ..Default::default()
    };
    let t = Instant::now();
    st.on_stream_events(b.hook_counters(), t);
    let mut stale = open("dir");
    stale.start_off = 10;
    // The previous command's record is still mirrored open at the latch.
    st.tick(&b, std::slice::from_ref(&stale), true, true, false, t);
    let i = st.gate_inputs(&b, std::slice::from_ref(&stale), true, t);
    assert!(!i.open_block, "the stale record is masked by the fresh prompt");
    st.on_raw_input(t);
    let mut new = open("claude");
    new.start_off = 500;
    let recs = [new];
    let i = st.gate_inputs(&b, &recs, true, t);
    assert!(i.open_block, "a record opened under the latch is a running command");
    assert_eq!(gate(&i), GateVerdict::Blocked(RawReason::Busy));
    st.tick(&b, &recs, true, true, true, t + Duration::from_millis(16));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::CliSession));
}

/// The DEMOTE flush fires queued lines only into a prompt that came back
/// after them. Here none did (an unterminated quote left bash at PS2, no
/// pre, no exec): the queue folds into the visible draft instead of being
/// typed into the open quote.
#[test]
fn demotion_without_a_fresh_prompt_folds_the_queue() {
    let (mut b, mut st) = armed();
    st.draft = "echo \"oops".into();
    let row = b.cursor_line();
    let _ = st.submit(&b, Some(row), Some("~"));
    st.draft = "ls".into();
    st.queue_draft();
    let t = out(&mut st, &mut b, b"echo \"oops\r\n> ");
    st.tick(&b, &[], true, false, false, t + POST_SUBMIT_FLUSH + Duration::from_millis(10));
    st.tick(&b, &[], true, false, false, t + POST_SUBMIT_FLUSH + DEMOTE + Duration::from_millis(20));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::NoPrompt));
    assert!(st.take_pending_clear().is_none(), "nothing typed into the open quote");
    assert_eq!(st.draft, "ls", "the queued line is back in the draft");
}

/// A nested shell whose prompt D2 cannot classify (powerline) used to hold
/// the outer editor forever: Enter queued for a prompt that never came.
#[test]
fn an_unreadable_nested_prompt_yields_after_the_stall() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "sudo su");
    let recs = [open("sudo su")];
    let t2 = out(&mut st, &mut b, "root \u{e0b0} /home/u \u{e0b0} ".as_bytes());
    st.tick(&b, &recs, true, false, false, t);
    let wake = st.tick(&b, &recs, true, false, false, settled(t2));
    assert_eq!(st.mode, ComposerMode::Compose, "D2 gets its chance first");
    assert!(!st.heur_live(&b), "powerline is not classifiable");
    assert!(wake.is_some_and(|w| w <= t2 + NESTED_STALL));
    st.tick(&b, &recs, true, false, false, t2 + NESTED_STALL + Duration::from_millis(5));
    assert!(yielded(&st), "the nested shell owns the keys: {:?}", st.mode);
}

/// An inline UI that hides the cursor and waits (prompts/inquirer, Ink)
/// gets the keys; a hidden-cursor spinner that keeps repainting does not.
#[test]
fn a_silent_hidden_cursor_ui_gets_the_keyboard() {
    // (Integration: the row is no question `prompt_detect` reads, so the
    // hidden-cursor rule itself is what decides here. A row it does read —
    // prompts' `? Project name: › …` — yields even sooner, below.)
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "npm create vite@latest");
    let recs = [open("npm create vite@latest")];
    st.tick(&b, &recs, true, false, false, t);
    let t2 = out(&mut st, &mut b, "\x1b[?25l  Scaffolding vite-project".as_bytes());
    let wake = st.tick(&b, &recs, true, false, false, t2 + HEUR_QUIET + Duration::from_millis(10));
    assert_eq!(st.mode, ComposerMode::Compose, "not silent long enough yet");
    assert!(wake.is_some_and(|w| w <= t2 + HIDDEN_QUIET));
    st.tick(&b, &recs, true, false, false, t2 + HIDDEN_QUIET + Duration::from_millis(5));
    assert!(yielded(&st), "the prompt UI owns the keys: {:?}", st.mode);

    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "npm create vite@latest");
    let recs = [open("npm create vite@latest")];
    st.tick(&b, &recs, true, false, false, t);
    let t2 = out(&mut st, &mut b, "\x1b[?25l? Project name: \u{203a} vite-project".as_bytes());
    st.tick(&b, &recs, true, false, false, t2 + HEUR_QUIET + Duration::from_millis(10));
    assert!(yielded(&st), "r2-02's survey classifier answers before the hidden-cursor wait: {:?}", st.mode);

    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "npm install");
    let recs = [open("npm install")];
    st.tick(&b, &recs, true, false, false, t);
    out(&mut st, &mut b, b"\x1b[?25l");
    for i in 0..30usize {
        let frame = format!("\r\x1b[K{} idealTree", ["-", "\\", "|", "/"][i % 4]);
        let t2 = out(&mut st, &mut b, frame.as_bytes());
        st.tick(&b, &recs, true, false, false, t2 + Duration::from_millis(80));
    }
    assert_eq!(st.mode, ComposerMode::Compose, "a repainting spinner is busy work");
    for p in ["root@box:/#", "C:\\Users\\alice>", "tcp@host />", "PS /home/tcp>", "host%", "host#"] {
        assert!(looks_like_shell_prompt(p, 1), "{p:?} is still a shell prompt");
    }
}

/// r2-02 (integrated at round 2): a program's question that happens to end
/// in a prompt sigil (`Press any key > `) is no nested shell prompt: the D2
/// latch never mints over it (the classifier alone read `> ` as a prompt, and
/// the composer armed over the question, taking its answer).
#[test]
fn a_question_ending_in_a_sigil_never_mints_the_heuristic_latch() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "sudo su");
    let recs = [open("sudo su")];
    assert!(looks_like_shell_prompt("Press any key > ", 0), "premise: the shape alone passes");
    let t2 = out(&mut st, &mut b, b"Press any key > ");
    st.tick(&b, &recs, true, true, false, t);
    st.tick(&b, &recs, true, true, false, settled(t2));
    assert!(st.heur.is_none(), "a question is not a nested prompt");
    assert!(st.heur_cover_row.is_none(), "nor covered as one");
}

/// Claude's empty input row (`❯ ` between two full-width rules) is not a
/// nested shell's prompt, though `❯` alone is pure/starship's prompt glyph.
/// In a reattached root shell (no open record of the current spawn) the D2
/// latch used to mint over it: "Type a command…" armed over claude, then
/// disarmed at the first typed key, flickering at every repaint.
#[test]
fn claudes_input_row_never_mints_the_heuristic_latch() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "sudo su");
    let recs = [open("sudo su")];
    assert!(looks_like_shell_prompt("\u{276f}", 1), "premise: the shape alone passes");
    let rule = "\u{2500}".repeat(60);
    let screen = format!(
        "\u{25cf} Done.\r\n{rule}\r\n\u{276f} \r\n{rule}\r\n  auto mode on\x1b[2A\r\x1b[2C"
    );
    let t2 = out(&mut st, &mut b, screen.as_bytes());
    assert!(b.cursor_in_agent_input(), "premise: the cursor sits in claude's input row");
    st.tick(&b, &recs, true, true, false, t);
    st.tick(&b, &recs, true, true, false, settled(t2));
    assert!(st.heur.is_none(), "claude's input box is not a nested prompt");
    assert!(st.heur_cover_row.is_none(), "nor covered as one");
    // The same row WITHOUT the rule above is a real `❯` shell prompt.
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "sudo su");
    let t2 = out(&mut st, &mut b, "\u{276f} ".as_bytes());
    assert!(!b.cursor_in_agent_input());
    st.tick(&b, &recs, true, true, false, t);
    st.tick(&b, &recs, true, true, false, settled(t2));
    assert!(st.heur.is_some(), "a bare `❯` prompt still mints");
}

/// r2-02 (integrated at round 2): the manual `❯ Compose` offer stands down
/// over a question at the cursor. Without a live latch any question vetoes;
/// under one only a secret does (a stale latch must never put a password in
/// a visible editor), and a shell prompt never does.
#[test]
fn the_compose_offer_stands_down_over_a_question() {
    let at = |row: &[u8]| {
        let mut b = TermBackend::new(GridSize { cols: 60, rows: 8, cell_width: 8.0, cell_height: 16.0 });
        b.advance_live(row);
        b
    };
    let confirm = at(b"Proceed ([y]/n)? ");
    let secret = at(b"[sudo] password for u: ");
    let prompt = at(b"u@box:~$ ");
    assert!(question_vetoes_arm(&confirm, false));
    assert!(question_vetoes_arm(&secret, false));
    assert!(!question_vetoes_arm(&prompt, false));
    assert!(question_vetoes_arm(&secret, true), "a secret vetoes even under a latch");
    assert!(!question_vetoes_arm(&confirm, true), "a certified prompt keeps its offer");
    assert!(!question_vetoes_arm(&prompt, true));
}
