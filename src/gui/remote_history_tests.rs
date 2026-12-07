//! r2-04: the composer's Up arrow (and its ghost and Ctrl-R) inside ssh,
//! `sudo su` and every other remote or nested shell — driven through the
//! real `show()` frame by frame, with the daemon's view of the terminal's
//! shell worlds (`ShellHistView`) as the app hands it over.
//!
//! The field report: "if i ssh in a server the composer does not have my up
//! arrow history". The walk read only the records Pulse had seen in this
//! terminal, unscoped: a fresh ssh tab had nothing, the server's own
//! history was never asked for, and Up inside the server walked local
//! PowerShell commands (and Up at PowerShell walked root's Linux ones).

use super::*;
use crate::gui::term_backend::GridSize;
use crate::protocol::ShellHistView;
use std::sync::Arc;

/// Shell ids, as `blocks::shell_id` would mint them.
const PWSH: u64 = 0x11; // the terminal's own PowerShell (never a world)
const LOGIN: u64 = 0x22; // tester@prod, the ssh login shell
const ROOT: u64 = 0x33; // root@prod, `sudo su` inside it
const WORLD: &str = "tester@prod";
const ROOT_WORLD: &str = "root@prod";

fn backend_at_clean_prompt() -> TermBackend {
    let mut b = TermBackend::new(GridSize::default());
    b.set_stream_pos(0);
    b.enable_block_scan();
    let hex: String = r#"{"e":0,"n":1,"d":"/root"}"#.bytes().map(|b| format!("{b:02x}")).collect();
    let mut data = format!("\x1b]7717;0;pre;{hex}\x07").into_bytes();
    data.extend_from_slice(b"$ ");
    data.extend_from_slice(b"\x1b]133;B\x07");
    b.advance_live(&data);
    assert!(b.cursor_at_prompt_end());
    b
}

fn rec(shell: u64, cmd: &str) -> BlockRec {
    BlockRec {
        epoch: 1,
        n: 0,
        cmd: cmd.into(),
        cwd: None,
        exit: Some(0),
        started_ms: 0,
        ended_ms: Some(1),
        start_off: 0,
        end_off: Some(1),
        truncated: false,
        shell,
    }
}

/// The view of a PowerShell tab that typed `ssh prod` (the login shell is
/// NESTED) and then `sudo su` — `front` is whoever spoke last.
fn view(front: u64, nested: bool, login_tail: &[&str], root_tail: &[&str]) -> ShellHistView {
    ShellHistView {
        front,
        front_nested: nested,
        idents: vec![(LOGIN, WORLD.into()), (ROOT, ROOT_WORLD.into())],
        worlds: vec![
            (WORLD.into(), login_tail.iter().map(|s| s.to_string()).collect()),
            (ROOT_WORLD.into(), root_tail.iter().map(|s| s.to_string()).collect()),
        ],
    }
}

/// The terminal's records: PowerShell, then the ssh login shell, then root.
fn mixed_recs() -> Vec<BlockRec> {
    vec![
        rec(PWSH, "dir"),
        rec(PWSH, "ssh prod"),
        rec(LOGIN, "make"),
        rec(LOGIN, "ls"),
        rec(ROOT, "systemctl restart bot"),
    ]
}

struct Rig {
    ctx: egui::Context,
    b: TermBackend,
    recs: Vec<BlockRec>,
    st: ComposerState,
    cwd: Option<String>,
}

impl Rig {
    fn new(recs: Vec<BlockRec>, v: Option<ShellHistView>, cwd: Option<&str>) -> Self {
        let b = backend_at_clean_prompt();
        let mut st = ComposerState::default();
        let now = Instant::now();
        st.on_stream_events(b.hook_counters(), now);
        st.tick(&b, &recs, true, true, false, now);
        assert_eq!(st.mode, ComposerMode::Compose);
        st.shell_hist = v.map(Arc::new);
        let mut rig = Rig { ctx: egui::Context::default(), b, recs, st, cwd: cwd.map(str::to_string) };
        let o = rig.frame(vec![]);
        assert!(o.has_focus, "rig: editor focused");
        rig
    }

    /// The app's per-frame handover of a new daemon view.
    fn set_view(&mut self, v: ShellHistView) {
        self.st.shell_hist = Some(Arc::new(v));
    }

