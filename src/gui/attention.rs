//! r3-04 (spec S1): the ONE attention and state model every surface reads.
//!
//! The sidebar row, the rail, the dashboard card and the titlebar each used
//! to paint their own dot from their own facts: the titlebar painted a green
//! SUCCESS dot for any running terminal while the sidebar beside it said
//! idle, and nothing anywhere knew that a program was asking a question
//! unless the question happened to match the agents' phrase table. Now:
//!
//! - [`TermState`] is the per-terminal state, one colour and one word each;
//! - [`App::term_state`] / [`App::term_state_of`] derive it (the only
//!   derivation);
//! - [`paint_state_dot`] is the only dot painter;
//! - [`ask_verdict`] decides whether a running program is ASKING, from the
//!   same `prompt_detect` classifier the composer's yield and question lane
//!   use, so the lane ("deploy is asking") and the amber can never disagree.
//!   `update_activity` runs it for EVERY terminal, shown or not.

use std::time::Instant;

use egui::{Color32, Pos2, Stroke};
use uuid::Uuid;

use super::prompt_detect::{self, Prompt, PromptKind, Verdict};
use super::term_backend::HookCounters;
use super::{Activity, App, BlockRec, TerminalMeta};

/// The per-terminal state, in one vocabulary (S1). Precedence when several
/// hold: Asleep > Disconnected > Exited > NeedsYou > Running > Failed > Idle.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TermState {
    /// Output in the last moment, or an agent mid-turn: pulsing accent.
    Running,
    /// Final-B: a command is running (an open block of this spawn) and
    /// quiet: a steady accent dot. A quiet bot is still running — it used to
    /// fade to the idle grey between its log lines.
    Busy,
    /// A program is asking (prompt detector), a bell rang, or a CLI turn
    /// finished; latched until viewed: amber with a halo.
    NeedsYou,
    /// The newest command exited non-zero (not a user interrupt) and the
    /// terminal is quiet at its prompt: red, until the next command starts.
    Failed,
    /// Running and quiet.
    Idle,
    /// Shelved by the user: the moon.
    Asleep,
    /// The process ended: a hollow ring.
    Exited,
    /// No live link: an ssh session reconnecting, or Pulse's background
    /// service unreachable (every terminal then): a faint dotted ring.
    Disconnected,
}

impl TermState {
    /// The state's one colour, on every surface.
    pub(crate) fn colour(self) -> Color32 {
        match self {
            TermState::Running | TermState::Busy => super::ACCENT,
            TermState::NeedsYou => super::ATTENTION,
            TermState::Failed => super::DANGER,
            TermState::Idle | TermState::Asleep | TermState::Exited => super::TEXT_MUTED,
            TermState::Disconnected => super::TEXT_FAINT,
        }
    }

    /// The state's one word (sidebar second line, tooltips, a11y).
    pub(crate) fn word(self) -> &'static str {
        match self {
            TermState::Running | TermState::Busy => "running",
            TermState::NeedsYou => "waiting",
            TermState::Failed => "failed",
            TermState::Idle => "idle",
            TermState::Asleep => "asleep",
            TermState::Exited => "exited",
            TermState::Disconnected => "disconnected",
        }
    }

}

/// The pure state rule: the activity derivation plus the two facts it does
/// not know (the link, the last command's outcome).
pub(super) fn state_from(act: Activity, disconnected: bool, failed: bool) -> TermState {
    match act {
        Activity::Asleep => TermState::Asleep,
        _ if disconnected => TermState::Disconnected,
        Activity::Dead => TermState::Exited,
        Activity::NeedsYou => TermState::NeedsYou,
        Activity::Working => TermState::Running,
        Activity::Idle if failed => TermState::Failed,
        Activity::Idle => TermState::Idle,
    }
}

/// Final-B: a quiet terminal whose command is still running is Busy (a
/// steady accent), never Idle grey.
pub(super) fn with_open_command(s: TermState, open: bool) -> TermState {
    if s == TermState::Idle && open {
        TermState::Busy
    } else {
        s
    }
}

