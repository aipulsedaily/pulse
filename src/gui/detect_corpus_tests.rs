//! r2-05: the DETECTION CORPUS.
//!
//! Realistic terminal states for every shell, TUI, REPL and interactive
//! prompt Pulse must classify — including the user's real workflow (ssh →
//! `sudo su` → root bash → `IS_SANDBOX=1 claude --dangerously-skip-permissions`)
//! — fed as BYTES through a real `TermBackend` and judged by the REAL
//! detection functions:
//!
//! - composer gating / prompt detection (`ComposerState::tick` driven by the
//!   backend's own hook counters; `looks_like_shell_prompt`, `pre_shell`);
//! - the interactive-prompt detectors (`prompt_detect::classify` over
//!   `prompt_detect::probe`, and `detect_auth_prompt`, which delegates to
//!   it), read off the live grid exactly as production reads them;
//! - CLI attribution (`tracker::analyze_cmdline[_with_cd]`,
//!   `nested_shell_cmd`, `crosses_to_posix`) and the NeedsYou prompt
//!   signature (`TermBackend::looks_like_prompt`);
//! - history scoping (`ComposerState::recall_prev`, `search_results`).
//!
//! THE RATCHET. Every fixture states the CORRECT verdict. A fixture the code
//! gets wrong today carries a `known` bug id (`B01-…` composer gating,
//! `B02-…` interactive prompts, `B03-…` CLI attribution / NeedsYou, `B04-…`
//! history scoping — the owning round-2 section). Each test fails when:
//!   - a fixture WITHOUT a bug id is judged wrongly (a regression), or
//!   - a fixture WITH a bug id is now judged correctly (the bug was fixed —
//!     delete the id so the fix is pinned from then on).
//!
//! Run with `--nocapture` to print every row (input, wanted, got, bug id).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::composer::{
    detect_auth_prompt, looks_like_shell_prompt, nested_shell_cmd, search_results, AuthPrompt,
    ComposerMode, ComposerState, RawReason,
};
use super::prompt_detect;
use super::term_backend::{GridSize, TermBackend};
use crate::daemon::tracker;
use crate::state::BlockRec;

// ───────────────────────────── the ratchet ─────────────────────────────

struct Row {
    id: String,
    input: String,
    want: String,
    got: String,
    ok: bool,
    known: Option<&'static str>,
}

/// One area's verdict ledger (see the module doc for the ratchet rules).
struct Ledger {
    area: &'static str,
    rows: Vec<Row>,
}

impl Ledger {
    fn new(area: &'static str) -> Self {
        Self {
            area,
            rows: Vec::new(),
        }
    }

    fn eq<T: PartialEq + std::fmt::Debug>(
        &mut self,
        id: impl Into<String>,
        input: impl Into<String>,
        want: T,
        got: T,
        known: Option<&'static str>,
    ) {
        let ok = want == got;
        self.rows.push(Row {
            id: id.into(),
            input: input.into(),
            want: format!("{want:?}"),
            got: format!("{got:?}"),
            ok,
            known,
        });
    }

    fn finish(self) {
        let mut regressions = Vec::new();
        let mut fixed = Vec::new();
        let mut open = 0usize;
        println!(
            "\n=== detection corpus: {} ({} fixtures) ===",
            self.area,
            self.rows.len()
        );
        for r in &self.rows {
            let tag = match (r.ok, r.known) {
                (true, None) => "ok   ",
                (false, Some(_)) => {
                    open += 1;
                    "KNOWN"
                }
                (false, None) => {
                    regressions.push(r);
                    "FAIL "
                }
                (true, Some(_)) => {
                    fixed.push(r);
                    "FIXED"
                }
            };
            println!(
                "{tag} {:<44} want={:<22} got={:<22} {}  input={}",
                r.id,
                r.want,
                r.got,
                r.known.unwrap_or(""),
                r.input
            );
        }
        println!(
            "--- {}: {open} known-open, {} regressions, {} newly fixed",
            self.area,
            regressions.len(),
            fixed.len()
        );
        let mut msg = String::new();
        for r in &regressions {
            msg.push_str(&format!(
                "\nREGRESSION {}: want {} got {} — input {}",
                r.id, r.want, r.got, r.input
            ));
        }
        for r in &fixed {
            msg.push_str(&format!(
                "\nFIXED {} ({}): now judged {} — delete the bug id so the fix stays pinned",
                r.id,
                r.known.unwrap_or(""),
                r.got
            ));
        }
        assert!(msg.is_empty(), "detection corpus [{}]:{msg}", self.area);
    }
}