    fn frame(&mut self, events: Vec<egui::Event>) -> ComposerOutput {
        let strip = Rect::from_min_max(Pos2::new(0.0, 564.0), Pos2::new(800.0, 600.0));
        let grid = Rect::from_min_max(Pos2::ZERO, Pos2::new(800.0, 564.0));
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_max(Pos2::ZERO, Pos2::new(800.0, 600.0))),
            events,
            ..Default::default()
        };
        let (st, b, recs, cwd) = (&mut self.st, &self.b, &self.recs, self.cwd.as_deref());
        let mut out = None;
        let _ = self.ctx.run_ui(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                out = Some(show(
                    ui,
                    strip,
                    grid,
                    Uuid::nil(),
                    st,
                    b,
                    recs,
                    1,
                    true,
                    false,
                    false,
                    FontId::monospace(13.0),
                    None,
                    cwd,
                    None,
                ));
            });
        });
        let o = out.expect("show ran");
        self.st.has_focus = o.has_focus;
        o
    }

    fn typed(&mut self, s: &str) {
        let o = self.frame(vec![egui::Event::Text(s.into())]);
        assert!(o.write.is_empty(), "typing never writes to the PTY");
    }

    fn press(&mut self, k: Key) -> ComposerOutput {
        self.frame(vec![key(k)])
    }

    /// Up `n` times, one press per frame: what each press showed.
    fn ups(&mut self, n: usize) -> Vec<String> {
        (0..n)
            .map(|_| {
                self.press(Key::ArrowUp);
                self.st.draft.clone()
            })
            .collect()
    }
}

fn key(k: Key) -> egui::Event {
    egui::Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
}

// ── The field report ─────────────────────────────────────────────────────

/// THE REPORT: a fresh ssh tab — nothing run through Pulse yet — and Up
/// offers the server's own history, newest first, exactly as the shell's
/// own Up arrow would. It used to do nothing at all.
#[test]
fn fresh_ssh_tab_up_offers_the_servers_own_history() {
    let v = ShellHistView {
        front: LOGIN,
        front_nested: false, // a Pulse ssh tab: the login shell is the terminal's own
        idents: vec![(LOGIN, WORLD.into())],
        worlds: vec![(WORLD.into(), vec!["htop".into(), "cd /opt/bot".into(), "./bot --live".into()])],
    };
    let mut r = Rig::new(Vec::new(), Some(v), Some("/home/tester"));
    r.typed("half");
    assert_eq!(r.ups(4), vec!["./bot --live", "cd /opt/bot", "htop", "htop"]);
    for _ in 0..3 {
        r.press(Key::ArrowDown);
    }
    assert_eq!(r.st.draft, "half", "the line being typed is never lost");
    assert!(r.st.recall.is_none());
}

/// A PowerShell tab that typed `ssh prod`: Up inside the server walks the
/// server's world — what ran there, then its own history beneath — and
/// never `ssh prod` / `dir`. A command both in the records and the shell's
/// history is walked once (the newest occurrence).
#[test]
fn typed_ssh_up_walks_the_remote_world_not_powershell() {
    let v = view(LOGIN, true, &["uptime", "make"], &["id"]);
    let mut r = Rig::new(mixed_recs(), Some(v), Some("/home/tester"));
    let walked = r.ups(4);
    assert_eq!(walked, vec!["ls", "make", "uptime", "uptime"]);
    assert!(!walked.iter().any(|c| c == "ssh prod" || c == "dir" || c.starts_with("systemctl")));
}

/// `sudo su`: root's prompt walks root's world (its command, then root's
/// own history); `exit` back to the login prompt walks the login world —
/// root's commands never follow the user back out.
#[test]
fn sudo_su_and_exit_each_walk_their_own_world() {
    let mut r = Rig::new(mixed_recs(), Some(view(ROOT, true, &["uptime"], &["journalctl -u bot", "id"])), Some("/root"));
    assert_eq!(r.ups(4), vec!["systemctl restart bot", "id", "journalctl -u bot", "journalctl -u bot"]);
    r.press(Key::Escape); // end the walk
    // `exit`: the login shell is in front again.
    r.set_view(view(LOGIN, true, &["uptime"], &["journalctl -u bot", "id"]));
    let walked = r.ups(4);
    assert_eq!(walked, vec!["ls", "make", "uptime", "uptime"]);
    assert!(!walked.iter().any(|c| c.starts_with("systemctl") || c.starts_with("journalctl")));
}

/// Back at the PowerShell prompt (no world in front): Up walks the local
/// commands only — never the Linux ones that ran on the far side.
#[test]
fn back_at_powershell_up_never_offers_remote_commands() {
    let mut r = Rig::new(mixed_recs(), Some(view(PWSH, false, &["uptime"], &["id"])), Some("C:\\"));
    let walked = r.ups(3);
    assert_eq!(walked, vec!["ssh prod", "dir", "dir"]);
}