/// Is a command running now: the newest record is open and belongs to the
/// CURRENT spawn (an older epoch's open record is a session that died
/// mid-command). The sidebar's `row_blocks_of` reads the same rule.
pub(super) fn command_open(recs: &[BlockRec], epoch: u32) -> bool {
    recs.last().is_some_and(|r| r.end_off.is_none() && r.epoch == epoch)
}

/// A user interrupt is not a failure: bash's 128+SIGINT, and Windows'
/// STATUS_CONTROL_C_EXIT (0xC000013A) as signed and unsigned. Nor is
/// Windows ending the program because its console went away — shutdown,
/// reboot, logoff, a closed console: DBG_TERMINATE_PROCESS (0x40010004).
fn interrupted(code: i64) -> bool {
    matches!(code, 130 | -1_073_741_510 | 3_221_225_786 | 1_073_807_364)
}

/// Did the newest command fail? Closed, non-zero, not an interrupt, and run
/// by the CURRENT spawn (`epoch`): a command that failed in a shell that has
/// since been restarted (Pulse restart, update, reboot) is history, not the
/// state of the terminal now. An open newest record (a command running now)
/// is never a failure.
pub(super) fn last_command_failed(recs: &[BlockRec], epoch: u32) -> bool {
    recs.last().is_some_and(|r| {
        r.epoch == epoch
            && r.end_off.is_some()
            && r.exit.is_some_and(|e| e != 0 && !interrupted(e))
    })
}

/// One dot painter for every surface. `r` is the core radius (4.0 for the
/// sidebar row, dashboard card and titlebar, 4.5 for the rail); `bg` is the
/// opaque fill under the dot (the moon's bite); `time` is `ui.input(|i|
/// i.time)` for the Running pulse.
pub(crate) fn paint_state_dot(
    p: &egui::Painter,
    c: Pos2,
    r: f32,
    s: TermState,
    bg: Color32,
    time: f64,
) {
    let col = s.colour();
    match s {
        TermState::Running => {
            let pulse = 0.75 + 0.25 * (time as f32 * std::f32::consts::TAU).sin();
            p.circle_filled(c, r * 1.5, col.gamma_multiply(0.20 * pulse));
            p.circle_filled(c, r, col.gamma_multiply(pulse));
        }
        TermState::NeedsYou => {
            p.circle_filled(c, r * 1.5, col.gamma_multiply(0.22));
            p.circle_filled(c, r, col);
        }
        TermState::Busy | TermState::Failed | TermState::Idle => {
            p.circle_filled(c, r, col);
        }
        TermState::Asleep => super::draw_moon(p, c, r * 1.125, col, bg),
        TermState::Exited => {
            p.circle_stroke(c, r * 0.875, Stroke::new(1.5, col));
        }
        TermState::Disconnected => {
            // Eight beads on the ring: "no link", distinct from the solid
            // Exited ring at a glance and at rail size.
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::TAU / 8.0;
                let at = c + egui::Vec2::new(a.cos(), a.sin()) * (r * 0.875);
                p.circle_filled(at, 0.9, col);
            }
        }
    }
}

/// What `ask_verdict` needs to know about the terminal, beyond the grid.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct AskGate {
    /// The process is live and not asleep.
    pub live: bool,
    /// A full-screen app owns the screen (its cursor is anywhere).
    pub alt: bool,
    /// A command is running: the latest hook event was an exec, or an open
    /// record (cmd.exe has no exec hook).
    pub busy: bool,
    /// No hook event yet this lifetime (ssh auth, an unhooked shell).
    pub pre_shell: bool,
    /// An agent CLI owns the terminal (its own prose is not a question).
    pub cli: bool,
    /// The agent reports its own status (OSC 7501): its report decides.
    pub agent_reports: bool,
}

impl AskGate {
    pub(super) fn from_counters(
        live: bool,
        alt: bool,
        c: HookCounters,
        open_rec: bool,
        cli: bool,
        agent_reports: bool,
    ) -> Self {
        AskGate {
            live,
            alt,
            busy: c.exec_ord > c.pre_ord || open_rec,
            pre_shell: c.pre_seen == 0 && c.exec_seen == 0,
            cli,
            agent_reports,
        }
    }
}