/// Escape control bytes so a fixture's exact input prints on one line.
fn shown(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let mut o = String::new();
    for c in s.chars() {
        match c {
            '\x1b' => o.push_str("\\e"),
            '\r' => o.push_str("\\r"),
            '\n' => o.push_str("\\n"),
            '\x07' => o.push_str("\\a"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\x{:02x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

// ───────────────────────────── byte builders ─────────────────────────────

const TOK: &str = "0123456789abcdef";

fn json_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn hook(verb: &str, json: &str) -> Vec<u8> {
    let hex: String = json.bytes().map(|b| format!("{b:02x}")).collect();
    format!("\x1b]7717;{TOK};{verb};{hex}\x07").into_bytes()
}

fn exec_hook(cmd: &str) -> Vec<u8> {
    hook("exec", &format!(r#"{{"c":"{}"}}"#, json_str(cmd)))
}

fn pre_hook(n: u32, cwd: &str) -> Vec<u8> {
    hook(
        "pre",
        &format!(r#"{{"e":0,"n":{n},"d":"{}"}}"#, json_str(cwd)),
    )
}

/// A hooked bash/zsh prompt exactly as the bootstrap body paints it:
/// PROMPT_COMMAND's `pre`, readline's bracketed-paste enable, then PS1
/// wrapped in 133;A … 133;B (`bootstrap.rs` PS1 wrap).
fn posix_prompt(n: u32, cwd: &str, ps1: &str) -> Vec<u8> {
    let mut v = b"\r\n".to_vec();
    v.extend(pre_hook(n, cwd));
    v.extend_from_slice(b"\x1b[?2004h\x1b]133;A\x07");
    v.extend_from_slice(ps1.as_bytes());
    v.extend_from_slice(b"\x1b]133;B\x07");
    v
}

/// A hooked PowerShell prompt (pre written by the prompt fn, 133;B after
/// the host wrote the prompt text — `bootstrap.rs` pwsh body).
fn pwsh_prompt(n: u32, cwd: &str) -> Vec<u8> {
    let mut v = b"\r\n".to_vec();
    v.extend(pre_hook(n, cwd));
    v.extend_from_slice(format!("PS {cwd}> ").as_bytes());
    v.extend_from_slice(b"\x1b]133;B\x07");
    v
}

/// A hooked cmd.exe prompt (`$E]9;9;$P$E\$E]7717;…;pre;…$E\$E]133;A$E\$P$G$E]133;B$E\`).
fn cmd_prompt(n: u32, cwd: &str) -> Vec<u8> {
    let json = format!(r#"{{"e":0,"n":{n},"d":"{}"}}"#, json_str(cwd));
    let hex: String = json.bytes().map(|b| format!("{b:02x}")).collect();
    format!(
        "\r\n\x1b]9;9;{cwd}\x1b\\\x1b]7717;{TOK};pre;{hex}\x1b\\\x1b]133;A\x1b\\{cwd}>\x1b]133;B\x1b\\"
    )
    .into_bytes()
}

/// What bash prints between the user's Enter and the command's first byte:
/// the line echo, readline's bracketed-paste disable, the newline, and the
/// DEBUG-trap exec hook.
fn posix_exec(cmd: &str) -> Vec<u8> {
    let mut v = cmd.as_bytes().to_vec();
    v.extend_from_slice(b"\x1b[?2004l\r\r\n");
    v.extend(exec_hook(cmd));
    v
}

fn pwsh_exec(cmd: &str) -> Vec<u8> {
    let mut v = cmd.as_bytes().to_vec();
    v.extend_from_slice(b"\r\n");
    v.extend(exec_hook(cmd));
    v
}

fn open_rec(cmd: &str, shell: u64) -> BlockRec {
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
        shell,
    }
}

fn closed_rec(cmd: &str, shell: u64, cwd: &str) -> BlockRec {
    BlockRec {
        cwd: Some(PathBuf::from(cwd)),
        exit: Some(0),
        ended_ms: Some(1),
        end_off: Some(1),
        ..open_rec(cmd, shell)
    }
}

// ───────────────────────────── the composer rig ─────────────────────────────

/// Where the user's NEXT keystroke lands: the composer's editor (Compose —
/// the draft) or the program on the PTY (any Raw mode).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Dest {
    Editor,
    Program,
}

/// A hooked terminal driven exactly as `central.rs` drives it: live output
/// through `advance_live`, the backend's hook counters into
/// `on_stream_events`, and a per-frame `tick` with the daemon's
/// attributed-CLI flag.
struct Sim {
    b: TermBackend,
    st: ComposerState,
    recs: Vec<BlockRec>,
    now: Instant,
    /// The daemon's `inner_cli.is_some()` as the Snapshot reports it.
    cli: bool,
    n: u32,
}

impl Sim {
    fn hooked() -> Self {
        let mut b = TermBackend::new(GridSize::default());
        b.set_stream_pos(0);
        b.enable_block_scan();
        Sim {
            b,
            st: ComposerState::default(),
            recs: Vec::new(),
            now: Instant::now(),
            cli: false,
            n: 0,
        }
    }

    fn out(&mut self, bytes: &[u8]) {
        self.b.advance_live(bytes);
        // The backend stamps its output clock with the REAL clock; keep the
        // simulated frame clock at or after it so quiet windows are honest.
        self.now = self.now.max(Instant::now());
        self.st.on_stream_events(self.b.hook_counters(), self.now);
        self.frame(0);
    }

    /// One app frame: the backend's per-frame pumps (DECSET-2026 flush,
    /// pending prompt-end upgrade — `gui::mod` / `central.rs`), then `tick`.
    fn frame(&mut self, ms: u64) {
        self.now += Duration::from_millis(ms);
        let _ = self.b.pump_sync();
        let _ = self.b.poll_pending_prompt_end(self.now);
        // r2-03: production's `cli_session` (central.rs) is the daemon's
        // attribution OR the stream's own evidence (`agent_cli_evident`:
        // `cli_live`, the open record, the agent's input box on screen).
        let cli = self.cli || self.b.agent_cli_evident(&self.recs);
        self.st.tick(&self.b, &self.recs, true, true, cli, self.now);
    }

    /// Let the terminal sit idle for ~1.5s of frames (heuristic quiet
    /// windows, demote clocks, hysteresis all elapse).
    fn idle(&mut self) {
        for _ in 0..6 {
            self.frame(250);
        }
    }

    fn dest(&self) -> Dest {
        if self.st.mode == ComposerMode::Compose {
            Dest::Editor
        } else {
            Dest::Program
        }
    }

    /// A hooked prompt returns: the newest open rec (the command that just
    /// finished) closes, as the daemon's `pre` handling does.
    fn posix_prompt(&mut self, cwd: &str, ps1: &str) {
        if let Some(r) = self.recs.iter_mut().rev().find(|r| r.end_off.is_none()) {
            r.end_off = Some(1);
            r.exit = Some(0);
        }
        self.n += 1;
        let v = posix_prompt(self.n, cwd, ps1);
        self.out(&v);
    }

    /// A NESTED shell's first hooked prompt (nested-shell-hooks injected the
    /// body into `sudo su`): the opener's rec stays open around it.
    fn nested_prompt(&mut self, cwd: &str, ps1: &str) {
        self.n += 1;
        let v = posix_prompt(self.n, cwd, ps1);
        self.out(&v);
    }

    fn pwsh_prompt(&mut self, cwd: &str) {
        if let Some(r) = self.recs.iter_mut().rev().find(|r| r.end_off.is_none()) {
            r.end_off = Some(1);
        }
        self.n += 1;
        let v = pwsh_prompt(self.n, cwd);
        self.out(&v);
    }

    /// The user submitted `cmd` from an armed composer at a POSIX prompt.
    fn posix_run(&mut self, cmd: &str) {
        self.recs.push(open_rec(cmd, 1));
        let v = posix_exec(cmd);
        self.out(&v);
    }

    fn pwsh_run(&mut self, cmd: &str) {
        self.recs.push(open_rec(cmd, 1));
        let v = pwsh_exec(cmd);
        self.out(&v);
    }
}

/// A plain (hookless) backend parked after `bytes` — the input every
/// cursor-row detector reads in production.
fn grid(bytes: &[u8], cols: u16) -> TermBackend {
    let mut b = TermBackend::new(GridSize {
        cols,
        rows: 24,
        ..GridSize::default()
    });
    b.advance_live(bytes);
    b
}

/// Claude Code's current UI on the PRIMARY screen, mid-turn: transcript,
/// its input box (`❯` between two full-width rules), the mode line and the
/// agents panel whose timer line repaints every second. Cursor hidden,
/// bracketed paste on (Ink's own editor).
fn claude_v2_screen(cols: usize, timer: &str) -> Vec<u8> {
    let rule = "\u{2500}".repeat(cols);
    let mut v = b"\x1b[?2004h\x1b[?25l".to_vec();
    v.extend_from_slice(
        format!(
            "\u{25cf} I'll check the config defaults next.\r\n\r\n{rule}\r\n\u{276f} \r\n{rule}\r\n  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} \u{2193} to manage          \u{25ce} /goal active (4d)\r\n  \u{25cf} main\r\n"
        )
        .as_bytes(),
    );
    v.extend(claude_v2_timer(timer));
    v
}

/// One repaint of claude's agents-panel timer line (Ink rewrites it in place).
fn claude_v2_timer(t: &str) -> Vec<u8> {
    format!("\r\x1b[2K  \u{25cb} general-purpose  Checking config.mjs defaults \u{2026}     {t} \u{b7} \u{2193} 152.3k tokens")
        .into_bytes()
}

const UBUNTU_PS1: &str ="\x1b[01;32mubuntu@vps-trader\x1b[00m:\x1b[01;34m~\x1b[00m$ ";
const ROOT_PS1: &str = "root@vps-trader:/home/ubuntu# ";
const ROOT_BOT_PS1: &str = "root@vps-trader:/root/bot# ";

// ══════════════════════ 1. composer gating (section 01) ══════════════════════

/// Every terminal state, with where the next keystroke MUST land.
#[test]
fn corpus_composer_gating() {
    let mut l = Ledger::new("composer gating (01)");

    // ── shells at a hooked prompt: the editor owns the keyboard ──
    {
        let mut s = Sim::hooked();
        s.pwsh_prompt("C:\\Users\\alice");
        l.eq(
            "pwsh/prompt",
            shown(&pwsh_prompt(1, "C:\\Users\\alice")),
            Dest::Editor,
            s.dest(),
            None,
        );
    }
    {
        let mut s = Sim::hooked();
        s.out(&cmd_prompt(1, "C:\\Users\\alice"));
        l.eq(
            "cmd/prompt",
            shown(&cmd_prompt(1, "C:\\Users\\alice")),
            Dest::Editor,
            s.dest(),
            None,
        );
    }
    {
        let mut s = Sim::hooked();
        s.posix_prompt("/home/ubuntu", UBUNTU_PS1);
        l.eq(
            "bash/prompt (ssh login shell)",
            UBUNTU_PS1,
            Dest::Editor,
            s.dest(),
            None,
        );
    }
    {
        let mut s = Sim::hooked();
        s.posix_prompt("/home/ubuntu/bot", "ubuntu@vps-trader ~/bot % ");
        l.eq(
            "zsh/prompt",
            "ubuntu@vps-trader ~/bot % ",
            Dest::Editor,
            s.dest(),
            None,
        );
    }
    {
        // A login shell Pulse cannot hook (fish / busybox ash / tcsh): the
        // ssh terminal is hooked (epoch > 0) but no hook ever arrives, so it
        // sits pre-shell forever and the heuristic latch never runs (it
        // needs an OPEN nested-shell rec). The prompt is plainly a prompt.
        let mut s = Sim::hooked();
        let bytes = b"Welcome to Ubuntu 24.04 LTS\r\n\r\nubuntu@vps-trader ~> ";
        s.out(bytes);
        s.idle();
        l.eq(
            "fish/prompt as an UNHOOKABLE ssh login shell",
            shown(bytes),
            Dest::Editor,
            s.dest(),
            None,
        );
    }

    // ── busy commands: type-ahead into the editor is the design ──
    {
        let mut s = Sim::hooked();
        s.posix_prompt("/root/bot", ROOT_BOT_PS1);
        s.posix_run("cargo build --release");
        s.out(b"   Compiling tokio v1.40.0\r\n   Compiling bot v0.3.1 (/root/bot)\r\n");
        s.idle();
        l.eq(
            "busy/cargo build (type-ahead)",
            "cargo build output",
            Dest::Editor,
            s.dest(),
            None,
        );
    }

    // ── full-screen TUIs (alt screen) ──
    for (id, bytes) in [
        (
            "tui/vim",
            "\x1b[?1049h\x1b[22;0;0t\x1b[?1h\x1b=\x1b[H\x1b[2J~\r\n~\r\n\"bot.py\" 120L, 3400B",
        ),
        (
            "tui/htop",
            "\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[H\x1b[2J  1[|||   12.0%]   Tasks: 54",
        ),
        (
            "tui/less (man page, alt screen)",
            "\x1b[?1049h\x1b[?1h\x1b=BASH(1)   General Commands Manual\r\n\x1b[7m Manual page bash(1) line 1 (press h for help or q to quit)\x1b[27m",
        ),
        (
            "tui/tmux",
            "\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[H\x1b[2J[0] 0:bash*",
        ),
    ] {
        let mut s = Sim::hooked();
        s.posix_prompt("/root/bot", ROOT_BOT_PS1);
        s.posix_run(id.trim_start_matches("tui/"));
        s.out(bytes.as_bytes());
        s.idle();
        l.eq(id, shown(bytes.as_bytes()), Dest::Program, s.dest(), None);
    }

    // ── pagers WITHOUT the alt screen: git's LESS=FRX, systemd's
    //    LESS=FRSXMK, Windows `more`. Keypad-transmit (DECCKM `?1h`) is
    //    the tell: less sends it even under -X. ──
    for (id, cmd, bytes, known) in [
        (
            "pager/git log (LESS=FRX)",
            "git log",
            "\x1b[?1h\x1b=\x1b[33mcommit 3bac92b\x1b[m\r\nAuthor: bot <bot@vps>\r\n\r\n    fix order sizing\r\n:".to_string(),
            None,
        ),
        (
            "pager/journalctl -u bot (LESS=FRSXMK)",
            "journalctl -u bot",
            {
                let mut s = "\x1b[?1h\x1b=".to_string();
                for i in 0..41 {
                    s.push_str(&format!("Dec 07 12:00:{i:02} vps-trader bot[812]: tick {i}\r\n"));
                }
                s.push_str("\x1b[7mlines 1-41/1200 3%\x1b[27m\x1b[K");
                s
            },
            None,
        ),
        (
            "pager/systemctl status bot",
            "systemctl status bot",
            "\x1b[?1h\x1b=\x1b[0;1;32m●\x1b[0m bot.service - trading bot\r\n     Active: \x1b[0;1;32mactive (running)\x1b[0m\r\n\x1b[7mlines 1-23/23 (END)\x1b[27m\x1b[K".to_string(),
            None,
        ),
    ] {
        let mut s = Sim::hooked();
        s.posix_prompt("/root/bot", ROOT_BOT_PS1);
        s.posix_run(cmd);
        s.out(bytes.as_bytes());
        s.idle();
        l.eq(id, shown(bytes.as_bytes()), Dest::Program, s.dest(), known);
    }
    {
        let mut s = Sim::hooked();
        s.pwsh_prompt("C:\\code\\bot");
        s.pwsh_run("type bot.log | more");
        let bytes = b"2026-12-07 12:00:01 tick\r\n2026-12-07 12:00:02 tick\r\n-- More (3%) -- ";
        s.out(bytes);
        s.idle();
        l.eq(
            "pager/cmd more",
            shown(bytes),
            Dest::Program,
            s.dest(),
            None,
        );
    }

    // ── REPLs: a busy block whose program reads LINES itself ──
    for (id, cmd, bytes) in [
        (
            "repl/python3 (readline: re-enables ?2004)",
            "python3",
            "Python 3.12.3 (main, Nov  6 2024, 18:32:19) [GCC 13.2.0] on linux\r\nType \"help\", \"copyright\", \"credits\" or \"license\" for more information.\r\n\x1b[?2004h>>> ",
        ),
        (
            "repl/python3.13 (pyrepl, colour prompt)",
            "python3.13",
            "Python 3.13.0 (main, Oct  8 2024) [GCC 13.2.0] on linux\r\n\x1b[?2004h\x1b[1;35m>>> \x1b[0m",
        ),
        (
            "repl/node",
            "node",
            "Welcome to Node.js v20.11.1.\r\nType \".help\" for more information.\r\n\x1b[1G\x1b[0J> \x1b[3G",
        ),
        (
            "repl/psql (prompt ends in #)",
            "sudo -u postgres psql",
            "psql (16.4 (Ubuntu 16.4-0ubuntu0.24.04.2))\r\nType \"help\" for help.\r\n\r\n\x1b[?2004hpostgres=# ",
        ),
        (
            "repl/mysql",
            "mysql -u bot -p",
            "Welcome to the MySQL monitor.  Commands end with ; or \\g.\r\n\r\nmysql> ",
        ),
        ("repl/redis-cli", "redis-cli", "127.0.0.1:6379> "),
    ] {
        let mut s = Sim::hooked();
        s.posix_prompt("/root/bot", ROOT_BOT_PS1);
        s.posix_run(cmd);
        s.out(bytes.as_bytes());
        s.idle();
        l.eq(
            id,
            shown(bytes.as_bytes()),
            Dest::Program,
            s.dest(),
            None,
        );
    }
    {
        // PowerShell nested REPL-like host: `python` launched from pwsh.
        let mut s = Sim::hooked();
        s.pwsh_prompt("C:\\code\\bot");
        s.pwsh_run("python");
        let bytes = b"Python 3.12.4 (tags/v3.12.4:8e8a4ba, Jun  6 2024) [MSC v.1940 64 bit (AMD64)] on win32\r\n>>> ";
        s.out(bytes);
        s.idle();
        l.eq(
            "repl/python (pwsh, conhost)",
            shown(bytes),
            Dest::Program,
            s.dest(),
            None,
        );
    }

    // ── primary-screen mouse / cursor-hidden UIs started late (> the 300ms
    //    post-submit window, so its alt/mouse flip rules never see them) ──
    {
        let mut s = Sim::hooked();
        s.posix_prompt("/root/bot", ROOT_BOT_PS1);
        s.posix_run("find / -name '*.log' | fzf --height 40%");
        s.idle();
        let bytes = b"\x1b[?1000h\x1b[?1006h\r\n\r\n  1203/88231\r\n> ";
        s.out(bytes);
        s.idle();
        l.eq(
            "tui/fzf --height (mouse on, primary screen)",
            shown(bytes),
            Dest::Program,
            s.dest(),
            None,
        );
    }
    {
        let mut s = Sim::hooked();
        s.posix_prompt("/root", ROOT_BOT_PS1);
        s.posix_run("npm create vite@latest");
        let bytes = b"\x1b[?25l\x1b[36m?\x1b[39m \x1b[1mProject name:\x1b[22m \x1b[90m\xe2\x80\xba\x1b[39m vite-project";
        s.out(bytes);
        s.idle();
        l.eq(
            "prompt-ui/npm create (prompts lib, cursor hidden)",
            shown(bytes),
            Dest::Program,
            s.dest(),
            None  /* r2-02: prompts' `? Project name: › …` row is a survey question */,
        );
    }

    // ── attributed agent CLI on the PRIMARY screen (Ink never uses alt) ──
    let claude_boot: &[u8] = b"\x1b[?2004h\x1b[?1004h\x1b[?25l\xe2\x95\xad\xe2\x94\x80\xe2\x94\x80\xe2\x95\xae\r\n\xe2\x94\x82 \xe2\x9c\xbb Welcome to Claude Code! \xe2\x94\x82\r\n\xe2\x95\xb0\xe2\x94\x80\xe2\x94\x80\xe2\x95\xaf\r\n\r\n> \r\n  \xe2\x8f\xb5\xe2\x8f\xb5 bypass permissions on (shift+tab to cycle)";
    {
        let mut s = Sim::hooked();
        s.posix_prompt("/root/bot", ROOT_BOT_PS1);
        s.posix_run("IS_SANDBOX=1 claude --dangerously-skip-permissions");
        s.cli = true; // the daemon attributed it (analyze_cmdline)
        s.out(claude_boot);
        s.idle();
        l.eq(
            "cli/claude attributed",
            shown(claude_boot),
            Dest::Program,
            s.dest(),
            None,
        );
        l.eq(
            "cli/claude attributed: lane reason",
            "",
            ComposerMode::Raw(RawReason::CliSession),
            s.st.mode,
            None,
        );
    }
    {
        // Attribution lag: the exec hook is in the GUI's stream the frame it
        // arrives, but `inner_cli` needs the daemon's analysis + a Snapshot
        // round-trip. Keys typed in that gap land in the draft.
        let mut s = Sim::hooked();
        s.posix_prompt("/root/bot", ROOT_BOT_PS1);
        s.posix_run("IS_SANDBOX=1 claude --dangerously-skip-permissions");
        s.out(claude_boot);
        l.eq(
            "cli/claude before the Snapshot attributes it",
            "exec hook {\"c\":\"IS_SANDBOX=1 claude --dangerously-skip-permissions\"} + Ink boot, cli_session=false",
            Dest::Program,
            s.dest(),
            None,
        );
    }
    {
        // `npx @anthropic-ai/claude-code` (r2-03: now attributed from the
        // exec text — `tracker::names_agent_cli` / `TermBackend::cli_live`;
        // an alias stays unattributable, see B01-cursor-hidden-ui). Ink
        // still hid the cursor and re-enabled bracketed paste — the program
        // is reading keys itself.
        let mut s = Sim::hooked();
        s.posix_prompt("/root/bot", ROOT_BOT_PS1);
        s.posix_run("npx @anthropic-ai/claude-code");
        s.out(claude_boot);
        s.idle();
        l.eq(
            "cli/claude via npx",
            shown(claude_boot),
            Dest::Program,
            s.dest(),
            None,
        );
    }

    // ── a claude already running when Pulse came up (an update restarted
    // it): the replayed image carries no exec hook, and a claude started
    // before OSC 7501 never reports. Only the open record and the screen say
    // what is running; claude's timer repaints, so it is never quiet. ──
    let resume = "cd '/root/trading bot' && IS_SANDBOX=1 claude --dangerously-skip-permissions --resume 1d2c3b4a-0000-4000-8000-00000000c0de";
    let image = claude_v2_screen(160, "5m 13s");
    {
        let mut s = Sim::hooked();
        s.recs.push(open_rec(resume, 1));
        s.b.advance(&image); // the attach replay, not live output
        s.frame(0);
        for t in ["5m 14s", "5m 15s", "5m 16s", "5m 17s"] {
            s.out(&claude_v2_timer(t));
        }
        l.eq(
            "cli/claude resumed before a restart (open record names it)",
            shown(&image),
            Dest::Program,
            s.dest(),
            None,
        );
        l.eq(
            "cli/claude resumed before a restart: lane reason",
            resume,
            ComposerMode::Raw(RawReason::CliSession),
            s.st.mode,
            None,
        );
        // claude exits and a hooked prompt comes back: its box is still on
        // screen above the prompt, but nothing is open any more.
        s.out(b"\x1b[?25h\x1b[?2004l\r\n");
        s.posix_prompt("/root/trading bot", "root@vps-trader:/root/trading bot# ");
        s.idle();
        l.eq(
            "cli/claude resumed before a restart: back at the prompt",
            "root@vps-trader:/root/trading bot# ",
            Dest::Editor,
            s.dest(),
            None,
        );
    }
    {
        // The same, launched through an alias the record cannot name: the
        // input box on screen is the evidence.
        let mut s = Sim::hooked();
        s.recs.push(open_rec("ai --resume 1d2c3b4a-0000-4000-8000-00000000c0de", 1));
        s.b.advance(&image);
        s.frame(0);
        for t in ["5m 14s", "5m 15s", "5m 16s"] {
            s.out(&claude_v2_timer(t));
        }
        l.eq(
            "cli/claude via an alias, before a restart (its input box)",
            shown(&image),
            Dest::Program,
            s.dest(),
            None,
        );
    }
    {
        // Not an agent: a cold-attached bot whose log quotes a markdown note
        // between short rules keeps the busy editor (the keys queue).
        let log = "[12:00:01] note:\r\n────────\r\n> buy the dip\r\n────────\r\n[12:00:02] waiting for signal\r\n";
        let mut s = Sim::hooked();
        s.recs.push(open_rec("python3 bot.py", 1));
        s.b.advance(log.as_bytes());
        s.frame(0);
        s.out(b"[12:00:03] waiting for signal\r\n");
        l.eq(
            "cold-attached bot quoting `> …` between short rules",
            shown(log.as_bytes()),
            Dest::Editor,
            s.dest(),
            None,
        );
    }

    // ── interactive prompts mid-command (the inline-yield exception) ──
    for (id, cmd, bytes, known) in [
        (
            "ask/apt [Y/n]",
            "apt upgrade",
            "After this operation, 12.3 MB of additional disk space will be used.\r\nDo you want to continue? [Y/n] ",
            None,
        ),
        (
            "ask/sudo password",
            "sudo systemctl restart bot",
            "[sudo] password for ubuntu: ",
            None,
        ),
        (
            "ask/pip (Y/n)?",
            "pip uninstall requests",
            "Proceed (Y/n)? ",
            None,
        ),
        (
            "ask/npx (y)",
            "npx create-vite",
            "Need to install the following packages:\r\ncreate-vite@5.2.3\r\nOk to proceed? (y) ",
            None,
        ),
        (
            "ask/git add -p",
            "git add -p",
            "\x1b[1;34m(1/3) Stage this hunk [y,n,q,a,d,j,J,g,/,e,?]? \x1b[m",
            None,
        ),
        (
            "ask/git https username",
            "git push",
            "Username for 'https://github.com': ",
            None,
        ),
        (
            "ask/git https password (URL colon)",
            "git push",
            "Password for 'https://bot@github.com': ",
            None,
        ),
        (
            "ask/terraform Enter a value",
            "terraform apply",
            "  Only 'yes' will be accepted to approve.\r\n\r\n  \x1b[1mEnter a value:\x1b[0m ",
            None,
        ),
        (
            "ask/rm -i",
            "rm -i notes.txt",
            "rm: remove regular file 'notes.txt'? ",
            None,
        ),
    ] {
        let mut s = Sim::hooked();
        s.posix_prompt("/root/bot", ROOT_BOT_PS1);
        s.posix_run(cmd);
        s.out(bytes.as_bytes());
        s.idle();
        l.eq(id, shown(bytes.as_bytes()), Dest::Program, s.dest(), known);
    }
    for (id, cmd, bytes, known) in [
        (
            "ask/cmd pause",
            "pause",
            "Press any key to continue . . . ",
            None,
        ),
        (
            "ask/pwsh confirm",
            "Remove-Item C:\\tmp\\x -Recurse",
            "\r\nConfirm\r\nThe item at C:\\tmp\\x has children and the Recurse parameter was not specified.\r\n[Y] Yes  [A] Yes to All  [N] No  [L] No to All  [S] Suspend  [?] Help (default is \"Y\"): ",
            None,
        ),
        (
            "ask/cmd del (Y/N)?",
            "del *",
            "C:\\tmp\\*, Are you sure (Y/N)? ",
            None,
        ),
        (
            "ask/winget agreements",
            "winget install jq",
            "Do you agree to all the source agreements terms?\r\n[Y] Yes  [N] No: ",
            None,
        ),
        (
            "ask/ssh passphrase, Windows key path",
            "ssh -i C:\\Users\\alice\\.ssh\\id_ed25519 ubuntu@vps-trader",
            "Enter passphrase for key 'C:\\Users\\alice/.ssh/id_ed25519': ",
            None,
        ),
        (
            "ask/ssh host key",
            "ssh ubuntu@vps-trader",
            "The authenticity of host 'vps-trader (203.0.113.10)' can't be established.\r\nED25519 key fingerprint is SHA256:abc.\r\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ",
            None,
        ),
        (
            "ask/ssh password",
            "ssh ubuntu@vps-trader",
            "ubuntu@vps-trader's password: ",
            None,
        ),
    ] {
        let mut s = Sim::hooked();
        s.pwsh_prompt("C:\\Users\\alice");
        s.pwsh_run(cmd);
        s.out(bytes.as_bytes());
        s.idle();
        l.eq(id, shown(bytes.as_bytes()), Dest::Program, s.dest(), known);
    }

    // ── pre-shell (an ssh terminal talking to ssh, not the shell yet) ──
    for (id, bytes) in [
        ("preshell/ssh password", "ubuntu@203.0.113.10's password: "),
        (
            "preshell/ssh host key",
            "Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
        ),
        (
            "preshell/ssh banner, slow login",
            "Welcome to Ubuntu 24.04 LTS (GNU/Linux 6.8.0-45-generic x86_64)\r\n\r\n",
        ),
    ] {
        let mut s = Sim::hooked();
        s.out(bytes.as_bytes());
        s.idle();
        l.eq(id, shown(bytes.as_bytes()), Dest::Program, s.dest(), None);
    }

    // ── the ⌨ escape hatch must never open a visible editor over a
    //    password the running command is asking for (Neon 05 #15) ──
    {
        let mut s = Sim::hooked();
        s.pwsh_prompt("C:\\Users\\alice");
        s.pwsh_run("ssh prod-2");
        let bytes = b"ubuntu@prod-2's password: ";
        s.out(bytes);
        s.idle();
        l.eq(
            "kbd toggle offered over a nested ssh password",
            shown(bytes),
            false,
            super::composer::kbd_toggle_available(&s.st, &s.b, true),
            None,
        );
    }

    // ── DECSET 2026 synchronized output around the prompt (Neon 05 #22) ──
    {
        let mut s = Sim::hooked();
        let mut v = b"\x1b[?2026h".to_vec();
        v.extend(pwsh_prompt(1, "C:\\Users\\alice"));
        v.extend_from_slice(b"\x1b[?2026l");
        s.out(&v);
        l.eq(
            "sync-wrapped pwsh prompt, one chunk",
            shown(&v),
            Dest::Editor,
            s.dest(),
            None,
        );
        l.eq(
            "sync-wrapped pwsh prompt, one chunk: prompt end",
            shown(&v),
            true,
            s.b.cursor_at_prompt_end(),
            None,
        );
    }
    {
        let mut s = Sim::hooked();
        let all = pwsh_prompt(1, "C:\\Users\\alice");
        let cut = all.len() - b"\x1b]133;B\x07".len();
        let mut a = b"\x1b[?2026h".to_vec();
        a.extend_from_slice(&all[..cut]);
        let mut b = all[cut..].to_vec();
        b.extend_from_slice(b"\x1b[?2026l");
        s.out(&a);
        s.out(&b);
        s.idle();
        l.eq(
            "sync-wrapped pwsh prompt, 133;B in a later chunk",
            format!("{} | {}", shown(&a), shown(&b)),
            true,
            s.b.cursor_at_prompt_end(),
            None,
        );
    }

    // ── zsh RPROMPT: raw-typed text must stay reclaimable (Neon 05 #17) ──
    {
        let mut s = Sim::hooked();
        let mut v = b"\r\n".to_vec();
        v.extend(pre_hook(1, "/home/ubuntu/bot"));
        v.extend_from_slice(b"\x1b]133;A\x07ubuntu@vps-trader ~/bot % \x1b]133;B\x07");
        // RPROMPT painted flush to the right margin (12 cells ending on column
        // 160 of 160, ZLE_RPROMPT_INDENT=0; r2-07: 150G overflowed the row by
        // one cell, a wrap zsh never produces), cursor restored.
        v.extend_from_slice(b"\x1b7\x1b[149G[main] 12:00\x1b8");
        s.out(&v);
        s.st.on_raw_input(s.now);
        s.out(b"git st");
        l.eq(
            "zsh RPROMPT + raw `git st`: reclaim reads the typed text",
            format!("{} then raw `git st`", shown(&v)),
            super::term_backend::Reclaim::Text("git st".into()),
            s.b.reclaim_text(),
            None,
        );
    }

    l.finish();
}

// ══════════════════ 2. the user's real workflow, end to end ══════════════════

/// Ssh terminal → bash → `sudo su` (password) → root bash → claude, with the
/// nested hooks injected (the field configuration since nested-shell-hooks)
/// and without them (injection declined: the heuristic lane).
#[test]
fn corpus_user_workflow() {
    let mut l = Ledger::new("user workflow: ssh → sudo su → claude");

    // ── hooked nested shell ──
    let mut s = Sim::hooked();
    s.out(b"Welcome to Ubuntu 24.04 LTS (GNU/Linux 6.8.0-45-generic x86_64)\r\n");
    l.eq(
        "1 login banner (pre-shell)",
        "motd",
        Dest::Program,
        s.dest(),
        None,
    );
    s.posix_prompt("/home/ubuntu", UBUNTU_PS1);
    l.eq("2 ubuntu prompt", UBUNTU_PS1, Dest::Editor, s.dest(), None);
    s.posix_run("sudo su");
    s.out(b"[sudo] password for ubuntu: ");
    s.idle();
    l.eq(
        "3 sudo password",
        "[sudo] password for ubuntu: ",
        Dest::Program,
        s.dest(),
        None,
    );
    // The user types the password raw; sudo prints a newline; the daemon
    // injects the hook body (its echo erased) and the nested shell paints
    // its first hooked prompt.
    s.st.on_raw_input(s.now);
    s.out(b"\r\n");
    s.nested_prompt("/home/ubuntu", ROOT_PS1);
    s.idle();
    l.eq(
        "4 root prompt (nested hooks)",
        ROOT_PS1,
        Dest::Editor,
        s.dest(),
        None,
    );
    s.recs.push(open_rec("cd /root/bot", 2));
    s.out(&posix_exec("cd /root/bot"));
    s.posix_prompt("/root/bot", ROOT_BOT_PS1);
    l.eq(
        "5 root prompt after cd",
        ROOT_BOT_PS1,
        Dest::Editor,
        s.dest(),
        None,
    );
    s.posix_run("IS_SANDBOX=1 claude --dangerously-skip-permissions");
    s.cli = tracker::analyze_cmdline(
        "IS_SANDBOX=1 claude --dangerously-skip-permissions",
        Path::new("/root/bot"),
    )
    .is_some_and(|c| c.adapter == "claude");
    s.out(b"\x1b[?2004h\x1b[?25l\xe2\x9c\xbb Welcome to Claude Code!\r\n\r\n> \r\n  \xe2\x8f\xb5\xe2\x8f\xb5 bypass permissions on (shift+tab to cycle)");
    s.idle();
    l.eq(
        "6 claude running (attributed)",
        "Ink boot",
        Dest::Program,
        s.dest(),
        None,
    );
    // Claude asks a multiple-choice question (AskUserQuestion) — still the
    // CLI's keys.
    s.out(b"\r\n\xe2\x98\x90 Exchange\r\n\r\nWhich exchange should the bot trade on?\r\n\r\n\xe2\x9d\xaf 1. Binance\r\n  2. Kraken\r\n  3. Type something.\r\n");
    s.idle();
    l.eq(
        "7 claude AskUserQuestion",
        "❯ 1. Binance …",
        Dest::Program,
        s.dest(),
        None,
    );
    // /exit: claude restores the cursor, bash prompts again, the daemon
    // clears inner_cli with the block.
    s.out(b"\x1b[?25h\x1b[?2004l");
    s.cli = false;
    s.posix_prompt("/root/bot", ROOT_BOT_PS1);
    l.eq(
        "8 back at the root prompt",
        ROOT_BOT_PS1,
        Dest::Editor,
        s.dest(),
        None,
    );

    // ── injection declined: the heuristic lane ──
    let mut s = Sim::hooked();
    s.posix_prompt("/home/ubuntu", UBUNTU_PS1);
    s.posix_run("sudo su");
    s.out(b"\r\n");
    s.out(ROOT_PS1.as_bytes());
    s.idle();
    l.eq(
        "H1 root prompt, unhooked (heuristic)",
        ROOT_PS1,
        Dest::Editor,
        s.dest(),
        None,
    );
    l.eq(
        "H1 heuristic latch live",
        ROOT_PS1,
        true,
        s.st.heur_live(&s.b),
        None,
    );
    // The submission rides the ledger (no exec hook can come back from an
    // unhooked shell); claude paints its Ink UI on the primary screen.
    s.out(b"IS_SANDBOX=1 claude --dangerously-skip-permissions\r\n");
    s.out(b"\x1b[?2004h\x1b[?25l\xe2\x9c\xbb Welcome to Claude Code!\r\n\r\n> \r\n  \xe2\x8f\xb5\xe2\x8f\xb5 bypass permissions on (shift+tab to cycle)");
    s.idle();
    l.eq(
        "H2 claude inside an UNHOOKED sudo su",
        "ledger submit + Ink boot, no exec hook, cli_session=false",
        Dest::Program,
        s.dest(),
        None,
    );
    // python3 inside the unhooked root shell.
    let mut s = Sim::hooked();
    s.posix_prompt("/home/ubuntu", UBUNTU_PS1);
    s.posix_run("sudo su");
    s.out(b"\r\n");
    s.out(ROOT_PS1.as_bytes());
    s.idle();
    s.out(b"python3\r\nPython 3.12.3 (main) [GCC 13.2.0] on linux\r\n\x1b[?2004h>>> ");
    s.idle();
    l.eq(
        "H3 python3 inside an UNHOOKED sudo su",
        ">>> ",
        Dest::Program,
        s.dest(),
        None,
    );

    l.finish();
}

// ══════════════ 3. interactive-prompt detectors (section 02) ══════════════

/// `prompt_detect::classify(probe())` — the busy-yield signal —
/// over real prompt transcripts, plus ordinary output that must NOT trip it.
#[test]
fn corpus_interactive_prompts() {
    let mut l = Ledger::new("interactive prompts (02)");
    // (id, bytes, cols, expected, known)
    let cases: &[(&str, &str, u16, bool, Option<&str>)] = &[
        // ── must detect ──
        ("apt", "Do you want to continue? [Y/n] ", 160, true, None),
        ("dnf", "Is this ok [y/N]: ", 160, true, None),
        (
            "pacman",
            ":: Proceed with installation? [Y/n] ",
            160,
            true,
            None,
        ),
        ("pip", "Proceed (Y/n)? ", 160, true, None),
        ("yarn", "Continue? (y/N) ", 160, true, None),
        (
            "ssh-keygen overwrite",
            "/root/.ssh/id_ed25519 already exists.\r\nOverwrite (y/n)? ",
            160,
            true,
            None,
        ),
        (
            "cmd del",
            "C:\\tmp\\*, Are you sure (Y/N)? ",
            160,
            true,
            None,
        ),
        ("sudo", "[sudo] password for ubuntu: ", 160, true, None),
        (
            "sudo retry",
            "Sorry, try again.\r\n[sudo] password for ubuntu: ",
            160,
            true,
            None,
        ),
        ("su", "Password: ", 160, true, None),
        ("passwd", "New password: ", 160, true, None),
        ("mysql -p", "Enter password: ", 160, true, None),
        ("ansible vault", "Vault password: ", 160, true, None),
        (
            "ssh-keygen passphrase",
            "Enter passphrase (empty for no passphrase): ",
            160,
            true,
            None,
        ),
        (
            "ssh key passphrase (posix path)",
            "Enter passphrase for key '/root/.ssh/id_ed25519': ",
            160,
            true,
            None,
        ),
        (
            "ssh host key",
            "Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
            160,
            true,
            None,
        ),
        (
            "ssh host key (old)",
            "Are you sure you want to continue connecting (yes/no)? ",
            160,
            true,
            None,
        ),
        (
            "duo passcode",
            "Passcode or option (1-1): ",
            160,
            true,
            None,
        ),
        (
            "ssh key passphrase (Windows path)",
            "Enter passphrase for key 'C:\\Users\\alice/.ssh/id_ed25519': ",
            160,
            true,
            None,
        ),
        (
            "ssh-add (Windows path)",
            "Enter passphrase for C:\\Users\\alice/.ssh/id_ed25519: ",
            160,
            true,
            None,
        ),
        (
            "git https password",
            "Password for 'https://bot@github.com': ",
            160,
            true,
            None,
        ),
        (
            "git https username",
            "Username for 'https://github.com': ",
            160,
            true,
            None,
        ),
        (
            "docker login username",
            "Username: ",
            160,
            true,
            None,
        ),
        (
            "openssl pass phrase",
            "Enter pass phrase for server.key:",
            160,
            true,
            None,
        ),
        (
            "openssl PEM",
            "Enter PEM pass phrase:",
            160,
            true,
            None,
        ),
        (
            "FIDO PIN",
            "Enter PIN for authenticator: ",
            160,
            true,
            None,
        ),
        (
            "2FA code",
            "Verification code: ",
            160,
            true,
            None,
        ),
        (
            "ssh host key retry",
            "Please type 'yes', 'no' or the fingerprint: ",
            160,
            true,
            None,
        ),
        (
            "npx",
            "Ok to proceed? (y) ",
            160,
            true,
            None,
        ),
        (
            "conda",
            "Proceed ([y]/n)? ",
            160,
            true,
            None,
        ),
        (
            "git add -p",
            "\x1b[1;34m(1/3) Stage this hunk [y,n,q,a,d,j,J,g,/,e,?]? \x1b[m",
            160,
            true,
            None,
        ),
        (
            "unzip",
            "replace README.md? [y]es, [n]o, [A]ll, [N]one, [r]ename: ",
            160,
            true,
            None,
        ),
        (
            "cp -i",
            "cp: overwrite 'b.txt'? ",
            160,
            true,
            None,
        ),
        (
            "rm -i",
            "rm: remove regular file 'notes.txt'? ",
            160,
            true,
            None,
        ),
        (
            "terraform",
            "  Enter a value: ",
            160,
            true,
            None,
        ),
        (
            "pwsh confirm",
            "[Y] Yes  [A] Yes to All  [N] No  [L] No to All  [S] Suspend  [?] Help (default is \"Y\"): ",
            160,
            true,
            None,
        ),
        (
            "winget",
            "[Y] Yes  [N] No: ",
            160,
            true,
            None,
        ),
        (
            "choco",
            "Do you want to run the script?([Y]es/[A]ll - yes to all/[N]o/[P]rint): ",
            160,
            true,
            None,
        ),
        (
            "cmd choice",
            "Continue [Y,N]?",
            160,
            true,
            None,
        ),
        (
            "cmd pause",
            "Press any key to continue . . . ",
            160,
            true,
            None,
        ),
        (
            "pwsh pause",
            "Press Enter to continue...: ",
            160,
            true,
            None,
        ),
        (
            "npm init",
            "package name: (bot) ",
            160,
            true,
            None,
        ),
        // A prompt wider than the grid: only its wrapped TAIL is on the
        // cursor row (80 columns, like a split pane).
        (
            "wrapped sudo prompt (80 cols)",
            "[sudo] password for a-very-long-service-account-name-used-by-the-trading-bot-deploy: ",
            80,
            true,
            None,
        ),
        (
            "wrapped apt prompt (20 cols)",
            "Do you want to continue? [Y/n] ",
            20,
            true,
            None,
        ),
        // ── must NOT detect (ordinary output parked at the cursor) ──
        (
            "progress",
            "Receiving objects:  45% (450/1000)",
            160,
            false,
            None,
        ),
        (
            "apt progress",
            "Reading package lists... Done",
            160,
            false,
            None,
        ),
        (
            "cargo",
            "   Compiling bot v0.3.1 (/root/bot)",
            160,
            false,
            None,
        ),
        (
            "bot log mid-line",
            "2026-12-07 12:00:01 INFO order filled (y/n) flag=",
            160,
            false,
            None,
        ),
        (
            "passwd success",
            "passwd: password updated successfully",
            160,
            false,
            None,
        ),
        (
            "question in output then newline",
            "Are you sure (y/n)?\r\n",
            160,
            false,
            None,
        ),
        (
            "a shell prompt",
            "root@vps-trader:/root/bot# ",
            160,
            false,
            None,
        ),
        ("pwsh prompt", "PS C:\\Users\\alice> ", 160, false, None),
        ("empty row", "", 160, false, None),
    ];
    for (id, bytes, cols, want, known) in cases {
        let b = grid(bytes.as_bytes(), *cols);
        // r2-02: the busy-yield signal is now `prompt_detect` over the
        // cursor's logical line (soft-wrapped rows joined) — any tier.
        let got = prompt_detect::classify(&prompt_detect::probe(&b)).is_some();
        l.eq(
            *id,
            format!(
                "{} [cursor row: {:?}]",
                shown(bytes.as_bytes()),
                b.cursor_row_text()
            ),
            *want,
            got,
            *known,
        );
    }

    // The pre-shell classifier (lane label + the Password lock line).
    let auth: &[(&str, &str, AuthPrompt, Option<&str>)] = &[
        (
            "ssh password",
            "ubuntu@203.0.113.10's password: ",
            AuthPrompt::Password,
            None,
        ),
        (
            "ssh kbd-interactive",
            "(ubuntu@vps-trader) Password: ",
            AuthPrompt::Password,
            None,
        ),
        (
            "ssh host key",
            "Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
            AuthPrompt::HostKey,
            None,
        ),
        (
            "duo",
            "Passcode or option (1-1): ",
            AuthPrompt::Password,
            None,
        ),
        (
            "key passphrase, Windows path",
            "Enter passphrase for key 'C:\\Users\\alice/.ssh/hosting.pem': ",
            AuthPrompt::Password,
            None,
        ),
        (
            "FIDO PIN",
            "Enter PIN for authenticator: ",
            AuthPrompt::Password,
            None,
        ),
        (
            "google-authenticator PAM",
            "Verification code: ",
            AuthPrompt::Password,
            None,
        ),
        (
            "host key retry",
            "Please type 'yes', 'no' or the fingerprint: ",
            AuthPrompt::HostKey,
            None,
        ),
        (
            "qualifier with a colon",
            "Enter password (user:root): ",
            AuthPrompt::Password,
            None,
        ),
        (
            "log tail ending in a colon",
            "error: invalid password:",
            AuthPrompt::None,
            None,
        ),
        (
            "banner",
            "Welcome to Ubuntu 24.04 LTS",
            AuthPrompt::None,
            None,
        ),
        (
            "last login",
            "Last login: Sun Dec  7 11:58:01 2026 from 198.51.100.7",
            AuthPrompt::None,
            None,
        ),
    ];
    for (id, bytes, want, known) in auth {
        let b = grid(bytes.as_bytes(), 160);
        let got = detect_auth_prompt(&b.cursor_row_text());
        l.eq(
            format!("auth/{id}"),
            shown(bytes.as_bytes()),
            *want,
            got,
            *known,
        );
    }
    l.finish();
}

// ══════════════ 4. heuristic nested-shell prompt shapes (01) ══════════════

/// `looks_like_shell_prompt(cursor_prefix_gap())` over prompts captured from
/// real distros/themes (the unhooked `sudo su` lane), and REPL / output
/// shapes that must not arm the shell composer.
#[test]
fn corpus_heuristic_prompt_shapes() {
    let mut l = Ledger::new("heuristic prompt shapes (01)");
    let cases: &[(&str, &str, bool, Option<&str>)] = &[
        (
            "ubuntu root (colour)",
            "\x1b[01;31mroot@vps-trader\x1b[00m:\x1b[01;34m/home/ubuntu\x1b[00m# ",
            true,
            None,
        ),
        ("debian root", "root@debian:~# ", true, None),
        (
            "amazon linux user",
            "[ec2-user@ip-172-31-5-10 ~]$ ",
            true,
            None,
        ),
        (
            "amazon linux root",
            "[root@ip-172-31-5-10 ec2-user]# ",
            true,
            None,
        ),
        (
            "venv prefix",
            "(venv) root@vps-trader:/root/bot# ",
            true,
            None,
        ),
        (
            "git branch suffix",
            "ubuntu@vps-trader:~/bot (main)$ ",
            true,
            None,
        ),
        ("timestamped", "[12:01:33] root@vps-trader:~# ", true, None),
        (
            "kali two-line tail",
            "\u{250c}\u{2500}\u{2500}(kali\u{327f}kali)-[~]\r\n\u{2514}\u{2500}$ ",
            true,
            None,
        ),
        (
            "oh-my-zsh robbyrussell",
            "\u{279c}  bot git:(main) \u{2717} ",
            true,
            None,
        ),
        (
            "starship two-line tail",
            "bot on \u{e0a0} main via \u{1f40d} v3.12.3\r\n\u{276f} ",
            true,
            None,
        ),
        ("fish", "ubuntu@vps-trader ~/bot> ", true, None),
        ("busybox ash", "/ # ", true, None),
        (
            "zsh RPROMPT (cursor left of it)",
            "root@vps ~ # \x1b[s\x1b[60G[12:00]\x1b[u",
            true,
            None,
        ),
        // ── REPLs and output: must refuse ──
        ("python REPL", ">>> ", false, None),
        ("python continuation", "... ", false, None),
        ("node REPL", "> ", false, None),
        ("bash PS2", "> ", false, None),
        ("psql", "postgres=# ", false, None),
        ("mysql", "mysql> ", false, None),
        (
            "redis-cli",
            "127.0.0.1:6379> ",
            false,
            None,
        ),
        ("sqlite3", "sqlite> ", false, None),
        (
            "irb",
            "irb(main):001> ",
            false,
            None,
        ),
        ("ftp", "ftp> ", false, None),
        (
            "progress with spaced %",
            "Uploading model.bin  100 %",
            false,
            None,
        ),
        ("progress 45%", "Downloading... 45%", false, None),
        ("sudo password", "[sudo] password for ubuntu: ", false, None),
        (
            "apt question",
            "Do you want to continue? [Y/n] ",
            false,
            None,
        ),
        ("dirty prompt", "root@vps-trader:/root/bot# ls", false, None),
        ("less prompt", ":", false, None),
        // Neon 05 #5: the leading-glyph shortcut accepts ANY text after it.
        (
            "claude permission menu row",
            "\u{276f} 1. Yes",
            false,
            None,
        ),
        (
            "claude input row with text",
            "\u{276f} fix the trading bot",
            false,
            None,
        ),
        (
            "dirty robbyrussell prompt",
            "\u{279c}  ~ rm -rf /tmp/foo",
            false,
            None,
        ),
    ];
    for (id, bytes, want, known) in cases {
        let b = grid(bytes.as_bytes(), 160);
        let (prefix, gap) = b.cursor_prefix_gap();
        let got = looks_like_shell_prompt(&prefix, gap);
        l.eq(
            *id,
            format!("{} [prefix {prefix:?} gap {gap}]", shown(bytes.as_bytes())),
            *want,
            got,
            *known,
        );
    }
    l.finish();
}

// ══════════════ 5. CLI attribution and NeedsYou (section 03) ══════════════

/// The daemon's text classifiers for hook-fed worlds (ssh, WSL, nested
/// root shells): what a typed command line launches.
#[test]
fn corpus_cli_attribution() {
    let mut l = Ledger::new("CLI attribution (03)");
    let cwd = Path::new("/root/bot");
    let adapter = |cmd: &str| tracker::analyze_cmdline_with_cd(cmd, cwd).map(|c| c.adapter);
    let cases: &[(&str, Option<&str>, Option<&str>)] = &[
        ("claude", Some("claude"), None),
        (
            "IS_SANDBOX=1 claude --dangerously-skip-permissions",
            Some("claude"),
            None,
        ),
        (
            "IS_SANDBOX=1 DISABLE_AUTOUPDATER=1 claude --dangerously-skip-permissions --model opus",
            Some("claude"),
            None,
        ),
        (
            "env IS_SANDBOX=1 claude --dangerously-skip-permissions",
            Some("claude"),
            None,
        ),
        (
            "claude --resume 0b9f6c1e-2f7a-4f43-9a51-0d9d3c2f1a77",
            Some("claude"),
            None,
        ),
        ("claude -c", Some("claude"), None),
        ("/usr/local/bin/claude", Some("claude"), None),
        ("~/.local/bin/claude --continue", Some("claude"), None),
        (
            "cd /root/bot && claude --resume 0b9f6c1e-2f7a-4f43-9a51-0d9d3c2f1a77",
            Some("claude"),
            None,
        ),
        ("codex", Some("codex"), None),
        (
            "codex resume 0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
            Some("codex"),
            None,
        ),
        (
            "cd /root/bot; claude",
            Some("claude"),
            None,
        ),
        ("sudo claude", Some("claude"), None),
        (
            "sudo -E claude --dangerously-skip-permissions",
            Some("claude"),
            None,
        ),
        (
            "npx @anthropic-ai/claude-code",
            Some("claude"),
            None,
        ),
        (
            "node /usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
            Some("claude"),
            None,
        ),
        ("exec claude", Some("claude"), None),
        ("gemini", Some("gemini"), None),
        (
            "npx @google/gemini-cli",
            Some("gemini"),
            None,
        ),
        // ── finite invocations are not interactive sessions ──
        (
            "claude -p 'summarize bot.log'",
            None,
            None,
        ),
        ("claude update", None, None),
        ("claude mcp list", None, None),
        (
            "codex exec 'fix the tests'",
            None,
            None,
        ),
        ("cat claude.md", None, None),
        ("vim CLAUDE.md", None, None),
        ("git commit -m claude", None, None),
        ("python3 bot.py --claude", None, None),
    ];
    for (cmd, want, known) in cases {
        l.eq(
            format!("cli/{cmd}"),
            *cmd,
            want.map(String::from),
            adapter(cmd),
            *known,
        );
    }

    // Nested-shell openers (the breadcrumb, the nested-hook injection and
    // the heuristic lane all key off this one verdict).
    let nested: &[(&str, bool, Option<&str>)] = &[
        ("sudo su", true, None),
        ("sudo su -", true, None),
        ("sudo su - deploy", true, None),
        ("sudo -i", true, None),
        ("sudo -s", true, None),
        ("sudo bash", true, None),
        ("sudo -u deploy -i", true, None),
        ("sudo -E su", true, None),
        ("IS_SANDBOX=1 sudo su", true, None),
        ("su -", true, None),
        ("su - deploy", true, None),
        ("bash -l", true, None),
        ("zsh", true, None),
        ("ssh ubuntu@203.0.113.10", true, None),
        ("ssh -p 2222 -i ~/.ssh/k.pem ubuntu@vps-trader", true, None),
        (
            "ssh -i \"C:\\Users\\alice\\.ssh\\hosting.pem\" ubuntu@203.0.113.10",
            true,
            None,
        ),
        ("docker exec -it bot bash", true, None),
        ("kubectl exec -it bot-0 -- /bin/sh", true, None),
        ("wsl -d Ubuntu", true, None),
        ("sudo -iu deploy", true, None),
        ("sudo -Hiu deploy", true, None),
        ("sudo -su deploy", true, None),
        ("exec sudo su", true, None),
        (
            "ssh -t ubuntu@vps-trader sudo su",
            true,
            Some("B03-ssh-remote-shell-cmd"),
        ),
        (
            "docker compose exec bot bash",
            true,
            None,
        ),
        ("docker-compose exec bot sh", true, None),
        // Neon 05 #11/#19.
        (
            "ssh -i '/home/me/my keys/prod.pem' ubuntu@10.0.0.1",
            true,
            None,
        ),
        ("sudo --user root bash", true, None),
        (
            "kubectl -n prod exec -it web-0 -- bash",
            true,
            None,
        ),
        ("ssh -tp 2222 ubuntu@vps-trader", true, None),
        ("su -lc whoami", false, None),
        // ── finite: never a nested shell ──
        ("sudo systemctl restart bot", false, None),
        ("sudo su -c 'systemctl restart bot'", false, None),
        ("sudo -u postgres psql", false, None),
        ("sudo -l", false, None),
        ("bash deploy.sh", false, None),
        (
            "ssh ubuntu@vps-trader 'tail -f /root/bot/bot.log'",
            false,
            None,
        ),
        ("docker exec bot ls", false, None),
        ("python3", false, None),
        ("tmux attach -t bot", false, None),
    ];
    for (cmd, want, known) in nested {
        l.eq(
            format!("nested/{cmd}"),
            *cmd,
            *want,
            nested_shell_cmd(cmd),
            *known,
        );
    }
    // A typed ssh opener the nested classifier accepts must also yield the
    // argv the holder side lane reuses (`typed_ssh_argv` / `ssh_destination`)
    // — the two grammars must agree (Neon 05 #19).
    for (cmd, known) in [
        ("ssh ubuntu@vps-trader", None),
        ("ssh -p 2222 ubuntu@vps-trader", None),
        // Fixed at the round-2 integration (`state::ssh_destination` reads
        // flag clusters like `ssh_interactive_login`).
        ("ssh -tp 2222 ubuntu@vps-trader", None),
    ] {
        l.eq(
            format!("ssh-argv/{cmd}"),
            cmd,
            nested_shell_cmd(cmd),
            tracker::typed_ssh_argv(cmd).is_some(),
            known,
        );
    }
    // Resume-token extraction for the forms the user types (Explicit only).
    let sid = "0b9f6c1e-2f7a-4f43-9a51-0d9d3c2f1a77";
    for (cmd, known) in [
        (format!("claude --resume {sid}"), None),
        (
            format!("IS_SANDBOX=1 claude --dangerously-skip-permissions --resume {sid}"),
            None,
        ),
        (format!("claude -r {sid}"), None),
        (
            format!("cd '/srv/trading bot' && IS_SANDBOX=1 claude --resume {sid}"),
            None,
        ),
    ] {
        let tok = tracker::analyze_cmdline_with_cd(&cmd, cwd).and_then(|c| c.resume_token);
        l.eq(
            format!("token/{cmd}"),
            cmd.clone(),
            Some(sid.to_string()),
            tok,
            known,
        );
    }
    for (cmd, want) in [
        ("ssh ubuntu@vps-trader", true),
        ("wsl", true),
        ("docker exec -it bot bash", true),
        ("sudo su", false),
        ("bash", false),
    ] {
        l.eq(
            format!("crosses/{cmd}"),
            cmd,
            want,
            tracker::crosses_to_posix(cmd),
            None,
        );
    }
    l.finish();
}

/// The NeedsYou prompt signature (`TermBackend::looks_like_prompt`, scanned
/// fleet-wide every output frame) over agent-CLI and shell screens.
#[test]
fn corpus_needs_you_signature() {
    let mut l = Ledger::new("NeedsYou prompt signature (03)");
    let screens: &[(&str, &str, bool, Option<&str>)] = &[
        (
            "claude bash permission (2.x)",
            " Bash command\r\n\r\n   systemctl restart bot\r\n   Restart the trading bot service\r\n\r\n Do you want to proceed?\r\n \u{276f} 1. Yes\r\n   2. Yes, and don't ask again for systemctl restart commands in /root/bot\r\n   3. No, and tell Claude what to do differently (esc)\r\n",
            true,
            None,
        ),
        (
            "claude bordered permission (1.x)",
            "\u{256d}\u{2500}\u{2500}\u{256e}\r\n\u{2502} Edit file                          \u{2502}\r\n\u{2502} Do you want to make this edit to bot.py? \u{2502}\r\n\u{2502} \u{276f} 1. Yes                          \u{2502}\r\n\u{2502}   2. Yes, allow all edits during this session (shift+tab) \u{2502}\r\n\u{2502}   3. No, and tell Claude what to do differently (esc) \u{2502}\r\n\u{2570}\u{2500}\u{2500}\u{256f}\r\n",
            true,
            None,
        ),
        (
            "claude trust folder",
            " Do you trust the files in this folder?\r\n\r\n /root/bot\r\n\r\n \u{276f} 1. Yes, proceed\r\n   2. No, exit\r\n",
            true,
            None,
        ),
        (
            "claude plan approval",
            " Would you like to proceed?\r\n\r\n \u{276f} 1. Yes, and auto-accept edits\r\n   2. Yes, and manually approve edits\r\n   3. No, keep planning\r\n",
            true,
            None,
        ),
        (
            "claude AskUserQuestion",
            "\u{2610} Exchange\r\n\r\nWhich exchange should the bot trade on?\r\n\r\n\u{276f} 1. Binance\r\n     Lowest fees\r\n  2. Kraken\r\n  3. Type something.\r\n\r\nEnter to select \u{b7} Tab/Arrow keys to navigate \u{b7} Esc to cancel\r\n",
            true,
            None,
        ),
        (
            "claude bypass-permissions warning (no IS_SANDBOX)",
            " WARNING: Claude Code running in Bypass Permissions mode\r\n\r\n \u{276f} 1. No, exit\r\n   2. Yes, I accept\r\n",
            true,
            None,
        ),
        (
            "codex approval",
            "Would you like to run the following command?\r\n\r\n  $ systemctl restart bot\r\n\r\n\u{203a} 1. Yes, proceed (y)\r\n  2. Yes, and don't ask again for this command (a)\r\n  3. No, and tell Codex what to do differently (esc)\r\n",
            true,
            None,
        ),
        (
            "gemini approval",
            "Allow execution of: 'systemctl'?\r\n\r\n\u{25cf} 1. Yes, allow once\r\n  2. Yes, allow always\r\n  3. No, suggest changes (esc)\r\n",
            true,
            None,
        ),
        // ── must not latch ──
        (
            "claude idle (bypass on)",
            "\u{2500}\u{2500}\u{2500}\u{2500}\r\n> \r\n\u{2500}\u{2500}\u{2500}\u{2500}\r\n  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle)\r\n",
            false,
            None,
        ),
        (
            "claude working",
            "\u{273b} Cogitating\u{2026} (23s \u{b7} \u{2193} 1.2k tokens \u{b7} esc to interrupt)\r\n\r\n> \r\n",
            false,
            None,
        ),
        (
            "shell: README text at a prompt",
            "## Contributing\r\nDo you want to contribute? See CONTRIBUTING.md\r\nroot@vps-trader:/root/bot# ",
            false,
            None,
        ),
        (
            "shell: bot log at a prompt",
            "12:00:01 filled BUY 0.1 BTC\r\n12:00:02 filled SELL 0.1 BTC\r\nroot@vps-trader:/root/bot# ",
            false,
            None,
        ),
    ];
    for (id, text, want, known) in screens {
        let b = grid(text.as_bytes(), 120);
        l.eq(
            *id,
            shown(text.as_bytes()),
            *want,
            b.looks_like_prompt(),
            *known,
        );
    }

    // The attention latch over the user's real Claude turn, in production
    // order (Neon 05 #6): the user submits a prompt while LOOKING at the
    // terminal (input ⇒ `rearm_attention`), the very next frame still has
    // them viewing it, then they alt-tab away; Claude streams its answer
    // and goes quiet. That is exactly the moment NeedsYou exists for.
    {
        use super::{step_attention, ActivityState};
        let ms = Duration::from_millis;
        let mut st = ActivityState::new();
        st.armed = true; // rearm_attention (user input)
        st.cli_stream = false;
        step_attention(&mut st, false, false, true, ms(0), true); // still viewing
        st.cli_stream = true; // Claude's answer streams after they left
        step_attention(&mut st, false, false, true, ms(3500), false); // quiet, unfocused
        l.eq(
            "attention: submit to claude, alt-tab, claude finishes ⇒ NeedsYou",
            "rearm → 1 viewing frame → leave → stream → 3.5s quiet",
            true,
            st.needs_you,
            None,
        );
    }
    l.finish();
}

// ══════════════ 6. history scoping (section 04) ══════════════

/// Shell incarnation ids (`BlockRec::shell` = `blocks::shell_id(token)`).
const LOCAL_PWSH: u64 = 0x11;
const REMOTE_UBUNTU: u64 = 0x22;
const REMOTE_ROOT: u64 = 0x33;
const WSL_BASH: u64 = 0x44;

/// The recs a local PowerShell terminal holds after: local work, `ssh` to
/// the trading VPS (still open), work as ubuntu, `sudo su` (still open),
/// work as root.
fn ssh_session_recs() -> Vec<BlockRec> {
    vec![
        closed_rec("dir", LOCAL_PWSH, "C:\\Users\\alice"),
        closed_rec("cd C:\\code\\pulse", LOCAL_PWSH, "C:\\Users\\alice"),
        closed_rec("cargo build --release", LOCAL_PWSH, "C:\\code\\pulse"),
        open_rec("ssh ubuntu@vps-trader", LOCAL_PWSH),
        closed_rec("cd ~/bot", REMOTE_UBUNTU, "/home/ubuntu"),
        closed_rec("tail -n 50 bot.log", REMOTE_UBUNTU, "/home/ubuntu/bot"),
        open_rec("sudo su", REMOTE_UBUNTU),
        closed_rec("cd /root/bot", REMOTE_ROOT, "/home/ubuntu"),
        closed_rec("systemctl restart bot", REMOTE_ROOT, "/root/bot"),
        closed_rec(
            "IS_SANDBOX=1 claude --dangerously-skip-permissions",
            REMOTE_ROOT,
            "/root/bot",
        ),
    ]
}

/// The daemon's view of `ssh_session_recs`'s terminal at the root prompt
/// (`D2C::ShellHistory`, r2-04): root's shell is in front (nested), each
/// remote shell reported its world; PowerShell never reports one.
fn root_prompt_view() -> crate::protocol::ShellHistView {
    crate::protocol::ShellHistView {
        front: REMOTE_ROOT,
        front_nested: true,
        idents: vec![(REMOTE_UBUNTU, "ubuntu@vps-trader".into()), (REMOTE_ROOT, "root@vps-trader".into())],
        worlds: Vec::new(),
    }
}

/// ArrowUp `n` times from an empty draft; every draft shown, in order.
/// r2-04: through the composer's own history source — the records scoped
/// to the front shell's world by the daemon's view (`scoped_recs`, what
/// `show()` hands the walk), or every record when there is no view.
fn walk_up(recs: &[BlockRec], n: usize) -> Vec<String> {
    walk_up_in(recs, None, n)
}

fn walk_up_in(recs: &[BlockRec], view: Option<crate::protocol::ShellHistView>, n: usize) -> Vec<String> {
    let mut st = ComposerState::default();
    st.shell_hist = view.map(std::sync::Arc::new);
    let scoped = st.scoped_recs(recs);
    let recs: &[BlockRec] = scoped.as_deref().map_or(recs, |v| v.as_slice());
    let mut shown = Vec::new();
    for _ in 0..n {
        st.recall_prev(recs);
        if shown.last() != Some(&st.draft) {
            shown.push(st.draft.clone());
        }
    }
    shown
}

#[test]
fn corpus_history_scoping() {
    let mut l = Ledger::new("history scoping (04)");
    let recs = ssh_session_recs();
    let walked = walk_up_in(&recs, Some(root_prompt_view()), 20);
    let local: Vec<&str> = ["dir", "cd C:\\code\\pulse", "cargo build --release"].into();

    // The newest entries at the root prompt are root's own.
    l.eq(
        "root prompt: first ↑ is the newest root command",
        format!("{walked:?}"),
        Some("IS_SANDBOX=1 claude --dangerously-skip-permissions".to_string()),
        walked.first().cloned(),
        None,
    );
    // A remote root prompt must never offer LOCAL PowerShell commands.
    let leaked: Vec<&String> = walked
        .iter()
        .filter(|c| local.contains(&c.as_str()))
        .collect();
    l.eq(
        "root prompt over ssh: ↑ never reaches local pwsh commands",
        format!("walk {walked:?}"),
        Vec::<&String>::new(),
        leaked,
        None,
    );
    // The world openers themselves (`ssh …`, `sudo su`) are outer-world
    // commands, not something to re-run inside the world they opened.
    let openers: Vec<&String> = walked
        .iter()
        .filter(|c| c.as_str() == "ssh ubuntu@vps-trader")
        .collect();
    l.eq(
        "root prompt over ssh: ↑ never offers the local ssh opener",
        format!("walk {walked:?}"),
        Vec::<&String>::new(),
        openers,
        None,
    );
    // Per-user scoping inside one host (root vs ubuntu): a design call for
    // section 04 — pinned as the stricter reading the brief asks for.
    let ubuntu_cmds: Vec<&String> = walked
        .iter()
        .filter(|c| ["cd ~/bot", "tail -n 50 bot.log"].contains(&c.as_str()))
        .collect();
    l.eq(
        "root prompt: ↑ offers root's commands before ubuntu's (per-user scope)",
        format!("walk {walked:?}"),
        Vec::<&String>::new(),
        ubuntu_cmds,
        None,
    );

    // Ctrl-R over the same terminal at the root prompt.
    let scoped = {
        let mut st = ComposerState::default();
        st.shell_hist = Some(std::sync::Arc::new(root_prompt_view()));
        st.scoped_recs(&recs).expect("a front shell is known")
    };
    let hits: Vec<String> = search_results(&scoped, "cd", 10)
        .into_iter()
        .map(|h| h.cmd)
        .collect();
    l.eq(
        "Ctrl-R `cd` at the root prompt: no local pwsh hits",
        format!("hits {hits:?}"),
        false,
        hits.iter().any(|c| c == "cd C:\\code\\pulse"),
        None,
    );

    // Back in local pwsh after `wsl` exited: bash commands must not be
    // offered at the PowerShell prompt.
    let wsl = vec![
        closed_rec("Get-ChildItem", LOCAL_PWSH, "C:\\Users\\alice"),
        closed_rec("wsl", LOCAL_PWSH, "C:\\Users\\alice"),
        closed_rec("ls -la /mnt/c", WSL_BASH, "/home/alice"),
        closed_rec("sudo apt update", WSL_BASH, "/home/alice"),
    ];
    // The view: PowerShell (no world) is in front again; the WSL bash
    // reported its own.
    let pwsh_front = crate::protocol::ShellHistView {
        front: LOCAL_PWSH,
        front_nested: false,
        idents: vec![(WSL_BASH, "alice@DESKTOP".into())],
        worlds: Vec::new(),
    };
    let walked = walk_up_in(&wsl, Some(pwsh_front), 1);
    l.eq(
        "pwsh prompt after wsl exited: first ↑ is a pwsh command",
        format!("walk {walked:?}"),
        Some("wsl".to_string()),
        walked.first().cloned(),
        None,
    );

    // ↑ dedupe (Neon 05 #23): alternating commands, one with a trailing
    // space. Ctrl-R already trims and dedupes globally; ↑ should never show
    // the same command twice in one walk.
    let alt = vec![
        closed_rec("cargo test", REMOTE_ROOT, "/root/bot"),
        closed_rec("git status", REMOTE_ROOT, "/root/bot"),
        closed_rec("cargo test", REMOTE_ROOT, "/root/bot"),
        closed_rec("git status", REMOTE_ROOT, "/root/bot"),
        closed_rec("cargo test ", REMOTE_ROOT, "/root/bot"),
    ];
    let walked = walk_up(&alt, 10);
    let mut seen: Vec<&str> = walked.iter().map(|c| c.trim()).collect();
    seen.sort_unstable();
    seen.dedup();
    l.eq(
        "↑ never shows the same (trimmed) command twice",
        format!("walk {walked:?}"),
        seen.len(),
        walked.len(),
        None,
    );

    // A fresh ssh terminal (or the first prompt after a reconnect into a new
    // epoch with no records): the user's complaint — ↑ has nothing, while
    // the server's own shell history exists. Needs 04's read-only remote
    // history source wired into the recall walk.
    // r2-04: the login shell's first prompt reported its own history.
    let fresh = crate::protocol::ShellHistView {
        front: REMOTE_UBUNTU,
        front_nested: false,
        idents: vec![(REMOTE_UBUNTU, "ubuntu@vps-trader".into())],
        worlds: vec![("ubuntu@vps-trader".into(), vec!["cd ~/bot".into(), "tail -n 50 bot.log".into()])],
    };
    let walked = walk_up_in(&[], Some(fresh), 1);
    l.eq(
        "fresh ssh session: ↑ offers the remote shell's own history",
        "recs = [] (remote ~/.bash_history has entries)",
        true,
        walked.iter().any(|c| !c.is_empty()),
        None,
    );
    l.finish();
}

// ══════════════ 7. end-to-end evidence through the real `show()` ══════════════

/// One app frame for the selected terminal, in central's order: `tick`, then
/// `show`. Returns the PTY bytes `show` emitted and any Cmd-ledger
/// submission (`take_submit_cmd` — what the daemon would type).
fn show_frame(
    ctx: &egui::Context,
    s: &mut Sim,
    events: Vec<egui::Event>,
    cwd: &str,
) -> (Vec<u8>, Option<String>) {
    use egui::{FontId, Pos2, Rect};
    s.frame(16);
    let strip = Rect::from_min_max(Pos2::new(0.0, 564.0), Pos2::new(800.0, 600.0));
    let grid = Rect::from_min_max(Pos2::ZERO, Pos2::new(800.0, 564.0));
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_max(Pos2::ZERO, Pos2::new(800.0, 600.0))),
        events,
        ..Default::default()
    };
    let mut out = None;
    let (st, b, recs) = (&mut s.st, &s.b, &s.recs);
    let _ = ctx.run_ui(raw, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            out = Some(super::composer::show(
                ui,
                strip,
                grid,
                uuid::Uuid::nil(),
                st,
                b,
                recs,
                1,
                true,
                false,
                false,
                FontId::monospace(13.0),
                None,
                Some(cwd),
                None,
            ));
        });
    });
    let o = out.expect("show ran");
    s.st.has_focus = o.has_focus;
    // central ships `show`'s bytes, then the tick's queued flush
    // (`take_pending_clear`), then the ledger submission.
    let mut write = o.write;
    write.extend(s.st.take_pending_clear().unwrap_or_default());
    (write, s.st.take_submit_cmd())
}

fn enter_key() -> egui::Event {
    egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// cmd.exe has no exec hook (block records come from the SubmitCommand
/// ledger), so nothing ever clears the composer's prompt latch after a cmd
/// submission (Neon 05 #4). Correct: while `ping` runs, a second command
/// the user submits waits for the next prompt — it is never typed into the
/// running program — and `pause`'s "Press any key" gets the keys.
#[test]
fn corpus_show_level_cmd_evidence() {
    let mut l = Ledger::new("show() evidence, cmd.exe (01)");
    let ctx = egui::Context::default();
    let mut s = Sim::hooked();
    s.st.is_cmd = true;
    s.out(&cmd_prompt(1, "C:\\Users\\alice"));
    let cwd = "C:\\Users\\alice";
    show_frame(&ctx, &mut s, vec![], cwd);
    show_frame(
        &ctx,
        &mut s,
        vec![egui::Event::Text("ping -n 30 127.0.0.1".into())],
        cwd,
    );
    let (_, sub) = show_frame(&ctx, &mut s, vec![enter_key()], cwd);
    l.eq(
        "cmd: first submission rides the ledger",
        "typed ping -n 30 127.0.0.1 + Enter",
        Some("ping -n 30 127.0.0.1".to_string()),
        sub,
        None,
    );
    // The daemon types it, opens the synthetic block; cmd echoes and ping
    // starts printing — the cursor leaves the prompt row.
    s.recs.push(open_rec("ping -n 30 127.0.0.1", 1));
    let run = b"ping -n 30 127.0.0.1\r\n\r\nPinging 127.0.0.1 with 32 bytes of data:\r\nReply from 127.0.0.1: bytes=32 time<1ms TTL=128\r\n";
    s.out(run);
    // The user types the NEXT command straight away (the typeahead the
    // permanent editor exists for).
    let mut leaked = Vec::new();
    let mut subs = Vec::new();
    for ev in [
        vec![egui::Event::Text("dir".into())],
        vec![enter_key()],
        vec![],
    ] {
        let (w, sub) = show_frame(&ctx, &mut s, ev, cwd);
        leaked.extend(w);
        subs.extend(sub);
    }
    for _ in 0..8 {
        s.frame(200);
        let (w, sub) = show_frame(&ctx, &mut s, vec![], cwd);
        leaked.extend(w);
        subs.extend(sub);
    }
    l.eq(
        "cmd: the editor stays up while ping runs (permanent editor)",
        format!("{} [mode {:?}]", shown(run), s.st.mode),
        ComposerMode::Compose,
        s.st.mode,
        None,
    );
    l.eq(
        "cmd: `dir` typed while ping runs is never typed INTO ping",
        format!(
            "{} then typed dir + Enter [PTY got {:?}, ledger got {subs:?}]",
            shown(run),
            shown(&leaked)
        ),
        false,
        String::from_utf8_lossy(&leaked).contains("dir") || !subs.is_empty(),
        None,
    );

    // `pause` in cmd: the keys belong to it.
    let mut s = Sim::hooked();
    s.st.is_cmd = true;
    s.out(&cmd_prompt(1, "C:\\Users\\alice"));
    show_frame(&ctx, &mut s, vec![], cwd);
    show_frame(&ctx, &mut s, vec![egui::Event::Text("pause".into())], cwd);
    show_frame(&ctx, &mut s, vec![enter_key()], cwd);
    s.recs.push(open_rec("pause", 1));
    let bytes = b"pause\r\nPress any key to continue . . . ";
    s.out(bytes);
    s.idle();
    show_frame(&ctx, &mut s, vec![], cwd);
    l.eq(
        "cmd: pause gets the keys",
        shown(bytes),
        Dest::Program,
        s.dest(),
        None,
    ); // r2-01: cmd's busy span now holds the editor; `pause` yields via its prompt shape
    l.finish();
}

/// The headline gating bug, reproduced through the REAL per-frame path
/// (`tick` then `show`, central's order) rather than the mode alone: the
/// user submits `python3` from the composer, python paints `>>> `, and the
/// user types `print(1)` + Enter. Correct: those bytes reach python.
#[test]
fn corpus_show_level_repl_evidence() {
    let mut l = Ledger::new("show() evidence (01)");
    let ctx = egui::Context::default();
    let mut s = Sim::hooked();
    s.posix_prompt("/root/bot", ROOT_BOT_PS1);
    let frame = |s: &mut Sim, events: Vec<egui::Event>| show_frame(&ctx, s, events, "/root/bot").0;
    let enter = enter_key;
    frame(&mut s, vec![]);
    frame(&mut s, vec![egui::Event::Text("python3".into())]);
    let sent = frame(&mut s, vec![enter()]);
    l.eq(
        "submit `python3` at the root prompt",
        "typed python3 + Enter",
        true,
        String::from_utf8_lossy(&sent).contains("python3"),
        None,
    );
    s.recs.push(open_rec("python3", 1));
    let mut boot = posix_exec("python3");
    boot.extend_from_slice(
        b"Python 3.12.3 (main, Nov  6 2024, 18:32:19) [GCC 13.2.0] on linux\r\n\x1b[?2004h>>> ",
    );
    s.out(&boot);
    s.idle();
    let mut wrote = Vec::new();
    wrote.extend(frame(&mut s, vec![]));
    wrote.extend(frame(&mut s, vec![egui::Event::Text("print(1)".into())]));
    wrote.extend(frame(&mut s, vec![enter()]));
    s.idle();
    wrote.extend(frame(&mut s, vec![]));
    // r2-01: once the editor yields, the keystrokes are the GRID's (central
    // routes them to term_view when the composer is not Compose), which
    // `show()` alone never sees as bytes. "Reaches python" is therefore:
    // the keyboard belongs to the program, and the composer neither drafted
    // nor queued the line.
    l.eq(
        "python3 REPL: `print(1)` + Enter reaches python",
        format!(
            "{} then typed print(1) + Enter [draft now {:?}, mode {:?}]",
            shown(&boot),
            s.st.draft,
            s.st.mode
        ),
        true,
        s.dest() == Dest::Program
            && !s.st.draft.contains("print(1)")
            && !s.st.buffering()
            && !String::from_utf8_lossy(&wrote).contains("\x1b[200~print(1)"),
        None,
    );
    // Python exits (Ctrl+D typed on the grid) and bash prompts again. The
    // line the user meant for python must never fire into BASH now.
    s.out(b"\x1b[?2004l\r\n");
    s.posix_prompt("/root/bot", ROOT_BOT_PS1);
    let mut late = Vec::new();
    for _ in 0..4 {
        late.extend(frame(&mut s, vec![]));
    }
    l.eq(
        "python3 REPL: the swallowed line never fires into bash after exit",
        format!(
            "python exits, bash prompt {ROOT_BOT_PS1:?} returns [bash got {:?}]",
            shown(&late)
        ),
        false,
        String::from_utf8_lossy(&late).contains("print(1)"),
        None,
    );
    l.finish();
}