/// No view (a terminal none of whose shells reported a world): the walk is
/// every record, exactly as before.
#[test]
fn without_a_view_the_walk_is_unchanged() {
    let mut r = Rig::new(mixed_recs(), None, Some("C:\\"));
    assert_eq!(r.ups(6), vec!["systemctl restart bot", "ls", "make", "ssh prod", "dir", "dir"]);
}

// ── The walk itself ──────────────────────────────────────────────────────

/// A walk steps the list frozen when it began: records replaced under it
/// (a Blocks resync, an eviction) or a new view mid-walk cannot shift it —
/// it used to index the live records, and a shrink skipped or repeated
/// commands (or, past the end, dropped the recalled line).
#[test]
fn a_walk_is_frozen_against_resync() {
    let mut r = Rig::new(vec![rec(0, "a"), rec(0, "b"), rec(0, "c"), rec(0, "d")], None, None);
    assert_eq!(r.ups(2), vec!["d", "c"]);
    r.recs = vec![rec(0, "x")]; // a full resync shrank the records mid-walk
    r.set_view(ShellHistView { front: 9, ..Default::default() });
    assert_eq!(r.ups(3), vec!["b", "a", "a"]);
    r.press(Key::Escape);
    assert_eq!(r.ups(1), vec!["x"], "the NEXT walk sees the new records");
}

/// `ls` and `ls ` look identical: one step, not two.
#[test]
fn trimmed_duplicates_are_one_step() {
    let mut r = Rig::new(vec![rec(0, "pwd"), rec(0, "ls"), rec(0, "ls ")], None, None);
    assert_eq!(r.ups(2), vec!["ls ", "pwd"]);
}

/// Held Up: every press queued in one frame is a step (key repeat on a
/// busy frame used to drop all but one).
#[test]
fn every_queued_press_is_a_step() {
    let mut r = Rig::new(vec![rec(0, "a"), rec(0, "b"), rec(0, "c")], None, None);
    r.frame(vec![key(Key::ArrowUp), key(Key::ArrowUp)]);
    assert_eq!(r.st.draft, "b");
}

/// Neon #15: Ctrl+Z right after an Up brings back the line that was being
/// typed (the walk's start is an undo point).
#[test]
fn ctrl_z_after_up_restores_the_typed_line() {
    let mut r = Rig::new(vec![rec(0, "git status")], None, None);
    r.typed("half");
    r.press(Key::ArrowUp);
    assert_eq!(r.st.draft, "git status");
    let ctrl = Modifiers { ctrl: true, command: true, ..Modifiers::NONE };
    r.frame(vec![egui::Event::Key { key: Key::Z, physical_key: None, pressed: true, repeat: false, modifiers: ctrl }]);
    assert_eq!(r.st.draft, "half");
}

// ── The ghost and Ctrl-R follow the same scope ───────────────────────────

/// Neon #21: on a POSIX filesystem `/srv/Bot` and `/srv/bot` are two
/// directories — a relative command recorded in one is never ghosted in
/// the other (it was: the comparison folded case). The same directory
/// still matches, and `/` is `/`.
#[test]
fn the_ghost_compares_posix_cwds_exactly() {
    let mut cat = rec(LOGIN, "cat ./config.yaml");
    cat.cwd = Some("/srv/Bot".into());
    let v = ShellHistView { front: LOGIN, front_nested: false, idents: vec![(LOGIN, WORLD.into())], worlds: vec![] };
    let mut r = Rig::new(vec![cat.clone()], Some(v.clone()), Some("/srv/bot"));
    r.typed("cat ./c");
    r.press(Key::ArrowRight);
    assert_eq!(r.st.draft, "cat ./c", "another directory: no ghost");
    let mut r = Rig::new(vec![cat], Some(v), Some("/srv/Bot/"));
    r.typed("cat ./c");
    r.press(Key::ArrowRight);
    assert_eq!(r.st.draft, "cat ./config.yaml", "the same directory: ghosted");
    assert!(same_cwd(Some(std::path::Path::new("/")), Some("/")));
    assert!(!same_cwd(Some(std::path::Path::new("")), Some("/")));
    assert!(same_cwd(Some(std::path::Path::new("C:\\Users\\A")), Some("c:\\users\\a\\")), "Windows paths still fold");
}