/// S1: is a program in this terminal ASKING the user right now? The cursor
/// classification (`prompt_detect::classify`, cached per consumed byte by the
/// caller) under the attention gates, then the prompt's own quiet window,
/// exactly like the composer's yield:
///
/// - a running command (`busy`): every classified question; inside an agent
///   CLI only the unmistakable shapes (its prose is not a free-text question);
/// - before the first hook (`pre_shell`: ssh's password and host key, an
///   unhooked shell): only the unmistakable shapes, so a bare shell prompt
///   can never read as a question;
/// - an idle hooked shell at its prompt, a full-screen app, a dead or asleep
///   terminal, and an agent that reports its own status: never.
pub(super) fn ask_verdict(
    class: Option<Prompt>,
    gate: AskGate,
    last_output: Option<Instant>,
    now: Instant,
) -> Verdict {
    let Some(p) = class else { return Verdict::None };
    if !gate.live || gate.alt || gate.agent_reports {
        return Verdict::None;
    }
    let unmistakable = p.immediate || p.kind == PromptKind::Secret;
    let allowed = if gate.busy {
        unmistakable || !gate.cli
    } else {
        gate.pre_shell && unmistakable
    };
    if !allowed {
        return Verdict::None;
    }
    prompt_detect::verdict_for(p, last_output, now)
}

impl App {
    /// S1: this terminal's state (meta in hand: the hot sidebar/dashboard
    /// path).
    pub(crate) fn term_state(&self, t: &TerminalMeta) -> TermState {
        let act = self.activity_from_meta(t);
        let b = self.blocks.get(&t.id);
        let failed = b.is_some_and(|b| last_command_failed(&b.recs, b.epoch));
        // An agent CLI (claude, codex, …) sitting at its own input box is a
        // running process but not busy: its "running" is a turn in progress
        // (Activity::Working → Running), its "needs you" the latch. Idle at
        // its prompt it reads Idle grey like a shell — a sidebar of resting
        // claude sessions all steady-blue read as "everything is busy".
        let agent = matches!(t.kind, crate::state::TermKind::Claude { .. })
            || t.inner_cli.is_some()
            || self.activity.get(&t.id).is_some_and(|s| s.cli_now || s.agent_live || s.agent_seen);
        let open = !agent && b.is_some_and(|b| command_open(&b.recs, b.epoch));
        with_open_command(state_from(act, t.reconnecting || self.disconnected(), failed), open)
    }

    /// S1: this terminal's state by id. A terminal the state no longer
    /// lists reads Exited.
    pub(crate) fn term_state_of(&self, id: Uuid) -> TermState {
        match self.state.terminal(id) {
            Some(t) => self.term_state(t),
            None => state_from(self.activity_of(id), self.disconnected(), false),
        }
    }

    /// S1: the question a running program in this terminal is asking now
    /// (the verdict the attention latch read this frame), shown or not.
    /// Independent of the amber's ack: viewing acknowledges the amber, but
    /// the question stays on screen until it is answered.
    pub(crate) fn asking(&self, id: Uuid) -> Option<Prompt> {
        self.activity.get(&id).and_then(|s| s.asking)
    }

