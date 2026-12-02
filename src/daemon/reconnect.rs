//! SSH auto-reconnect: the backoff state machine (task D13). A child
//! module of `daemon` (private-field access to `Core` is deliberate — this
//! is the reconnect half of Core, not a separate abstraction): the pure
//! qualification/backoff functions, the `Reconnect` supervision record, and
//! the Core methods that drive it. The pump rides the 250ms journal-flush
//! tick in mod.rs; launches route through `Core::probe_aware_launch` (also
//! mod.rs) so a probe-due reconnect never blocks that tick.

use super::*;

/// One ssh auto-reconnect supervision. Backoff: attempts fire 2s/10s/30s
/// after the (previous) death; success = the fresh session's first
/// token-checked `pre` hook (the link is interactive again — the same
/// witness the qualification used); give-up = attempts exhausted (terminal
/// stays Dead with the ordinary Restore affordances) or 30s running without
/// hooks (interactive auth wall — the attempt is left running, honest).
#[derive(Debug, Clone, Copy)]
pub(super) struct Reconnect {
    /// Attempts already fired (0 = none yet). u32: a MANUAL supervision is
    /// unlimited — a long outage can run past 255 attempts.
    attempt: u32,
    /// Waiting: when the next attempt fires. Watching: when the in-flight
    /// attempt was spawned (hook-arrival deadline base).
    at: Instant,
    /// An attempt is currently in flight (spawned, hooks not yet seen).
    watching: bool,
    /// USER-INITIATED supervision (`Retry ▸` / `tc retry`, ssh-reestablish
    /// F1): the ladder never exhausts — backoff grows to the 30s ceiling and
    /// attempts continue until success, Cancel, or the auth-wall stop. The
    /// automatic (`hooks_were_live`) path keeps its 3-attempt cap.
    manual: bool,
    /// N4: this supervision's own identity — a new supervision (after a
    /// Cancel, a success, a deletion) never shares it, even at the same
    /// rung. Every transition compares it (with the rung) under the ONE
    /// lock hold that applies it.
    sup: u64,
    /// R10: the spawn generation this watched rung is about — bound by the
    /// launch of the attempt before its exit can be finalized
    /// (`bind_reconnect_spawn`), or the running spawn the pump adopted.
    /// ONLY that spawn's exit advances or stops the rung (R9 let whichever
    /// exit came next consume whatever entry was watching: an old exit,
    /// finalized late, advanced — or, on its own auth tail, stopped — a new
    /// supervision whose launch was still waiting).
    spawn: Option<u64>,
    /// R12 (CD-2, Astra medium): the serial of the FIRE whose launch
    /// reservation this in-flight rung is — minted at every fire, never
    /// reused. A reservation that expired and was re-queued fires again at
    /// the SAME `(sup, attempt)`; R11 compared only those, so the expired
    /// fire's delayed worker (or its outcome callback) satisfied the new
    /// fire's reservation: it launched for it, bound its spawn to it,
    /// advanced or re-queued it.
    fire: u64,
}

/// N4/R12: exactly which reservation an in-flight attempt is — its
/// supervision, its rung (the displayed attempt), and the fire that made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rung {
    sup: u64,
    attempt: u32,
    fire: u64,
}

impl Rung {
    /// The displayed attempt number.
    pub(super) fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Is `rc` still exactly this reservation: in flight, unbound, at this
    /// supervision, rung and fire?
    fn reserved_by(&self, rc: &Reconnect) -> bool {
        rc.watching && rc.spawn.is_none() && rc.sup == self.sup && rc.attempt == self.attempt && rc.fire == self.fire
    }
}