/// The history ghost suggests from the front world: inside the server the
/// server's own history (`up` → `uptime`), at PowerShell never a remote
/// command (`ma` → nothing, though `make` ran in this terminal).
#[test]
fn the_ghost_follows_the_scope() {
    let mut r = Rig::new(mixed_recs(), Some(view(LOGIN, true, &["uptime"], &[])), Some("/home/tester"));
    r.typed("up");
    r.press(Key::ArrowRight);
    assert_eq!(r.st.draft, "uptime");
    let mut r = Rig::new(mixed_recs(), Some(view(PWSH, false, &["uptime"], &[])), Some("C:\\"));
    r.typed("ma");
    r.press(Key::ArrowRight);
    assert_eq!(r.st.draft, "ma", "a remote command is never ghosted at PowerShell");
}

/// Neon #7: inside a typed ssh (the terminal's family is still PowerShell)
/// a POSIX-absolute path is absolute — `cat /etc/nginx/nginx.conf`, run in
/// another directory, is still ghosted. With the spawn family it read as a
/// relative path and the ghost died on every `cd`.
#[test]
fn the_ghost_reads_paths_in_the_world_it_is_in() {
    let mut cat = rec(LOGIN, "cat /etc/nginx/nginx.conf");
    cat.cwd = Some("/root".into());
    let v = ShellHistView { front: LOGIN, front_nested: true, idents: vec![(LOGIN, WORLD.into())], worlds: vec![] };
    let mut r = Rig::new(vec![cat], Some(v), Some("/srv/bot"));
    assert!(matches!(r.st.fam, complete::Family::Pwsh), "premise: a PowerShell tab");
    r.typed("cat /e");
    r.press(Key::ArrowRight);
    assert_eq!(r.st.draft, "cat /etc/nginx/nginx.conf");
}

/// Ctrl-R ranks the front world's history too, and nothing from another.
#[test]
fn ctrl_r_searches_the_front_world() {
    let recs = mixed_recs();
    let v = view(ROOT, true, &[], &["journalctl -u bot"]);
    let scoped = scoped_history(&recs, &v).expect("a front shell is known");
    let hits: Vec<String> = search_results(&scoped, "", SEARCH_MAX).into_iter().map(|h| h.cmd).collect();
    assert_eq!(hits, vec!["systemctl restart bot", "journalctl -u bot"]);
}

// ── The scoping rules ────────────────────────────────────────────────────

/// Records whose shell never reported a world (a record from before worlds
/// existed, an unhooked nested shell's composer submission): kept at the
/// terminal's OWN prompt, never inside a nested shell.
#[test]
fn world_less_records_belong_to_the_outer_prompt() {
    let recs = vec![rec(0, "legacy"), rec(LOGIN, "ls")];
    let outer = ShellHistView { front: LOGIN, front_nested: false, idents: vec![(LOGIN, WORLD.into())], worlds: vec![] };
    let cmds = |v: &ShellHistView| scoped_history(&recs, v).unwrap().into_iter().map(|r| r.cmd).collect::<Vec<_>>();
    assert_eq!(cmds(&outer), vec!["legacy", "ls"], "a Pulse ssh tab keeps its old records");
    let nested = ShellHistView { front_nested: true, ..outer.clone() };
    assert_eq!(cmds(&nested), vec!["ls"]);
    // Front not known yet: nothing to scope by.
    assert!(scoped_history(&recs, &ShellHistView { front: 0, ..outer }).is_none());
}

/// The memo answers the same list for the same inputs and a new one when
/// either the records or the view change.
#[test]
fn scoped_recs_memo_follows_its_inputs() {
    let mut st = ComposerState::default();
    let recs = mixed_recs();
    assert!(st.scoped_recs(&recs).is_none(), "no view: unscoped");
    st.shell_hist = Some(Arc::new(view(LOGIN, true, &[], &[])));
    let a = st.scoped_recs(&recs).unwrap();
    let b = st.scoped_recs(&recs).unwrap();
    assert!(Arc::ptr_eq(&a, &b), "unchanged inputs: the memo");
    let mut more = recs.clone();
    more.push(rec(LOGIN, "pwd"));
    assert_eq!(st.scoped_recs(&more).unwrap().last().map(|r| r.cmd.as_str()), Some("pwd"));
    st.shell_hist = Some(Arc::new(view(PWSH, false, &[], &[])));
    assert_eq!(st.scoped_recs(&more).unwrap().last().map(|r| r.cmd.as_str()), Some("ssh prod"));
}