    /// S1: the state in words, for a dot's tooltip: what is being asked
    /// (the composer lane's own sentence, naming the asking program) or the
    /// state's word.
    pub(crate) fn state_words(&self, id: Uuid) -> String {
        if let Some(p) = self.asking(id) {
            let who = self
                .blocks
                .get(&id)
                .and_then(|b| b.recs.iter().rev().find(|r| r.end_off.is_none()))
                .and_then(|r| prompt_detect::asker(&r.cmd));
            return prompt_detect::lane_label(&p, who.as_deref());
        }
        let w = self.term_state_of(id).word();
        let mut cs = w.chars();
        cs.next()
            .map(|c| c.to_ascii_uppercase().to_string() + cs.as_str())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::prompt_detect::classify_row;
    use std::time::Duration;

    /// The spawn `rec` belongs to (the terminal's current epoch).
    const EP: u32 = 1;

    fn rec(exit: Option<i64>, closed: bool) -> BlockRec {
        BlockRec {
            epoch: 1,
            n: 0,
            cmd: "./deploy.sh".into(),
            cwd: None,
            exit,
            started_ms: 0,
            ended_ms: closed.then_some(1),
            start_off: 0,
            end_off: closed.then_some(1),
            truncated: false,
            shell: 0,
        }
    }

    /// One colour per state, and the signals never share a colour with the
    /// quiet states (the round-2 titlebar painted "running" in SUCCESS
    /// green beside a grey idle row).
    #[test]
    fn one_colour_and_one_word_per_state() {
        use TermState::*;
        let all = [Running, NeedsYou, Failed, Idle, Asleep, Exited, Disconnected];
        let words: std::collections::HashSet<_> = all.iter().map(|s| s.word()).collect();
        assert_eq!(words.len(), all.len(), "one word each");
        // Busy is Running without the pulse: the same word and colour.
        assert_eq!(Busy.word(), Running.word());
        assert_eq!(Busy.colour(), Running.colour());
        assert_eq!(NeedsYou.colour(), super::super::ATTENTION);
        assert_eq!(Failed.colour(), super::super::DANGER);
        assert_eq!(Running.colour(), super::super::ACCENT);
        for quiet in [Idle, Asleep, Exited, Disconnected] {
            for loud in [Running, Busy, NeedsYou, Failed] {
                assert_ne!(quiet.colour(), loud.colour(), "{quiet:?} vs {loud:?}");
            }
        }
        assert!(
            all.iter().all(|s| s.colour() != super::super::SUCCESS),
            "no green state dot"
        );
    }

    /// Precedence: Asleep > Disconnected > Exited > NeedsYou > Running >
    /// Failed > Idle.
    #[test]
    fn state_precedence() {
        use Activity as A;
        use TermState as S;
        assert_eq!(state_from(A::Asleep, true, true), S::Asleep);
        assert_eq!(state_from(A::NeedsYou, true, false), S::Disconnected);
        assert_eq!(state_from(A::Dead, true, false), S::Disconnected);
        assert_eq!(state_from(A::Dead, false, true), S::Exited);
        assert_eq!(state_from(A::NeedsYou, false, true), S::NeedsYou);
        assert_eq!(state_from(A::Working, false, true), S::Running);
        assert_eq!(state_from(A::Idle, false, true), S::Failed);
        assert_eq!(state_from(A::Idle, false, false), S::Idle);
    }

    /// Final-B: a quiet terminal with its command still running reads Busy
    /// (steady accent), not Idle grey; an older spawn's open record, a
    /// closed one, and every louder state are left alone.
    #[test]
    fn a_quiet_running_command_is_busy_not_idle() {
        use TermState as S;
        let open = |epoch| BlockRec { epoch, ..rec(None, false) };
        assert!(command_open(&[open(1)], 1));
        assert!(!command_open(&[open(1)], 2), "a dead spawn's command");
        assert!(!command_open(&[rec(Some(0), true)], 1));
        assert!(!command_open(&[], 1));
        assert_eq!(with_open_command(S::Idle, true), S::Busy);
        assert_eq!(with_open_command(S::Idle, false), S::Idle);
        for s in [S::Running, S::NeedsYou, S::Asleep, S::Exited, S::Disconnected] {
            assert_eq!(with_open_command(s, true), s);
        }
        assert_eq!(S::Busy.colour(), super::super::ACCENT);
    }

    /// Failed = the newest command closed non-zero; a Ctrl+C is the user's
    /// own act, and a running newest command is not a failure.
    #[test]
    fn failed_is_the_newest_closed_non_zero_non_interrupt() {
        assert!(last_command_failed(&[rec(Some(101), true)], EP));
        assert!(last_command_failed(&[rec(Some(-1), true)], EP));
        assert!(!last_command_failed(&[rec(Some(0), true)], EP));
        assert!(!last_command_failed(&[rec(None, true)], EP), "unknown exit");
        assert!(!last_command_failed(&[rec(Some(1), false)], EP), "still running");
        assert!(!last_command_failed(&[rec(Some(130), true)], EP), "bash Ctrl+C");
        assert!(
            !last_command_failed(&[rec(Some(-1_073_741_510), true)], EP),
            "Windows Ctrl+C"
        );
        assert!(!last_command_failed(&[rec(Some(3_221_225_786), true)], EP), "unsigned");
        assert!(
            !last_command_failed(&[rec(Some(2), true), rec(Some(0), true)], EP),
            "the NEXT command's success clears it"
        );
        assert!(!last_command_failed(&[], EP));
        // Windows ending a program whose console went away (shutdown,
        // reboot): claude's `exit 1073807364` is not a failure.
        assert!(!last_command_failed(&[rec(Some(1_073_807_364), true)], EP), "DBG_TERMINATE_PROCESS");
        // A failure in an EARLIER spawn of the terminal is history: the
        // restarted shell has not failed anything.
        assert!(!last_command_failed(&[rec(Some(2), true)], EP + 1), "an older spawn's failure");
    }

    fn busy() -> AskGate {
        AskGate {
            live: true,
            busy: true,
            ..Default::default()
        }
    }

    /// The attention gates over the composer's own classifier.
    #[test]
    fn ask_gates() {
        let now = Instant::now();
        let quiet = Some(now - Duration::from_secs(5));
        let yn = classify_row("Continue? [y/N]", 0);
        let read_host =
            classify_row("Do you want to deploy release 2.14.0 to prod-bot-1? [y/N]:", 0);
        let pw = classify_row("[sudo] password for alice:", 0);
        let host = classify_row(
            "Are you sure you want to continue connecting (yes/no/[fingerprint])?",
            0,
        );
        let any = classify_row("Press any key to continue . . .", 0);
        let free = classify_row("What is the project name?", 0);
        for p in [yn, read_host, pw, host, any, free] {
            assert!(p.is_some(), "premise: classified");
        }
        let yields = |c, g, last| matches!(ask_verdict(c, g, last, now), Verdict::Yield(_));
        // A running command: every classified question.
        for p in [yn, read_host, pw, host, any, free] {
            assert!(yields(p, busy(), quiet), "{p:?}");
        }
        // Inside an agent CLI: the unmistakable shapes only.
        let cli = AskGate { cli: true, ..busy() };
        assert!(yields(yn, cli, quiet) && yields(pw, cli, quiet));
        assert!(!yields(free, cli, quiet), "an agent's prose is not a question");
        // Pre-shell (ssh auth, unhooked): unmistakable only.
        let pre = AskGate {
            live: true,
            pre_shell: true,
            ..Default::default()
        };
        assert!(yields(pw, pre, quiet) && yields(host, pre, quiet) && yields(read_host, pre, quiet));
        assert!(!yields(free, pre, quiet));
        // An idle hooked shell at its prompt: never.
        let idle = AskGate {
            live: true,
            ..Default::default()
        };
        for p in [yn, pw, host, any, free] {
            assert!(!yields(p, idle, quiet), "{p:?}");
        }
        // Dead, alt-screen, a self-reporting agent: never.
        assert!(!yields(yn, AskGate { live: false, ..busy() }, quiet));
        assert!(!yields(yn, AskGate { alt: true, ..busy() }, quiet));
        assert!(!yields(yn, AskGate { agent_reports: true, ..busy() }, quiet));
        // The quiet window: still streaming → Pending at the prompt's own
        // quiet; nothing live since attach counts as quiet.
        let streaming = Some(now);
        assert!(matches!(ask_verdict(free, busy(), streaming, now), Verdict::Pending(_)));
        assert!(matches!(ask_verdict(yn, busy(), streaming, now), Verdict::Pending(_)));
        assert!(yields(pw, busy(), streaming), "a secret yields at once");
        assert!(yields(free, busy(), None));
        assert!(matches!(ask_verdict(None, busy(), quiet, now), Verdict::None));
    }

    /// The gate from the hook counters: busy = the latest hook event was an
    /// exec (or an open record), pre-shell = no hook event yet.
    #[test]
    fn gate_from_counters() {
        let g = |c, open| AskGate::from_counters(true, false, c, open, false, false);
        assert!(g(HookCounters::exec_last(1, 1), false).busy);
        assert!(!g(HookCounters::prompt_last(2, 1), false).busy);
        assert!(g(HookCounters::prompt_last(2, 0), true).busy, "cmd.exe: the open record");
        assert!(g(HookCounters::default(), false).pre_shell);
        assert!(!g(HookCounters::prompt_last(1, 0), false).pre_shell);
    }
}