static NEXT_SUP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn new_sup() -> u64 {
    NEXT_SUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// R12 (CD-2): fire serials (unique per fire, process-wide).
static NEXT_FIRE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn new_fire() -> u64 {
    NEXT_FIRE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// R10: what the GUI is shown of a terminal's ladder (the Snapshot's
/// `reconnecting` flag and `retry_attempt`/`retry_next_s` progress), as
/// decided by ONE map transition — and that transition's place in the
/// map's order (`ver`, minted in the same `reconnects` hold). Published
/// after the hold; a publication older than the last one applied is
/// dropped (`publish_shown`). R9 published flag and progress after the
/// hold with nothing to order them: a Cancel landing between an insert and
/// its `reconnecting = true` was overwritten by it (a flag left on with no
/// ladder), and a progress write could land on a cancelled ladder (R9-4).
#[derive(Debug, Clone, Copy)]
pub(super) struct Shown {
    ver: u64,
    on: bool,
    attempt: u32,
    next_s: u32,
}

static SHOWN_VER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The last `Shown::ver` applied per terminal (LEAF, taken under `state`).
static SHOWN_LAST: Mutex<Option<HashMap<Uuid, u64>>> = Mutex::new(None);

impl Shown {
    /// Minted ONLY inside the `reconnects` hold of the transition it shows.
    fn of(on: bool, attempt: u32, next_s: u32) -> Self {
        let ver = SHOWN_VER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if on {
            Shown { ver, on, attempt, next_s }
        } else {
            Shown { ver, on, attempt: 0, next_s: 0 }
        }
    }

    fn off() -> Self {
        Self::of(false, 0, 0)
    }
}

/// A deleted terminal's publication order (nothing is shown for it again).
pub(super) fn shown_forget(id: Uuid) {
    if let Some(m) = SHOWN_LAST.lock().as_mut() {
        m.remove(&id);
    }
    if let Some(m) = MANUAL_SUCCESS.lock().as_mut() {
        m.remove(&id);
    }
}

/// N4 (pure): advance a watched entry past a failed attempt `attempts_done`
/// IN PLACE (same supervision); the delay to publish, or None (the
/// defensive give-up — the caller removes it).
fn advance_entry(rc: &mut Reconnect, attempts_done: u32, now: Instant) -> Option<Duration> {
    let delay = reconnect_backoff_after(attempts_done, rc.manual)?;
    rc.attempt = attempts_done;
    rc.at = now + delay;
    rc.watching = false;
    rc.spawn = None;
    Some(delay)
}

/// What an advance shows: the next rung's countdown, or (the defensive
/// give-up) nothing.
fn shown_advance(attempts_done: u32, delay: Option<Duration>) -> Shown {
    match delay {
        Some(d) => Shown::of(true, attempts_done, d.as_secs() as u32),
        None => Shown::off(),
    }
}

/// SSH reconnect backoff table (seconds after death/failure). Tests pin it.
const RECONNECT_BACKOFF: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
/// F1: the manual ladder's backoff ceiling — every rung past the table
/// repeats at this pace, forever, until success or Cancel. The user asked
/// for this one explicitly ("keep trying until my server is back") and is
/// watching it, so it stays fast.
const MANUAL_BACKOFF_CEILING: Duration = Duration::from_secs(30);

/// The AUTOMATIC ladder's tail, past `RECONNECT_BACKOFF`.
///
/// Field report: the auto ladder used to give up after those three rungs —
/// about 42 seconds — and then the terminal just sat Dead. One user's log
/// shows four ssh terminals giving up within the same second during a single
/// network outage; a second user's laptop sleeps overnight and his sessions
/// are simply gone in the morning, so he retypes every ssh by hand. Forty-two
/// seconds answers a hiccup, not an outage, and "reinstate when the
/// connection comes back" is the actual ask.
///
/// So the automatic ladder no longer gives up either. It does back OFF
/// harder than the manual one, because nobody is watching it: re-dialling an
/// unreachable host every 30s all night is ~2,900 attempts, each a process
/// spawn and a DNS/TCP timeout. This tail reaches the ceiling in about 20
/// minutes and then costs ~96 attempts a day, while still restoring a
/// sleeping laptop's sessions within a quarter of an hour of it waking.
const AUTO_BACKOFF_TAIL: [Duration; 4] = [
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
    Duration::from_secs(600),
];
/// Where the automatic tail settles, repeating forever until success or
/// Cancel. Fifteen minutes is the compromise between "my machine woke up and
/// my sessions came back on their own" and "do not hammer a host that is
/// genuinely gone".
const AUTO_BACKOFF_CEILING: Duration = Duration::from_secs(900);
/// How long a spawned reconnect attempt may run without its hooks arming
/// before supervision stops (the attempt itself is LEFT RUNNING — it may be
/// sitting at an interactive auth prompt, which is a usable terminal).
pub(super) const RECONNECT_HOOK_WINDOW: Duration = Duration::from_secs(30);
/// R11: how long a fired rung's launch reservation (watching, no spawn yet)
/// may stay unreported before the pump re-queues it. Every launch path
/// reports back (bound, advanced, re-queued, adopted); this only covers a
/// launch worker that died. Longer than the slowest honest launch: the
/// admission bound (`ADMIT_MAX`, 15s), a CLI-resume probe (≤25s) and a
/// holder delivery.
const LAUNCH_RESERVATION_MAX: Duration = Duration::from_secs(120);

/// R11 (Opus A low 4): terminal → the spawn whose link proof RESOLVED a
/// MANUAL supervision. When that same spawn's death starts a new
/// supervision, the new one is manual too (C3 × R-C1: an attached-then-died
/// spawn used to turn the user's unlimited ladder into an automatic one).
/// LEAF, written and taken only inside a `reconnects` hold.
static MANUAL_SUCCESS: Mutex<Option<HashMap<Uuid, u64>>> = Mutex::new(None);

/// Delay before the next attempt after `attempts_done` failures; None =
/// exhausted (give up to Dead + the ordinary Restore affordances). A MANUAL
/// supervision (F1: the user said "keep trying until my server is back")
/// never exhausts: past the table it repeats at the 30s ceiling, unlimited —
/// success, Cancel, or the per-attempt auth-wall stop are the only exits.
/// Probe staging (`TC_RETRY_BACKOFF_MS`, TC_DATA_DIR-isolated builds only —
/// the TC_SSH_VIA_WSL guard class) flattens every rung to a constant so the
/// unlimited ladder is provable in seconds, never against installed daemons.
fn reconnect_backoff_after(attempts_done: u32, manual: bool) -> Option<Duration> {
    if let Ok(ms) = std::env::var("TC_RETRY_BACKOFF_MS") {
        if crate::state::data_dir_overridden() {
            if let Ok(ms) = ms.parse::<u64>() {
                // Both ladders are unlimited now, so the staging override is
                // too — a probe can drive any rung in seconds.
                return Some(Duration::from_millis(ms.clamp(50, 60_000)));
            }
        }
    }
    let i = attempts_done as usize;
    if let Some(d) = RECONNECT_BACKOFF.get(i).copied() {
        return Some(d);
    }
    if manual {
        return Some(MANUAL_BACKOFF_CEILING);
    }
    // Automatic: the slower tail, then its own ceiling, forever.
    Some(
        AUTO_BACKOFF_TAIL
            .get(i - RECONNECT_BACKOFF.len())
            .copied()
            .unwrap_or(AUTO_BACKOFF_CEILING),
    )
}

/// nested-death reinstate: the delay before replaying a nested opener after
/// `attempts_done` failed replays — the AUTOMATIC table: 2s, 10s, 30s, then
/// the slow tail up to a 15-minute ceiling, forever.
///
/// It used the MANUAL table (30s forever), which is for a ladder the user
/// started and is watching. Nobody starts this one and nobody is watching
/// it, and every rung is a command TYPED into the user's shell — a block, a
/// history line, a TCP timeout — so all night at 30s was ~2,900 of them.
/// The terminal underneath stays alive, so there is still nothing to give
/// up to: it just backs off like the other unattended ladder.
pub(super) fn reconnect_backoff_after_for_nested(attempts_done: u32) -> Duration {
    reconnect_backoff_after(attempts_done, false).unwrap_or(AUTO_BACKOFF_CEILING)
}

/// The ssh failures no retry can cure — the key or the host was REJECTED —
/// read off the last lines of the screen. Returns the matched phrase.
///
/// These all exit 255, exactly like a dropped link, and each retry is
/// another failed authentication against the user's own server: a default
/// fail2ban sshd jail bans the source address after five in ten minutes,
/// which the ladders' first rungs reach in under two. So both ladders stop
/// on them (`maybe_schedule_reconnect`, `Core::reinstate_nested_chain`).
/// Name resolution and connection failures are deliberately NOT here: a
/// laptop waking with no network fails exactly those ways, and that is the
/// outage the ladders exist to ride out.
pub(super) fn ssh_auth_wall(tail: &[String]) -> Option<&'static str> {
    const WALLS: &[&str] = &[
        "permission denied (",
        "host key verification failed",
        "remote host identification has changed",
        "too many authentication failures",
        "no supported authentication methods available",
    ];
    tail.iter().find_map(|l| {
        let l = l.to_ascii_lowercase();
        WALLS.iter().find(|w| l.contains(*w)).copied()
    })
}

/// What to do with a nested episode the exit status says DIED.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReplayCall {
    Replay,
    /// It never got far enough to have been established — a typo'd host, a
    /// refused connection, a rejected key on the FIRST connect. That is a
    /// failed command, not a dropped link.
    NeverEstablished,
    /// The server rejected the key or the host key (`ssh_auth_wall`).
    AuthWall(&'static str),
}

/// Decide a died nested episode's replay (pure, table-tested).
///
/// `established`: this episode's nested shell reported its hooks — Pulse
/// SAW the far side's prompt — before it died. A ladder already climbing
/// keeps going without that proof (its replays are retrying a link that was
/// proven earlier), but only until the auth wall: a rejected key is never
/// retried, whoever started the ladder.
pub(super) fn nested_replay_call(
    established: bool,
    ladder_live: bool,
    tail: &[String],
) -> ReplayCall {
    if let Some(wall) = ssh_auth_wall(tail) {
        return ReplayCall::AuthWall(wall);
    }
    if !established && !ladder_live {
        return ReplayCall::NeverEstablished;
    }
    ReplayCall::Replay
}

/// Is a replay ladder still "live" for an episode that has now ended after
/// `episode_age`? A replayed opener that stayed up for a whole
/// `RECONNECT_HOOK_WINDOW` CONNECTED — its ladder succeeded even if the far
/// shell could not be hooked — so whatever ends it later is judged afresh.
/// Without this a live ladder read ANY later non-zero exit as a death and
/// resurrected a session the user had deliberately closed (`exit` after a
/// failing command returns that command's status through ssh).
/// TEST ONLY: terminal `id` has a ladder waiting for its next rung.
#[cfg(test)]
pub(super) fn test_waiting(core: &Core, id: uuid::Uuid) -> bool {
    core.reconnects.lock().get(&id).is_some_and(|r| !r.watching)
}

/// TEST ONLY: terminal `id`'s current spawn is a watched reconnect attempt.
#[cfg(test)]
pub(super) fn test_watch(core: &Core, id: uuid::Uuid) -> Rung {
    let (sup, fire) = (new_sup(), new_fire());
    core.reconnects.lock().insert(id, Reconnect { attempt: 1, at: Instant::now(), watching: true, manual: false, sup, spawn: None, fire });
    Rung { sup, attempt: 1, fire }
}

/// TEST ONLY: the spawn terminal `id`'s watched rung is bound to.
#[cfg(test)]
pub(super) fn test_bound(core: &Core, id: uuid::Uuid) -> Option<u64> {
    core.reconnects.lock().get(&id).and_then(|r| r.spawn)
}

/// TEST ONLY: terminal `id`'s ladder: (attempts fired, in flight).
#[cfg(test)]
pub(super) fn test_rung(core: &Core, id: uuid::Uuid) -> Option<(u32, bool)> {
    core.reconnects.lock().get(&id).map(|r| (r.attempt, r.watching))
}

/// TEST ONLY: terminal `id` has a ladder WAITING to fire at once.
#[cfg(test)]
pub(super) fn test_wait_due(core: &Core, id: uuid::Uuid) -> Rung {
    let sup = new_sup();
    core.reconnects.lock().insert(id, Reconnect { attempt: 0, at: Instant::now(), watching: false, manual: true, sup, spawn: None, fire: 0 });
    Rung { sup, attempt: 0, fire: 0 }
}

/// TEST ONLY (R11): whether terminal `id`'s ladder is a manual one.
#[cfg(test)]
pub(super) fn test_manual(core: &Core, id: uuid::Uuid) -> Option<bool> {
    core.reconnects.lock().get(&id).map(|r| r.manual)
}

/// TEST ONLY (R11): a MANUAL supervision whose rung 1 is in flight, bound to
/// spawn `gen`.
#[cfg(test)]
pub(super) fn test_manual_bound(core: &Core, id: uuid::Uuid, gen: u64) {
    let sup = new_sup();
    core.reconnects.lock().insert(id, Reconnect { attempt: 1, at: Instant::now(), watching: true, manual: true, sup, spawn: Some(gen), fire: new_fire() });
}

/// TEST ONLY (R11): terminal `id`'s ladder entry was last stamped `ago` ago.
#[cfg(test)]
pub(super) fn test_backdate(core: &Core, id: uuid::Uuid, ago: Duration) {
    if let Some(rc) = core.reconnects.lock().get_mut(&id) {
        rc.at = Instant::now().checked_sub(ago).expect("uptime");
    }
}

pub(super) fn ladder_still_live(ladder_live: bool, episode_age: Duration) -> bool {
    ladder_live && episode_age < RECONNECT_HOOK_WINDOW
}

/// The pure ssh auto-reconnect qualification (maybe_schedule_reconnect owns
/// the witnesses): NOT deliberate, NOT a clean remote exit (code 0 = the
/// user typed `exit`), the dying connection had HOOKED (bootstrap ran ⇒
/// auth completed without interaction — password hosts and never-connected
/// sessions never qualify), family Ssh, not asleep, opt-in (default on).
fn reconnect_qualifies(
    expected: bool,
    code: Option<u32>,
    hooks_were_live: bool,
    is_ssh: bool,
    asleep: bool,
    opt_in: bool,
) -> bool {
    !expected && code != Some(0) && hooks_were_live && is_ssh && !asleep && opt_in
}

/// The MANUAL retry qualification (dead-relaunch fix b, proto 13): an
/// explicit `Retry ▸` click skips the auto path's witnesses — deliberate?
/// exit code? `hooks_were_live`? opt-in? — because the click IS the consent
/// (a user retrying a password host gets exactly one spawned attempt per
/// rung, and the RECONNECT_HOOK_WINDOW auth-wall stop still ends
/// supervision; the AUTO gates stay untouched for the automatic path). It
/// still requires: family Ssh (relaunch loops make no sense elsewhere —
/// plain Restore covers those), plainly Dead (never surprise-restart a
/// running terminal; asleep is the stronger, deliberate intent), and no
/// supervision already running (idempotent double-click).
fn manual_retry_allowed(is_ssh: bool, dead: bool, asleep: bool, supervised: bool) -> bool {
    is_ssh && dead && !asleep && !supervised
}

impl Core {
    /// SSH auto-reconnect qualification, run on every exit (D13 revisited
    /// with field evidence: two hooked ssh sessions died with exit 255 at
    /// the same second — a link-level event across PC sleep — and stayed
    /// Dead until manual restores). Qualifies when ALL hold:
    ///   - the exit was NOT deliberate (kill/delete/sleep stamped it),
    ///   - exit code != 0 (a clean remote `exit` is the user leaving),
    ///   - the dying connection had HOOKED (its bootstrap ran ⇒ auth
    ///     completed non-interactively — password hosts and never-connected
    ///     sessions never qualify),
    ///   - family is Ssh, terminal still exists, not asleep,
    ///   - ShellCfg.auto_reconnect (default ON) — the opt-out.
    ///
    /// A death of an in-flight ATTEMPT advances the backoff instead — R10:
    /// only the death of THAT attempt's own spawn (`gen`, bound to the rung
    /// by its launch), and a deliberate end (`expected`: `hexit`, `hkick`,
    /// Kill, an unconfirmed end) stops the ladder instead of retrying it.
    pub(super) fn maybe_schedule_reconnect(
        &self,
        id: Uuid,
        gen: u64,
        code: Option<u32>,
        expected: bool,
        hooks_were_live: bool,
        tail: &[String],
    ) {
        // An existing supervision: the death of ITS watched attempt advances
        // the backoff; any other entry is untouched (the pump owns a waiting
        // one; a watched one belongs to another spawn — a launch still
        // waiting, or a newer attempt).
        // N4: judged and applied in ONE hold of the map — a Cancel (or a
        // new supervision) can never land between the look and the write.
        enum Step {
            Untouched,
            Stopped(&'static str, Shown),
            Advanced(u32, Option<Duration>, Shown),
        }
        let step = {
            let mut map = self.reconnects.lock();
            match map.get_mut(&id) {
                None => None,
                Some(rc) if !(rc.watching && rc.spawn == Some(gen)) => Some(Step::Untouched),
                Some(rc) => Some(match (expected, ssh_auth_wall(tail)) {
                    // R10: the attempt's session ended ON PURPOSE (its
                    // `hexit`/`hkick`, a Kill): never retried.
                    (true, _) => {
                        map.remove(&id);
                        Step::Stopped("the session ended on purpose", Shown::off())
                    }
                    // An attempt the server REJECTED dies just as fast as one
                    // that found no route, and is never cured by waiting: stop
                    // the ladder instead of feeding fail2ban (`ssh_auth_wall`).
                    (false, Some(wall)) => {
                        map.remove(&id);
                        Step::Stopped(wall, Shown::off())
                    }
                    (false, None) => {
                        let attempt = rc.attempt;
                        let delay = advance_entry(rc, attempt, Instant::now());
                        if delay.is_none() {
                            map.remove(&id);
                        }
                        Step::Advanced(attempt, delay, shown_advance(attempt, delay))
                    }
                }),
            }
        };
        #[cfg(test)]
        testpoint::hit_gen("ladder-exit-judged", id, gen);
        if let Some(step) = step {
            match step {
                Step::Untouched => {}
                Step::Stopped(why, shown) => {
                    log::info!("terminal {id}: ssh reconnect stopped — {why}; retrying would only repeat it");
                    self.publish_shown(id, shown);
                }
                Step::Advanced(attempt, delay, shown) => {
                    match delay {
                        Some(d) => log::info!("terminal {id}: ssh reconnect attempt {attempt} failed — next in {d:?}"),
                        None => log::info!("terminal {id}: ssh reconnect gave up after {attempt} attempts"),
                    }
                    self.publish_shown(id, shown);
                }
            }
            return;
        }
        let (is_ssh, asleep, opt_in) = {
            let state = self.state.lock();
            match state.terminal(id) {
                Some(t) => (
                    matches!(
                        crate::state::shell_family(&t.kind, &t.program, &t.args),
                        crate::state::ShellFamily::Ssh { .. }
                    ),
                    t.asleep,
                    t.shell_cfg.as_ref().is_none_or(|c| c.auto_reconnect),
                ),
                None => return,
            }
        };
        if !reconnect_qualifies(expected, code, hooks_were_live, is_ssh, asleep, opt_in) {
            return;
        }
        log::info!(
            "terminal {id}: unexpected ssh death (exit {code:?}) — auto-reconnect in {:?}",
            RECONNECT_BACKOFF[0]
        );
        let shown = {
            // N4: a supervision another path started meanwhile is kept.
            let mut map = self.reconnects.lock();
            if map.contains_key(&id) {
                return;
            }
            // R11: this spawn was the success of the user's own (manual)
            // ladder — its death continues THAT kind of ladder.
            let manual = {
                let mut g = MANUAL_SUCCESS.lock();
                let m = g.get_or_insert_with(HashMap::new);
                let hit = m.get(&id) == Some(&gen);
                if hit {
                    m.remove(&id);
                }
                hit
            };
            map.insert(
                id,
                Reconnect {
                    attempt: 0,
                    at: Instant::now() + reconnect_backoff_after(0, manual).unwrap_or(RECONNECT_BACKOFF[0]),
                    watching: false,
                    manual,
                    sup: new_sup(),
                    spawn: None,
                    fire: 0,
                },
            );
            Shown::of(true, 0, 0)
        };
        self.publish_shown(id, shown);
    }

    /// C2D::RetryReconnect / ctl `retry` (proto 13, dead-relaunch fix b +
    /// ssh-reestablish F1): user-initiated entry into the same supervision
    /// maybe_schedule_reconnect runs — the identical 2s/10s/30s ladder,
    /// resolved by the fresh session's first token-checked `pre`,
    /// cancellable via CancelReconnect, and still subject to the
    /// RECONNECT_HOOK_WINDOW interactive-auth stop (an attempt sitting at a
    /// password prompt ends the loop; the attempt is left running). Two
    /// differences from the automatic path: the entry gate is
    /// `manual_retry_allowed` (the click IS the consent) instead of the
    /// `reconnect_qualifies` witnesses — which stay untouched — and the
    /// ladder is UNLIMITED past the table (30s ceiling) instead of capped at
    /// 3: the user said "keep trying until my server is back". Returns the
    /// typed refusal for the ctl surface; the C2D path drops it.
    pub(super) fn manual_reconnect(&self, id: Uuid) -> Result<(), (&'static str, String)> {
        let (is_ssh, dead, asleep) = {
            let state = self.state.lock();
            match state.terminal(id) {
                Some(t) => (
                    matches!(
                        crate::state::shell_family(&t.kind, &t.program, &t.args),
                        crate::state::ShellFamily::Ssh { .. }
                    ),
                    t.status == TermStatus::Dead,
                    t.asleep,
                ),
                None => return Err(("not_found", format!("no terminal {id}"))),
            }
        };
        let shown = {
            // Check-and-insert under ONE lock: a concurrent auto-schedule
            // (or a double-click racing itself) must not stack entries.
            let mut map = self.reconnects.lock();
            if !manual_retry_allowed(is_ssh, dead, asleep, map.contains_key(&id)) {
                return Err(if !is_ssh {
                    ("not_ssh", "retry is for ssh terminals; use restart".into())
                } else if asleep {
                    ("asleep", "terminal is asleep; wake it instead".into())
                } else if !dead {
                    ("running", "terminal is not dead".into())
                } else {
                    ("supervised", "a reconnect supervision is already running".into())
                });
            }
            let first = reconnect_backoff_after(0, true).unwrap_or(RECONNECT_BACKOFF[0]);
            map.insert(
                id,
                Reconnect {
                    attempt: 0,
                    at: Instant::now() + first,
                    watching: false,
                    manual: true,
                    sup: new_sup(),
                    spawn: None,
                    fire: 0,
                },
            );
            (Shown::of(true, 0, first.as_secs() as u32), first)
        };
        let (shown, first) = shown;
        // (R12 CD-6: logged with the map released.)
        log::info!(
            "terminal {id}: manual ssh reconnect requested — first attempt in {first:?}, unlimited attempts until success or cancel"
        );
        self.publish_shown(id, shown);
        Ok(())
    }

    /// The backoff engine, riding the 250ms flush tick. Fires due attempts
    /// through launch() (reconnect IS restart — same preface/seam/bootstrap
    /// machinery), and expires watched attempts whose hooks never arrived
    /// (interactive auth wall: supervision stops, the attempt is LEFT
    /// running — a password prompt is a usable terminal).
    ///
    /// NEITHER ladder gives up any more. The manual one never did; the
    /// automatic one used to stop after three rungs (~42s) and leave the
    /// terminal Dead, which is what made a single network outage lose four of
    /// a user's sessions at once and an overnight laptop sleep lose all of
    /// them. It now climbs the slower `AUTO_BACKOFF_TAIL` to a 15-minute
    /// ceiling and keeps going until it succeeds, the user cancels, or the
    /// per-attempt auth-wall stop fires. Every rung is SHOWN (`retrying —
    /// attempt N · next in Ss`), the automatic ladder's too: an unbounded
    /// supervision the user cannot see would be worse than the old give-up,
    /// and this is also what puts Cancel in front of them.
    pub(super) fn pump_reconnects(self: &Arc<Self>) {
        let now = Instant::now();
        let due: Vec<(Uuid, Reconnect)> = {
            let map = self.reconnects.lock();
            if map.is_empty() {
                return;
            }
            map.iter()
                .filter(|(_, rc)| {
                    if rc.watching && rc.spawn.is_some() {
                        // R11: the hook window runs from the BIND — the
                        // moment the attempt's spawn exists.
                        now.duration_since(rc.at) >= RECONNECT_HOOK_WINDOW
                    } else if rc.watching {
                        // R11: a reservation whose launch is still queued
                        // (waiting out a retirement, probing, delivering)
                        // has no spawn to give a hook window to yet.
                        now.duration_since(rc.at) >= LAUNCH_RESERVATION_MAX
                    } else {
                        now >= rc.at
                    }
                })
                .map(|(id, rc)| (*id, *rc))
                .collect()
        };
        for (id, rc) in due {
            #[cfg(test)]
            testpoint::hit_for("reconnect-selected", id);
            // N4: the entry SELECTED above is transitioned only if it is still
            // exactly that entry (same supervision, rung, phase, spawn) —
            // compared and written in one hold. A Cancel, a success or a new
            // supervision in between is never overwritten or resurrected.
            let same = |x: &Reconnect| {
                x.sup == rc.sup && x.attempt == rc.attempt && x.watching == rc.watching && x.spawn == rc.spawn && x.fire == rc.fire
            };
            // Remove the selected entry (if still it): what to show then.
            let remove_same = || {
                let mut map = self.reconnects.lock();
                let hit = map.get(&id).is_some_and(same);
                if hit {
                    map.remove(&id);
                }
                hit.then(Shown::off)
            };
            if rc.watching && rc.spawn.is_none() {
                // R11: a launch reservation no launch ever reported back on
                // (its worker died): back to waiting at the same rung — the
                // ladder stays in charge (an auth wall is a SPAWN's verdict).
                log::warn!("terminal {id}: reconnect attempt {}'s launch never reported — re-queued", rc.attempt);
                self.requeue_reconnect(id, Rung { sup: rc.sup, attempt: rc.attempt, fire: rc.fire });
                continue;
            }
            if rc.watching {
                if let Some(shown) = remove_same() {
                    log::info!(
                        "terminal {id}: ssh reconnect attempt {} running without hooks for {:?} — supervision stopped (interactive auth?)",
                        rc.attempt,
                        RECONNECT_HOOK_WINDOW
                    );
                    self.publish_shown(id, shown);
                }
                continue;
            }
            let status = {
                let state = self.state.lock();
                state.terminal(id).map(|t| (t.status, t.asleep))
            };
            match status {
                None => {
                    // Deleted while waiting (nothing left to show it on).
                    let _ = remove_same();
                }
                Some((_, true)) => {
                    // Slept while waiting — sleep is the stronger intent.
                    if let Some(shown) = remove_same() {
                        self.publish_shown(id, shown);
                    }
                }
                Some((TermStatus::Running, _)) => {
                    // Manually restored while waiting: adopt the running
                    // process as the attempt and watch for its hooks — bound
                    // to THAT spawn. R11 (Astra 7, Neon 2 N10-2): looked up
                    // and bound in ONE `sessions` hold (the map under it):
                    // a spawn's exit removes its session in a `sessions`
                    // hold BEFORE it judges its ladder, so the spawn bound
                    // here is either still in the map (its exit, later,
                    // finds the rung bound to it and advances it) or gone
                    // (nothing is adopted). R10 read the generation, dropped
                    // the lock, then bound: an exit in between found the
                    // rung unbound (Untouched) and the pump then bound the
                    // dead spawn — no exit left to advance it, and the hook
                    // window stopped the ladder on a Dead terminal.
                    let shown = {
                        let sessions = self.sessions.lock();
                        let Some(gen) = sessions.get(&id).map(|s| s.gen) else { continue };
                        #[cfg(test)]
                        testpoint::hit_for("reconnect-adopt", id);
                        let mut map = self.reconnects.lock();
                        map.get_mut(&id).filter(|x| same(x)).map(|x| {
                            x.at = now;
                            x.watching = true;
                            x.spawn = Some(gen);
                            Shown::of(true, x.attempt, 0)
                        })
                    };
                    if let Some(shown) = shown {
                        self.publish_shown(id, shown);
                    }
                }
                Some((TermStatus::Dead, _)) => {
                    let attempt = rc.attempt + 1;
                    // R12 (CD-2): this fire's own serial — its reservation
                    // is never another fire's, even at the same rung.
                    let fire = new_fire();
                    let claimed = {
                        let mut map = self.reconnects.lock();
                        map.get_mut(&id).filter(|x| same(x)).map(|x| {
                            x.attempt = attempt;
                            x.at = now;
                            x.watching = true;
                            x.spawn = None;
                            x.fire = fire;
                            // In flight: `retrying — attempt N…` (next_s = 0).
                            Shown::of(true, attempt, 0)
                        })
                    };
                    let Some(shown) = claimed else {
                        log::info!("terminal {id}: ssh reconnect attempt {attempt} not fired — its supervision changed meanwhile");
                        continue;
                    };
                    if rc.manual {
                        log::info!(
                            "terminal {id}: ssh reconnect attempt {attempt} (manual, unlimited)"
                        );
                    } else {
                        log::info!(
                            "terminal {id}: ssh reconnect attempt {attempt} (auto, unlimited)"
                        );
                    }
                    self.publish_shown(id, shown);
                    // This pump rides the 250ms journal-fsync tick, and the
                    // launch may run a remote CLI-resume probe (a blocking
                    // sftp leg, 10-25s against an unreachable host — exactly
                    // the situation a reconnect is in). Inline it would stall
                    // EVERY terminal's flush for the whole connect timeout,
                    // so a probe-due launch moves to the probe-launch worker;
                    // the still-dead accounting travels with it.
                    self.probe_aware_launch(id, Some(Rung { sup: rc.sup, attempt, fire }));
                }
            }
        }
    }

    /// R10: the launch of attempt `rung` spawned generation `gen`: bind the
    /// rung to it (only while the ladder is still at that rung, in flight,
    /// unbound — i.e. while the launch's RESERVATION stands). Called before
    /// the spawn's exit can be finalized. R11: inside the launch's
    /// publication (`state` hold, this leaf map under it) — a reservation
    /// that was cancelled (Cancel, sleep, delete) is never published — and
    /// the hook window starts HERE, when the attempt's spawn exists (R10
    /// left it running from the pump's fire, so a launch that waited out a
    /// retirement and a probe could be stopped as "interactive auth?" before
    /// its shell had a chance to speak).
    pub(super) fn bind_reconnect_spawn(&self, id: Uuid, rung: Rung, gen: u64) -> bool {
        let mut map = self.reconnects.lock();
        match map.get_mut(&id) {
            Some(rc) if rung.reserved_by(rc) => {
                rc.spawn = Some(gen);
                rc.at = Instant::now();
                true
            }
            _ => false,
        }
    }

    /// R11: does the launch reservation of `rung` still stand (the ladder is
    /// at that rung, in flight, no spawn bound)? A queued launch asks at
    /// admission; its publication binds (`bind_reconnect_spawn`) instead.
    pub(super) fn rung_reserved(&self, id: Uuid, rung: Rung) -> bool {
        self.reconnects.lock().get(&id).is_some_and(|rc| rung.reserved_by(rc))
    }

    /// R11 (Opus A low 1): the launch of `rung` launched nothing — the
    /// terminal was not Dead (restored meanwhile), or its reservation was
    /// revoked. A spawn running now becomes the attempt (adopted, bound
    /// to it, exactly as the pump's adopt arm does — compared and bound in
    /// one `sessions → reconnects` hold); with none, the rung goes back to
    /// waiting. R10 left it watching and unbound: judged by nobody's exit,
    /// it ended at the hook window ("interactive auth?") instead of
    /// advancing. A reservation no longer standing is left alone.
    pub(super) fn adopt_or_requeue(&self, id: Uuid, rung: Rung) {
        let attempt = rung.attempt;
        let adopted = {
            let sessions = self.sessions.lock();
            let live = sessions.get(&id).map(|s| s.gen);
            let mut map = self.reconnects.lock();
            match (map.get_mut(&id), live) {
                (Some(rc), Some(gen)) if rung.reserved_by(rc) => {
                    rc.spawn = Some(gen);
                    rc.at = Instant::now();
                    Some((gen, Shown::of(true, attempt, 0)))
                }
                _ => None,
            }
        };
        match adopted {
            Some((gen, shown)) => {
                log::info!("terminal {id}: reconnect attempt {attempt} adopted the running spawn {gen}");
                self.publish_shown(id, shown);
            }
            None => self.requeue_reconnect(id, rung),
        }
    }

    /// M2: `advance_reconnect` for attempt `attempt` — only while the
    /// ladder is still AT that attempt (in flight, and — R10 — with no
    /// spawn of its own: a spawned attempt is its exit's to judge). An entry
    /// another path removed (an auth wall stopped it, Cancel, delete) or
    /// moved on is never resurrected. Returns whether it advanced.
    /// N4: compared and advanced in ONE hold of the map (R8 dropped the
    /// lock between the check and an unconditional insert).
    pub(super) fn advance_reconnect_current(&self, id: Uuid, rung: Rung) -> bool {
        #[cfg(test)]
        testpoint::hit_for("reconnect-transition", id);
        let attempt = rung.attempt;
        let advanced = {
            let mut map = self.reconnects.lock();
            match map.get_mut(&id) {
                Some(rc) if rung.reserved_by(rc) => {
                    let delay = advance_entry(rc, attempt, Instant::now());
                    if delay.is_none() {
                        map.remove(&id);
                    }
                    Some((delay, shown_advance(attempt, delay)))
                }
                _ => None,
            }
        };
        // (R12 CD-6: logged with the map released.)
        let Some((delay, shown)) = advanced else {
            log::info!("terminal {id}: reconnect attempt {attempt} is no longer current — not advanced");
            return false;
        };
        match delay {
            Some(d) => log::info!("terminal {id}: ssh reconnect attempt {attempt} failed — next in {d:?}"),
            None => log::info!("terminal {id}: ssh reconnect gave up after {attempt} attempts"),
        }
        self.publish_shown(id, shown);
        true
    }

    /// r2-F9: an attempt the pump marked `watching` never actually launched
    /// (its probe_aware_launch lost the `probing` claim to a concurrent
    /// manual restore, or its launch coalesced / could not be admitted).
    /// Undo the rung: back to waiting at the PREVIOUS attempt count, so the
    /// ladder retries the same step instead of the watching entry expiring
    /// into "supervision stopped". If the coalesced launch does revive the
    /// terminal, the pre hook resolves supervision before this retry fires;
    /// if it was manually restored but hookless, the pump's Running arm
    /// re-adopts it.
    pub(super) fn requeue_reconnect(&self, id: Uuid, rung: Rung) {
        let attempt = rung.attempt;
        let shown = {
            let mut map = self.reconnects.lock();
            map.get_mut(&id)
                .filter(|rc| rung.reserved_by(rc))
                .map(|rc| {
                    let attempts_done = attempt.saturating_sub(1);
                    let delay = reconnect_backoff_after(attempts_done, rc.manual).unwrap_or(RECONNECT_BACKOFF[0]);
                    rc.watching = false;
                    rc.attempt = attempts_done;
                    rc.at = Instant::now() + delay;
                    Shown::of(true, attempts_done, delay.as_secs() as u32)
                })
        };
        if let Some(shown) = shown {
            log::info!("terminal {id}: reconnect attempt {attempt} coalesced away — re-queued");
            self.publish_shown(id, shown);
        }
    }

    /// A token-checked hook (or a settled holder attach) of spawn `gen`
    /// arrived for `id`: if a reconnect supervision of THAT spawn exists,
    /// the link is interactively alive again — success. (Also adopts manual
    /// restores: a hooked comeback of the session running now resolves an
    /// unbound supervision.)
    ///
    /// R10 (R-C1): judged for the spawn the evidence came from, never by id
    /// alone. A supervision resolves only when its rung is bound to `gen`,
    /// or it is unbound and `gen` is the session running now. Judged and
    /// applied in ONE hold of `sessions` with the leaf map under it: a
    /// spawn's exit removes its session before it can schedule a new
    /// supervision, so a late proof of a spawn that died (an attach settled
    /// just before its link fell, a drained hook) never resolves the
    /// supervision its own death started, nor a successor's rung.
    pub(super) fn resolve_reconnect_for(&self, id: Uuid, gen: u64) {
        // R12 (CD-6, Astra lock table): judged under `sessions →
        // reconnects`, LOGGED after both are released (the logger writes a
        // file; R11 wrote it with both held).
        enum Proof {
            Resolved(u32, Shown),
            Elsewhere,
            None,
        }
        let resolved = {
            let sessions = self.sessions.lock();
            let live = sessions.get(&id).map(|s| s.gen);
            let mut map = self.reconnects.lock();
            match map.get(&id) {
                Some(rc) if rc.spawn == Some(gen) || (rc.spawn.is_none() && live == Some(gen)) => match map.remove(&id) {
                    Some(rc) => {
                        // R11: the user's ladder succeeded through THIS
                        // spawn — if it dies, the next ladder is manual too.
                        let mut g = MANUAL_SUCCESS.lock();
                        let m = g.get_or_insert_with(HashMap::new);
                        if rc.manual {
                            m.insert(id, gen);
                        } else {
                            m.remove(&id);
                        }
                        Proof::Resolved(rc.attempt, Shown::off())
                    }
                    None => Proof::None,
                },
                Some(_) => Proof::Elsewhere,
                None => Proof::None,
            }
        };
        let resolved = match resolved {
            Proof::Resolved(attempt, shown) => Some((attempt, shown)),
            Proof::Elsewhere => {
                #[cfg(test)]
                testpoint::hit_for("reconnect-proof-elsewhere", id);
                log::info!("terminal {id}: a link proof of spawn {gen} left another spawn's reconnect supervision alone");
                None
            }
            Proof::None => None,
        };
        if let Some((attempt, shown)) = resolved {
            log::info!("terminal {id}: ssh reconnected (attempt {})", attempt.max(1));
            self.publish_shown(id, shown);
        }
    }

    /// remote-persistence Phase 4 — "reconnect now": the PC woke up or the
    /// network changed, so every WAITING rung fires on the next pump instead
    /// of sitting out its backoff (up to the 15-minute ceiling — a held
    /// session survives the wait, but the user should not have to). The
    /// ladder position is kept: a rung that fails backs off as before.
    pub(super) fn reconnect_now(&self, why: &str) -> usize {
        let now = Instant::now();
        let moved: Vec<(Uuid, Shown)> = {
            let mut map = self.reconnects.lock();
            map.iter_mut()
                .filter(|(_, rc)| !rc.watching && rc.at > now)
                .map(|(id, rc)| {
                    rc.at = now;
                    (*id, Shown::of(true, rc.attempt, 0))
                })
                .collect()
        };
        if !moved.is_empty() {
            log::info!("{} ssh reconnect attempt(s) moved up: {why}", moved.len());
        }
        let n = moved.len();
        for (id, shown) in moved {
            self.publish_shown(id, shown);
        }
        n
    }

    /// C2D::CancelReconnect / internal teardown: stop supervising. An
    /// in-flight attempt keeps running (it is a real ssh process). Returns
    /// whether a supervision existed (the ctl Kill path replies Done for a
    /// dead-but-supervised target instead of the misleading `dead` refusal).
    pub(super) fn cancel_reconnect(&self, id: Uuid) -> bool {
        let shown = {
            let mut map = self.reconnects.lock();
            map.remove(&id).map(|_| Shown::off())
        };
        match shown {
            Some(shown) => {
                log::info!("terminal {id}: ssh reconnect cancelled");
                self.publish_shown(id, shown);
                true
            }
            None => false,
        }
    }

    /// TEST ONLY: show the flag through the production saver, as a
    /// transition minted now would (lockorder's K8 saver test).
    #[cfg(test)]
    pub(super) fn set_reconnecting_flag(&self, id: Uuid, on: bool) {
        self.publish_shown(id, Shown::of(on, 0, 0));
    }

    /// R10: show a ladder transition (its flag and progress) — unless a
    /// LATER transition of this terminal's ladder was shown already (then
    /// this one is stale: dropped). Judged and applied in one `state` hold
    /// (`SHOWN_LAST`, a leaf, under it); saved and broadcast on change only.
    /// The single writer of `reconnecting` / `retry_attempt` /
    /// `retry_next_s`; dropping the flag zeroes the progress (every
    /// supervision exit: success, cancel, give-up, auth-wall or deliberate
    /// stop, sleep, hook-window expiry).
    fn publish_shown(&self, id: Uuid, s: Shown) {
        #[cfg(test)]
        testpoint::hit_for("reconnect-publish", id);
        let mut save = None;
        let changed = {
            let mut state = self.state.lock();
            let fresh = {
                let mut g = SHOWN_LAST.lock();
                let last = g.get_or_insert_with(HashMap::new).entry(id).or_insert(0);
                let fresh = s.ver > *last;
                if fresh {
                    *last = s.ver;
                }
                fresh
            };
            match state.terminal_mut(id) {
                Some(t) if fresh && (t.reconnecting, t.retry_attempt, t.retry_next_s) != (s.on, s.attempt, s.next_s) => {
                    t.reconnecting = s.on;
                    t.retry_attempt = s.attempt;
                    t.retry_next_s = s.next_s;
                    save = Some(self.state_snapshot(&state));
                    true
                }
                _ => false,
            }
        };
        self.write_state(save, "reconnect ladder");
        if changed {
            self.broadcast_snapshot();
        }
    }
}

/// Phase 4 wake detection, pure: the 250ms flush tick saw the wall clock
/// jump far past one tick — the machine was suspended (or the daemon was
/// frozen) in between. Steady ticks and small scheduler hiccups are not.
pub(super) fn woke_from_gap(prev_wall_ms: u64, now_wall_ms: u64) -> bool {
    prev_wall_ms > 0 && now_wall_ms.saturating_sub(prev_wall_ms) >= 15_000
}

/// Phase 4 network-change detection: the local address the OS would route
/// an outbound packet from. `connect` on a UDP socket only picks the route —
/// nothing is sent (TEST-NET-1 destination, RFC 5737). None = no route.
pub(super) fn route_local_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

/// Did the route source change in a way that means "a different network"?
/// Gaining a route (offline → online) counts; losing one does not (there
/// is nothing to reconnect over yet).
pub(super) fn network_changed(prev: Option<std::net::IpAddr>, now: Option<std::net::IpAddr>) -> bool {
    now.is_some() && prev != now
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_and_network_change_detection() {
        assert!(!woke_from_gap(0, 1_000_000), "first tick");
        assert!(!woke_from_gap(1_000_000, 1_000_250));
        assert!(!woke_from_gap(1_000_000, 1_005_000), "a slow tick is not a sleep");
        assert!(woke_from_gap(1_000_000, 1_000_000 + 3_600_000), "an hour asleep");
        let a: std::net::IpAddr = "192.168.1.5".parse().unwrap();
        let b: std::net::IpAddr = "10.0.0.7".parse().unwrap();
        assert!(network_changed(Some(a), Some(b)));
        assert!(network_changed(None, Some(a)), "came online");
        assert!(!network_changed(Some(a), None), "went offline: nothing to dial yet");
        assert!(!network_changed(Some(a), Some(a)));
    }

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// The failures no retry can cure stop both ladders; the ones an outage
    /// produces never do.
    #[test]
    fn auth_walls_stop_and_outages_do_not() {
        for wall in [
            "dev@host: Permission denied (publickey).",
            "ubuntu@3.1.2.3: Permission denied (publickey,password).",
            "Host key verification failed.",
            "@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @",
            "Received disconnect from 10.0.0.1 port 22:2: Too many authentication failures",
        ] {
            assert!(
                ssh_auth_wall(&lines(&["PS C:\\> ssh host", wall, "PS C:\\>"])).is_some(),
                "{wall}"
            );
        }
        for outage in [
            "ssh: Could not resolve hostname host: No such host is known.",
            "ssh: connect to host 10.0.0.1 port 22: Connection timed out",
            "ssh: connect to host 10.0.0.1 port 22: Connection refused",
            "client_loop: send disconnect: Connection reset",
            "Connection to 10.0.0.1 closed by remote host.",
        ] {
            assert_eq!(ssh_auth_wall(&lines(&[outage, "PS C:\\>"])), None, "{outage}");
        }
    }

    /// H1: a nested ssh that dies with 255 is replayed only if its far side
    /// was REACHED. A typo'd host, a refused connection or a rejected key on
    /// the first connect is a failed command — replaying it typed it into the
    /// user's shell forever. A ladder already climbing (it retries a link
    /// proven earlier) continues through outages, and nothing ever retries a
    /// rejected key.
    #[test]
    fn only_an_established_nested_session_is_replayed() {
        let quiet = lines(&["PS C:\\>"]);
        let refused = lines(&["dev@host: Permission denied (publickey).", "PS C:\\>"]);
        let typo = lines(&["ssh: Could not resolve hostname hots: No such host is known.", "PS C:\\>"]);
        // A session that was up and hooked, then dropped: replay.
        assert_eq!(nested_replay_call(true, false, &quiet), ReplayCall::Replay);
        // The first connect never got there: never replay.
        assert_eq!(nested_replay_call(false, false, &typo), ReplayCall::NeverEstablished);
        assert_eq!(nested_replay_call(false, false, &quiet), ReplayCall::NeverEstablished);
        // Mid-ladder, the host still down (or DNS still down after a wake):
        // keep climbing.
        assert_eq!(nested_replay_call(false, true, &typo), ReplayCall::Replay);
        // A rejected key stops it, first death or mid-ladder.
        for (est, ladder) in [(true, false), (false, true), (false, false)] {
            assert!(
                matches!(nested_replay_call(est, ladder, &refused), ReplayCall::AuthWall(_)),
                "established={est} ladder={ladder}"
            );
        }
    }

    /// M7: a replay that stayed up for a whole hook window CONNECTED, so its
    /// ladder is over — a later `exit 1` is the user's, not a death.
    #[test]
    fn a_replay_that_stayed_up_ends_its_ladder() {
        assert!(ladder_still_live(true, Duration::from_secs(3)));
        assert!(!ladder_still_live(true, RECONNECT_HOOK_WINDOW));
        assert!(!ladder_still_live(true, Duration::from_secs(600)));
        assert!(!ladder_still_live(false, Duration::ZERO));
    }

    /// M6: the nested replay ladder is unattended, so it backs off like the
    /// automatic ssh ladder, not like the manual one the user is watching.
    #[test]
    fn the_nested_ladder_backs_off_like_the_unattended_one() {
        if std::env::var("TC_RETRY_BACKOFF_MS").is_ok() {
            return;
        }
        for n in 0..12 {
            assert_eq!(
                Some(reconnect_backoff_after_for_nested(n)),
                reconnect_backoff_after(n, false),
                "rung {n}"
            );
        }
        assert_eq!(reconnect_backoff_after_for_nested(2), Duration::from_secs(30));
        assert!(reconnect_backoff_after_for_nested(3) > MANUAL_BACKOFF_CEILING);
        assert_eq!(reconnect_backoff_after_for_nested(100), AUTO_BACKOFF_CEILING);
    }

    /// SSH auto-reconnect: the backoff table and the qualification truth
    /// table. The state machine's transitions ride these pure functions; the
    /// live paths are probes `ssh_reconnect` and `dead_retry_manual`.
    ///
    /// FIELD BUG: the AUTO lane used to be 2s/10s/30s and then GIVE UP —
    /// about 42 seconds. One user's daemon.log shows four ssh terminals
    /// giving up inside the same second during one outage; another user's
    /// laptop sleeps overnight and every session is gone by morning. Both
    /// ladders are unlimited now; the auto one climbs a slower tail so an
    /// unattended retry against a genuinely dead host costs ~96 attempts a
    /// day instead of ~2,900.
    #[test]
    fn reconnect_backoff_and_qualification() {
        assert_eq!(reconnect_backoff_after(0, false), Some(Duration::from_secs(2)));
        assert_eq!(reconnect_backoff_after(1, false), Some(Duration::from_secs(10)));
        assert_eq!(reconnect_backoff_after(2, false), Some(Duration::from_secs(30)));
        // THE REGRESSION: this was `None` (give up) and must never be again.
        assert_eq!(
            reconnect_backoff_after(3, false),
            Some(Duration::from_secs(60)),
            "auto must NOT give up after the table"
        );
        assert_eq!(reconnect_backoff_after(4, false), Some(Duration::from_secs(120)));
        assert_eq!(reconnect_backoff_after(5, false), Some(Duration::from_secs(300)));
        assert_eq!(reconnect_backoff_after(6, false), Some(Duration::from_secs(600)));
        for n in [7u32, 8, 100, 10_000] {
            assert_eq!(
                reconnect_backoff_after(n, false),
                Some(Duration::from_secs(900)),
                "auto attempt {n} rests at the 15min ceiling — unlimited, not give-up"
            );
        }
        // The ladder is monotonic and reaches its ceiling in a sane time: a
        // laptop that wakes gets its sessions back within ~15 minutes, and
        // the first 20 minutes of an outage cost only a handful of dials.
        let mut prev = Duration::ZERO;
        let mut total = Duration::ZERO;
        for n in 0..7u32 {
            let d = reconnect_backoff_after(n, false).unwrap();
            assert!(d >= prev, "rung {n} must not go backwards");
            prev = d;
            total += d;
        }
        assert!(
            total <= Duration::from_secs(20 * 60),
            "the ramp must reach its ceiling within ~20min, got {total:?}"
        );
        assert!(
            reconnect_backoff_after(50, false).unwrap() >= MANUAL_BACKOFF_CEILING,
            "an unattended ladder must back off at least as hard as a watched one"
        );

        // F1 — the manual ladder shares the table's ramp, then NEVER gives
        // up: every rung past it is the 30s ceiling.
        assert_eq!(reconnect_backoff_after(0, true), Some(Duration::from_secs(2)));
        assert_eq!(reconnect_backoff_after(1, true), Some(Duration::from_secs(10)));
        assert_eq!(reconnect_backoff_after(2, true), Some(Duration::from_secs(30)));
        assert_eq!(
            reconnect_backoff_after(3, true),
            Some(Duration::from_secs(30)),
            "manual: ceiling, not give-up"
        );
        for n in [4u32, 7, 100, 10_000] {
            assert_eq!(
                reconnect_backoff_after(n, true),
                Some(Duration::from_secs(30)),
                "manual attempt {n} keeps the 30s ceiling — unlimited"
            );
        }

        let q = reconnect_qualifies;
        // The field case: unexpected 255 on a hooked ssh session.
        assert!(q(false, Some(255), true, true, false, true));
        // Signal-killed transports (WSL stand-in kill -9) qualify too.
        assert!(q(false, Some(137), true, true, false, true));
        assert!(q(false, None, true, true, false, true));
        // Every gate flips it off.
        assert!(!q(true, Some(255), true, true, false, true), "deliberate kill");
        assert!(!q(false, Some(0), true, true, false, true), "clean remote exit");
        assert!(!q(false, Some(255), false, true, false, true), "never hooked");
        assert!(!q(false, Some(255), true, false, false, true), "not ssh");
        assert!(!q(false, Some(255), true, true, true, true), "asleep");
        assert!(!q(false, Some(255), true, true, false, false), "opted out");
    }

    /// Fix b — the manual `Retry ▸` gate: the click replaces the auto
    /// witnesses (hooks_were_live / exit code / deliberate / opt-in are
    /// deliberately ABSENT from this signature — a never-hooked timed-out
    /// host is exactly the case it exists for), but ssh-only, plainly-Dead
    /// (asleep is the stronger intent), and idempotent under an existing
    /// supervision.
    #[test]
    fn manual_retry_gate() {
        let m = manual_retry_allowed;
        // The field case: a never-hooked ssh tab dead on connect timeout.
        assert!(m(true, true, false, false));
        assert!(!m(false, true, false, false), "not ssh — Restore covers it");
        assert!(!m(true, false, false, false), "running/never-launched");
        assert!(!m(true, true, true, false), "asleep stays asleep");
        assert!(!m(true, true, false, true), "already supervised (double-click)");
    }
}
