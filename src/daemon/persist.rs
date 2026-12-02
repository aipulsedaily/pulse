//! remote-persistence, the Pulse half: Pulse-spawned ssh terminals run their
//! remote shell inside a `pulse-hold` session holder, so the shell — and the
//! `sudo su` and `claude` inside it — keeps running while the PC is off, and
//! a reconnect REATTACHES instead of starting over.
//!
//! A child module of `daemon` (private-field access to `Core`, like
//! `reconnect`). What lives here:
//!
//!   - the embedded holder binaries (build.rs) and their compiled-in sha256
//!     manifest;
//!   - delivery: a BatchMode side lane over the terminal's own ssh — probe
//!     `uname -sm`, upload to `~/.pulse/rt/<sha12>/`, verify with the
//!     binary's own `self-check <sha256>`, atomic rename — with an honest
//!     degrade (key auth missing, unsupported platform, unsafe `~/.pulse`);
//!   - the per-terminal checkpoint file `journals/<id>.remote.json`: the
//!     session secret, the last DURABLE holder mark, and the hook tokens the
//!     held shells still carry;
//!   - the holder verbs (`on_holder_event`): `hauth` → type the secret;
//!     `hattach` → created (fall back to today's re-establish, exactly) or
//!     reattached (SPLICE the journal, keep tokens/blocks/nested state, never
//!     type a byte); `hmark` → checkpoint candidate; `hexit` → deliberate
//!     end, no reconnect; `hkick` → attached elsewhere, no reconnect.
//!
//! The invariants (each pinned by a test in this file or the probe suite):
//!   1. a reattach never re-types the nested chain, never replays the launch
//!      line, never rotates hook tokens and never closes the open block;
//!   2. a holder that is gone (server rebooted) falls back to today's
//!      behaviour, byte-identical: the staged rotation/F2/notices commit;
//!   3. detached output lands in the journal gaplessly and without
//!      duplicates, power cut included (the checkpoint is only ever a mark
//!      the journal has fsynced past);
//!   4. one query responder: the holder answers only while detached;
//!   5. a deliberate `exit` ends the session and never reconnects;
//!   6. no listener; 0700 dir; SO_PEERCRED; a RAM-only per-session secret
//!      typed over the encrypted ssh stream, never on remote disk or argv.
//!
//! The release scope is Pulse ssh terminals (the `ssh.exe` terminal kind,
//! which owns its connection). Two EXPERIMENTAL lanes are OFF unless the
//! daemon's environment opts in:
//!   - `PULSE_PIPE_LANE=1` — the pipe transport for held sessions;
//!   - `PULSE_TYPED_LANE=1` — typed-ssh persistence: an `ssh host` typed
//!     inside a pwsh, cmd or WSL tab promoted into a session holder (the
//!     consent question, the promotion, the in-band upload, the credential
//!     typed into the tab's shared PTY, the typed session list). Off, a
//!     typed ssh is exactly v0.1.22's: a plain ssh with nested-hook
//!     injection only, and NOTHING of this lane is asked, armed, written or
//!     typed (`typed_lane_on`, the one predicate every entry point checks).
//!     Its known open issues are listed in the R13 report ("typed lane:
//!     known open issues").

use super::*;
use pulse_hold::verbs::{self, Verb};

// ─────────────────────────── embedded binaries ───────────────────────────

static HOLD_X86_64: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pulse-hold-x86_64"));
static HOLD_AARCH64: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pulse-hold-aarch64"));
const SHA_X86_64: &str = env!("PULSE_HOLD_SHA_X86_64");
const SHA_AARCH64: &str = env!("PULSE_HOLD_SHA_AARCH64");

#[derive(Debug, Clone, Copy)]
pub(crate) struct HolderBin {
    pub arch: &'static str,
    pub bytes: &'static [u8],
    pub sha: &'static str,
}

impl HolderBin {
    pub fn h12(&self) -> &'static str {
        &self.sha[..self.sha.len().min(12)]
    }
}

pub(crate) fn bins() -> [HolderBin; 2] {
    [
        HolderBin { arch: "x86_64", bytes: HOLD_X86_64, sha: SHA_X86_64 },
        HolderBin { arch: "aarch64", bytes: HOLD_AARCH64, sha: SHA_AARCH64 },
    ]
}

/// The holder build for a `uname -m` machine name, when bundled.
pub(crate) fn bin_for_machine(m: &str) -> Option<HolderBin> {
    let arch = match m.trim() {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        _ => return None,
    };
    bins().into_iter().find(|b| b.arch == arch && !b.bytes.is_empty() && !b.sha.is_empty())
}

/// `pulse.exe --holders`: what this binary embeds, re-hashed from the
/// embedded bytes (so a manifest that disagrees with them shows).
pub(crate) fn holders_manifest_json() -> String {
    let v: Vec<serde_json::Value> = bins()
        .iter()
        .map(|b| {
            serde_json::json!({
                "arch": b.arch,
                "len": b.bytes.len(),
                "sha": pulse_hold::sha256_hex(b.bytes),
                "manifest": b.sha,
            })
        })
        .collect();
    serde_json::Value::Array(v).to_string()
}

pub(crate) fn bundled() -> bool {
    bins().iter().any(|b| !b.bytes.is_empty())
}

/// Idle-at-a-bare-prompt reap policy for detached sessions (the holder
/// applies it; a session with anything running is never reaped).
pub(crate) const REAP_DAYS: u32 = 14;

// ─────────────────────────── checkpoint file ───────────────────────────

/// `journals/<id>.remote.json` — written atomically (tmp + fsync + rename).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct PersistFile {
    pub v: u32,
    /// The per-session secret (hex, 32 bytes). Lives here and in the
    /// holder's RAM only.
    pub secret: String,
    /// Holder instance of the checkpointed mark (marks are per instance).
    pub inst: String,
    /// The last holder mark the journal has fsynced PAST, and the absolute
    /// journal offset just after it. Never ahead of durable bytes.
    pub mark: Option<u64>,
    pub mark_off: Option<u64>,
    /// The journal stream at `mark_off` is on the alternate screen.
    pub mark_alt: bool,
    /// The holder build (sha256[..12]) the live session runs — attach
    /// through it even after a Pulse update (gc keeps it while live).
    pub holder_build: String,
    /// A holder session is believed alive (created, never seen exiting).
    pub session_live: bool,
    /// The hook tokens the held shells carry (outer, nested by depth).
    pub outer_token: String,
    pub nested_tokens: Vec<String>,
    /// F1 runtime nested-episode marker and the inner-CLI block key, kept
    /// across reattaches (both are runtime-only for ordinary terminals).
    pub nested_open: bool,
    pub cli_block: Option<(u32, u64)>,
    /// The logind/linger explanation was shown once.
    pub linger_explained: bool,
    /// Phase 2 (typed `ssh host` in a pwsh/cmd tab): the host key and the
    /// typed opener's argv (for the side lane), the nested depth the
    /// promoted shell lives at, and the hook token it carries.
    pub typed_host: String,
    pub typed_program: String,
    pub typed_args: Vec<String>,
    pub typed_depth: usize,
    pub typed_token: String,
    /// A typed session's file is keyed by its SESSION id (one per tab and
    /// host): the tab that owns it, so deleting the tab finds every one.
    pub owner: Option<Uuid>,
    /// The completion lane's per-depth knowledge (depth, shell, proved
    /// `comp`): a reattached shell never re-sends `init`.
    pub comp_shells: Vec<(usize, String, bool)>,
    /// Typed lane: the tab journal's end when the episode's outer prompt
    /// came back (the link died), with the journal revision it is valid in.
    /// Commands started before it ran INSIDE the held session; only those
    /// after it were typed in the local tab. Consumed by the next attach.
    pub typed_left_off: Option<(u64, u64)>,
    /// Typed lane: where the held session's output begins in the tab
    /// journal (offset, journal revision) — the episode-scoped splice point
    /// when no checkpoint mark is usable.
    pub typed_start: Option<(u64, u64)>,
    /// The REMOTE session id of the holder incarnation this checkpoint
    /// belongs to. Minted fresh for every new session (never reused), so a
    /// kill aimed at one incarnation — even one still in flight — can never
    /// reach its successor, and a lost checkpoint leaves a listable orphan
    /// instead of a session Pulse would have to kill blind.
    pub hold_id: Option<Uuid>,
    /// `hold_id` (with `secret`) was minted for a new session that has not
    /// SETTLED: no attach of it was ever seen, it never ended, no kill of
    /// it was acknowledged. Its holder may exist on the host (the link or
    /// Pulse died between its creation and its `hattach`), so the next
    /// launch REUSES it — the same id and secret attach to it if it is
    /// there, and create it if not — instead of minting another and
    /// orphaning it (where a claude could be resumed twice). Kill/Delete
    /// target it like a live one.
    pub pending: bool,
    /// The hook token the unsettled incarnation's shell was (or will be)
    /// created with — recorded BEFORE its spawn, so a relaunch that reuses
    /// the incarnation hands its rc the SAME token: if that session exists,
    /// its shell carries this one; if it does not, the new shell gets it.
    pub pending_token: String,
    /// R11 (B1-1): the holder INSTANCE a reattach found that is not the
    /// recorded one (`inst`), while it is still unknown which candidate its
    /// shell carries — the recorded `typed_token` or the unsettled creation
    /// token (`pending_token`). While set, the record keeps naming the
    /// recorded instance (`inst` is not stamped: a second reattach of the
    /// same found holder must still see an instance change and keep both
    /// candidates — R10 stamped it, and that reattach dropped the creation
    /// token for good). Resolved — cleared, `inst` committed — by the found
    /// shell's own first hook with either token.
    #[serde(default)]
    pub pending_inst: String,
    /// R11 (B1-6): creation tokens a shell incarnation has CONSUMED without
    /// becoming this record's session (a refused holder's fallback shell ran
    /// the promotion's rc with it). Never handed to another creation: every
    /// shell incarnation has its own token (history identity, D6).
    #[serde(default)]
    pub retired_tokens: Vec<String>,
    /// R15 (B2, Astra 6): the creation tokens EARLIER launches of this
    /// unsettled incarnation recorded (each launch runs its own,
    /// `pending_token`): if one of them created the holder, its shell
    /// carries that token — an ATTACH candidate only, never run again by a
    /// creation or a fallback. Cleared with a new incarnation and at the
    /// settle.
    #[serde(default)]
    pub pending_alts: Vec<String>,
    /// J3: a hook of THIS incarnation's shells was authenticated with the
    /// tokens recorded here (they are the shells' own): a reattach to this
    /// same instance restores them LIVE. Cleared with a new incarnation;
    /// never set for an adopted orphan (its file is built from the vault).
    #[serde(default)]
    pub hooks_verified: bool,
    /// N6: the EXACT tokens whose shells authenticated a hook (a subset of
    /// the tokens recorded here). `hooks_verified` = any of them; a file
    /// written before this field credits no token, and an unversioned list
    /// may withhold the outer one (`verified_for`).
    #[serde(default)]
    pub verified_tokens: Vec<String>,
    /// R11 (Astra D1 note): the version of the evidence in
    /// `verified_tokens` — `VERIFIED_V` once a build whose outer-token
    /// credit is the outer shell's own (R10-D) re-derived it. 0: written
    /// before (an R9/R10 file), see `verified_for`.
    #[serde(default)]
    pub verified_v: u32,
}

/// R11: the current version of `PersistFile::verified_tokens`' evidence.
pub(crate) const VERIFIED_V: u32 = 1;

impl PersistFile {
    /// N6: the verified tokens a restore may credit — exactly the recorded
    /// ones. R10-D: a file from before per-token verification
    /// (`verified_tokens` empty, `hooks_verified` set) proves no particular
    /// token: its producer set the one bool for ANY shell's hook (a nested
    /// one's included), so it credits none — those shells are verified by
    /// their next own hook. (R9 credited the top shell with it.)
    ///
    /// R11 (Astra D1 note): R9 itself wrote POPULATED lists that could name
    /// the outer token falsely — a nested shell's hook set the outer flag,
    /// and the list was built from it. An unversioned record (no
    /// `verified_v`) that credits the outer token while it also records
    /// nested shells is ambiguous: the outer token is withheld, so the outer
    /// shell is verified by a fresh hook of its own. (Without nested shells
    /// no other token could have been accepted: its outer credit stands.)
    /// Nested tokens were always credited by their own hook (N6) and stand.
    pub fn verified_for(&self, _top: &str) -> Vec<String> {
        let ambiguous = self.verified_v < VERIFIED_V && !self.nested_tokens.is_empty();
        self.verified_tokens
            .iter()
            .filter(|t| !(ambiguous && !self.outer_token.is_empty() && **t == self.outer_token))
            .cloned()
            .collect()
    }

    /// The remote session id to attach / end (`fid` = this file's id: the
    /// remote id of files written before incarnation ids existed).
    pub fn hold_id_or(&self, fid: Uuid) -> Uuid {
        self.hold_id.unwrap_or(fid)
    }

    /// The incarnation the next launch attaches: the live one (reattach),
    /// or a brand-new id when no live session is believed to exist — never
    /// the id of one that was ended or lost (it may still be running; it is
    /// then an orphan, listed and ended on its own id, never killed blind).
    pub fn next_incarnation(&mut self, fid: Uuid) -> (Uuid, bool) {
        if self.session_live {
            return (self.hold_id_or(fid), true);
        }
        if let Some(id) = self.hold_id.filter(|_| self.pending && self.secret_bytes().is_some()) {
            // Unsettled: it may exist — the same id and secret again.
            return (id, false);
        }
        let fresh = Uuid::new_v4();
        self.hold_id = Some(fresh);
        self.pending = true;
        self.pending_token.clear();
        self.pending_alts.clear();
        self.pending_inst.clear();
        // Its own secret (minted by the caller).
        self.secret.clear();
        // A new session: nothing of the old incarnation applies to it.
        self.inst.clear();
        self.mark = None;
        self.mark_off = None;
        self.mark_alt = false;
        self.outer_token.clear();
        self.nested_tokens.clear();
        self.hooks_verified = false;
        self.verified_tokens.clear();
        self.nested_open = false;
        self.cli_block = None;
        self.comp_shells.clear();
        self.typed_left_off = None;
        self.typed_start = None;
        (fresh, false)
    }
}

/// Does Kill/Delete have to end this checkpoint's remote session (pure)?
/// A live one, and an unsettled new one (it may exist).
pub(crate) fn end_targets(f: &PersistFile) -> bool {
    f.session_live || (f.pending && f.hold_id.is_some())
}

/// A probe's switch: `<data dir>/<name>` exists — honoured ONLY when the
/// data dir is an isolated one (`TC_DATA_DIR`), never in a user's install.
pub(crate) fn probe_flag(name: &str) -> bool {
    crate::state::data_dir_overridden() && crate::state::data_dir().join(name).exists()
}

/// Global order of checkpoint-file writes: a save of a NEWER state never
/// loses to a slower save of an older one (writes happen outside locks).
static SAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
/// The newest sequence on disk, per checkpoint file. R11 (B1-7): ONE mutex
/// PER FILE — the table lock is held only to find (or make) a file's own
/// entry, never across I/O; the file's entry is held across that file's
/// write I/O (the compare, the write and the record of its sequence are one
/// step). R10 held one mutex across every terminal's write, so one slow
/// disk write delayed every other terminal's checkpoint. Both are LEAVES:
/// nothing else is acquired while either is held (the table is released
/// before a file's entry is taken), and no caller holds another lock around
/// a checkpoint write. R12 (B1-4): `PersistFile::update_ordered` also READS
/// that one file under its entry (a read-compare-write, the remote end's
/// per-file commit guard) — still that file's own I/O, nothing acquired.
static SAVED_SEQ: Mutex<Option<HashMap<Uuid, Arc<Mutex<Saved>>>>> = Mutex::new(None);

/// A checkpoint file's own write-order entry (see `SAVED_SEQ`).
fn saved_entry(id: Uuid) -> Arc<Mutex<Saved>> {
    SAVED_SEQ.lock().get_or_insert_with(HashMap::new).entry(id).or_default().clone()
}

/// K3: one checkpoint file's write order. `persisted` is the newest
/// sequence whose write SUCCEEDED (a failed attempt never advances it — an
/// older save then still writes); `deleted` is the sequence of the newest
/// delete (a tombstone: a save decided before it never writes the file
/// back).
///
/// R14 (B3, Astra 6): `writes` counts every change of the file on disk (a
/// write or a delete) — the VERSION a caller that loads, decides and then
/// commits compares at its commit (`load_versioned` / `commit_if_current`).
#[derive(Default, Clone, Copy)]
struct Saved {
    persisted: u64,
    deleted: u64,
    writes: u64,
}

/// R14 (B3, Astra 6): the version of one checkpoint file as a caller READ
/// it (`PersistFile::load_versioned`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileVer(u64);

/// R15 (B3, Astra 7): each checkpoint file's LAUNCH REVOCATIONS (file id →
/// count). A Remote End, a Kill or a Delete that ends (or removes) the
/// record bumps it — in the same commit-guard hold as its write (the live
/// branches under the persist lock that marks the runtime ended). A launch
/// plan reads it with the record (`load_versioned`, the same guard hold):
/// its `LaunchAuth` stays valid only while nothing revoked since. A leaf:
/// map operations only, nothing acquired under it.
static LAUNCH_REV: Mutex<Option<HashMap<Uuid, u64>>> = Mutex::new(None);

fn launch_rev(fid: Uuid) -> u64 {
    LAUNCH_REV.lock().as_ref().and_then(|m| m.get(&fid).copied()).unwrap_or(0)
}

/// R16 (B7, Astra 9): per terminal, the newest spawn generation whose
/// session `on_exit` REMOVED from the sessions map — recorded in the very
/// `sessions` hold that removes it (`session_removed`). A splice or append
/// admitted for generation `g` requires `g` newer than it: judged before
/// any cold recovery (`Core::journal_admitted`) and again inside the
/// terminal's runtime ownership, before the first durable mutation and at
/// the publication. Retirement takes that ownership after the removal
/// (`persist_on_exit`): an operation admitted before the removal publishes
/// before the runtime goes; one judged after it changes nothing. R15
/// compared the runtime's generation with a snapshot of the session read
/// before the ownership — a session removed since still matched. A leaf
/// (under `sessions`, or under the ownership).
static SESSION_GONE: Mutex<Option<HashMap<Uuid, u64>>> = Mutex::new(None);

/// R16 (B7): `on_exit` removed spawn `gen`'s session (call it in the
/// `sessions` hold that removes it).
pub(super) fn session_removed(id: Uuid, gen: u64) {
    let mut g = SESSION_GONE.lock();
    let e = g.get_or_insert_with(HashMap::new).entry(id).or_insert(0);
    *e = (*e).max(gen);
}

/// R16 (B7): is spawn `gen`'s session still in the map (never removed by
/// its exit)?
fn session_present(id: Uuid, gen: u64) -> bool {
    SESSION_GONE.lock().as_ref().and_then(|m| m.get(&id)).is_none_or(|g| *g < gen)
}

/// R16 (B2, Astra 5): deleted checkpoints whose file removal failed (a
/// sharing violation), retried by the shared upkeep
/// (`PersistFile::delete_retry`). A leaf, taken under a checkpoint guard.
static DELETE_RETRY: Mutex<Option<HashSet<Uuid>>> = Mutex::new(None);

/// R16 (B2): every checkpoint this daemon deleted (the tombstones, as a
/// leaf set a plain `PersistFile::load` asks without the file's guard).
/// Inserted under the guard, in the delete's own hold. One small entry per
/// deleted terminal for the daemon's life (as `Saved::deleted`).
static DELETED_IDS: Mutex<Option<HashSet<Uuid>>> = Mutex::new(None);

/// R15 (B3, Astra 7): every launch authorized on checkpoint `fid` so far is
/// revoked — its holder's credential read is refused (it can neither attach
/// nor create), its pipe-lane HELLO is never sent.
pub(super) fn revoke_launches(fid: Uuid) {
    *LAUNCH_REV.lock().get_or_insert_with(HashMap::new).entry(fid).or_default() += 1;
}

/// R15 (B3, Astra 7): what a launch plan was authorized on — checkpoint
/// `fid` as it was read (its revocation count then). Carried through
/// `persist_install` into the runtime and checked where the launch could
/// still reach the remote session: the credential read (`hauth`) and the
/// pipe lane's HELLO. R14's versioned commit protected the plan's WRITE
/// only: an End that committed after it, before the spawn, left the plan
/// free to `attach --create` the ended session again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LaunchAuth {
    fid: Uuid,
    rev: u64,
}

impl LaunchAuth {
    /// Nothing revoked it since it was read.
    pub(super) fn valid(&self) -> bool {
        launch_rev(self.fid) == self.rev
    }
}

/// R15 (B3, Astra 7): a runtime whose launch authorization was revoked — an
/// End, Kill or Delete ended the incarnation its plan decided on: its
/// record says so (as the End's own live branch writes it), so none of its
/// later saves (the refused attach client's fallback shell, a mark) can
/// name the ended session live again over what the End wrote.
fn end_revoked(rt: &mut PersistRt) {
    rt.file.session_live = false;
    rt.file.pending = false;
    rt.file.mark = None;
    rt.file.mark_off = None;
    rt.file.inst.clear();
    rt.hexit = Some(0);
}

/// R15 (B3, Astra 7): why a checkpoint could not be read as a decision's
/// basis. Genuine absence (no file, never deleted here) is NOT an error —
/// a first creation.
#[derive(Debug)]
pub(crate) enum LoadErr {
    /// This daemon deleted it (the terminal was deleted): nothing is
    /// decided for it any more.
    Deleted,
    /// It exists but could not be read, or does not parse: never taken
    /// for a first creation (that would replace a live holder's identity).
    Unreadable(String),
}

/// R14 (B3): why a versioned commit did not happen.
#[derive(Debug)]
pub(crate) enum CommitErr {
    /// The file changed (written or deleted) since it was read: the
    /// decision was taken on a stale state — re-read and decide again.
    Stale,
    Io(std::io::Error),
}

/// K4: every held runtime's own incarnation number — an identity snapshot
/// is bound to the runtime it was read from, not only to its generation
/// (which starts at 0 for every runtime).
static RT_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// K4: the identity version a snapshot of the held shells was read at:
/// (runtime incarnation, identity generation).
pub(super) type ShellsVer = (u64, u64);

fn next_save_seq() -> u64 {
    SAVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A checkpoint-file write taken under the persist lock, run after it
/// (`Core::persist_run`). It carries the runtime incarnation and identity
/// generation of the file it snapshots: a successful run records that
/// identity as on disk (K3).
pub(super) struct SaveJob {
    tid: Uuid,
    fid: Uuid,
    file: PersistFile,
    seq: u64,
    ver: ShellsVer,
}

impl SaveJob {
    /// The runtime's checkpoint as it is now (under the persist lock).
    fn of(tid: Uuid, rt: &PersistRt) -> Self {
        SaveJob { tid, fid: rt.file_id, file: rt.file.clone(), seq: next_save_seq(), ver: (rt.epoch, rt.shells_gen) }
    }

    /// Write the checkpoint (outside every lock). Ok: this state, or a newer
    /// one, is on disk.
    fn write(&self) -> std::io::Result<()> {
        self.file.save_ordered(self.fid, self.seq)
    }
}

/// The `owner` of a `<sid>.remote.json` checkpoint (boot reaper).
pub(crate) fn remote_file_owner(path: &std::path::Path) -> Option<Uuid> {
    let f: PersistFile = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    f.owner
}

/// R13 (B6, Astra 11): the undelivered-keystrokes segment of a status note
/// (`nesthook::with_undelivered` composes it: `<reason> · <segment>`).
fn undelivered_part(note: &str) -> Option<&str> {
    note.split(" · ").find(|p| p.contains("typed during setup w"))
}

/// R13 (B6), pure: a status note's REASON — everything but its
/// undelivered-keystrokes segment.
pub(crate) fn note_reason(note: &str) -> String {
    note.split(" · ").filter(|p| !p.is_empty() && !p.contains("typed during setup w")).collect::<Vec<_>>().join(" · ")
}

/// R13 (B6), pure: `note` with its reason replaced by `reason` (empty:
/// none) — the undelivered-keystrokes segment it carries is KEPT. A later
/// status about something else never erases what was said about typing
/// that was dropped (R12: every `s.note = …` replaced the whole line, so the
/// notice vanished on the next status of any kind).
pub(crate) fn note_with_reason(note: &str, reason: &str) -> String {
    match (reason.is_empty(), undelivered_part(note)) {
        (_, None) => reason.to_string(),
        (true, Some(u)) => u.to_string(),
        (false, Some(u)) => format!("{reason} · {u}"),
    }
}

/// Set the reason of status `s` (see `note_with_reason`).
fn set_note(s: &mut crate::state::PersistStatus, reason: String) {
    s.note = note_with_reason(&s.note, &reason);
}

/// R13 (B6, Astra 11), pure: is `reason` a SPECIFIC account of why this
/// episode is not kept running — one a later GENERIC fallback status of
/// the same episode ("…did not attach", "…could not be started") must not
/// replace? (R12: the fallback's generic line overwrote the specific one,
/// so the tab said the less useful thing last.)
pub(crate) fn reason_is_specific(reason: &str) -> bool {
    reason == UNIDENTIFIED_SSH_NOTE || reason == AUTH_WITHHELD_NOTE || reason.starts_with("server: ")
}

/// Set a GENERIC fallback reason on `s` — unless the episode already says
/// something specific (`reason_is_specific`): one account per episode, the
/// specific one.
fn set_generic_note(s: &mut crate::state::PersistStatus, generic: String) {
    if !reason_is_specific(&note_reason(&s.note)) {
        set_note(s, generic);
    }
}

/// The typed-tab status a returning local prompt leaves: nothing of the
/// episode (host question, notes, held / elsewhere).
fn clear_typed_status(s: &mut crate::state::PersistStatus) {
    s.held = false;
    s.elsewhere = false;
    s.retry = false;
    s.ask_host.clear();
    s.ask_nonce = 0;
    s.orphans = 0;
    set_note(s, String::new());
}

/// May a typed reattach splice the tab journal from `cut`? Every command
/// the LOCAL tab started since must be a reconnect to THIS episode's host
/// (the opener replayed, or the user re-typing an ssh to the same host) or
/// Pulse's own hook injection. Anything else — a local command, or an ssh
/// to ANOTHER host, whose whole session would go with the splice — keeps
/// the journal. Commands started before `left_off` ran inside the held
/// session itself — the image re-sends them. `recs` = (start, cmd).
pub(crate) fn typed_range_clean<'a>(
    recs: impl IntoIterator<Item = (u64, &'a str)>,
    cut: u64,
    left_off: Option<u64>,
    host: &str,
) -> bool {
    let from = left_off.map_or(cut, |l| l.max(cut));
    recs.into_iter()
        .filter(|(off, _)| *off >= from)
        .all(|(_, cmd)| tracker::typed_ssh_argv(cmd).is_some_and(|(p, a)| host_key(&p, &a) == host) || bootstrap::is_nested_reader(cmd))
}

/// The splice prefix of a TYPED tab. Its screen at the cut is the local
/// session's (the pwsh prompt, the ssh line, its banner) as much as the
/// remote's, and the holder's image only knows the remote part: push that
/// screen into the history instead of erasing it (the Pulse ssh lane's
/// prefix). The image then repaints from a blank screen. Cost, when the
/// splice is taken: the remote rows that were on screen at the cut show
/// twice — at most one screen. (When no splice is allowed the bound is far
/// larger — see the no-splice branch of the typed attach.)
pub(crate) fn typed_splice_prefix(cut_alt: bool, rows: u16) -> Vec<u8> {
    let mut v = Vec::new();
    if cut_alt {
        v.extend_from_slice(b"\x1b[?1049l");
    }
    v.push(b'\r');
    v.extend(std::iter::repeat_n(b'\n', rows.max(1) as usize));
    v
}

fn file_path(id: Uuid) -> std::path::PathBuf {
    crate::state::journals_dir().join(format!("{id}.remote.json"))
}

impl PersistFile {
    pub fn load(id: Uuid) -> Self {
        // R16 (B2, Astra 5): a record this daemon deleted is gone, whatever
        // bytes a failed removal left on disk (see `delete`). Asked of the
        // `DELETED_IDS` leaf: a plain read never waits on (or holds) the
        // file's commit guard.
        if DELETED_IDS.lock().as_ref().is_some_and(|s| s.contains(&id)) {
            return Self::default();
        }
        std::fs::read(file_path(id))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// TEST ONLY (R14: production writes are sequenced, versioned or
    /// read-modify-write — `SaveJob`, `commit_if_current`, `update_now`,
    /// `update_ordered`, `save_checked`): a fixture's record.
    #[cfg(test)]
    pub fn save(&self, id: Uuid) {
        let _ = self.save_checked(id);
    }

    /// `save`, reporting whether the state reached the disk.
    ///
    /// R13 (B5, Neon 2 N12-4b): a direct save is the caller's state NOW, so
    /// its ORDER among this file's writes is taken INSIDE the file's own
    /// commit guard (`SAVED_SEQ` entry): newer than every write already
    /// committed. R12 minted it before taking the guard — a remote end that
    /// minted later but committed first (`update_ordered`, judged on the
    /// OLD record) made this save a silent `Ok` no-op, and a new
    /// incarnation launched with a secret no disk recorded. The DECISION's
    /// sequence (minted before the guard, as before) still decides against
    /// a delete: a save decided before the file was deleted never writes it
    /// back.
    pub fn save_checked(&self, id: Uuid) -> std::io::Result<()> {
        let decided = next_save_seq();
        #[cfg(test)]
        super::testpoint::hit_for("save-checked-decided", id);
        // R15 (Astra lock audit): a failed write's line is written after
        // the file's commit guard is released (`write_file` defers it).
        let _log = super::nesthook::LogDefer::new();
        let entry = saved_entry(id);
        let mut s = entry.lock();
        #[cfg(test)]
        super::testpoint::hit_for("checkpoint-write", id);
        // R16 (B2, Neon 1 F3, Neon 2 N15-2, Astra 5): a deleted record is
        // never written again, whenever the state was taken (terminal ids
        // are never reused). R15 refused only a state taken BEFORE the
        // delete (`decided < deleted`).
        if s.deleted > 0 {
            return Err(std::io::Error::other(format!("the checkpoint was deleted (state taken at {decided})")));
        }
        let seq = next_save_seq();
        self.write_file(id)?;
        s.persisted = s.persisted.max(seq);
        s.writes += 1;
        Ok(())
    }

    /// R14 (B3, Astra 6): the file as it is on disk NOW, with the version
    /// it was read at — read under the file's own commit guard, so no write
    /// is half-seen. A caller that decides on it commits with
    /// `commit_if_current`, which refuses when anything changed the file
    /// since (R13's `save_checked` wrote a plan's state loaded long before:
    /// a remote end committed meanwhile was overwritten, the ended session
    /// named live again with the newest sequence).
    ///
    /// R15 (B3, Astra 7): it tells apart a file this daemon DELETED, one it
    /// could not read (or parse), and genuine absence (Ok, the default — a
    /// first creation). R14 read `.ok()…unwrap_or_default()`: a transient
    /// read failure or a malformed file looked like a first creation and a
    /// new identity replaced a live holder's. With the launch authorization
    /// read in the same hold (`LaunchAuth`): a revocation is committed in
    /// the same guard hold as its write, so the record and the
    /// authorization are one state.
    pub(super) fn load_versioned(id: Uuid) -> Result<(Self, FileVer, LaunchAuth), LoadErr> {
        let entry = saved_entry(id);
        let s = entry.lock();
        #[cfg(test)]
        super::testpoint::hit_for("checkpoint-load", id);
        let auth = LaunchAuth { fid: id, rev: launch_rev(id) };
        // R16 (B2, Astra 5): the tombstone is consulted BEFORE any bytes are
        // accepted: a removal that failed (a sharing violation) leaves a
        // readable file that is still deleted. R15 asked it only on
        // `NotFound`.
        if s.deleted > 0 {
            return Err(LoadErr::Deleted);
        }
        let file = match std::fs::read(file_path(id)) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| LoadErr::Unreadable(format!("it does not parse: {e}")))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => PersistFile::default(),
            Err(e) => return Err(LoadErr::Unreadable(e.to_string())),
        };
        Ok((file, FileVer(s.writes), auth))
    }

    /// R15 (B3): was checkpoint `id` deleted by this daemon (its commit
    /// guard's tombstone)?
    fn deleted_here(id: Uuid) -> bool {
        saved_entry(id).lock().deleted > 0
    }

    /// R14 (B3, Astra 6): commit a decision taken on the state read at
    /// `ver` — only while the file is still at that version (no write, no
    /// delete since): judged and written in ONE hold of the file's commit
    /// guard. `write` false: the decision changed nothing — the version is
    /// still checked (the state it was taken on must still be the disk's),
    /// nothing is written. The write's sequence is minted inside the guard
    /// (newer than every write committed before it).
    pub(super) fn commit_if_current(&self, id: Uuid, ver: FileVer, write: bool) -> Result<(), CommitErr> {
        // R15 (Astra lock audit): a failed write's line is written after
        // the file's commit guard is released (`write_file` defers it).
        let _log = super::nesthook::LogDefer::new();
        let entry = saved_entry(id);
        let mut s = entry.lock();
        #[cfg(test)]
        super::testpoint::hit_for("checkpoint-commit", id);
        // R16 (B2): and a deleted record is never written again.
        if s.writes != ver.0 || s.deleted > 0 {
            return Err(CommitErr::Stale);
        }
        if !write {
            return Ok(());
        }
        let seq = next_save_seq();
        self.write_file(id).map_err(CommitErr::Io)?;
        s.persisted = s.persisted.max(seq);
        s.writes += 1;
        Ok(())
    }

    /// R14 (B3, Astra 6): a read-modify-write of one checkpoint file NOW:
    /// the disk's state is read inside the file's commit guard, `change`
    /// decides on it (false: nothing written), and the write — sequenced
    /// inside the guard, newer than every write committed before — happens
    /// in the same hold. For a caller whose change must apply to whatever
    /// the file holds when it commits, compared on identity (the Kill
    /// path's end of the incarnation it loaded: R13 saved its loaded copy
    /// whole, over whatever a successor wrote meanwhile). Ok(true): written.
    ///
    /// R15 (B2/B3): a record that is not on disk is not changed (never
    /// created by a change meant for it — a deleted terminal's checkpoint is
    /// not written back), and one that cannot be read is an error, never a
    /// default record overwritten with the change.
    pub(super) fn update_now(id: Uuid, change: impl FnOnce(&mut PersistFile) -> bool) -> std::io::Result<bool> {
        // R15 (Astra lock audit): a failed write's line is written after
        // the file's commit guard is released (`write_file` defers it).
        let _log = super::nesthook::LogDefer::new();
        let entry = saved_entry(id);
        let mut s = entry.lock();
        // R16 (B2): a deleted record is not changed (whatever a failed
        // removal left on disk).
        if s.deleted > 0 {
            return Ok(false);
        }
        let Some(mut f) = PersistFile::read_disk(id)? else { return Ok(false) };
        if !change(&mut f) {
            return Ok(false);
        }
        let seq = next_save_seq();
        f.write_file(id)?;
        s.persisted = s.persisted.max(seq);
        s.writes += 1;
        Ok(true)
    }

    /// R15 (B3): the record on disk — None: there is none (genuinely
    /// absent); an unreadable or malformed file is an error.
    fn read_disk(id: Uuid) -> std::io::Result<Option<PersistFile>> {
        match std::fs::read(file_path(id)) {
            Ok(b) => serde_json::from_slice(&b).map(Some).map_err(std::io::Error::other),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write this state unless a NEWER one (`seq`) is already on disk. The
    /// per-file sequence check and the write share the SAVED_SEQ leaf.
    ///
    /// K3: Ok means this state or a NEWER one is on disk. Only a write that
    /// SUCCEEDED advances the file's sequence: after a failed newer attempt
    /// an older save still writes (and says so). A save decided before the
    /// file was deleted writes nothing and is not a success.
    pub fn save_ordered(&self, id: Uuid, seq: u64) -> std::io::Result<()> {
        // R15 (Astra lock audit): a failed write's line is written after
        // the file's commit guard is released (`write_file` defers it).
        let _log = super::nesthook::LogDefer::new();
        let entry = saved_entry(id);
        let mut s = entry.lock();
        #[cfg(test)]
        super::testpoint::hit_for("checkpoint-write", id);
        // R16 (B2, Neon 1 F3, Neon 2 N15-2, Astra 5): never after a delete,
        // a job minted AFTER it included (a runtime still installed between
        // the terminal's `persist_end_remote` and its `persist_retire`).
        // R15 refused only `seq < deleted`.
        if s.deleted > 0 {
            return Err(std::io::Error::other(format!("the checkpoint was deleted (state taken at {seq})")));
        }
        if seq <= s.persisted {
            return Ok(());
        }
        self.write_file(id)?;
        s.persisted = seq;
        s.writes += 1;
        Ok(())
    }

    /// R12 (B1-4): read-compare-write one checkpoint file under its own
    /// per-file commit guard (the `SAVED_SEQ` entry every save of it takes),
    /// at save sequence `seq` — taken by the caller BEFORE its decision. A
    /// delete after it wins: nothing is read or written. Otherwise the file
    /// is read FROM DISK inside the guard, and `change` decides on that
    /// state (false: unchanged, nothing written).
    ///
    /// R14 (B3, Astra 6): a newer save on disk no longer skips the change
    /// by its sequence alone — `change` judges the record ON DISK by its
    /// identity (the remote end: the same remote id and instance, still a
    /// target), so a newer write of THAT SAME incarnation (a launch plan
    /// that committed its reattach of it after this end minted its
    /// sequence) is still ended; a successor's record never matches and is
    /// never touched. R13 skipped it: the plan's write left the killed
    /// session named live. The file's sequence never moves backwards
    /// (`max`): an in-flight save minted after `seq` still lands.
    pub(super) fn update_ordered(id: Uuid, seq: u64, change: impl FnOnce(&mut PersistFile) -> bool) -> std::io::Result<()> {
        // R15 (Astra lock audit): a failed write's line is written after
        // the file's commit guard is released (`write_file` defers it).
        let _log = super::nesthook::LogDefer::new();
        let entry = saved_entry(id);
        let mut s = entry.lock();
        // R16 (B2): never after a delete (R15: `seq < deleted` only).
        if s.deleted > 0 {
            return Ok(());
        }
        // R15 (B3): never a default record for an unreadable one; none on
        // disk: nothing to change.
        let Some(mut f) = PersistFile::read_disk(id)? else { return Ok(()) };
        if !change(&mut f) {
            return Ok(());
        }
        f.write_file(id)?;
        s.persisted = s.persisted.max(seq);
        s.writes += 1;
        Ok(())
    }

    fn write_file(&self, id: Uuid) -> std::io::Result<()> {
        let data = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        let path = file_path(id);
        // It holds the session secret: owner-only, and durable.
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(crate::state::journals_dir())?;
            super::privfile::write_durable(&path, &data, true)
        };
        let res = write();
        if let Err(e) = &res {
            // R15 (Astra lock audit): through the thread's deferral — every
            // caller holds the file's commit guard here and opened a scope
            // that writes the line after releasing it.
            super::nesthook::emit_log(log::Level::Error, format!("remote checkpoint save failed for {id}: {e}"));
        }
        res
    }

    /// R16 (B2, Neon 1 F3, Neon 2 N15-2, Astra 5): delete checkpoint `id`
    /// for good. Its tombstone (`Saved::deleted`) is set whether or not a
    /// file exists yet (a first launch's plan may be about to write one:
    /// its commit is refused), and from then on no write of the record
    /// lands and no read accepts its bytes. A removal that FAILED (a sharing
    /// violation: a backup or a scanner holds the file without delete
    /// sharing) is kept and retried (`delete_retry`); the boot reaper
    /// removes what a daemon exit left. R15 ignored the failure.
    pub fn delete(id: Uuid) {
        // (A failure's line is written after the guard is released.)
        let _log = super::nesthook::LogDefer::new();
        // L: the delete takes a sequence like a save, under the same leaf.
        let entry = saved_entry(id);
        let mut s = entry.lock();
        s.deleted = next_save_seq();
        s.writes += 1;
        DELETED_IDS.lock().get_or_insert_with(HashSet::new).insert(id);
        // R15 (B3, Astra 7): a plan that read the record before this holds
        // an authorization that ends here.
        revoke_launches(id);
        Self::remove_now(id);
    }

    /// TEST ONLY: a fixture's "no record on disk" — the file removed as R15's
    /// `delete` did, with NO tombstone (the id is reused by the test: a
    /// typed session id is the same for its tab and host). Production never
    /// reuses a deleted id; tests that delete for real call `delete`.
    #[cfg(test)]
    pub fn test_reset(id: Uuid) {
        let entry = saved_entry(id);
        let mut s = entry.lock();
        s.deleted = 0;
        s.writes += 1;
        if let Some(d) = DELETED_IDS.lock().as_mut() {
            d.remove(&id);
        }
        revoke_launches(id);
        let _ = std::fs::remove_file(file_path(id));
    }

    /// R16 (B2): remove deleted checkpoint `id`'s file (its guard held by
    /// the caller); a failure other than absence is kept for a retry.
    /// True: the file is gone.
    fn remove_now(id: Uuid) -> bool {
        #[cfg(test)]
        super::testpoint::hit_for("checkpoint-remove", id);
        match std::fs::remove_file(file_path(id)) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => {
                DELETE_RETRY.lock().get_or_insert_with(HashSet::new).insert(id);
                super::nesthook::emit_log(log::Level::Warn, format!("deleted remote checkpoint {id} could not be removed yet ({e}) — it is retried"));
                false
            }
        }
    }

    /// R16 (B2): retry the removals that failed (the shared upkeep, and
    /// tests). Each under its file's guard.
    pub(super) fn delete_retry() {
        let due: Vec<Uuid> = DELETE_RETRY.lock().as_ref().map(|s| s.iter().copied().collect()).unwrap_or_default();
        for id in due {
            let _log = super::nesthook::LogDefer::new();
            let entry = saved_entry(id);
            let _s = entry.lock();
            // Taken out first: a failure puts it back.
            if let Some(set) = DELETE_RETRY.lock().as_mut() {
                set.remove(&id);
            }
            if Self::remove_now(id) {
                super::nesthook::emit_log(log::Level::Info, format!("deleted remote checkpoint {id} removed (retried)"));
            }
        }
    }

    /// Every typed-session file a tab owns: (session id, file).
    pub fn typed_of(owner: Uuid) -> Vec<(Uuid, PersistFile)> {
        let Ok(rd) = std::fs::read_dir(crate::state::journals_dir()) else { return Vec::new() };
        rd.flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                let sid = Uuid::parse_str(n.strip_suffix(".remote.json")?).ok()?;
                let f = PersistFile::load(sid);
                (f.owner == Some(owner) && !f.typed_host.is_empty()).then_some((sid, f))
            })
            .collect()
    }

    pub fn secret_bytes(&self) -> Option<[u8; 32]> {
        pulse_hold::unhex(&self.secret).and_then(|v| v.try_into().ok())
    }

    pub fn since(&self) -> Option<String> {
        match (self.inst.is_empty(), self.mark) {
            (false, Some(m)) => Some(format!("{}:{m}", self.inst)),
            _ => None,
        }
    }
}

fn new_secret() -> [u8; 32] {
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let mut s = [0u8; 32];
    s[..16].copy_from_slice(a.as_bytes());
    s[16..].copy_from_slice(b.as_bytes());
    s
}

// ─────────────────────────── host delivery cache ───────────────────────────

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct HostEntry {
    arch: String,
    /// Full sha256 of the build last verified on the host.
    sha: String,
    ok_ms: u64,
    fail: String,
    fail_ms: u64,
    /// The failure needs the user (key auth, platform, permissions): retry
    /// rarely, not on every reconnect rung.
    sticky: bool,
    /// The side lane was refused for want of key auth: a typed ssh goes
    /// straight to the in-band upload.
    no_key_auth: bool,
    /// Phase 5: when the pipe lane last failed its handshake here (the tty
    /// lane is used until `PIPE_RETRY` has passed).
    pipe_fail_ms: u64,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct HostCache {
    hosts: HashMap<String, HostEntry>,
}

static HOSTS: Mutex<Option<HostCache>> = Mutex::new(None);

fn hosts_path() -> std::path::PathBuf {
    crate::state::data_dir().join("holder-hosts.json")
}

fn host_get(key: &str) -> Option<HostEntry> {
    let mut g = HOSTS.lock();
    let c = g.get_or_insert_with(|| {
        std::fs::read(hosts_path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    });
    c.hosts.get(key).cloned()
}

fn host_put(key: &str, f: impl FnOnce(&mut HostEntry)) {
    let mut g = HOSTS.lock();
    let c = g.get_or_insert_with(HostCache::default);
    f(c.hosts.entry(key.to_string()).or_default());
    if let Ok(data) = serde_json::to_vec(&*c) {
        if let Err(e) = super::privfile::write_durable(&hosts_path(), &data, false) {
            log::warn!("holder host cache not saved: {e}");
        }
    }
}

/// The identity of "the same host, reached the same way": the ssh program
/// and the terminal's persisted args (flags + destination).
pub(crate) fn host_key(program: &str, args: &[String]) -> String {
    let mut k = program.to_ascii_lowercase();
    for a in args {
        k.push('\u{1f}');
        k.push_str(a);
    }
    k
}

const FAIL_RETRY: u64 = 10 * 60 * 1000;
const STICKY_RETRY: u64 = 60 * 60 * 1000;

fn recently_failed(e: &HostEntry, now: u64) -> bool {
    e.fail_ms > 0 && e.fail_ms >= e.ok_ms && now.saturating_sub(e.fail_ms) < if e.sticky { STICKY_RETRY } else { FAIL_RETRY }
}

// ─────────────────────────── the side lane ───────────────────────────

/// `sh -c '<body>'` for the remote login shell (any family): the body must
/// be free of single quotes, backslashes and `!` (the bootstrap contract).
pub(crate) fn sh_c(body: &str) -> String {
    debug_assert!(
        !body.contains('\'') && !body.contains('!') && !body.contains('\\'),
        "side-lane body must survive any login shell's quoting"
    );
    format!("sh -c '{body}'")
}

/// The side-lane argv: ours first (ssh takes the FIRST occurrence of an
/// option, so BatchMode can never be overridden into a password prompt and
/// no tty can be forced onto the binary stream), the user's flags verbatim,
/// `-T` after them (last tty flag wins), destination, command.
/// The pipe lane's argv: the program's own prefix (`/c wrapper.cmd` for an
/// ssh that resolves to a .cmd/.bat — exactly as the tty lane runs it),
/// then BatchMode/no-tty (ours must win), the user's own flags, our
/// keepalives LAST (the user's win, exactly as on the tty lane's
/// `synth_ssh_args`: ssh is first-occurrence-wins).
pub(crate) fn pipe_args(prefix: &[String], meta_args: &[String], remote: &str) -> Vec<String> {
    let Some((dest, flags)) = meta_args.split_last() else {
        return Vec::new();
    };
    let mut out: Vec<String> = prefix.to_vec();
    out.extend(
        ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "RequestTTY=no"]
            .iter()
            .map(|s| s.to_string()),
    );
    out.extend(flags.iter().cloned());
    for s in ["-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=4", "-T"] {
        out.push(s.to_string());
    }
    out.push(dest.clone());
    out.push(remote.to_string());
    out
}

/// The flush tick's durability verdict (pure): bytes up to `upto` are on
/// disk only if the fsync succeeded AND no splice/compaction rewrote the
/// file in between (a rewrite starts its own durability story).
pub(crate) fn durable_watermark(sync_ok: bool, rev_then: u64, rev_now: u64, upto: u64) -> Option<u64> {
    (sync_ok && rev_then == rev_now).then_some(upto)
}

pub(crate) fn side_args(meta_args: &[String], remote: &str) -> Vec<String> {
    let Some((dest, flags)) = meta_args.split_last() else {
        return Vec::new();
    };
    let mut out: Vec<String> = [
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "RequestTTY=no",
        "-o",
        "ServerAliveInterval=10",
        "-o",
        "ServerAliveCountMax=2",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    out.extend(flags.iter().cloned());
    out.push("-T".into());
    out.push(dest.clone());
    out.push(remote.to_string());
    out
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DeliverErr {
    /// Needs the user: an untrusted host key, an unsupported platform, an
    /// unsafe `~/.pulse`, noexec home.
    Sticky(String),
    /// BatchMode refused (a password or 2FA host): sticky for the side
    /// lane; a typed ssh can still be set up in-band (Phase 2).
    NoKeyAuth(String),
    /// Transient (unreachable, timeout): retried soon.
    Transient(String),
}

impl DeliverErr {
    fn text(&self) -> &str {
        match self {
            DeliverErr::Sticky(s) | DeliverErr::NoKeyAuth(s) | DeliverErr::Transient(s) => s,
        }
    }
}

fn classify_side_failure(out: &std::process::Output) -> DeliverErr {
    let err = String::from_utf8_lossy(&out.stderr);
    match crate::ssh_transport::classify_conn(&err) {
        crate::ssh_transport::ConnErr::Auth => DeliverErr::NoKeyAuth(
            "this host needs a password or 2FA; a Pulse ssh terminal needs key-based ssh to stay running".into(),
        ),
        crate::ssh_transport::ConnErr::HostKeyUntrusted => {
            DeliverErr::Transient("the host key is not trusted yet (connect once interactively)".into())
        }
        crate::ssh_transport::ConnErr::Timeout | crate::ssh_transport::ConnErr::Refused | crate::ssh_transport::ConnErr::Dns => {
            DeliverErr::Transient("the host is unreachable right now".into())
        }
        other => DeliverErr::Transient(format!("{other:?}")),
    }
}

/// The side lane's run of an already-present holder (`self-check`): trust
/// and hash checked in the SAME command, right before the run.
pub(crate) fn have_check_body(h12: &str, sha: &str) -> String {
    format!(
        "{}{}h=\"$__PH/.pulse/rt/{h12}/pulse-hold\"; [ -x \"$h\" ] && __phok \"$h\" && [ \"$(__psha \"$h\")\" = {sha} ] || {{ echo FAIL untrusted; exit 9; }}; \
         exec \"$h\" self-check {sha}",
        bootstrap::SH_TRUST,
        bootstrap::SH_SHA256,
    )
}

/// The side lane's upload: into a directory verified ours and private all
/// the way up (home included), to a temp file created exclusively there;
/// hash-checked with the host's own tool BEFORE it is ever executed; only
/// then self-checked and renamed into place (R11, A1: by itself —
/// `pulse-hold publish`, under the publish lock gc honours). Stdin = the
/// binary.
pub(crate) fn upload_body(h12: &str, sha: &str) -> String {
    format!(
        "{trust}{sha_fn}umask 077; __phome || {{ echo FAIL unsafe-home; exit 9; }}; d=\"$__PH/.pulse/rt/{h12}\"; mkdir -p \"$d\" || exit 9; \
         __ppt \"$__PH/.pulse\" && __ppt \"$__PH/.pulse/rt\" && __ppt \"$d\" || {{ echo FAIL unsafe-dir; exit 9; }}; \
         t=$(mktemp \"$d/.up.XXXXXX\") || exit 9; \
         cat > \"$t\" && [ \"$(__psha \"$t\")\" = {sha} ] || {{ rm -f \"$t\"; echo FAIL sha-mismatch; exit 8; }}; \
         chmod 700 \"$t\" && \"$t\" self-check {sha} && \"$t\" publish \"$d\"; r=$?; rm -f \"$t\"; exit $r",
        trust = bootstrap::SH_TRUST,
        sha_fn = bootstrap::SH_SHA256,
    )
}

/// The side lane's presence probe: the platform, which of `builds` (h12,
/// sha) are present and trusted, and whether a sha256 tool exists.
pub(crate) fn probe_body_for(builds: &[(String, String)]) -> String {
    let checks: Vec<String> = builds
        .iter()
        .map(|(h12, sha)| format!("h=\"$__PH/.pulse/rt/{h12}/pulse-hold\"; [ -x \"$h\" ] && __phok \"$h\" && [ \"$(__psha \"$h\")\" = {sha} ] && echo HAVE {h12}"))
        .collect();
    format!(
        "{}{}uname -sm; {}; __psha /dev/null | grep -q . && echo SHATOOL; true",
        bootstrap::SH_TRUST,
        bootstrap::SH_SHA256,
        checks.join("; ")
    )
}

/// Probe + (if needed) upload. Ok = the arch and the full sha now verified
/// on the host.
pub(crate) fn deliver(program: &str, meta_args: &[String]) -> Result<HolderBin, DeliverErr> {
    // "Present" means: the path is ours and private all the way down AND
    // the bytes hash to the build — checked by the host's own sha256 tool,
    // never by running the binary we are not sure of yet.
    let probe_body = probe_body_for(&bins().iter().filter(|b| !b.sha.is_empty()).map(|b| (b.h12().to_string(), b.sha.to_string())).collect::<Vec<_>>());
    let out = crate::ssh_transport::run_hidden(program, &side_args(meta_args, &sh_c(&probe_body)), None, Duration::from_secs(25))
        .map_err(|e| DeliverErr::Transient(format!("ssh: {e}")))?;
    if !out.status.success() {
        return Err(classify_side_failure(&out));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let uname = lines.next().unwrap_or("").trim().to_string();
    let mut it = uname.split_whitespace();
    let (os, machine) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    if os != "Linux" {
        return Err(DeliverErr::Sticky(format!("{uname:?} is not supported yet (Linux x86_64/aarch64)")));
    }
    let Some(bin) = bin_for_machine(machine) else {
        return Err(DeliverErr::Sticky(format!("{uname:?} is not supported yet (Linux x86_64/aarch64)")));
    };
    if !text.lines().any(|l| l.trim() == "SHATOOL") {
        return Err(DeliverErr::Sticky(
            "the host has no sha256 tool (sha256sum, shasum or openssl) to verify the holder with".into(),
        ));
    }
    if text.lines().any(|l| l.trim() == format!("HAVE {}", bin.h12())) {
        // Present, private and hash-verified: now it may run, to prove the
        // home is not noexec and ~/.pulse is usable. This is a SEPARATE
        // connection: trust and hash are checked again in it, right
        // before the run (another account must not get a window between
        // the probe and the exec).
        let body = have_check_body(bin.h12(), bin.sha);
        let out = crate::ssh_transport::run_hidden(program, &side_args(meta_args, &sh_c(&body)), None, Duration::from_secs(25))
            .map_err(|e| DeliverErr::Transient(format!("ssh: {e}")))?;
        if out.status.success() && String::from_utf8_lossy(&out.stdout).starts_with("ok ") {
            return Ok(bin);
        }
    }
    // Upload into a directory verified ours and private, to a temp file
    // created exclusively there; hash-check it with the host's own tool
    // BEFORE it is ever executed; only then self-check and rename.
    let body = upload_body(bin.h12(), bin.sha);
    let mut args = side_args(meta_args, &sh_c(&body));
    args.insert(0, "Compression=yes".into());
    args.insert(0, "-o".into());
    let out = crate::ssh_transport::run_hidden(program, &args, Some(bin.bytes.to_vec()), Duration::from_secs(120))
        .map_err(|e| DeliverErr::Transient(format!("ssh: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if out.status.success() && stdout.starts_with("ok ") {
        return Ok(bin);
    }
    if out.status.code() == Some(255) {
        return Err(classify_side_failure(&out));
    }
    // The host ran our command and said no: a self-check failure is never
    // transient (noexec home, unsafe ~/.pulse, a corrupted transfer is
    // retried on the next sticky window).
    let why = stdout
        .lines()
        .find(|l| l.starts_with("FAIL"))
        .map(|l| l.trim_start_matches("FAIL ").to_string())
        .unwrap_or_else(|| {
            let e = String::from_utf8_lossy(&out.stderr);
            e.lines().next().unwrap_or("upload failed").to_string()
        });
    Err(DeliverErr::Sticky(format!("the holder could not be installed in ~/.pulse ({why})")))
}

/// Why a remote kill did not (provably) end the session.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum KillErr {
    /// The host refused BatchMode (password/2FA): never retried on a timer
    /// (that is how fail2ban bans an IP) — it waits for the next real
    /// interactive connection to that host.
    NoKeyAuth,
    /// No holder build is known for the host: nothing to run there.
    NoHolder,
    /// Anything else — unreachable, timed out, a non-zero exit, no
    /// positive answer: the session may well be alive. Kept queued.
    Failed(String),
    /// R14 (B2, Astra 5): an instance-qualified kill found ANOTHER holder
    /// instance under the id (a replacement): nothing was ended — proof the
    /// expected one no longer runs there; the successor was left alone.
    Replaced(String),
    /// R15 (B1, Astra 5): no holder build on the host advertises the
    /// instance-qualified kill (`KILL_INST_CAP`): nothing was sent to any
    /// holder — an older build would have ignored `--inst`.
    OldBuild,
}

impl KillErr {
    fn text(&self) -> String {
        match self {
            KillErr::NoKeyAuth => "the host needs a password".into(),
            KillErr::NoHolder => "no holder build known for the host".into(),
            KillErr::OldBuild => "the host's session holder is an older build that cannot end one specific session — nothing was ended (it is updated on the next connection)".into(),
            KillErr::Failed(s) => s.clone(),
            KillErr::Replaced(inst) => format!("a newer session (instance {inst}) runs under that id now — nothing was ended"),
        }
    }
}

/// R14 (B2, Astra 5): what an acknowledged kill ended.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum KillAck {
    /// The holder ended the session — the instance it reported ending
    /// (None: an older holder build that does not report it).
    Ended(Option<String>),
    /// Verified: no session runs under the id (nor, then, any instance).
    Absent,
}

/// R14 (B2): a holder instance the side lane may name (`engine.inst()`:
/// 1–64 hex digits); anything else is no usable expectation.
fn kill_inst_ok(inst: &str) -> bool {
    (1..=64).contains(&inst.len()) && inst.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The verdict of a kill run (pure): success needs exit 0 AND one of the
/// holder's positive answers for exactly this id.
pub(crate) fn kill_verdict(code: Option<i32>, stdout: &str, id: Uuid) -> Result<(), KillErr> {
    kill_verdict_for(code, stdout, id, None).map(|_| ())
}

/// R14 (B2, Astra 5), pure: the verdict of a kill run that EXPECTED holder
/// instance `expect` (None: unqualified). The holder's answers (agreed with
/// r14-a): `ended <id> <inst>` then `killed <id>` (exit 0) — the instance it
/// actually ended; `replaced <id> <actual>` (exit 5) — another instance runs
/// under the id, nothing ended; `absent <id>` (exit 0); `error …`.
/// Qualified, success needs the holder's own word that it ended EXACTLY
/// `expect` — a bare `killed` (a build that ignored `--inst`) leaves which
/// instance ended unverified: no success.
pub(crate) fn kill_verdict_for(code: Option<i32>, stdout: &str, id: Uuid, expect: Option<&str>) -> Result<KillAck, KillErr> {
    let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
    let word = |verb: &str| {
        let pre = format!("{verb} {id} ");
        lines.iter().find_map(|l| l.strip_prefix(pre.as_str()).map(|r| r.trim().to_string()))
    };
    if code == Some(5) {
        if let Some(actual) = word("replaced").filter(|a| !a.is_empty()) {
            return Err(KillErr::Replaced(actual));
        }
    }
    // R15 integration (A5 x B1): the holder this build re-execs into (the
    // session's own, another build) lacks the instance check — it answered
    // `unsupported <id> <inst> (…)`, exit `KILL_UNSUPPORTED_RC`, and handed
    // nothing over: an older build, exactly as the side lane's `noqual`.
    // Nothing ended; the kill stays queued and backs off. (`error <id>: …`,
    // exit 3 — "a holder may be starting under this id" among them — stays
    // `Failed`: uncertain, kept queued, never an absence.)
    if code == Some(KILL_UNSUPPORTED_RC) && word("unsupported").is_some() {
        return Err(KillErr::OldBuild);
    }
    let killed = lines.iter().any(|l| *l == format!("killed {id}"));
    let absent = lines.iter().any(|l| *l == format!("absent {id}"));
    let ended = word("ended").filter(|e| !e.is_empty());
    match code {
        Some(0) if absent => Ok(KillAck::Absent),
        Some(0) if killed => match expect {
            None => Ok(KillAck::Ended(ended)),
            Some(e) if ended.as_deref() == Some(e) => Ok(KillAck::Ended(ended)),
            Some(e) => Err(KillErr::Failed(format!(
                "the holder did not confirm which session it ended (expected instance {e}, it said {})",
                ended.as_deref().unwrap_or("nothing")
            ))),
        },
        _ => {
            let why = lines.iter().find(|l| l.starts_with("error")).copied().unwrap_or("no positive answer");
            Err(KillErr::Failed(format!("exit {code:?}: {why}")))
        }
    }
}

/// R15 (B1, Astra 5; the contract with section A): the capability word a
/// holder build's `version` line carries when its `kill` honours `--inst`
/// (compares the expected instance in the step that ends the session, and
/// never hands a qualified kill to a build that would not). A qualified kill
/// is executed only by a build that ADVERTISES it — checked in the same
/// shell command, right before the exec. An older build, which would ignore
/// `--inst` and end whatever runs under the id, is never handed the kill:
/// nothing is ended, the side lane says `noqual`.
pub(crate) const KILL_INST_CAP: &str = "kill-inst";

/// What the side lane prints (exit `KILL_NOQUAL_RC`) when a known holder
/// build is there but none advertises `KILL_INST_CAP`: nothing was sent to
/// any holder.
pub(crate) const KILL_NOQUAL: &str = "noqual";
const KILL_NOQUAL_RC: i32 = 9;

/// R15 integration (the contract with section A, `ctl::KILL_UNSUPPORTED_RC`):
/// the holder's exit when a qualified kill met a session of another build
/// that does not advertise `KILL_INST_CAP` (its `unsupported` answer).
pub(crate) const KILL_UNSUPPORTED_RC: i32 = 7;

/// The side lane's UNQUALIFIED kill body (None: no usable build) — kept
/// for the probes' own fixtures only: no daemon path sends it (R15, B1:
/// every kill Pulse sends names the instance it is for).
pub(crate) fn kill_body(id: Uuid, hashes: &[String]) -> Option<String> {
    let tries: Vec<String> = usable_builds(hashes)
        .map(|h| format!("h=\"$__PH/.pulse/rt/{h}/pulse-hold\"; [ -x \"$h\" ] && __phok \"$h\" && \"$h\" version >/dev/null 2>&1 && exec \"$h\" kill --id {id}"))
        .collect();
    (!tries.is_empty()).then(|| format!("{}{}; echo nohold; exit 7", bootstrap::SH_TRUST, tries.join("; ")))
}

fn usable_builds(hashes: &[String]) -> impl Iterator<Item = &String> {
    hashes.iter().filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// R14 (B2, Astra 5): the kill body, qualified with the holder instance it
/// is FOR (`--inst`, compared by the receiving holder in the step that
/// would end it). An instance that is not a holder's (`kill_inst_ok`) is
/// never sent: None (no usable body).
///
/// R15 (B1, Astra 5): and only a build whose `version` advertises
/// `KILL_INST_CAP` is handed it (checked right before its exec). R14 checked
/// only that `version` ran: an older build ignored `--inst` and ended
/// whatever ran under the id before Pulse could reject its bare `killed`.
pub(crate) fn kill_body_for(id: Uuid, hashes: &[String], inst: &str) -> Option<String> {
    if !kill_inst_ok(inst) {
        return None;
    }
    let tries: Vec<String> = usable_builds(hashes)
        .map(|h| {
            format!(
                "h=\"$__PH/.pulse/rt/{h}/pulse-hold\"; [ -x \"$h\" ] && __phok \"$h\" && __pv=$(\"$h\" version 2>/dev/null) && if {SH_CAP_FN} \"$__pv\" {KILL_INST_CAP}; then exec \"$h\" kill --id {id} --inst {inst}; else __pnq=1; fi"
            )
        })
        .collect();
    (!tries.is_empty()).then(|| {
        format!(
            "{}{SH_HAS_CAP}; __pnq=; {}; [ -n \"$__pnq\" ] && {{ echo {KILL_NOQUAL}; exit {KILL_NOQUAL_RC}; }}; echo nohold; exit 7",
            bootstrap::SH_TRUST,
            tries.join("; ")
        )
    })
}

/// R16 (B5, Astra 7b): the shell function the kill body defines and asks.
pub(crate) const SH_CAP_FN: &str = "__phcap";

/// R16 (B5, Astra 7b): ONE capability grammar at both ends of the
/// compatibility boundary — exactly the holder's `ctl::version_caps`: the
/// FIRST line of `version`'s output, split on whitespace, every whole word
/// after the first `caps` word is a capability. `__phcap "$out" word`
/// succeeds only when `word` is one of them. Pure pattern matching — the
/// first line cut at the first newline (made by `echo`, never a literal),
/// everything up to the first whitespace-delimited `caps` removed, the
/// word matched QUOTED between `[[:space:]]` (space, tab, CR, VT, FF): no
/// word splitting, no IFS, no glob expansion, no external command — and
/// no `'`, `!` or `\` (the side lane's `sh_c` quoting). R15 matched
/// `*"kill-inst"*` anywhere in the output: a near-name (`kill-inst2`), a
/// word before `caps` or a diagnostic carrying the text passed.
pub(crate) const SH_HAS_CAP: &str = "__phcap() { __pcn=$(echo; echo .); __pcn=${__pcn%.}; __pcl=${1%%\"$__pcn\"*}; __pcl=\" $__pcl \"; \
case $__pcl in *[[:space:]]caps[[:space:]]*) ;; *) return 1;; esac; __pcl=\" ${__pcl#*[[:space:]]caps[[:space:]]} \"; \
case $__pcl in *[[:space:]]\"$2\"[[:space:]]*) return 0;; esac; return 1; }";

/// R16 (B5, Astra 7b), pure: the same grammar in Rust (`pulse_hold`'s
/// `ctl::version_caps`, which is unix-only): does `version` output `out`
/// advertise capability `cap`? (The tests' host stand-ins answer with it.)
#[cfg(test)]
pub(crate) fn version_has_cap(out: &str, cap: &str) -> bool {
    out.lines().next().unwrap_or("").split_whitespace().skip_while(|w| *w != "caps").skip(1).any(|w| w == cap)
}

/// End a session over the side lane (closes its PTY: everything on it is
/// hung up, root processes included) — EXACTLY holder instance `expect`
/// (see `kill_verdict_for`). Ok = the holder ended that instance, or its
/// absence was verified on the host — nothing less.
pub(crate) fn remote_kill_for(program: &str, meta_args: &[String], id: Uuid, hashes: &[String], expect: &str) -> Result<KillAck, KillErr> {
    let Some(body) = kill_body_for(id, hashes, expect) else {
        return Err(if kill_inst_ok(expect) { KillErr::NoHolder } else { KillErr::Failed(format!("{expect:?} is no holder instance")) });
    };
    let out = side_run(program, meta_args, &body).map_err(|e| KillErr::Failed(e.to_string()))?;
    if out.status.code() == Some(255) {
        return Err(match classify_side_failure(&out) {
            DeliverErr::NoKeyAuth(_) => KillErr::NoKeyAuth,
            e => KillErr::Failed(e.text().to_string()),
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if out.status.code() == Some(KILL_NOQUAL_RC) && stdout.lines().any(|l| l.trim() == KILL_NOQUAL) {
        return Err(KillErr::OldBuild);
    }
    kill_verdict_for(out.status.code(), &stdout, id, Some(expect))
}

/// R15 (B1, Astra 5, Neon 2 R14-2): what a fresh `pulse-hold ls` says runs
/// under one session id — the ONLY ground for a kill whose instance no
/// selection and no record names.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Listed {
    /// Listed, running this holder instance.
    Inst(String),
    /// A COMPLETE listing does not list it (or lists it stale): nothing
    /// runs under the id — settled without sending any kill.
    Absent,
    /// The listing is incomplete or could not be read, or it lists the id
    /// without a usable instance (unknown liveness): fail closed.
    Unknown(String),
}

/// R15 (B1), pure: `sid` in the holder's listing `lines`.
///
/// R16 (B4, Astra 6; the contract with section A): the WHOLE listing is
/// validated FIRST — an `incomplete` record, a session whose liveness is
/// unknown (a lock-only, being-created id included: `{"id":…,"unknown":
/// true}`) or an unreadable line fails closed, whatever the id's own line
/// says. R15 returned a matching instance before asking, so a listing that
/// held the target beside an `incomplete` record authorized a kill.
pub(crate) fn listed_sid(lines: &[String], sid: Uuid) -> Listed {
    if let Some(why) = listing_incomplete(lines) {
        return Listed::Unknown(format!("the host's session list is incomplete ({why})"));
    }
    for l in lines {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
        if v["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) != Some(sid) || v["stale"].as_bool() == Some(true) {
            continue;
        }
        return match v["inst"].as_str().filter(|i| kill_inst_ok(i)) {
            Some(i) if v["unknown"].as_bool() != Some(true) => Listed::Inst(i.to_string()),
            _ => Listed::Unknown("the host lists that session without saying which holder instance runs it".into()),
        };
    }
    Listed::Absent
}

/// R15 (B1): `sid`'s holder instance as the host lists it NOW.
fn listed_now(program: &str, args: &[String], hashes: &[String], sid: Uuid) -> Listed {
    match remote_ls(program, args, hashes) {
        Ok(lines) => listed_sid(&lines, sid),
        Err(e) => Listed::Unknown(e),
    }
}

/// One side-lane command (`body`, run by `sh -c` on the host) — the kill
/// and the listing. TEST ONLY: a host that has a stand-in installed
/// (`test_side_lane`) answers through it instead of ssh — the host side of
/// the holder's contract; nothing reaches a network.
fn side_run(program: &str, meta_args: &[String], body: &str) -> std::io::Result<std::process::Output> {
    #[cfg(test)]
    if let Some(out) = test_side_lane_run(meta_args, body) {
        return Ok(out);
    }
    crate::ssh_transport::run_hidden(program, &side_args(meta_args, &sh_c(body)), None, Duration::from_secs(25))
}

/// TEST ONLY: a side-lane stand-in per ssh destination: (body) → (exit
/// code, stdout).
#[cfg(test)]
type SideLane = Box<dyn FnMut(&str) -> (i32, String) + Send>;
#[cfg(test)]
static TEST_SIDE_LANE: Mutex<Option<HashMap<String, SideLane>>> = Mutex::new(None);

/// TEST ONLY: answer side-lane commands for destination `dest` with `f`.
#[cfg(test)]
pub(super) fn test_side_lane(dest: &str, f: impl FnMut(&str) -> (i32, String) + Send + 'static) {
    TEST_SIDE_LANE.lock().get_or_insert_with(HashMap::new).insert(dest.to_string(), Box::new(f));
}

#[cfg(test)]
fn test_side_lane_run(meta_args: &[String], body: &str) -> Option<std::process::Output> {
    use std::os::windows::process::ExitStatusExt;
    let dest = crate::state::ssh_destination(meta_args)?.to_string();
    // Taken out while it runs (a stand-in may block on a barrier).
    let mut f = TEST_SIDE_LANE.lock().as_mut()?.remove(&dest)?;
    let (code, stdout) = f(body);
    TEST_SIDE_LANE.lock().get_or_insert_with(HashMap::new).insert(dest, f);
    Some(std::process::Output { status: std::process::ExitStatus::from_raw(code as u32), stdout: stdout.into_bytes(), stderr: Vec::new() })
}

/// Phase 3: `pulse-hold ls` on the host — one JSON object per session.
pub(crate) fn remote_ls(program: &str, meta_args: &[String], hashes: &[String]) -> Result<Vec<String>, String> {
    // (Lines as the holder printed them; `listing_complete` reads its
    // `incomplete` record.)
    let Some(body) = ls_body(hashes) else {
        return Err("no holder build known for this host yet".into());
    };
    let out = side_run(program, meta_args, &body).map_err(|e| e.to_string())?;
    if out.status.code() == Some(255) {
        return Err(classify_side_failure(&out).text().to_string());
    }
    if !out.status.success() {
        // A timeout (the watchdog's TerminateProcess) or any failure is an
        // error, never an empty list.
        return Err(format!("ls failed (exit {:?})", out.status.code()));
    }
    ls_lines(&String::from_utf8_lossy(&out.stdout))
}

/// The line the side lane prints right before it execs the holder's `ls`.
/// A plain shell word (found by the probes: `echo #pulse-ls` printed an
/// EMPTY line — `#` starts a comment — so no listing ever "started").
pub(crate) const LS_MARK: &str = "PULSE-LS-BEGIN";

/// The side lane's `ls` body (None: no usable build).
pub(crate) fn ls_body(hashes: &[String]) -> Option<String> {
    let tries: Vec<String> = hashes
        .iter()
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|h| ls_try(h))
        .collect();
    (!tries.is_empty()).then(|| format!("{}{}; echo NOHOLD", bootstrap::SH_TRUST, tries.join("; ")))
}

/// One build's attempt in the side lane's `ls` body: trusted and runnable,
/// then the marker, then the holder's own listing.
pub(crate) fn ls_try(h: &str) -> String {
    format!("h=\"$__PH/.pulse/rt/{h}/pulse-hold\"; [ -x \"$h\" ] && __phok \"$h\" && \"$h\" version >/dev/null 2>&1 && {{ echo {LS_MARK}; exec \"$h\" ls; }}")
}

/// M6 (pure): the holder's listing in the side lane's stdout — EVERY
/// non-empty line after [`LS_MARK`] (whatever a login script printed
/// before it is not the listing). No marker: the listing never started —
/// an error, never an empty list. Lines are kept as printed: one that is
/// not a session record makes the listing incomplete
/// ([`listing_incomplete`]), it is never filtered away.
pub(crate) fn ls_lines(text: &str) -> Result<Vec<String>, String> {
    let mut lines = text.lines().map(str::trim);
    if !lines.any(|l| l == LS_MARK) {
        if text.lines().any(|l| l.trim() == "NOHOLD") {
            // No known holder build answered: that says nothing about which
            // sessions run there (G9) — an error, never an empty list.
            return Err("no holder build Pulse knows is installed on the host".into());
        }
        return Err("the host's session list never started".into());
    }
    Ok(lines.filter(|l| !l.is_empty()).map(str::to_string).collect())
}

/// J11 (pure): did the holder enumerate EVERY session (no `incomplete`
/// record, no session whose liveness was unknown)? Only a complete listing
/// may prune anything.
pub(crate) fn listing_complete(lines: &[String]) -> bool {
    listing_incomplete(lines).is_none()
}

/// K10: why a listing is NOT complete (None: complete). Fails closed: the
/// holder's `incomplete` record, a session whose liveness is unknown, and
/// any line that is not a JSON object (truncated, garbled) all make it
/// incomplete — never "no sessions".
pub(crate) fn listing_incomplete(lines: &[String]) -> Option<String> {
    let mut why = Vec::new();
    for l in lines {
        match serde_json::from_str::<serde_json::Value>(l) {
            Ok(v) if v.is_object() => {
                if let Some(w) = v.get("incomplete") {
                    why.push(w.as_str().map(str::to_string).unwrap_or_else(|| w.to_string()));
                } else if v["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()).is_none() {
                    // M6: every record names a usable session — one that
                    // does not is not a session the listing accounted for.
                    why.push("a record without a usable session id".into());
                } else if v["unknown"].as_bool() == Some(true) {
                    why.push(format!("session {} could not be checked", v["id"].as_str().unwrap_or("?")));
                }
            }
            _ => why.push("a line of the listing could not be read".into()),
        }
    }
    (!why.is_empty()).then(|| why.join("; "))
}

/// K10: an orphan scan is done for this run only on a COMPLETE listing —
/// a failed or incomplete one is looked at again by the next attach.
pub(crate) fn orphan_scan_settled<E>(listing: &Result<RemoteListing, E>) -> bool {
    listing.as_ref().is_ok_and(|l| l.incomplete.is_empty())
}

/// A host's session list as Pulse read it. `incomplete` non-empty: the
/// enumeration (or a liveness check) failed — what is listed is not all.
pub(crate) struct RemoteListing {
    pub host: String,
    pub list: Vec<crate::protocol::CtlRemoteSession>,
    pub incomplete: String,
}

/// Phase 3: one host listing (`lines` as [`ls_lines`] read them) → the
/// dialog's sessions, the kept secrets pruned ONLY on a complete listing
/// (never young ones — a launch in flight — nor ones a local checkpoint
/// names), and why it is incomplete. K10: the caller is TOLD (the dialog
/// says so; the orphan scan looks again) — never a successful "nothing
/// there".
pub(crate) fn remote_listing(
    host: String,
    key: &str,
    lines: &[String],
    local: &HashMap<Uuid, Uuid>,
    not_queued: impl Fn(Uuid) -> bool,
    now: u64,
) -> RemoteListing {
    let list = classify_sessions(lines, local, |sid| not_queued(sid) && vault_secret(sid, key).is_some());
    let named: HashSet<Uuid> = local.keys().copied().collect();
    let incomplete = listing_incomplete(lines);
    vault_after_listing(key, lines, &list, &named, now);
    RemoteListing { host, list, incomplete: incomplete.unwrap_or_default() }
}

/// Phase 3 (pure): classify `ls` lines against the local terminals.
/// `local` maps every session id Pulse owns — a Pulse ssh terminal's own
/// id, and each typed session's id — to the terminal that owns it. A
/// `stale` line (a dead sidecar) is not a session.
pub(crate) fn classify_sessions(
    lines: &[String],
    local: &HashMap<Uuid, Uuid>,
    adoptable: impl Fn(Uuid) -> bool,
) -> Vec<crate::protocol::CtlRemoteSession> {
    lines
        .iter()
        .filter_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            if v["stale"].as_bool() == Some(true) || v["unknown"].as_bool() == Some(true) || v.get("incomplete").is_some() {
                return None;
            }
            let session = v["id"].as_str()?.to_string();
            // M6: a record without a usable session id is no session (and
            // makes the listing incomplete — `listing_incomplete`).
            let sid = Uuid::parse_str(&session).ok()?;
            let owner = local.get(&sid).copied();
            Some(crate::protocol::CtlRemoteSession {
                adoptable: owner.is_none() && adoptable(sid),
                orphan: owner.is_none(),
                owner,
                attached: v["attached"].as_bool().unwrap_or(false),
                detached_s: v["detached_s"].as_u64(),
                idle_prompt: v["fg_shell"].as_bool().unwrap_or(false),
                raw: l.clone(),
                session,
            })
        })
        .collect()
}

// ─────────────────────────── runtime state ───────────────────────────

/// Where a holder verb sits in the stream: the absolute journal offset just
/// past its OSC, and whether the stream is on the alternate screen there.
#[derive(Debug, Clone, Copy)]
pub struct HolderAt {
    pub abs: u64,
    pub alt: bool,
}

/// launch()'s F2 arming: the chain steps and the optional nested resume.
pub(super) type F2Arm = (Vec<String>, Option<(String, String)>);

/// J2/R11 (B1-4): a markless reattach's history scratch, with the held
/// runtime it was recorded for: it joins the live store only while that
/// runtime is still the terminal's (judged in the hold that merges it) —
/// never into a store a later episode or spawn of the same tab now owns.
pub(super) struct HistoryScratch {
    epoch: u64,
    store: blocks::BlockStore,
}
/// What one held spawn decided at launch time.
pub(super) struct PersistPlan {
    pub spawn: bootstrap::HeldSpawn,
    pub secret: [u8; 32],
    pub file: PersistFile,
    pub program: String,
    pub args: Vec<String>,
    /// A held session was believed alive: this launch expects a REATTACH.
    pub expect_reattach: bool,
    /// Everything today's launch does for a FRESH shell, staged: committed
    /// verbatim if the holder reports `created:true` (or never answers and
    /// the plain shell's hooks arrive), dropped on a reattach.
    pub staged: Staged,
    /// The hook token this launch's rc carries (see `PersistFile::pending_token`).
    pub rc_token: String,
    /// This launch reuses an unsettled incarnation (its shell may exist).
    pub reused_pending: bool,
    /// R15 (B2): the creation tokens of the reused unsettled incarnation's
    /// EARLIER launches (`PersistFile::pending_alts`) — the token a found
    /// holder's shell may carry. Accepted only from a reattach that finds
    /// that holder; never run by this launch's rc.
    pub attach_tokens: Vec<String>,
    /// R15 (B3, Astra 7): what this launch was authorized on (None: a
    /// plan that reads no checkpoint — a test's). Invalidated by an End,
    /// a Kill or a Delete of the record; checked at the credential read.
    pub auth: Option<LaunchAuth>,
}

/// R16 integration (A10 x B3, Astra 4): the held command's mode for `plan`.
/// A known, settled session (`expect_reattach`: the record names it live)
/// is reached ATTACH-ONLY — its command line can create nothing, so an End
/// committed after the credential decision can never be undone by it; a
/// session proven gone is re-created only by a separate launch with its
/// own authorization (`persist_attach_absent`). Anything else (a first
/// launch, a reused unsettled incarnation that may not exist yet) creates.
pub(super) fn held_mode_of(plan: &PersistPlan) -> bootstrap::HeldMode {
    if plan.expect_reattach {
        bootstrap::HeldMode::AttachOnly
    } else {
        bootstrap::HeldMode::Create
    }
}

/// R15 (B2): how many earlier creation tokens of one unsettled incarnation
/// stay attach candidates (each a crash/link loss before its settle).
const ATTACH_ALTS_KEEP: usize = 4;

#[derive(Default)]
pub(super) struct Staged {
    /// launch()'s hook-token rotation: (new token, journal offset for the
    /// dangling close).
    pub rotation: Option<(String, u64)>,
    /// launch()'s F2 chain re-establish arming (steps, nested resume).
    pub f2: Option<F2Arm>,
    /// launch()'s preface notices (re-establish line, ambiguous CLI, …).
    pub notices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct MarkRec {
    inst: String,
    m: u64,
    off: u64,
    alt: bool,
}

pub(super) struct PersistRt {
    gen: u64,
    /// The token every holder verb of this connection is stamped with. It
    /// never appears on the remote command line: the attach client learns
    /// it from the secret line (tty lane) or HELLO (pipe lane).
    htok: String,
    /// The one-shot value the remote command line carries (argv is world-
    /// readable): it authenticates `hauth` — the request for the secret —
    /// and nothing else.
    nonce: String,
    /// Where this runtime's checkpoint file lives: the terminal's id for a
    /// Pulse ssh terminal, the session id for a typed session.
    file_id: Uuid,
    /// The user typed while the connection came up: a fresh shell's F2
    /// chain must not type behind (or into) what they typed.
    typed_ahead: bool,
    secret: [u8; 32],
    program: String,
    args: Vec<String>,
    /// Journal length when the launch began (before its seam): the splice
    /// point when no checkpoint exists.
    launch_off: u64,
    expect_reattach: bool,
    /// See `PersistPlan::reused_pending`.
    reused_pending: bool,
    /// R15 (B2): see `PersistPlan::attach_tokens`.
    attach_tokens: Vec<String>,
    /// R16 (B1, Neon 1 F2, Neon 2 N15-1, Astra 3): the attach candidates
    /// still UNRESOLVED beside the outer token a `created:false` settle
    /// assumed (`file.outer_token`): the found shell may carry any of them.
    /// Kept here AND in the record (`file.pending_alts`) until a real hook
    /// selects one (`persist_before_hook`): the outer token speaking clears
    /// them; one of them speaking becomes the outer token (the block store
    /// retargeted, records and epoch kept) — the others are retired, both
    /// durably. R15 kept them in the consumed `Staged` only: the swap read
    /// a staging that was always gone, and the settle cleared the record.
    attach_alts: Vec<String>,
    /// R15 (B3, Astra 7): see `PersistPlan::auth`.
    launch_auth: Option<LaunchAuth>,
    /// R16 integration (A10 x B3): this launch's held command was
    /// ATTACH-ONLY (`held_mode_of`): it can create nothing. Fixed at
    /// install (`expect_reattach` may change later; this never does).
    attach_only: bool,
    /// R16 integration: this attach-only launch's holder PROVED its session
    /// absent (`persist_attach_absent`): the record no longer names a live
    /// session, and the link authenticated without interaction — the exit
    /// that follows starts the separately authorized creation (the ladder).
    absent_seen: bool,
    /// Bumped every time the held shells' identity in `file` CHANGES — by
    /// any writer: `persist_sync_held`, a certification, the local-
    /// retirement capture, the attach settle (K4). Every snapshot of the
    /// shells is committed only against the (epoch, generation) it was read
    /// at (G3/J4/K4).
    shells_gen: u64,
    /// K4: this runtime's incarnation (`RT_EPOCH`): a snapshot read from a
    /// replaced runtime never commits into its successor.
    epoch: u64,
    /// K3: the newest identity generation known to be ON DISK (a save of it
    /// succeeded). `shells_gen` is the desired identity; this, the durable
    /// one. Equality in memory is not durability.
    synced_gen: u64,
    staged: Option<Staged>,
    /// `Some(created)` once `hattach` arrived on this spawn.
    attached: Option<bool>,
    inst: String,
    /// The post-splice re-delivery window (image + replayed hooks, until
    /// the holder's next mark): no typing side effects, user input held.
    replaying: Option<Instant>,
    /// This reattach asked for no mark (no checkpoint mark was ever
    /// published): the holder re-delivers EVERY hook of the session, from
    /// its first prompt on. Those predate the shells' identity the
    /// checkpoint carries (restored from it) — replayed, an old OUTER
    /// prompt would retire the live nested shells. They are history only:
    /// not processed (their blocks are in the tab already).
    history_hooks_off: bool,
    /// J2: the history's record scratch, and how many records the splice
    /// removed (that many are rebuilt from its tail when the window ends).
    history: Option<HistoryScratch>,
    /// Input typed while the connection is still coming up (before the
    /// holder's `hattach`) is held too: the attach client reads its tty for
    /// the secret line in that window, so type-ahead would otherwise be
    /// dropped (or worse, split the secret). Delivered on attach.
    connecting: Option<Instant>,
    held: Vec<u8>,
    last_mark: Option<MarkRec>,
    hexit: Option<i32>,
    kicked: Option<String>,
    file: PersistFile,
    /// R11 (B1-3): the answer to this runtime's ONE credential read (its
    /// nonce): see AuthState.
    auth: AuthState,
    /// R12 (B1-3): the read was REFUSED because the credential was
    /// withheld (no positive transport evidence), not because the reader's
    /// own wait closed: the fallback's status says why.
    auth_withheld: bool,
    /// R12 (B1-6): a trusted `hauth` of this runtime arrived — its attach
    /// client RAN (the promotion's payload did not fail before it).
    hauth_seen: bool,
    /// Phase 2: this runtime is a typed-ssh promotion inside a pwsh/cmd
    /// tab (the tab's own session is NOT held): (nested depth, host key).
    typed: Option<(usize, String)>,
    /// Typed lane: the token a NEWLY created held shell is hooked with
    /// (N7: its own incarnation, minted per promotion).
    typed_new_token: String,
    /// R11 (B1-1): `typed_new_token` was READ from the record (an earlier,
    /// unsettled creation chose it and may have run it), not minted by this
    /// promotion: only then can a found holder's shell carry it unseen.
    typed_new_recorded: bool,
    /// R11 (B1-2): this promotion was typed ATTACH-ONLY (its checkpoint
    /// could not record a creation token): it can reattach the live session,
    /// never create one.
    typed_attach_only: bool,
    /// Typed lane: the login shell's token on THIS connection (the one the
    /// promotion ran in; the plain shell on a fallback).
    typed_login_token: String,
    /// R10: the typed episode's transport evidence, captured when the
    /// promotion was armed (the Win32 ssh.exe below the tab's shell; none
    /// can be observed in a WSL tab). The auth secret and held input need
    /// it positively (`Evidence::proves`).
    typed_transport: nesthook::Evidence,
    /// R10: the token the held session's shell at the typed depth is KNOWN
    /// to carry — set when the attach settles (the created shell's; the
    /// recorded one on a reattach; the fallback shell's), changed only by a
    /// hook of the alternative candidate below. Held input is released only
    /// to the shell carrying exactly this token (R9 accepted any of three).
    typed_slot: String,
    /// R10: a reattach of a LIVE record that a creation could also have
    /// replaced unseen (an earlier promotion's attach created a new session
    /// and the link or Pulse died before its `hattach` settled): the token
    /// that creation used — the found shell may carry it instead of the
    /// recorded one. Its first hook adopts it (`persist_before_hook`).
    typed_alt: String,
    /// R14 (B4, Astra 7): this runtime's attach has settled (`attached`
    /// set, the record's instance-owned identity cleared and saved) but the
    /// LIVE maps — the block store's tokens and verification, completion,
    /// the nested marker, the CLI key — still hold what this daemon had
    /// before it (another holder instance's shells, or a dead process
    /// tree's) until the restore (reattach) or the staged rotation (new
    /// session) replaces them. While set, no snapshot of the live maps is
    /// committed into this runtime's record (`commit_shells`, a sync, a
    /// certification, the retirement capture): R13's shutdown sync in that
    /// window certified A's shells as B's, and a crash left them on disk
    /// beside B's instance. Set in the settle hold, cleared in the hold
    /// that replaced the maps.
    identity_restoring: bool,
    /// The held shells' state (hook tokens, completion lane, nested marker,
    /// CLI block) captured at the moment the LOCAL side retires it — the
    /// outer prompt returning, or the ssh process exiting. The shells
    /// themselves live on in the holder: every checkpoint from then on
    /// records this capture, never the store the local lifecycle wiped.
    held_shells: Option<HeldShells>,
}

/// K4: the ONE way a snapshot of the held shells enters the checkpoint (a
/// sync, a certification, the retirement capture): the identity fields
/// take the snapshot (verification only ever accumulates within an
/// incarnation), and a CHANGE advances the identity generation — every
/// other snapshot read before it is then stale.
fn commit_shells(rt: &mut PersistRt, shells: &HeldShells) {
    // R14 (B4): never a snapshot of live maps that are not this runtime's
    // shells yet (see `PersistRt::identity_restoring`).
    if rt.identity_restoring {
        return;
    }
    // N6: verification is per EXACT token. It accumulates within an
    // incarnation for the tokens the shells still carry, and a token that
    // left (its shell exited, or was replaced) takes its verification with
    // it. R8 kept one sticky bool, and a restore credited it to every token.
    let carried: Vec<&String> = std::iter::once(&shells.outer).chain(shells.nested.iter()).filter(|t| !t.is_empty()).collect();
    let mut verified: Vec<String> = Vec::new();
    // R11 (D1 note): the recorded evidence only as far as it is creditable
    // (`verified_for` — an ambiguous R9-era outer credit is never carried
    // into a re-versioned file); the shells' own hooks re-add it.
    let prior = rt.file.verified_for(&rt.file.outer_token);
    for t in prior.iter().chain(shells.verified.iter()) {
        if carried.contains(&t) && !verified.contains(t) {
            verified.push(t.clone());
        }
    }
    let any = !verified.is_empty();
    let same = rt.file.outer_token == shells.outer
        && rt.file.nested_tokens == shells.nested
        && rt.file.comp_shells == shells.comp
        && rt.file.nested_open == shells.nested_open
        && rt.file.cli_block == shells.cli_block
        && rt.file.verified_tokens == verified
        && rt.file.hooks_verified == any
        && rt.file.verified_v == VERIFIED_V;
    if same {
        return;
    }
    rt.file.outer_token = shells.outer.clone();
    rt.file.nested_tokens = shells.nested.clone();
    rt.file.comp_shells = shells.comp.clone();
    rt.file.nested_open = shells.nested_open;
    rt.file.cli_block = shells.cli_block;
    rt.file.verified_tokens = verified;
    rt.file.hooks_verified = any;
    rt.file.verified_v = VERIFIED_V;
    rt.shells_gen += 1;
}

/// What the held session's shells carry (see `PersistRt::held_shells`).
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct HeldShells {
    pub outer: String,
    pub nested: Vec<String>,
    /// N6: the exact tokens (of `outer`/`nested`) whose shells
    /// authenticated a hook (J3).
    pub verified: Vec<String>,
    pub comp: Vec<(usize, String, bool)>,
    pub nested_open: bool,
    pub cli_block: Option<(u32, u64)>,
}

/// The certify transaction (shared by the flush tick, the exit and the
/// typed link-death paths):
/// 1. under the journal lock, take a dup'd handle and the length/revision
///    it covers — the fsync itself runs with NO lock held (it can take a
///    saturated disk's worth of time);
/// 2. re-take the journal lock: only if the fsync succeeded AND no splice
///    or compaction rewrote the file meanwhile (same revision) is `upto`
///    durable, and `commit` runs INSIDE that same hold — nothing can
///    rewrite the file between the check and the commit.
///
/// `commit` must take nothing but leaf locks below the journal (persist).
/// Returns the certified length (0 = nothing certified). `now_please`: sync
/// even if the burst/age gate would wait.
pub(crate) fn certify_journal(journal: &Mutex<super::journal::Journal>, now_please: bool, commit: impl FnOnce(u64)) -> u64 {
    // K11: `clean` and the watermark are read AFTER starting the sync — the
    // degraded path (no duplicate handle) syncs under the lock inside
    // `begin_sync`, and what it made durable is certified now.
    let (pending, rev, clean, synced) = {
        let mut g = journal.lock();
        let pending = g.begin_sync(now_please);
        (pending, g.revision(), !g.is_dirty(), g.synced_len())
    };
    #[cfg(test)]
    let gate = if pending.is_some() { journal.lock().sync_gate_for_test.take() } else { None };
    // J6: what is certified is what a COMPLETED sync covers. Nothing to
    // start (`clean`) does not mean durable — another certifier's sync may
    // still be in flight (and may fail): then only the last successful
    // watermark is certified, never the bytes that sync is still writing.
    let (res, upto) = match &pending {
        Some(t) => {
            let res = t.file.sync_data();
            #[cfg(test)]
            if let Some((at, go)) = gate {
                let _ = at.send(());
                let _ = go.recv();
            }
            (res, t.upto)
        }
        None if clean => (Ok(()), synced),
        // A dirty journal the gate held back certifies nothing this time.
        None => return 0,
    };
    let mut g = journal.lock();
    #[cfg(test)]
    let res = if pending.is_some() && g.fail_sync_for_test { Err(std::io::Error::other("injected fsync failure")) } else { res };
    #[cfg(test)]
    g.test_rewrite_now();
    if let Some(t) = &pending {
        g.finish_tick_sync(t, &res);
    }
    let Some(upto) = durable_watermark(res.is_ok(), rev, g.revision(), upto) else { return 0 };
    commit(upto);
    drop(g);
    upto
}

/// R11 (B1-2): the terminal whose typed promotion is reserved, and by which
/// reservation (a module static: taken under `persist`, nothing under it).
static TYPED_ARMING: Mutex<Option<HashMap<Uuid, Arming>>> = Mutex::new(None);
static ARM_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// R12 (B1-5, Astra "slow promotion"): the episodes whose promotion was
/// turned away by ANOTHER episode's reservation, handed over when that
/// reservation is released (a module static, a leaf: never held with
/// `TYPED_ARMING`). Re-evaluated by `Core::typed_requeue`.
static TYPED_REQUEUE: Mutex<Option<HashMap<Uuid, Episode>>> = Mutex::new(None);

/// One terminal's promotion reservation: its serial, the episode it is
/// for, and the latest OTHER eligible episode it turned away meanwhile.
struct Arming {
    serial: u64,
    ep: EpisodeKey,
    waiting: Option<Episode>,
}

/// What tells two episodes of one terminal apart: the spawn, the depth,
/// the shell's token and the transport.
type EpisodeKey = (u64, usize, String, String);

fn episode_key(ep: &Episode) -> EpisodeKey {
    (ep.gen, ep.depth, ep.token.clone(), ep.key.clone())
}

/// R11 (B1-2): a reserved typed promotion (`Core::typed_reserve`). It owns
/// the episode's checkpoint read and save, its delivery and its rollback;
/// dropping it releases exactly this reservation. R12: an episode it turned
/// away is handed to `TYPED_REQUEUE` (the releasing caller re-evaluates it,
/// `Core::typed_requeue`).
pub(super) struct ArmReservation {
    id: Uuid,
    serial: u64,
}

impl Drop for ArmReservation {
    fn drop(&mut self) {
        let waiting = {
            let mut g = TYPED_ARMING.lock();
            match g.as_mut() {
                Some(m) if m.get(&self.id).is_some_and(|a| a.serial == self.serial) => m.remove(&self.id).and_then(|a| a.waiting),
                _ => None,
            }
        };
        if let Some(ep) = waiting {
            TYPED_REQUEUE.lock().get_or_insert_with(HashMap::new).insert(self.id, ep);
        }
    }
}
/// A typed connection's in-band kill phase, before its promotion: (ack
/// token, the remote ids it carries, the episode to promote on "done").
type KillPhase = (String, Vec<Uuid>, Episode);
static KILL_PHASE: Mutex<Option<HashMap<Uuid, KillPhase>>> = Mutex::new(None);

/// Terminals the user typed into while they had no session (the link was
/// down, a reconnect pending), and when.
static TYPED_DOWN: Mutex<Option<HashMap<Uuid, Instant>>> = Mutex::new(None);

/// How recent "typed while down" must be to count for the next spawn.
const TYPED_DOWN_FRESH: Duration = Duration::from_secs(60);

pub(super) fn note_typed_while_down(id: Uuid) {
    TYPED_DOWN.lock().get_or_insert_with(HashMap::new).insert(id, Instant::now());
}

/// R16 integration (A10 x B3): terminals whose attach-only launch proved
/// their known session ABSENT (a leaf). The separate launch that creates
/// the replacement consumes it at its `created` settle: it is that same
/// replacement R15's creating reattach made ("the held session was gone —
/// a new one started; re-establishing as before"), only now authorized on
/// its own.
static ABSENT_RECREATE: Mutex<Option<HashSet<Uuid>>> = Mutex::new(None);

fn absent_recreate_mark(id: Uuid) {
    ABSENT_RECREATE.lock().get_or_insert_with(HashSet::new).insert(id);
}

fn absent_recreate_take(id: Uuid) -> bool {
    ABSENT_RECREATE.lock().as_mut().is_some_and(|s| s.remove(&id))
}

/// Consume the mark (pure clock aside): typed recently enough to count?
fn take_typed_while_down(id: Uuid) -> bool {
    TYPED_DOWN
        .lock()
        .as_mut()
        .and_then(|m| m.remove(&id))
        .is_some_and(|t| t.elapsed() < TYPED_DOWN_FRESH)
}

/// The remote id a kill acknowledgement names, if it acknowledges one of
/// `ids` (pure): "killed <id>" or "absent <id>" — anything else proves
/// nothing.
pub(crate) fn kill_ack_target(text: &str, ids: &[Uuid]) -> Option<Uuid> {
    let rest = text.strip_prefix("killed ").or_else(|| text.strip_prefix("absent "))?;
    let id = Uuid::parse_str(rest.trim()).ok()?;
    ids.contains(&id).then_some(id)
}

impl PersistRt {
    fn from_plan(id: Uuid, gen: u64, plan: PersistPlan, launch_off: u64) -> Self {
        let PersistPlan { spawn, secret, file, program, args, expect_reattach, staged, reused_pending, attach_tokens, auth, .. } = plan;
        PersistRt {
            attach_tokens,
            attach_alts: Vec::new(),
            launch_auth: auth,
            attach_only: expect_reattach,
            absent_seen: false,
            typed_new_token: String::new(),
            typed_new_recorded: false,
            typed_attach_only: false,
            typed_login_token: String::new(),
            typed_transport: nesthook::Evidence::Unknown,
            typed_slot: String::new(),
            typed_alt: String::new(),
            identity_restoring: false,
            held_shells: None,
            // Typing while the link was down counts as typing ahead of this
            // connection (the chain must not type after it).
            typed_ahead: take_typed_while_down(id),
            gen,
            // The command line carries `spawn.htok` — so that is only the
            // nonce; the real token is minted here and never leaves the
            // encrypted link.
            htok: bootstrap::mint_token(),
            nonce: spawn.htok,
            file_id: id,
            secret,
            program,
            args,
            launch_off,
            expect_reattach,
            reused_pending,
            shells_gen: 0,
            epoch: RT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            synced_gen: 0,
            staged: Some(staged),
            attached: None,
            inst: String::new(),
            replaying: None,
            history_hooks_off: false,
            history: None,
            // Input is held from `hauth` on (the window the secret line
            // needs), not from the spawn: a passphrase, a host-key question
            // or 2FA in front of it must get its answer.
            connecting: None,
            held: Vec::new(),
            last_mark: None,
            hexit: None,
            kicked: None,
            file,
            auth: AuthState::Open,
            auth_withheld: false,
            hauth_seen: false,
            typed: None,
        }
    }
}

/// R12 (Astra lock table): emit a diagnostic only after the lock it was
/// decided under is released (the daemon's logger writes a file
/// synchronously: never under a global or per-terminal lock).
fn log_after<G>(guard: G, emit: impl FnOnce()) {
    drop(guard);
    emit();
}

/// R13 (B3, Astra 5): each terminal's RUNTIME OWNERSHIP boundary — the
/// one per-terminal lock a held runtime's replacement and a predecessor's
/// final publication into the terminal's stream share:
///  - every installation of a runtime (`rt_install`: the launch's
///    `persist_install`, a typed promotion's insert) takes it around its
///    insert (owner → persist);
///  - a reattach's splice (`persist_splice`: the journal rewrite, then the
///    mirror reset, the preface and the clients' reset) and a daemon-
///    authored append (`persist_append_for`) take it around their WHOLE
///    judgement-and-publication (owner → journal → term → preface →
///    clients → persist).
///
/// So a successor is installed either before the predecessor's judgement
/// (which then sees it and publishes nothing) or after its publication
/// (and writes its own preface / stream after it) — never between. R12
/// judged the runtime under a temporary `persist` guard inside the journal
/// hold and published after releasing it: a successor installed (and
/// wrote its preface) in that window got the predecessor's preface and an
/// unasked-for client reset. Holding the GLOBAL `persist` across the
/// journal rewrite would instead stall every terminal's runtime work behind
/// one file's I/O; this lock is the terminal's own.
///
/// Lock order: ranks right after `Session.master` (5) and before the
/// `journals` map (6); `RT_OWNERS` itself is a leaf held only for the
/// lookup. No caller holds `state`, `sessions`, a writer or a journal when
/// taking it, and nothing under it takes another terminal's owner.
static RT_OWNERS: Mutex<Option<HashMap<Uuid, Arc<Mutex<()>>>>> = Mutex::new(None);

/// Terminal `id`'s runtime ownership lock (see `RT_OWNERS`).
fn rt_owner(id: Uuid) -> Arc<Mutex<()>> {
    #[cfg(test)]
    super::testpoint::hit_for("rt-owner-wait", id);
    RT_OWNERS.lock().get_or_insert_with(HashMap::new).entry(id).or_default().clone()
}

/// Take terminal `id`'s runtime ownership (`rt_owner`'s lock).
///
/// R15 (Astra lock audit, the `rt-owner-wait` witness): TEST ONLY, a
/// contender that finds it HELD records that (`rt-owner-contended`, after a
/// failed `try_lock`) before it blocks — the witness a contention test
/// waits for. (`rt-owner-wait` fires before the table lookup: a contender
/// descheduled right after it proved nothing about the acquisition.)
fn own(owner: &Arc<Mutex<()>>, _id: Uuid) -> parking_lot::MutexGuard<'_, ()> {
    #[cfg(test)]
    {
        if let Some(g) = owner.try_lock() {
            return g;
        }
        super::testpoint::hit_for("rt-owner-contended", _id);
    }
    owner.lock()
}

/// R14 (Neon 2 F3): a deleted terminal's ownership entry goes — only while
/// nobody holds it (the table's own reference is the only one, judged under
/// the table lock every `rt_owner` takes): a holder keeps excluding with
/// the entry it has, and a later `rt_owner` (nobody's) makes a new one.
fn rt_owner_forget(id: Uuid) {
    if let Some(m) = RT_OWNERS.lock().as_mut() {
        if m.get(&id).is_some_and(|o| Arc::strong_count(o) == 1) {
            m.remove(&id);
        }
    }
}

/// TEST ONLY: is terminal `id`'s runtime ownership held right now (a failed
/// `try_lock` — the witness a contention test needs)?
#[cfg(test)]
pub(super) fn test_rt_owner_held(id: Uuid) -> bool {
    let o = RT_OWNERS.lock().as_ref().and_then(|m| m.get(&id).cloned());
    o.is_some_and(|o| o.try_lock().is_none())
}

/// TEST ONLY: does the ownership table still have an entry for `id`?
#[cfg(test)]
pub(super) fn test_rt_owner_known(id: Uuid) -> bool {
    RT_OWNERS.lock().as_ref().is_some_and(|m| m.contains_key(&id))
}

/// R11 (B1-4): is held runtime `epoch` still terminal `id`'s? For callers
/// HOLDING the persist lock — the judgement and the mutation it licenses
/// share that hold (a runtime is replaced only under it).
fn rt_is(map: &HashMap<Uuid, PersistRt>, id: Uuid, epoch: u64) -> bool {
    map.get(&id).is_some_and(|r| r.epoch == epoch)
}

/// R11 (B1-4): does a remote kill of incarnation `sid`, recorded in
/// checkpoint file `fid`, end runtime `r` (pure)? Only the runtime of THAT
/// incarnation: the file is shared by every incarnation of its terminal
/// (or typed host) — R10 compared the file id alone.
///
/// R13 (B4, Astra 6): and only THAT holder instance — `ended` is the
/// instance the end was decided for (taken before the kill). A
/// replacement holder under the SAME remote id (a new instance: the old
/// one was gone and the reconnect created another under that id) is a
/// successor, never retired by its predecessor's late end.
fn remote_end_hits(r: &PersistRt, fid: Uuid, sid: Uuid, ended: &str) -> bool {
    r.file_id == fid && r.file.hold_id_or(fid) == sid && rt_instance(r) == ended
}

/// The holder instance runtime `r` runs (pure): the one its attach found
/// (`r.inst`); before any attach, the one its record names.
fn rt_instance(r: &PersistRt) -> &str {
    if r.inst.is_empty() {
        &r.file.inst
    } else {
        &r.inst
    }
}

/// R13 (B4): one local record of a remote incarnation an end is decided
/// for — the terminal, the checkpoint file and the holder instance it
/// runs, all taken BEFORE the kill.
#[derive(Debug, Clone)]
pub(super) struct EndedInc {
    tab: Uuid,
    fid: Uuid,
    inst: String,
}

/// R14 (B2, Astra 5), pure: the ONE holder instance the local records of a
/// remote id say it runs (Ok(None): none recorded — or not one a holder
/// would name). Two records naming different instances: no end is decided
/// for either.
fn end_instance(ended: &[EndedInc]) -> Result<Option<String>, String> {
    let mut known: Vec<&str> = ended.iter().map(|e| e.inst.as_str()).filter(|i| kill_inst_ok(i)).collect();
    known.dedup();
    match known.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.to_string())),
        _ => Err("this PC's records disagree about which session runs under that id — nothing was ended".into()),
    }
}

/// R11 (B1-5): does a failed drain of spawn `gen` leave runtime `r`'s end
/// unconfirmed (pure)? A Pulse-lane runtime with no verdict of its own,
/// bound to exactly that spawn (attached or not), or unbound but attached.
fn unconfirmed_applies(r: &PersistRt, gen: u64) -> bool {
    let bound = r.gen != 0 && r.gen == gen;
    let unbound_attached = r.gen == 0 && r.attached.is_some();
    (bound || unbound_attached) && r.typed.is_none() && r.hexit.is_none() && r.kicked.is_none()
}

/// The ssh transport a terminal reaches a host with (see
/// `Core::remote_transport`).
struct Transport {
    program: String,
    args: Vec<String>,
    /// The checkpoint that names the builds the host has.
    file: PersistFile,
}

/// Which holder verbs a token may carry (pure): every verb under the
/// connection's real token; `hauth` — and only `hauth` — under the nonce
/// the command line exposes. A forged `hexit`/`hkick`/`hattach`/`hnote`
/// built from a token seen in `ps` is inert.
pub(crate) fn holder_token_ok(verb: &str, token: &str, htok: &str, nonce: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    token == htok || (verb == verbs::HAUTH && token == nonce)
}

/// What `on_exit` should do with a held terminal's exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HeldExit {
    /// Not a held session (or it never attached): today's path.
    Ordinary,
    /// The link died; the remote session lives on: keep its open block,
    /// its CLI key and its nested world — and reconnect as today.
    Alive,
    /// The session ended on purpose (`hexit`) — today's dead path, never a
    /// reconnect.
    Ended,
    /// Another device took it over — no auto-reconnect, keep the state.
    Elsewhere,
}

/// R11 (B1-3, agreed with A3): what a holder's `hauth` announces about the
/// credential read it waits in. The safety of the credential is ORDER on
/// the terminal's one input path, not time: an `ack` reader never hands its
/// tty to a fallback shell until Pulse typed the refusal line for its nonce
/// (`verbs::noauth_line`), and Pulse types at most ONE of credential and
/// refusal per read, deciding which under the terminal's writer. So the
/// credential, whenever it is typed, reaches only that reader — never a
/// fallback shell or an editor started from one. (R10 bounded the answer by
/// a window measured from Pulse's own processing of `hauth`; a backlog, a
/// slow link or an expired read made that no guarantee.)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AuthAsk {
    /// The reader waits for Pulse's refusal before any fallback (A3). A
    /// reader without it (`{}` from R9, R10's `{"inert":1,..}`) is never
    /// answered at all: it fails closed.
    pub ack: bool,
    /// The reader's close notice: its own wait is over; it waits on only
    /// for the credential (already on its way) or the refusal.
    pub closed: bool,
}

impl AuthAsk {
    /// Parse the `hauth` JSON (pure).
    pub(crate) fn of(json: &[u8]) -> Self {
        let v: serde_json::Value = serde_json::from_slice(json).unwrap_or_default();
        let flag = |k: &str| v.get(k).is_some_and(|x| x.as_bool() == Some(true) || x.as_u64() == Some(1));
        AuthAsk { ack: flag(pulse_hold::verbs::HAUTH_ACK), closed: flag(pulse_hold::verbs::HAUTH_CLOSED) }
    }
}

/// R11 (B1-3): the one credential read of a runtime (its nonce). `Open`
/// until Pulse decides it — under the terminal's writer, in the same hold
/// as the write: `Answered` (the credential was typed — or its write was
/// attempted: never reopened, so a failed write never turns into a refusal
/// the reader would act on with the credential possibly delivered) or
/// `Refused` (the refusal line was typed: the credential is never typed for
/// this read again). The two are mutually exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthState {
    Open,
    Answered,
    Refused,
}

/// R11 (B1-6): how many retired creation tokens a record remembers (each
/// is a fresh 64-bit token: a reuse needs one of the last few).
const RETIRED_KEEP: usize = 8;

/// R12 (B1-1, Astra 1): a fallback settlement's retirement that has not
/// reached its record on disk yet — the consumed creation token and, for an
/// unsettled incarnation, the remote id it abandoned.
#[derive(Debug, Clone, PartialEq)]
struct RetireDue {
    token: String,
    abandon: Option<Uuid>,
}

impl RetireDue {
    /// Apply it to a record read from disk (pure).
    fn apply(&self, f: &mut PersistFile) {
        if !f.retired_tokens.contains(&self.token) {
            f.retired_tokens.push(self.token.clone());
            let over = f.retired_tokens.len().saturating_sub(RETIRED_KEEP);
            f.retired_tokens.drain(..over);
        }
        if f.pending_token == self.token {
            f.pending_token.clear();
        }
        f.pending_alts.retain(|t| *t != self.token);
        if self.abandon.is_some() && f.hold_id == self.abandon && !f.session_live {
            f.pending = false;
            if f.typed_token == self.token {
                f.typed_token.clear();
            }
        }
    }
}

/// R12 (B1-1): retirements owed to a checkpoint file (by file id) whose
/// save failed — applied by the next promotion that reads the file, and
/// dropped once a save carrying them succeeds. A leaf (module static).
static RETIRE_DUE: Mutex<Option<HashMap<Uuid, Vec<RetireDue>>>> = Mutex::new(None);

fn retire_due_add(fid: Uuid, due: RetireDue) {
    let mut g = RETIRE_DUE.lock();
    let v = g.get_or_insert_with(HashMap::new).entry(fid).or_default();
    if !v.contains(&due) {
        v.push(due);
    }
}

fn retire_due_get(fid: Uuid) -> Vec<RetireDue> {
    RETIRE_DUE.lock().as_ref().and_then(|m| m.get(&fid).cloned()).unwrap_or_default()
}

/// R15 (B2, Neon 1 F2): write an owed retirement (registered under the
/// persist lock by its settlement) into checkpoint `fid` as it is ON DISK
/// now — a read-modify-write under the file's commit guard, never an
/// ordered save a newer sequence could skip — and settle it only once that
/// succeeded (a failure keeps it owed: the next plan applies it first).
fn retire_due_write(tid: Uuid, fid: Uuid, due: RetireDue) {
    let res = PersistFile::update_now(fid, |f| {
        let before = f.clone();
        due.apply(f);
        *f != before
    });
    match res {
        Ok(_) => retire_due_settle(fid, std::slice::from_ref(&due)),
        Err(e) => log::warn!("terminal {tid}: the fallback shell's token could not be retired on disk ({e}) — kept retired in memory until the record is written"),
    }
}

/// The retirements in `done` reached the disk: no longer owed.
fn retire_due_settle(fid: Uuid, done: &[RetireDue]) {
    if let Some(m) = RETIRE_DUE.lock().as_mut() {
        if let Some(v) = m.get_mut(&fid) {
            v.retain(|d| !done.contains(d));
            if v.is_empty() {
                m.remove(&fid);
            }
        }
    }
}

/// R10: which input-hold window a release is for. A timer or a mark that
/// closes ONE window carries the instant it opened at: the release does
/// nothing when that window is no longer the open one (R9's connect
/// timeout, landing after the attach moved the same runtime into its
/// replay window, closed the replay hold too).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HoldWindow {
    Connecting(Instant),
    Replaying(Instant),
}

/// How long the post-splice window may hold input without the closing mark.
const REPLAY_MAX: Duration = Duration::from_secs(8);
/// How long input typed into a connecting held terminal may be held.
const CONNECT_HOLD_MAX: Duration = Duration::from_secs(30);

impl Core {
    /// Eligibility, without IO: a Pulse ssh terminal with hooks and
    /// persistence on, a bundled holder, and not the probe WSL stand-in.
    pub(super) fn persist_eligible(meta: &TerminalMeta) -> bool {
        let crate::state::ShellFamily::Ssh { host } =
            crate::state::shell_family(&meta.kind, &meta.program, &meta.args)
        else {
            return false;
        };
        let cfg = meta.shell_cfg.clone().unwrap_or_default();
        if !cfg.remote_hooks || !cfg.remote_persist || !bundled() {
            return false;
        }
        let stand_in = std::env::var("TC_SSH_VIA_WSL").is_ok_and(|v| v == host)
            && crate::state::data_dir_overridden();
        !stand_in
    }

    /// The hashes a host can attach with, current build first.
    fn usable_hashes(entry: Option<&HostEntry>, file: &PersistFile) -> (Vec<String>, Option<HolderBin>) {
        let current = entry.and_then(|e| bin_for_machine(&e.arch));
        let mut v = Vec::new();
        if let (Some(e), Some(b)) = (entry, current) {
            if e.sha == b.sha && e.ok_ms > 0 {
                v.push(b.h12().to_string());
            }
        }
        if !file.holder_build.is_empty() && !v.contains(&file.holder_build) {
            v.push(file.holder_build.clone());
        }
        (v, current)
    }

    /// A launch must deliver the holder first (routes it to the worker).
    pub(super) fn delivery_due(&self, id: Uuid) -> bool {
        let Some(meta) = self.state.lock().terminal(id).cloned() else { return false };
        if meta.status != TermStatus::Dead || !Self::persist_eligible(&meta) {
            return false;
        }
        let key = host_key(&meta.program, &meta.args);
        let entry = host_get(&key);
        let file = PersistFile::load(id);
        let (hashes, _) = Self::usable_hashes(entry.as_ref(), &file);
        let current_ok = entry
            .as_ref()
            .is_some_and(|e| bin_for_machine(&e.arch).is_some_and(|b| b.sha == e.sha && e.ok_ms > 0));
        if current_ok || (file.session_live && !hashes.is_empty()) {
            return false;
        }
        !entry.as_ref().is_some_and(|e| recently_failed(e, now_ms()))
    }

    /// Decide (and, when due, DELIVER — this may block for seconds; callers
    /// route through the probe-launch worker via `delivery_due`) whether
    /// this launch is held.
    pub(super) fn persist_plan(&self, id: Uuid, meta: &TerminalMeta) -> Option<PersistPlan> {
        if !Self::persist_eligible(meta) {
            return None;
        }
        let key = host_key(&meta.program, &meta.args);
        // (The builds to try and whether a delivery is due — read from the
        // record as it is now; the incarnation itself is decided below, on
        // the record as it is at its commit.)
        let file = PersistFile::load(id);
        let entry = host_get(&key);
        let (mut hashes, current) = Self::usable_hashes(entry.as_ref(), &file);
        let current_listed = current.is_some_and(|b| hashes.first().is_some_and(|h| h == b.h12()));
        if !current_listed {
            if file.session_live && !hashes.is_empty() {
                // A live session on an older build: reattach through it NOW,
                // upload the current build for next time in the background.
                let (program, args) = (meta.program.clone(), meta.args.clone());
                let k = key.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("holder-deliver-{id}"))
                    .spawn(move || record_delivery(&k, deliver(&program, &args)));
            } else if entry.as_ref().is_some_and(|e| recently_failed(e, now_ms())) {
                let why = entry.map(|e| e.fail).unwrap_or_default();
                self.persist_status(id, |s| {
                    s.held = false;
                    set_note(s, format!("not persistent: {why}"));
                });
                return None;
            } else {
                let t0 = Instant::now();
                let res = deliver(&meta.program, &meta.args);
                let ok = res.as_ref().ok().copied();
                record_delivery(&key, res.clone());
                match ok {
                    Some(b) => {
                        log::info!(
                            "terminal {id}: session holder {} ({}) verified on the host in {:?}",
                            b.h12(),
                            b.arch,
                            t0.elapsed()
                        );
                        hashes.insert(0, b.h12().to_string());
                    }
                    None => {
                        let why = res.err().map(|e| e.text().to_string()).unwrap_or_default();
                        log::info!("terminal {id}: not persistent — {why}");
                        self.persist_status(id, |s| {
                            s.held = false;
                            set_note(s, format!("not persistent: {why}"));
                        });
                        return None;
                    }
                }
            }
        }
        if hashes.is_empty() {
            return None;
        }
        // R14 (B3, Astra 6): the incarnation is decided on the record AS IT
        // IS ON DISK and committed only while it still is (one version,
        // compared at the commit, `commit_if_current`): a remote end, a
        // Kill or any other writer that changed the record after this plan
        // read it makes the plan read and decide again. R13 loaded once at
        // the top and wrote the loaded state with the newest sequence: a
        // live session ended meanwhile was named live again, and this
        // launch's `--create` re-created the id the user had just ended.
        //
        // R15 (B3, Astra 7): the record is read with its launch
        // authorization (`LaunchAuth`, carried to the spawn); a deleted or
        // unreadable record decides nothing (never a first creation), and a
        // stale commit whose cause was a delete aborts instead of deciding
        // again on a default record.
        let mut attempt = 0;
        let (file, hold_id, expect_reattach, reused_pending, secret, rc_token, attach_tokens, auth) = loop {
            let (mut file, ver, auth) = match PersistFile::load_versioned(id) {
                Ok(v) => v,
                Err(LoadErr::Deleted) => {
                    log::info!("terminal {id}: its checkpoint was deleted — no held launch");
                    return None;
                }
                Err(LoadErr::Unreadable(why)) => {
                    log::warn!("terminal {id}: the remote checkpoint could not be read ({why}) — not made persistent this time (it is never taken for a new session)");
                    self.persist_status(id, |s| {
                        s.held = false;
                        set_note(s, format!("not persistent this time: the session record could not be read ({why})"));
                    });
                    return None;
                }
            };
            // R14 (B1, Astra 3a): a fallback shell's consumed creation token
            // whose retirement did not reach the disk yet is applied first
            // (`RETIRE_DUE`) — the record never hands it to a creation.
            let owed = retire_due_get(id);
            for due in &owed {
                due.apply(&mut file);
            }
            let loaded = file.clone();
            // Which holder incarnation: the live one, or a brand-new remote id.
            // An old incarnation that may still run (a Kill that did not get
            // through) keeps its own id and its queued kill — this launch can
            // never reach it, nor it this one.
            // J5: exactly the condition `next_incarnation` reuses on — an older
            // checkpoint's unsettled incarnation recorded no creation token, but
            // it IS reused (its holder may exist): never treated as fresh.
            let had_pending = file.pending && file.hold_id.is_some() && file.secret_bytes().is_some();
            let (hold_id, expect_reattach) = file.next_incarnation(id);
            let reused_pending = had_pending && !expect_reattach;
            let secret = match file.secret_bytes() {
                Some(s) => s,
                None => {
                    let s = new_secret();
                    file.secret = pulse_hold::hex(&s);
                    s
                }
            };
            // This launch's hook token: ALWAYS its own (R15, B2: Astra 6,
            // Neon 1 F2) — recorded as the incarnation's creation token
            // (`pending_token`) whenever this launch may create, BEFORE the
            // spawn. An unsettled incarnation's earlier creation tokens are
            // kept only as ATTACH candidates (`pending_alts`): if one of
            // those creations made the holder, its shell carries that token
            // (accepted on a reattach that finds it, `persist_on_attach`);
            // no executable creation or fallback ever runs one again. R14
            // handed the recorded token to the next creation: a fallback
            // shell that ran it before a crash (or before its retirement's
            // save) left it on disk, and a second shell ran the same
            // identity.
            // (An unsettled incarnation with no recorded token — an older
            // checkpoint — has no attach candidate: if its holder exists, its
            // shell's token is unknown and its hooks stay unaccepted — a raw
            // terminal, nothing typed into it.)
            let rc_token = bootstrap::mint_token();
            let mut attach_tokens = Vec::new();
            if reused_pending {
                let mut alts = std::mem::take(&mut file.pending_alts);
                if !file.pending_token.is_empty() && !alts.contains(&file.pending_token) {
                    alts.push(file.pending_token.clone());
                }
                alts.retain(|t| !file.retired_tokens.contains(t));
                let over = alts.len().saturating_sub(ATTACH_ALTS_KEEP);
                alts.drain(..over);
                file.pending_alts = alts.clone();
                attach_tokens = alts;
            } else if expect_reattach {
                // R16 (B1, Astra 3): a settled reattach whose found shell has
                // not said yet which candidate it carries (a restart between
                // the settle and its first hook): the alternatives the record
                // kept beside the assumed outer token are still accepted.
                attach_tokens = file.pending_alts.iter().filter(|t| !t.is_empty() && !file.retired_tokens.contains(t)).cloned().collect();
            }
            if !expect_reattach {
                file.pending_token = rc_token.clone();
            }
            file.v = 1;
            #[cfg(test)]
            super::testpoint::hit_for("plan-decided", id);
            // Before the spawn: a crash after it still knows the id, the secret
            // and the creation token. Not durable = not held (an incarnation
            // that might be created with an identity nobody recorded).
            //
            // K2: the save is REQUIRED only when this launch records a NEW
            // incarnation (its id, secret and creation token exist nowhere
            // else). A live session (reattach) or an unsettled one being reused
            // is already on disk and may exist on the host: a failed save is
            // logged and the launch stays held — falling back to an unheld
            // shell would start a SECOND shell beside it (the chain re-typed,
            // claude resumed twice).
            //
            // R15 (B2): when that save fails for a reused unsettled
            // incarnation, this launch's own creation token is on no disk: a
            // creation it makes runs a token nobody recorded (after a crash
            // its hooks stay unaccepted — fail closed); no token is ever run
            // twice.
            let changed = file != loaded || !owed.is_empty();
            let why = match file.commit_if_current(id, ver, changed) {
                Ok(()) => {
                    retire_due_settle(id, &owed);
                    break (file, hold_id, expect_reattach, reused_pending, secret, rc_token, attach_tokens, auth);
                }
                // R15 (B3, Astra 7): the change was the record's DELETION
                // (the terminal is gone): nothing is decided again — R14
                // re-read it as a default record and wrote a fresh
                // checkpoint for the deleted terminal.
                Err(CommitErr::Stale) if PersistFile::deleted_here(id) => {
                    log::info!("terminal {id}: its checkpoint was deleted while this launch decided — no held launch");
                    return None;
                }
                Err(CommitErr::Stale) if attempt < 8 => {
                    attempt += 1;
                    log::info!("terminal {id}: the checkpoint changed while this launch decided — deciding again on the record as it is now");
                    continue;
                }
            // The record never held still: no decision is the disk's.
                Err(CommitErr::Stale) => "it kept changing".to_string(),
                Err(CommitErr::Io(e)) if expect_reattach || reused_pending => {
                    log::warn!("terminal {id}: the checkpoint could not be rewritten ({e}) — attaching the recorded session anyway");
                    break (file, hold_id, expect_reattach, reused_pending, secret, rc_token, attach_tokens, auth);
                }
                Err(CommitErr::Io(e)) => e.to_string(),
            };
            self.persist_status(id, |s| {
                s.held = false;
                set_note(s, format!("not persistent this time: the session could not be recorded ({why})"));
            });
            return None;
        };
        // A copy of the secret outlives a lost checkpoint (orphan recovery).
        vault_put(hold_id, &file.secret, &host_key(&meta.program, &meta.args));
        Some(PersistPlan {
            spawn: bootstrap::HeldSpawn {
                id: hold_id,
                htok: bootstrap::mint_token(),
                since: file.since(),
                hashes,
                reap_days: REAP_DAYS,
            },
            secret,
            file,
            program: meta.program.clone(),
            args: meta.args.clone(),
            expect_reattach,
            staged: Staged::default(),
            rc_token,
            reused_pending,
            attach_tokens,
            auth: Some(auth),
        })
    }

    /// The held spawn is live: install its runtime (keyed to the session's
    /// generation, so a stale exit can never consume a successor's state).
    /// Returns the installed runtime's epoch (R12 CD-1: a launch that gives
    /// the spawn up removes exactly this runtime, `persist_uninstall_launch`).
    ///
    /// R15 (B3, Astra 7): the plan's launch authorization travels into the
    /// runtime: a revocation (End, Kill, Delete of the record) before or
    /// after this install makes its holder's credential read refused —
    /// the spawn can neither attach nor create the ended session.
    pub(super) fn persist_install(&self, id: Uuid, gen: u64, plan: PersistPlan, launch_off: u64) -> u64 {
        let auth = plan.auth;
        let mut rt = PersistRt::from_plan(id, gen, plan, launch_off);
        let revoked = auth.is_some_and(|a| !a.valid());
        if revoked {
            // Its record says what the revocation wrote (ended): no save of
            // this runtime names the session live again. (A revocation after
            // this check is caught at the credential read, which does the
            // same.)
            end_revoked(&mut rt);
        }
        let epoch = rt.epoch;
        self.rt_install(id, rt, |_| true);
        #[cfg(test)]
        super::testpoint::hit_for("plan-installed", id);
        if revoked {
            log::info!("terminal {id}: the session this launch planned was ended (or its record removed) before the spawn — it will not be attached or created");
        }
        self.persist_installed_status(id);
        epoch
    }

    /// R13 (B3): install `rt` as terminal `id`'s held runtime — inside the
    /// terminal's runtime ownership boundary (`RT_OWNERS`: owner → persist),
    /// when `admit` (judged on the map in the inserting hold) allows it.
    /// Returns whether it went in.
    fn rt_install(&self, id: Uuid, rt: PersistRt, admit: impl FnOnce(&HashMap<Uuid, PersistRt>) -> bool) -> bool {
        let owner = rt_owner(id);
        let _owned = own(&owner, id);
        let mut map = self.persist.lock();
        if !admit(&map) {
            return false;
        }
        map.insert(id, rt);
        true
    }

    /// R12 (CD-1): a launch gave its held spawn up before publishing it (the
    /// spawn failed, the terminal was deleted, a reconnect reservation was
    /// revoked) — the runtime IT installed goes, compared by epoch (never a
    /// runtime installed since by anyone else), and what installing it
    /// consumed is put back: the "typed while the link was down" note.
    ///
    /// R14 (B6, Astra 9): inside the terminal's runtime ownership boundary
    /// (`RT_OWNERS`, owner → persist), like every installation and every
    /// final publication: a splice or append that passed its judgement
    /// publishes before the runtime goes, never after.
    pub(super) fn persist_uninstall_launch(&self, id: Uuid, epoch: u64) {
        let removed = {
            let owner = rt_owner(id);
            let _owned = own(&owner, id);
            let mut map = self.persist.lock();
            match map.get(&id) {
                Some(rt) if rt.epoch == epoch => map.remove(&id),
                _ => None,
            }
        };
        if removed.is_some_and(|rt| rt.typed_ahead) {
            note_typed_while_down(id);
        }
    }

    /// R14 (B6, Astra 9, Neon 2 F3): a deleted terminal's held runtime goes
    /// — inside its runtime ownership boundary (owner → persist), as every
    /// installation, retirement and final publication — and then its
    /// ownership entry (`rt_owner_forget`). R13's delete removed the
    /// runtime with the global `persist` alone and never removed the entry.
    pub(super) fn persist_retire(&self, id: Uuid) {
        {
            let owner = rt_owner(id);
            let _owned = own(&owner, id);
            self.persist.lock().remove(&id);
        }
        rt_owner_forget(id);
    }

    /// The GUI status of a newly installed held runtime.
    ///
    /// R16 (Astra 13): applied in the terminal's discard-publication slot
    /// (`discard_reset_status`): a flush paused between its allocation and
    /// its publication finishes first, and its event is cleared with the
    /// old runtime — R15 cleared it here while that flush could still
    /// publish the old event into the new runtime's status.
    fn persist_installed_status(&self, id: Uuid) {
        self.discard_reset_status(id, |s| {
            s.held = false;
            s.elsewhere = false;
            s.retry = false;
            let reason = note_reason(&s.note);
            // R13 (B6): a new runtime is a new episode — what the last one
            // said about dropped typing has been said (it is not carried
            // into this one's status).
            s.note = if reason.starts_with("not persistent") || reason.starts_with("attached elsewhere") || reason.starts_with(UNCONFIRMED_NOTE) {
                String::new()
            } else {
                reason
            };
            // R15 (Neon 1 F6): and the structured event goes with the
            // note's segment (R14 left it up to `DISCARD_TTL`: a status
            // that no longer said it still carried it) — R16: cleared by
            // `discard_reset_status`, in the slot.
        });
    }

    /// The held spawn is in the sessions map: bind the runtime to its
    /// generation and stage launch()'s post-spawn fresh-shell effects. If the
    /// holder already answered (a very fast link), apply them now when it
    /// created a session, or drop them when it reattached.
    pub(super) fn persist_after_spawn(
        &self,
        id: Uuid,
        gen: u64,
        f2: Option<F2Arm>,
        notices: Vec<String>,
    ) {
        let apply_now = {
            let mut map = self.persist.lock();
            let Some(rt) = map.get_mut(&id) else { return };
            rt.gen = gen;
            match (&mut rt.staged, rt.attached) {
                (Some(st), _) => {
                    st.f2 = f2;
                    st.notices = notices;
                    None
                }
                // The user already typed into the fresh shell: no chain
                // may type behind (or into) that.
                (None, Some(true)) => Some((Staged { rotation: None, f2: f2.filter(|_| !rt.typed_ahead), notices }, rt.epoch)),
                (None, _) => None,
            }
        };
        if let Some((st, epoch)) = apply_now {
            self.persist_commit_staged(id, epoch, st);
        }
    }

    /// Change-gated update of the GUI-visible persistence status.
    pub(super) fn persist_status(&self, id: Uuid, f: impl FnOnce(&mut crate::state::PersistStatus)) {
        let changed = {
            let mut state = self.state.lock();
            let Some(t) = state.terminal_mut(id) else { return };
            let mut s = t.persist.clone().unwrap_or_default();
            f(&mut s);
            if t.persist.as_ref() != Some(&s) {
                t.persist = Some(s);
                true
            } else {
                false
            }
        };
        if changed {
            self.broadcast_snapshot();
        }
    }

    /// R11 (B1-4): `persist_status` on behalf of held runtime `epoch` only —
    /// judged and applied in ONE `state` hold (state → persist, order 3 →
    /// 9): a continuation of a runtime that was replaced meanwhile never
    /// publishes over its successor's status. Returns whether it applied.
    pub(super) fn persist_status_for(&self, id: Uuid, epoch: u64, f: impl FnOnce(&mut crate::state::PersistStatus)) -> bool {
        self.persist_status_if(id, |r| r.is_some_and(|r| r.epoch == epoch), f)
    }

    /// R11 (B1-4): the status a held runtime `epoch` leaves when it is GONE
    /// (removed by its own path): applied in one `state` hold only while no
    /// OTHER runtime took the terminal (none, or still `epoch`'s).
    pub(super) fn persist_status_after(&self, id: Uuid, epoch: u64, f: impl FnOnce(&mut crate::state::PersistStatus)) -> bool {
        self.persist_status_if(id, |r| r.is_none_or(|r| r.epoch == epoch), f)
    }

    fn persist_status_if(
        &self,
        id: Uuid,
        owner_ok: impl FnOnce(Option<&PersistRt>) -> bool,
        f: impl FnOnce(&mut crate::state::PersistStatus),
    ) -> bool {
        let changed = {
            let mut state = self.state.lock();
            if !owner_ok(self.persist.lock().get(&id)) {
                return false;
            }
            let Some(t) = state.terminal_mut(id) else { return false };
            let mut s = t.persist.clone().unwrap_or_default();
            f(&mut s);
            if t.persist.as_ref() != Some(&s) {
                t.persist = Some(s);
                true
            } else {
                false
            }
        };
        if changed {
            self.broadcast_snapshot();
        }
        true
    }

    /// R11 (B1-4): the expected-exit stamp (`mark_expected_exit`) on behalf
    /// of held runtime `epoch` and its spawn `gen` only — judged and applied
    /// in ONE hold, sessions → persist → expected_exits: the runtime is still
    /// `epoch`, bound to `gen` (or not yet bound), and spawn `gen` is still
    /// in the sessions map. `on_exit` removes its spawn from that map FIRST
    /// and reads the stamp later — so a stamp made here is consumed by THIS
    /// spawn's exit, and never left for a successor's (the stamp is keyed
    /// by terminal: R10 stamped after the validating hold, by id).
    ///
    /// R11 (integration): ...or spawn `gen` is RETIRING and its exit has not
    /// yet read the stamp (`super::exit_stamp_open`): `on_exit` removes the
    /// session before its drain barrier, and the drain is exactly when a
    /// deliberate end's trailing `hexit`/`hkick` is processed — refusing it
    /// there auto-retried sessions the user ended on purpose (found by the
    /// merged suite: `a_pipe_spawn_that_ends_before_publication_…`).
    /// `take_expected_exit` closes the stamp in a `sessions` hold, so a
    /// verdict processed after the read still stamps nothing.
    fn mark_expected_exit_for(&self, id: Uuid, epoch: u64, gen: u64) -> bool {
        let sessions = self.sessions.lock();
        let spawn_ok = sessions.get(&id).is_some_and(|s| s.gen == gen) || super::exit_stamp_open(id, gen);
        let map = self.persist.lock();
        let ok = spawn_ok && map.get(&id).is_some_and(|r| r.epoch == epoch && (r.gen == gen || r.gen == 0));
        if ok {
            self.expected_exits.lock().insert(id);
        } else {
            log::info!("terminal {id}: a holder verdict for a spawn that is no longer running stamps nothing");
        }
        ok
    }
    /// This terminal's current spawn is held (its hook epoch bump may still
    /// be staged — it is hooked all the same).
    pub(super) fn persist_held_spawn(&self, id: Uuid) -> bool {
        self.persist.lock().contains_key(&id)
    }

    /// Spawn `gen` of terminal `id` is held and its holder attached.
    pub(super) fn persist_attached_spawn(&self, id: Uuid, gen: u64) -> bool {
        // R16 integration: a proven absence counts too — its holder answered
        // over this very link, authenticated without interaction.
        self.persist.lock().get(&id).is_some_and(|r| (r.gen == gen || r.gen == 0) && (r.attached.is_some() || r.absent_seen))
    }

    /// R16 integration (A10 x B3, Astra 4): an ATTACH-ONLY launch's holder
    /// proved the known session absent (`hnote` kind `absent`, stamped with
    /// this launch's nonce; the attach client exits `ATTACH_ABSENT_RC`). True
    /// when the note was an absence note (consumed, whatever it settled).
    ///
    /// Settled for exactly the runtime it was stamped for, and only while
    /// its authorization stands (an End, Kill or Delete committed meanwhile
    /// leaves the record theirs): the record's session is no longer live
    /// (`session_live`, `pending`, mark and instance cleared — durably, the
    /// ordered save the tombstone guards), said on the tab, and the spawn's
    /// exit starts the reconnect ladder, whose launch plans a NEW incarnation
    /// with its own `LaunchAuth` (`next_incarnation`: a fresh id, `--create`).
    /// The attach-only command itself never creates. R15's creating
    /// reattach made the new session inside the authorized command.
    fn persist_attach_absent(&self, id: Uuid, gen: u64, token: &str, json: &[u8]) -> bool {
        let Some(Verb::Note(note)) = verbs::decode(verbs::HNOTE, json) else { return false };
        if note.kind != verbs::NOTE_ABSENT {
            return false;
        }
        let settled = {
            let mut map = self.persist.lock();
            match map.get_mut(&id) {
                Some(rt)
                    if (rt.gen == gen || rt.gen == 0)
                        && !token.is_empty()
                        && token == rt.nonce
                        && rt.attach_only
                        && rt.attached.is_none()
                        && rt.hexit.is_none()
                        && rt.kicked.is_none()
                        && rt.launch_auth.is_none_or(|a| a.valid()) =>
                {
                    rt.absent_seen = true;
                    rt.expect_reattach = false;
                    // What the user typed while the link was down belongs to
                    // the connection that creates the replacement: its chain
                    // must not type behind it either (H1).
                    if rt.typed_ahead {
                        note_typed_while_down(id);
                    }
                    rt.file.session_live = false;
                    rt.file.pending = false;
                    rt.file.mark = None;
                    rt.file.mark_off = None;
                    rt.file.inst.clear();
                    Some((rt.epoch, SaveJob::of(id, rt)))
                }
                _ => None,
            }
        };
        let Some((epoch, job)) = settled else {
            log::info!("terminal {id}: an absence note not stamped for an attach-only launch of this spawn ignored");
            return true;
        };
        #[cfg(test)]
        super::testpoint::hit_for("attach-absent-settled", id);
        absent_recreate_mark(id);
        let _ = self.persist_run(job);
        log::info!("terminal {id}: the held session is gone from the host (proven absent) — a new one is started by a separate launch");
        self.persist_status_for(id, epoch, |s| {
            s.held = false;
            s.retry = true;
            set_note(s, "the held session was gone (server restarted or session ended) — a new one starts".into());
        });
        true
    }

    /// The re-delivery window is open (no typing side effects).
    pub(super) fn persist_replaying(&self, id: Uuid) -> bool {
        self.persist.lock().get(&id).is_some_and(|r| r.replaying.is_some())
    }

    /// Inside the re-delivery window of a reattach that asked for no mark:
    /// the hooks arriving are the session's whole past (see
    /// `PersistRt::history_hooks_off`) — not processed.
    /// (R11: production reads the window inside `persist_history_apply`,
    /// with its identity; this is the tests' view of it.)
    #[cfg(test)]
    pub(super) fn persist_history_hook(&self, id: Uuid) -> bool {
        self.persist.lock().get(&id).is_some_and(|r| r.replaying.is_some() && r.history_hooks_off)
    }

    /// J2: a hook of a markless reattach's re-delivered past. It only ever
    /// rebuilds RECORDS, in the history scratch — no live effect of any
    /// kind (no completion state, no checkpoint write, no cwd, no waiter,
    /// no CLI block, no token retirement, no liveness, nothing typed).
    /// True = it was history and has been handled.
    pub(super) fn persist_history_apply(&self, id: Uuid, abs_off: u64, ev: &blocks::BlockEvent) -> bool {
        // R11 (B1-4): the history window this hook belongs to — its runtime
        // and the replay window's own instant — judged again in the hold
        // that records it (R10 checked the window, then mutated whatever
        // runtime and window were there by then).
        let window = self
            .persist
            .lock()
            .get(&id)
            .filter(|r| r.history_hooks_off)
            .and_then(|r| r.replaying.map(|t| (r.epoch, t)));
        let Some((epoch, opened)) = window else { return false };
        #[cfg(test)]
        super::testpoint::hit_for("history-hook-judged", id);
        let tokened = !matches!(ev.verb, blocks::HookVerb::PromptStart);
        if tokened && self.blocks.lock().get(&id).and_then(|s| s.scope_of(&ev.token)).is_none() {
            return true; // not the session's own shells: dropped
        }
        let now = super::now_ms();
        // K6: a history window whose splice did not run (a typed reattach
        // the splice was not allowed for, an incomplete image) still keeps
        // its past — in a scratch made now (the store is read first, the
        // persist lock after: never both).
        let fresh = if self.persist.lock().get(&id).is_some_and(|r| r.history.is_none()) {
            self.blocks.lock().get(&id).map(|s| s.history_scratch())
        } else {
            None
        };
        let mut map = self.persist.lock();
        let Some(rt) = map.get_mut(&id).filter(|r| r.epoch == epoch && r.history_hooks_off && r.replaying == Some(opened)) else {
            return true;
        };
        if rt.history.is_none() {
            rt.history = fresh.map(|store| HistoryScratch { epoch, store });
        }
        let Some(scratch) = rt.history.as_mut().map(|h| &mut h.store) else { return true };
        match &ev.verb {
            blocks::HookVerb::Exec { cmd } => {
                // M8: the record's shell, by the token its hook spoke with.
                scratch.open_block_from(blocks::shell_id(&ev.token), cmd.clone(), abs_off, now);
            }
            blocks::HookVerb::Pre { exit, n, cwd, .. } => {
                scratch.on_pre_from(blocks::shell_id(&ev.token), *exit, *n, cwd.clone(), abs_off, now);
            }
            blocks::HookVerb::PromptStart => {
                scratch.on_prompt_start(abs_off, now);
            }
            _ => {}
        }
        true
    }

    /// J2/K6: the history window ended: its records join the live store
    /// by identity (`BlockStore::adopt_history`) — the ones the splice
    /// removed AND the ones never seen (run while Pulse was away), a
    /// retained open record closed if it ended meanwhile — never anything
    /// the store already has.
    ///
    /// R10: only into the store of the spawn the history was recorded for
    /// (the scratch's block epoch): a store rotated since (a relaunch) is
    /// another spawn's, and the old history is dropped, not merged into it.
    /// R11 (B1-4): and only while the held RUNTIME it was recorded for is
    /// still the terminal's — judged in the same hold that merges it
    /// (persist → blocks). A block epoch spans every typed episode of a
    /// tab, and a held reattach: it alone cannot tell them apart.
    fn persist_history_adopt(&self, id: Uuid, scratch: Option<HistoryScratch>) {
        let Some(HistoryScratch { epoch, store: mut scratch }) = scratch else { return };
        scratch.flush_pending_close();
        let (snap, n, cli_closed) = {
            let pmap = self.persist.lock();
            if !rt_is(&pmap, id, epoch) {
                log_after(pmap, || log::info!("terminal {id}: a reattach's history belongs to a replaced session runtime — not adopted"));
                return;
            }
            let merged = {
                let mut map = self.blocks.lock();
                match map.get_mut(&id) {
                    Some(s) if s.epoch != scratch.epoch => None,
                    Some(s) => {
                        let (n, closed) = s.adopt_history(&scratch);
                        // The snapshot is taken in the merge's own hold (its
                        // save is ordered per file by that snapshot, CD-4).
                        Some(((n > 0).then(|| s.snapshot()), n, closed))
                    }
                    None => Some((None, 0, Vec::new())),
                }
            };
            let Some((snap, n, closed)) = merged else {
                log_after(pmap, || log::info!("terminal {id}: a reattach's history belongs to a replaced spawn — not adopted"));
                return;
            };
            // M8: a retained record the history closed ended while Pulse was
            // away — an inner CLI that was running in it is over (no resume
            // is offered). R12 (B1-4, Astra 6): compare-and-remove the EXACT
            // CLI key that record carried, in the persist hold that judged
            // the runtime (persist → cli_blocks, a leaf; blocks released):
            // R11 cleared it by id after every lock was gone, and compared
            // and removed in two acquisitions — a successor's CLI key
            // installed meanwhile was cleared for a record it never had.
            let cli_closed = {
                let mut cli = self.cli_blocks.lock();
                let hit = closed.iter().filter(|r| r.end_off.is_some()).map(|r| (r.epoch, r.start_off)).find(|k| cli.get(&id) == Some(k));
                if hit.is_some() {
                    cli.remove(&id);
                }
                hit
            };
            (snap, n, cli_closed)
        };
        #[cfg(test)]
        super::testpoint::hit_for("history-merged", id);
        if let Some(key) = cli_closed {
            // The removal above was this record's own: its follow-ons are
            // too — R13 (B3, Astra 5, Neon 2 N12-4a): each judged against
            // its OWN owner, never by id (a successor may own a CLI by now).
            self.cli_block_ended(id, key);
        }
        if let Some(s) = snap {
            s.save(id);
            log::info!("terminal {id}: {n} command record(s) rebuilt or closed from the session's past");
            self.notify_blocks_if_current(id, epoch, &s);
        }
    }

    /// R13 (B3, Astra 5, Neon 2 N12-4a): the follow-ons of CLI block `key`
    /// of terminal `id` having ended, for a caller that has just
    /// compare-and-removed exactly that key from `cli_blocks` (in one hold).
    /// Each is versioned by its actual owner, never applied by id:
    ///  - the terminal's `inner_cli` is cleared only while NO CLI block is
    ///    owned again — judged and applied in one `state` hold (state →
    ///    cli_blocks, forward): a successor's CLI inserts its key BEFORE it
    ///    sets its `inner_cli`, so it is either seen here (left alone) or
    ///    sets its own after this clear;
    ///  - the resume sidecar is deleted only while it is THIS block's
    ///    (`block_key == key`), compared and removed under the sidecar
    ///    files' own guard, which every sidecar save takes.
    ///
    /// R12 ran both by id after every lock was gone: a successor's CLI and
    /// resume sidecar, installed meanwhile, were erased.
    pub(super) fn cli_block_ended(&self, id: Uuid, key: (u32, u64)) {
        let mut save = None;
        let changed = {
            let mut state = self.state.lock();
            if self.cli_blocks.lock().contains_key(&id) {
                false
            } else {
                match state.terminal_mut(id) {
                    Some(t) if !matches!(t.kind, TermKind::Claude { .. }) && t.inner_cli.is_some() => {
                        t.inner_cli = None;
                        save = Some(self.state_snapshot(&state));
                        true
                    }
                    _ => false,
                }
            }
        };
        self.write_state(save, "inner_cli cleared (its CLI block ended)");
        if changed {
            self.broadcast_snapshot();
        }
        super::remote_probe::delete_sidecar_of(id, key);
    }

    /// R13 (B3): compare-and-remove CLI block `key` of terminal `id` in ONE
    /// `cli_blocks` hold and, when it was the one held, run its follow-ons
    /// (`cli_block_ended`). Returns whether it was. R12's
    /// `clear_cli_block_on_close` compared and removed in two acquisitions.
    pub(super) fn cli_block_close_if(&self, id: Uuid, key: (u32, u64)) -> bool {
        let hit = {
            let mut cli = self.cli_blocks.lock();
            let hit = cli.get(&id) == Some(&key);
            if hit {
                cli.remove(&id);
            }
            hit
        };
        if hit {
            self.cli_block_ended(id, key);
        }
        hit
    }

    /// R12 (B1-4): publish the full block state `s` to the attached clients
    /// only while it is STILL the store's state and runtime `epoch` still
    /// the terminal's — judged under the `clients` lock that enqueues it
    /// (clients → persist → blocks, forward): every other block publication
    /// enqueues under that lock too, so a newer one is either seen here (and
    /// this older snapshot dropped) or enqueued after this one. R11 notified
    /// after every lock was released: an older merge could overwrite a
    /// newer state in the GUI.
    fn notify_blocks_if_current(&self, id: Uuid, epoch: u64, s: &blocks::BlockStore) {
        let Some(frame) = frame_bytes(&D2C::Blocks { id, epoch: s.epoch, full: true, recs: s.recs.clone() }) else { return };
        let clients = self.clients.lock();
        #[cfg(test)]
        super::testpoint::hit_for("history-notify", id);
        if !rt_is(&self.persist.lock(), id, epoch) {
            return;
        }
        let current = self.blocks.lock().get(&id).is_some_and(|c| c.epoch == s.epoch && c.recs == s.recs);
        if !current {
            return;
        }
        for client in clients.iter() {
            if client.alive.load(Ordering::Relaxed) && client.attached.lock().contains(&id) {
                client.enqueue(&frame);
            }
        }
    }
    /// A shell token-checked hook is about to be processed. If it carries
    /// the STAGED rotation's token, the plain fresh shell spoke (the holder
    /// was missing on the host, or created a new session): commit today's
    /// launch rotation, F2 arming and notices first, exactly as launch()
    /// would have done eagerly.
    pub(super) fn persist_before_hook(&self, id: Uuid, token: &str) {
        self.typed_candidate_spoke(id, token);
        // Checkpoint writes happen after the persist lock is released.
        let mut deferred: Option<SaveJob> = None;
        // (The host cache is written after the persist lock is gone — G11.)
        let mut forget_host: Option<String> = None;
        // R14 (B1, Astra 3a): the retirement this fallback owes the record,
        // kept until it is on disk (see `RETIRE_DUE`).
        let mut owed: Option<(Uuid, RetireDue)> = None;
        let staged = {
            let mut map = self.persist.lock();
            let Some(rt) = map.get_mut(&id) else { return };
            // R16 (B1, Neon 1 F2, Neon 2 N15-1, Astra 3): a `created:false`
            // settle left attach candidates unresolved (`attach_alts`, also in
            // the record): the found shell's first hook says which it carries.
            //  - the assumed outer token: the others are retired;
            //  - another candidate: it IS the shell's — the block store's
            //    outer scope is retargeted to it in this hold (persist →
            //    blocks; its records and epoch kept, its verification left to
            //    this very hook), the record names it as the outer token
            //    (J5), and the others — the wrongly assumed one included —
            //    are retired.
            // Either way durably (the record's `pending_alts` cleared, the
            // retired ones remembered; a SaveJob after this hold). R15's swap
            // read the staging the settle had already consumed: dead code —
            // every hook of a shell carrying the second candidate rejected.
            if rt.attached == Some(false) && rt.typed.is_none() && !token.is_empty() && !rt.attach_alts.is_empty() {
                let hit = rt.attach_alts.iter().any(|t| t == token);
                if hit || rt.file.outer_token == token {
                    let mut retired: Vec<String> = std::mem::take(&mut rt.attach_alts);
                    if hit {
                        retired.push(std::mem::replace(&mut rt.file.outer_token, token.to_string()));
                        if let Some(s) = self.blocks.lock().get_mut(&id) {
                            let (_, nested) = s.tokens();
                            s.restore_tokens(token.to_string(), nested, &[]);
                        }
                    }
                    retired.retain(|t| !t.is_empty() && t != token);
                    for t in retired {
                        if !rt.file.retired_tokens.contains(&t) {
                            rt.file.retired_tokens.push(t);
                        }
                    }
                    let over = rt.file.retired_tokens.len().saturating_sub(RETIRED_KEEP);
                    rt.file.retired_tokens.drain(..over);
                    rt.file.pending_alts.clear();
                    rt.attach_tokens.clear();
                    rt.shells_gen += 1;
                    deferred = Some(SaveJob::of(id, rt));
                    #[cfg(test)]
                    super::testpoint::note_gen("attach-alt-resolved", id, u64::from(hit));
                }
            }
            let is_new = rt.staged.as_ref().is_some_and(|s| s.rotation.as_ref().is_some_and(|(t, _)| t == token));
            if !is_new && deferred.is_none() {
                return;
            }
            if is_new && rt.attached.is_none() {
                forget_host = Some(host_key(&rt.program, &rt.args));
                // The journal from here on is a plain shell's: a later
                // reattach of the old holder must never splice it away
                // (nor restore that holder's tokens over this shell's).
                rt.file.mark = None;
                rt.file.mark_off = None;
                rt.file.inst.clear();
                // R14 (B1, Astra 3a): this plain shell RAN the launch's rc —
                // the creation token is its identity now, consumed. It is
                // retired in the record in this same hold, and an unsettled
                // incarnation it was minted for is abandoned (its id stays
                // a listable, adoptable orphan in the vault — the attach-only
                // recovery candidate, should its holder exist after all):
                // the next launch mints its own id, secret and token, so no
                // later creation runs this shell's identity (two real shells
                // with one command-open identity, D6).
                //
                // R15 (B2, Astra 6, Neon 1 F2): the retirement is OWED from
                // this hold on (`RETIRE_DUE`, registered before the persist
                // lock is released — a concurrent plan applies it), and
                // reaches the disk by a read-modify-write of the record as
                // it is then (`update_now`), settled only once that write
                // succeeded. R14 owed it only after its ordered save had
                // FAILED (a plan in between reused the token), and an ordered
                // save skipped behind a newer sequence dropped it silently.
                // (Every launch runs its own token anyway — R15 B2 — so
                // even a retirement lost with the process hands the token to
                // no other shell.)
                let abandon = (!rt.file.session_live).then_some(rt.file.hold_id).flatten();
                let due = RetireDue { token: token.to_string(), abandon };
                due.apply(&mut rt.file);
                retire_due_add(rt.file_id, due.clone());
                owed = Some((rt.file_id, due));
                deferred = Some(SaveJob::of(id, rt));
            }
            if is_new {
                rt.staged.take().map(|st| (st, rt.epoch))
            } else {
                None
            }
        };
        if forget_host.is_some() {
            log::info!(
                "terminal {id}: the fresh shell spoke without a session holder — this connection is not persistent (the holder will be re-checked on the host)"
            );
        }
        if let Some(key) = forget_host {
            host_put(&key, |e| e.ok_ms = 0);
        }
        #[cfg(test)]
        if owed.is_some() {
            super::testpoint::hit_for("fallback-settled", id);
        }
        if let Some(j) = deferred {
            let _ = self.persist_run(j);
        }
        if let Some((fid, due)) = owed {
            retire_due_write(id, fid, due);
        }
        if let Some((mut st, epoch)) = staged {
            if self.persist.lock().get(&id).is_some_and(|r| r.typed_ahead) && st.f2.take().is_some() {
                log::info!("terminal {id}: you typed while it connected — the nested chain is not re-typed");
            }
            self.persist_commit_staged(id, epoch, st);
            self.persist_release_input(id, epoch, "the fresh shell spoke", true);
            if self.persist.lock().get(&id).is_some_and(|r| r.epoch == epoch && r.attached.is_none()) {
                self.persist_status_for(id, epoch, |s| {
                    s.held = false;
                    set_generic_note(s, "not persistent this time: the session holder was missing on the host".into());
                });
            }
        }
    }

    /// R10 (B1/B2): a typed runtime's CANDIDATE shell spoke — with a token
    /// Pulse minted for this runtime's creation (recorded before it was
    /// typed) that the store does not carry yet. Settled HERE, before the
    /// hook is classified, so the hook is accepted at the typed depth:
    ///  - no `hattach` came (`attached` None): the attach client fell back
    ///    to a plain shell running the promotion's rc (refused, could not
    ///    start, or its secret read timed out) — that shell carries the
    ///    creation token. It is installed at its depth, the input held for
    ///    the promotion is released to it (its own hook spoke), and THIS
    ///    runtime (by epoch) ends: the ssh is not persistent this time, and
    ///    the fallback shell is never promoted again (R9 rejected its hooks:
    ///    the init that should have ended the hold was dropped). R11
    ///    (B1-6): the token is RETIRED in the record in the same hold — the
    ///    fallback shell is its incarnation, so no later creation may run it
    ///    (two real shells would share one command-open identity, D6): an
    ///    unsettled incarnation is abandoned (its id stays listable as an
    ///    orphan; the next promotion mints a new id and token), a live
    ///    record forgets it as its creation candidate;
    ///  - a reattach found a holder an unsettled earlier creation made
    ///    (`typed_alt`): its shell carries that creation's token — adopted
    ///    at the typed depth and recorded as the session's own. R11 (B1-1):
    ///    with the found instance (`inst`, until now left naming the
    ///    recorded one) and nothing of the old instance's shells (its
    ///    subtree tokens, verification, completion, markers, mark);
    ///  - R11 (B1-1): the RECORDED token spoke while that candidate was
    ///    unresolved: the found holder runs the recorded session after all
    ///    (its record had a stale instance) — the candidate is dropped and
    ///    the found instance committed.
    fn typed_candidate_spoke(&self, id: Uuid, token: &str) {
        if token.is_empty() {
            return;
        }
        enum Spoke {
            FellBack,
            Alt,
            Recorded,
        }
        let deferred: Option<SaveJob>;
        // R12 (B1-1): the retirement this settlement owes the record, kept
        // until it is on disk (see `RETIRE_DUE`).
        let mut owed: Option<(Uuid, RetireDue)> = None;
        let fallback = {
            let mut map = self.persist.lock();
            let Some(rt) = map.get_mut(&id) else { return };
            let Some((depth, _)) = rt.typed.clone() else { return };
            let spoke = match rt.attached {
                None if rt.typed_new_token == token => Spoke::FellBack,
                Some(false) if !rt.typed_alt.is_empty() && rt.typed_alt == token => Spoke::Alt,
                Some(false) if !rt.typed_alt.is_empty() && rt.typed_slot == token => Spoke::Recorded,
                _ => return,
            };
            if !matches!(spoke, Spoke::Recorded) {
                if let Some(s) = self.blocks.lock().get_mut(&id) {
                    if s.scope_of(token).is_none() {
                        s.unverify_from(depth);
                        s.install_at(depth, token.to_string());
                    }
                }
            }
            rt.typed_slot = token.to_string();
            match spoke {
                Spoke::FellBack => {
                    if !rt.file.retired_tokens.iter().any(|t| t == token) {
                        rt.file.retired_tokens.push(token.to_string());
                        let over = rt.file.retired_tokens.len().saturating_sub(RETIRED_KEEP);
                        rt.file.retired_tokens.drain(..over);
                    }
                    if rt.file.pending_token == token {
                        rt.file.pending_token.clear();
                    }
                    let abandon = (!rt.file.session_live).then_some(rt.file.hold_id).flatten();
                    if !rt.file.session_live {
                        // The unsettled incarnation this creation was for is
                        // abandoned: the next promotion starts a new one.
                        rt.file.pending = false;
                        if rt.file.typed_token == token {
                            rt.file.typed_token.clear();
                        }
                    }
                    // R15 (B2, Neon 1 F2): owed from THIS hold (a concurrent
                    // promotion applies it), written to the record on disk
                    // below (`retire_due_write`).
                    let due = RetireDue { token: token.to_string(), abandon };
                    retire_due_add(rt.file_id, due.clone());
                    owed = Some((rt.file_id, due));
                    deferred = Some(SaveJob::of(id, rt));
                    Some((rt.epoch, rt.auth_withheld))
                }
                Spoke::Alt => {
                    rt.typed_alt.clear();
                    rt.file.typed_token = token.to_string();
                    rt.file.pending_token.clear();
                    rt.file.inst = rt.inst.clone();
                    rt.file.pending_inst.clear();
                    rt.file.mark = None;
                    rt.file.mark_off = None;
                    rt.file.outer_token.clear();
                    rt.file.nested_tokens.clear();
                    rt.file.comp_shells.clear();
                    rt.file.nested_open = false;
                    rt.file.cli_block = None;
                    rt.file.hooks_verified = false;
                    rt.file.verified_tokens.clear();
                    rt.shells_gen += 1;
                    deferred = Some(SaveJob::of(id, rt));
                    None
                }
                Spoke::Recorded => {
                    rt.typed_alt.clear();
                    rt.file.pending_token.clear();
                    rt.file.inst = rt.inst.clone();
                    rt.file.pending_inst.clear();
                    rt.file.mark = None;
                    rt.file.mark_off = None;
                    rt.shells_gen += 1;
                    deferred = Some(SaveJob::of(id, rt));
                    None
                }
            }
        };
        if let Some(j) = deferred {
            if fallback.is_none() {
                log::info!("terminal {id}: the reattached typed shell's identity is settled by its own hook");
            }
            #[cfg(test)]
            if owed.is_some() {
                super::testpoint::hit_for("typed-fallback-settled", id);
            }
            let _ = self.persist_run(j);
            // R12 (B1-1, Astra 1): a retirement that did not reach the disk
            // is never forgotten — the runtime goes below, and the next
            // promotion reads the disk, which still names this token as the
            // creation candidate (R11 ignored the failure: the next creation
            // ran the fallback shell's token). It is owed to the record until
            // a write of it succeeds (`typed_arm_reserved` applies it first).
            // R15 (B2, Neon 1 F2): owed since the settlement's hold, and
            // written as a read-modify-write of the record on disk — R14
            // registered it only after the ordered save had failed, and lost
            // it when that save was skipped behind a newer write.
            if let Some((fid, due)) = owed {
                retire_due_write(id, fid, due);
            }
            #[cfg(test)]
            if fallback.is_none() {
                super::testpoint::hit_for("candidate-adopted", id);
            }
        }
        let Some((epoch, withheld)) = fallback else { return };
        log::info!("terminal {id}: the typed session holder did not attach — this ssh is not persistent this time");
        typed_fellback_set(id, token);
        // The remote fallback shell itself spoke (its first hook).
        self.persist_release_input(id, epoch, "the promotion fell back to a plain shell", true);
        let ended = {
            // R14 (B6): retired inside the ownership boundary (owner → persist).
            let owner = rt_owner(id);
            let _owned = own(&owner, id);
            let mut map = self.persist.lock();
            if rt_is(&map, id, epoch) {
                // The promotion flag in the same hold (a successor's own
                // promotion, begun after this removal, keeps its flag).
                typed_promotion_done(id);
                map.remove(&id).is_some()
            } else {
                false
            }
        };
        if ended {
            self.persist_status_after(id, epoch, |s| {
                s.held = false;
                // R12 (B1-3): a withheld credential says why it fell back.
                if withheld {
                    set_note(s, AUTH_WITHHELD_NOTE.into());
                } else {
                    set_generic_note(s, "not persistent this time: the session holder did not attach".into());
                }
            });
        }
    }

    /// Apply launch()'s fresh-shell side effects that a held launch staged.
    ///
    /// R11 (B1-4): on behalf of held runtime `epoch` only — each effect is
    /// judged against the runtime in the SAME hold that applies it (the
    /// rotation and the leaf markers under `persist`; the chain arm under
    /// `sessions → persist → reestablish`; the notices under `sessions →
    /// preface → persist`). A continuation whose runtime was replaced
    /// meanwhile (a relaunch, a new typed episode) touches nothing of the
    /// successor's store, chain or preface.
    /// R14 (B4, Astra 7): runtime `epoch`'s live maps are its own shells
    /// now — snapshots of them may enter its record again.
    fn persist_identity_restored(&self, id: Uuid, epoch: u64) {
        if let Some(rt) = self.persist.lock().get_mut(&id).filter(|r| r.epoch == epoch) {
            rt.identity_restoring = false;
        }
    }

    fn persist_commit_staged(&self, id: Uuid, epoch: u64, st: Staged) {
        if let Some((token, abs)) = st.rotation {
            let pre = self.block_store_preload(id);
            let snap = {
                let map = self.persist.lock();
                if !rt_is(&map, id, epoch) {
                    log_after(map, || log::info!("terminal {id}: a replaced session runtime's staged launch effects dropped"));
                    return;
                }
                let snap = {
                    let mut blocks = self.blocks.lock();
                    let store = blocks.entry(id).or_insert_with(|| pre.unwrap_or_else(blocks::BlockStore::empty));
                    store.rotate(token);
                    store.close_dangling(abs, now_ms());
                    (!store.recs.is_empty() || store.epoch > 1).then(|| store.snapshot())
                };
                // A fresh process tree: the runtime nested-episode marker and
                // the CLI block key belong to the dead one. (Leaves, one at
                // a time, under the same persist hold.)
                self.nested_open.lock().remove(&id);
                self.cli_blocks.lock().remove(&id);
                snap
            };
            if let Some(s) = snap {
                s.save(id);
                self.notify_blocks(id, true, Vec::new());
            }
        }
        if let Some((steps, resume)) = st.f2 {
            // R12 (Astra lock table): the entry is built and armed under
            // `sessions → persist → reestablish`; its diagnostic is emitted
            // after they are released (R11 logged under them).
            let armed = {
                let sessions = self.sessions.lock();
                let spawn_gen = sessions.get(&id).map(|s| s.gen).unwrap_or(0);
                let map = self.persist.lock();
                #[cfg(test)]
                super::testpoint::hit_for("staged-chain-held", id);
                if rt_is(&map, id, epoch) {
                    super::reestablish::reestablish_entry(id, steps, resume, spawn_gen).map(|e| {
                        let line = super::reestablish::armed_line(id, &e);
                        self.reestablish.lock().insert(id, e);
                        line
                    })
                } else {
                    None
                }
            };
            if let Some(line) = armed {
                log::info!("{line}");
            }
        }
        if !st.notices.is_empty() {
            if let Some(s) = self.sessions.lock().get(&id) {
                let mut p = s.preface.lock();
                if rt_is(&self.persist.lock(), id, epoch) {
                    for n in &st.notices {
                        for line in n.lines() {
                            p.push_info_line(line);
                        }
                    }
                }
            }
        }
    }

    /// One holder verb, in stream order, from the ingest thread (journal
    /// lock released). `abs` = absolute journal offset just past the verb's
    /// OSC; `alt` = the stream is on the alternate screen there. Returns the
    /// offset shift a splice applied to everything after the verb (callers
    /// add it to the offsets of later events in the same chunk).
    pub fn on_holder_event(&self, id: Uuid, gen: u64, at: HolderAt, ev: &blocks::BlockEvent) -> i64 {
        let blocks::HookVerb::Holder { verb, json } = &ev.verb else { return 0 };
        let (verb, json, token, abs, alt) = (verb.as_str(), json.as_slice(), ev.token.as_str(), at.abs, at.alt);
        // R13 (Opus A R12-1, B2): a nested reader's "no hooks here" note,
        // under its injection's own token (agreed with Section A).
        if verb == verbs::HNOTE && self.nesthook_nohook_note(id, gen, token, json) {
            return 0;
        }
        if verb == verbs::HNOTE && self.inband_note(id, token, json) {
            return 0;
        }
        if verb == verbs::HNOTE && self.persist_kill_ack(id, token, json) {
            return 0;
        }
        if verb == verbs::HNOTE && self.typed_promo_note(id, gen, token, json) {
            return 0;
        }
        // R16 integration (A10): an attach-only attach's proof of absence is
        // stamped with the launch NONCE (it comes before any `hauth`) —
        // consumed here, before the generic note handler would show it as
        // "server: …".
        if verb == verbs::HNOTE && self.persist_attach_absent(id, gen, token, json) {
            return 0;
        }
        // Only the CURRENT spawn's holder token is trusted: a `cat` of an old
        // journal, or a program printing holder verbs, is inert.
        let trusted = self
            .persist
            .lock()
            .get(&id)
            .filter(|r| (r.gen == gen || r.gen == 0) && holder_token_ok(verb, token, &r.htok, &r.nonce))
            .map(|r| r.epoch);
        let Some(epoch) = trusted else {
            log::debug!("terminal {id}: holder verb {verb} with an unknown token ignored");
            return 0;
        };
        #[cfg(test)]
        super::testpoint::hit_for("holder-trusted", id);
        // R10 (the cross-cutting rule): every verb below mutates ONLY the
        // runtime it was trusted for — `epoch`, compared again in the same
        // hold as each mutation. A successor that replaced it meanwhile is
        // left exactly as it is: its state, its checkpoint, its status.
        match verbs::decode(verb, json) {
            Some(Verb::Auth) => {
                if let Some(rt) = self.persist.lock().get_mut(&id).filter(|r| r.epoch == epoch) {
                    rt.hauth_seen = true;
                }
                self.persist_answer_auth(id, epoch, AuthAsk::of(json));
                0
            }
            Some(Verb::Attach(info)) => self.persist_on_attach(id, epoch, abs, info),
            Some(Verb::Mark(m)) => {
                let end_replay = {
                    let mut map = self.persist.lock();
                    let Some(rt) = map.get_mut(&id).filter(|r| r.epoch == epoch) else { return 0 };
                    // Only QUIET marks become checkpoint candidates: through
                    // ConPTY, output that followed a mark in the same input
                    // chunk can be painted BEFORE the mark is passed through
                    // (field-found: a streaming-time cut lost a line). A mark
                    // placed after ≥100ms of quiet has nothing to reorder.
                    // (A typed session's tab journal is never spliced, so
                    // there the newest mark of any kind is the best `since`:
                    // the fewest lines re-sent, and none can be lost.)
                    // (The typed lane splices too now — same rule.)
                    if accept_as_checkpoint(&m) {
                        rt.last_mark = Some(MarkRec { inst: rt.inst.clone(), m: m.m, off: abs, alt });
                    }
                    rt.replaying
                };
                // The window this mark closes is the one open NOW, in this
                // runtime — not one a later attach may open in its place.
                if let Some(opened) = end_replay {
                    self.persist_end_replay_window(id, epoch, "the holder's post-image mark", Some(HoldWindow::Replaying(opened)));
                }
                0
            }
            Some(Verb::Exit(e)) => {
                // Deliberate: on_exit consumes the stamp, so the dying ssh
                // can never qualify for auto-reconnect. (A typed session's
                // tab is a pwsh/cmd that keeps running: nothing to stamp.)
                let (typed, job) = {
                    let mut map = self.persist.lock();
                    if !rt_is(&map, id, epoch) {
                        log_after(map, || log::info!("terminal {id}: a holder exit for a replaced session runtime ignored"));
                        return 0;
                    }
                    let Some(rt) = map.get_mut(&id) else { return 0 };
                    rt.hexit = Some(e.code);
                    rt.file.session_live = false;
                    rt.file.pending = false;
                    rt.file.mark = None;
                    rt.file.mark_off = None;
                    rt.file.inst.clear();
                    rt.file.pending_inst.clear();
                    (rt.typed.is_some(), SaveJob::of(id, rt))
                };
                log::info!("terminal {id}: the remote session ended (exit {}) — no reconnect", e.code);
                if !typed {
                    self.mark_expected_exit_for(id, epoch, gen);
                }
                let _ = self.persist_run(job);
                self.persist_status_for(id, epoch, |s| {
                    s.held = false;
                    set_note(s, String::new());
                });
                0
            }
            Some(Verb::Kick(k)) => {
                let by: String = k.by.chars().filter(|c| !c.is_control()).take(64).collect();
                let by = if by.is_empty() { "another device".to_string() } else { by };
                let typed = {
                    let mut map = self.persist.lock();
                    let Some(rt) = map.get_mut(&id).filter(|r| r.epoch == epoch) else {
                        log::info!("terminal {id}: a holder kick for a replaced session runtime ignored");
                        return 0;
                    };
                    rt.kicked = Some(by.clone());
                    rt.typed.is_some()
                };
                log::info!("terminal {id}: the remote session was taken over by {by} — not reconnecting");
                if !typed {
                    self.mark_expected_exit_for(id, epoch, gen);
                }
                // Retry restarts a Pulse ssh terminal; a typed ssh lives in
                // the user's own shell — Pulse never types it again.
                self.persist_status_for(id, epoch, |s| {
                    s.held = false;
                    s.elsewhere = true;
                    s.retry = !typed;
                    set_note(s, if typed {
                        format!("attached elsewhere ({by}) — run the ssh again here to take it back")
                    } else {
                        format!("attached elsewhere ({by}) — Retry reattaches here")
                    });
                });
                0
            }
            Some(Verb::Note(n)) => {
                // Server-supplied text: bounded, control characters out,
                // and said to come from the server.
                let text: String = n.text.chars().filter(|c| !c.is_control()).take(200).collect();
                if !text.is_empty() {
                    // R11 (B1-4): judged and published in one state hold.
                    self.persist_status_for(id, epoch, |s| set_note(s, format!("server: {text}")));
                }
                0
            }
            None => 0,
        }
    }

    /// An in-band kill's acknowledgement (its own one-shot token): retire
    /// that queued kill — and only on "killed"/"absent" for an id this
    /// connection actually carried.
    fn persist_kill_ack(&self, id: Uuid, token: &str, json: &[u8]) -> bool {
        let Some(Verb::Note(note)) = verbs::decode(verbs::HNOTE, json) else { return false };
        let ids = match KILL_PHASE.lock().as_ref().and_then(|m| m.get(&id)) {
            Some((tok, ids, _)) if !token.is_empty() && tok == token => ids.clone(),
            _ => return false,
        };
        if note.kind != "kill" {
            return true;
        }
        #[cfg(test)]
        super::testpoint::hit_for("kill-ack-checked", id);
        if note.text == "done" {
            // The kills ran (each acknowledged or still queued): now the
            // promotion this connection was going to do. R10: the phase
            // this acknowledgement's token belongs to, checked and removed
            // in ONE hold (R9 removed whatever phase the id had by then).
            let ep = {
                let mut g = KILL_PHASE.lock();
                match g.as_mut() {
                    Some(m) if m.get(&id).is_some_and(|(tok, _, _)| tok == token) => m.remove(&id).map(|(_, _, ep)| ep),
                    _ => None,
                }
            };
            if let Some(ep) = ep {
                self.typed_arm(ep);
            }
        } else if let Some(k) = kill_ack_target(&note.text, &ids) {
            if pending_ack(k) {
                log::info!("terminal {id}: queued remote session {k} acknowledged ended");
            }
        }
        true
    }

    /// `hauth`: answer the attach client's credential read. Through the PTY
    /// writer lock — the single serialized input path — so no keystroke can
    /// split it, and so the ONE decision per read (credential or refusal,
    /// `AuthState`) and its write are a single step on the byte stream.
    ///
    /// N2: bound to the runtime whose holder asked (`epoch`), its spawn
    /// (the writer still the session's, its generation exactly the
    /// runtime's — 0, not yet bound, is no spawn) and, for a typed runtime,
    /// its episode EXACTLY in front (the nested world open, the login
    /// shell's token at its depth, nothing deeper) — all judged under the
    /// writer. Anything else and NOTHING is typed: the reader then waits
    /// out its close notice unanswered and ends its connection (A3: no
    /// fallback without a refusal). R12 (B1-3): a typed episode's
    /// credential further needs its transport PROVEN (`Evidence::proves`);
    /// unproven, the read is refused (the clean fallback) — see below.
    ///
    /// R11 (B1-3, agreed with A3): only a reader that announced `ack` is
    /// answered — a legacy reader (`{}`, R10's `inert`) would exec a plain
    /// shell when its own time ran out, so it gets nothing at all (fails
    /// closed; R10 typed it the CR line). A fresh read is answered with the
    /// credential: the secret line, its `^U` and the second kill
    /// (`SECRET_INERT_TRAILER`) in ONE write. A close notice (`closed`) of
    /// a read still open is answered with the refusal line: the reader's
    /// cue to fall back — the credential is never typed for it afterwards.
    /// No time window: the order on the stream is the guarantee (a late
    /// credential still reaches the reader, which owns the tty until it
    /// reads a refusal).
    fn persist_answer_auth(&self, id: Uuid, epoch: u64, ask: AuthAsk) {
        if !ask.ack {
            log::info!("terminal {id}: a session holder's auth request from a reader that does not wait for Pulse's answer is not answered (it falls back on its own clock — nothing may be typed into it)");
            return;
        }
        // R13: a TYPED runtime's read is never answered while the typed lane
        // is off — not the credential, not even the refusal: nothing is typed
        // into a typed tab beyond v0.1.22's hooks. (Off, no typed runtime is
        // ever installed; this is the last line in front of the PTY. A
        // runtime's `typed` is set before it is inserted and never changes,
        // so judging it here, before the writer, is judging it for good.)
        if !typed_lane_on(id) && self.persist.lock().get(&id).is_some_and(|r| r.epoch == epoch && r.typed.is_some()) {
            log::info!("terminal {id}: a typed session holder's auth request is not answered — {TYPED_LANE_OFF}");
            return;
        }
        let Some(writer) = self.sessions.lock().get(&id).map(|s| s.writer.clone()) else { return };
        #[cfg(test)]
        super::testpoint::hit_for("wants-writer", id);
        let mut w = writer.lock();
        #[cfg(test)]
        super::testpoint::hit_for("auth-writer", id);
        // R15 integration (B2's closing contract, Astra 2b): a terminal being
        // deleted gets nothing typed — not the credential, not the refusal —
        // whoever held the writer while the deletion began.
        if nesthook::closing(id) {
            drop(w);
            nesthook::emit_log(log::Level::Info, format!("terminal {id}: a holder's auth request is not answered — the terminal is being deleted"));
            return;
        }
        let now_gen = self.sessions.lock().get(&id).map(|s| s.gen);
        let selected = writer_is(&writer, &self.sessions.lock(), id);
        let typed = self
            .persist
            .lock()
            .get(&id)
            .filter(|r| r.epoch == epoch)
            .map(|r| (r.typed.clone(), r.typed_login_token.clone(), r.gen, r.typed_transport.clone()));
        let Some((typed, login, rt_gen, transport)) = typed else {
            // R14 (Astra lock audit): logged with the writer released (R13
            // wrote the log file under it).
            drop(w);
            nesthook::emit_log(log::Level::Info, format!("terminal {id}: a holder's auth request for a replaced session runtime is not answered"));
            return;
        };
        let spawn_ok = selected && rt_gen != 0 && Some(rt_gen) == now_gen;
        let episode_ok = match &typed {
            None => true,
            Some((depth, _)) => {
                let nested = self.blocks.lock().get(&id).map(|s| s.tokens().1).unwrap_or_default();
                let front = nested.len() == *depth && nested.get(depth.wrapping_sub(1)).is_some_and(|t| !t.is_empty() && *t == login);
                front && self.nested_open.lock().contains(&id)
            }
        };
        // A Pulse ssh terminal's PTY child IS the ssh: no other shell can
        // be reading its tty (the spawn check above is its transport).
        //
        // R12 (B1-3, the lead's product decision — credentials fail
        // closed): a typed episode's credential is typed only on POSITIVE
        // evidence that the foreground transport is the episode's own ssh
        // (`Evidence::proves`). Unknown — a WSL tab, an unreadable process,
        // several candidates, a vanished foreground — WITHHOLDS it (R11
        // answered Unknown: an ssh that died after `hauth` handed the secret
        // to the local shell). Withheld, the reader still gets its answer:
        // the refusal line, so it falls back cleanly (non-persistent, said
        // in the status) instead of waiting out its close notice — unless
        // the watched transport is positively GONE (the reader with it: a
        // refusal would only land at the local prompt).
        let transport_ok = match (&typed, &transport) {
            (None, _) => true,
            (Some(_), t) => t.proves(now_gen),
        };
        let transport_gone = matches!(&transport, nesthook::Evidence::Watched(_, w) if !w.is_empty() && w.iter().all(|p| !p.alive()));
        if !spawn_ok || !episode_ok || transport_gone {
            drop(w);
            nesthook::emit_log(log::Level::Info, format!("terminal {id}: the holder's auth request is not answered — its shell is not established in front"));
            return;
        }
        let withhold = !transport_ok;
        // The ONE decision for this read, in the same writer hold as its
        // write (and the same persist hold as the runtime's identity).
        let (decided, revoked) = {
            let mut map = self.persist.lock();
            let Some(rt) = map.get_mut(&id).filter(|rt| rt.epoch == epoch) else { return };
            if rt.auth != AuthState::Open {
                // Already answered (the credential is ahead of this notice
                // on the stream) or refused.
                return;
            }
            // R15 (B3, Astra 7): the launch's authorization, judged in the
            // same hold as the answer — an End, Kill or Delete committed
            // since the plan read its record revoked it: refused, so the
            // attach client neither attaches nor creates the session that
            // was ended (it falls back to a plain shell of its own token).
            let revoked = rt.launch_auth.is_some_and(|a| !a.valid());
            let decided = if revoked {
                rt.auth = AuthState::Refused;
                // ...and its record is the ENDED one from here (the
                // revocation's End/Kill wrote it to disk): no later save of
                // this runtime (its fallback shell's, a mark) names the
                // session live again.
                end_revoked(rt);
                Err(rt.nonce.clone())
            } else if ask.closed || withhold {
                rt.auth = AuthState::Refused;
                rt.auth_withheld = withhold;
                Err(rt.nonce.clone())
            } else {
                rt.auth = AuthState::Answered;
                // From here until `hattach`, keystrokes wait: the client is
                // reading its tty for this line.
                rt.connecting = Some(Instant::now());
                Ok((rt.secret, rt.htok.clone()))
            };
            (decided, revoked)
        };
        #[cfg(test)]
        super::testpoint::hit_for("auth-decided", id);
        let mut bytes: Vec<u8> = Vec::new();
        match &decided {
            Ok((secret, htok)) => {
                let line = verbs::secret_line(secret, htok);
                bytes.extend_from_slice(line.trim_end_matches('\r').as_bytes());
                bytes.extend_from_slice(verbs::SECRET_INERT_TRAILER);
            }
            Err(nonce) => {
                bytes.extend_from_slice(verbs::noauth_line(nonce).as_bytes());
                bytes.extend_from_slice(b"\x15");
            }
        }
        // ONE write call: the line and its kills (or the refusal) never
        // split. R12 (B1-3, Astra 3): exactly one underlying write — a SHORT
        // write or an error is a FAILED delivery, and the rest is never
        // written after it (R11's `write_all` looped: the remainder of a
        // credential could follow a partial write onto whatever read the
        // tty by then). Never retried, never turned into a refusal.
        let ok = matches!(w.write(&bytes), Ok(n) if n == bytes.len()) && w.flush().is_ok();
        drop(w);
        match (&decided, ok) {
            (Ok(_), false) => {
                // Stays Answered (never reopened): the reader, unanswered,
                // ends its connection after its close notice.
                if let Some(rt) = self.persist.lock().get_mut(&id).filter(|rt| rt.epoch == epoch) {
                    rt.connecting = None;
                }
                log::warn!("terminal {id}: could not answer the session holder's auth request (the write failed or was cut short) — it is not retried");
            }
            (Err(_), true) if revoked => {
                log::info!("terminal {id}: the session this launch planned was ended (or its record removed) since — its holder's credential read refused: nothing is attached or created");
                self.persist_status_for(id, epoch, |s| {
                    s.held = false;
                    set_note(s, "not persistent this time: the session was ended".into());
                });
            }
            (Err(_), true) if withhold => {
                log::info!("terminal {id}: the session credential was WITHHELD — Pulse could not confirm the typed ssh it would travel through; refused (it falls back to a plain shell)");
                self.persist_status_for(id, epoch, |s| {
                    s.held = false;
                    set_note(s, AUTH_WITHHELD_NOTE.into());
                });
            }
            (Err(_), true) => log::info!("terminal {id}: the session holder's credential read closed unanswered — refused (it falls back to a plain shell)"),
            (Err(_), false) => log::warn!("terminal {id}: could not type the session holder's refusal"),
            (Ok(_), true) => {}
        }
    }

    fn persist_on_attach(&self, id: Uuid, epoch: u64, abs: u64, info: verbs::AttachInfo) -> i64 {
        let mut killed_on_logout = false;
        // R15 (B4): the old instance's live CLI key, dropped in the settle.
        let mut old_cli_key: Option<(u32, u64)> = None;
        // R16 (B7, Astra 9): the journal revision the typed launch point is
        // valid in — read through the same admission as the splice (this
        // runtime bound to the live spawn): an attach of a runtime that is
        // not never cold-opens (and so never recovers) the journal.
        let rev = {
            let sgen = self.sessions.lock().get(&id).map(|s| s.gen);
            let admitted = || {
                self.persist
                    .lock()
                    .get(&id)
                    .is_some_and(|r| r.epoch == epoch && sgen.is_some_and(|g| r.gen != 0 && r.gen == g && session_present(id, g)))
            };
            self.journal_admitted(id, &admitted).map(|j| j.lock().revision()).unwrap_or(0)
        };
        let deferred: Option<SaveJob>;
        // R-C1: the spawn this runtime is bound to (what the attach proves).
        let spawn_gen: u64;
        let (created, staged, cut, file, launch_off, typed, same_inst, attach_only_created) = {
            let mut map = self.persist.lock();
            // R10: the attach settles the runtime that asked for it, and
            // nothing else — a successor installed meanwhile (a relaunch, a
            // new typed episode) is not settled, re-tokened or splice-cut
            // by its predecessor's attach.
            if !rt_is(&map, id, epoch) {
                log_after(map, || log::info!("terminal {id}: a holder attach for a replaced session runtime ignored"));
                return 0;
            }
            // R16 (B3, Astra 4): the launch's authorization is checked AGAIN
            // in this hold, the one that settles the attach: an End, Kill or
            // Delete that committed after the credential was decided (or
            // written, or after `on_holder_event` trusted this verb) is never
            // undone — the record is not named live, and a session the
            // revoked launch CREATED is ended. R15 checked it only at the
            // credential read: a buffered `hattach` set `session_live` after
            // the End.
            if map.get(&id).is_some_and(|r| r.launch_auth.is_some_and(|a| !a.valid())) {
                return self.persist_attach_revoked(id, epoch, map, &info);
            }
            let Some(rt) = map.get_mut(&id) else { return 0 };
            spawn_gen = rt.gen;
            // M7: a NEW typed session's shell replaced the login shell at
            // its depth — the live store's verification of that subtree
            // (the login shell's) is reset BEFORE the checkpoint's is
            // (below, with the shells' generation bump): a sync reads the
            // generation first and the shells after, so none can carry the
            // old verification past the bump. Only the new shell's own hook
            // verifies it again. (R10: inside the same persist hold that
            // validated the runtime — persist ranks before blocks.)
            if info.created {
                if let Some((depth, _)) = rt.typed.as_ref() {
                    if let Some(s) = self.blocks.lock().get_mut(&id) {
                        s.unverify_from(*depth);
                        // N7: the new shell's own token takes the login
                        // shell's place at its depth (the login shell is now
                        // the attach client; nothing was inside it).
                        s.install_at(*depth, rt.typed_new_token.clone());
                    }
                }
            }
            let attach_only_created = info.created && rt.typed_attach_only;
            rt.attached = Some(info.created);
            // R14 (B4, Astra 7): from this hold on the record is this
            // attach's — the live maps are not, until they are replaced.
            rt.identity_restoring = true;
            let typed = rt.typed.clone();
            // R12 (B1-2): the recorded instance is the found one only when no
            // OTHER found instance is pending beside it (`pending_inst`: an
            // unresolved reattach found another holder — the record's
            // evidence is then nobody's until a hook settles it).
            let same_inst = rt.file.inst == info.inst && rt.file.pending_inst.is_empty();
            // The splice decision below reads the checkpoint as it was; the
            // link-death offset is consumed by this attach either way.
            let file_then = rt.file.clone();
            rt.file.typed_left_off = None;
            if info.created && typed.is_some() {
                // A NEW session (the old one was gone): its shell carries
                // THIS connection's token, and none of the old subtree.
                rt.file.typed_token = rt.typed_new_token.clone();
                rt.file.outer_token.clear();
                rt.file.nested_tokens.clear();
                rt.file.comp_shells.clear();
                rt.file.nested_open = false;
                rt.file.cli_block = None;
                // K12: a NEW typed session is verified by its own hooks only.
                rt.file.hooks_verified = false;
                rt.file.verified_tokens.clear();
                rt.shells_gen += 1;
                rt.file.typed_start = Some((abs, rev));
            }
            rt.inst = info.inst.clone();
            rt.last_mark = None;
            // A found mark whose image has a GAP (more came while away than
            // the image could carry) is no splice point: the journal still
            // holds bytes after the mark that the image cannot give back —
            // keep them (a bounded repeat) rather than lose them.
            let cut = if !info.created && info.since_found && same_inst && !info.gap {
                rt.file.mark_off.map(|o| (o, rt.file.mark_alt))
            } else {
                None
            };
            if !same_inst {
                rt.file.mark = None;
                rt.file.mark_off = None;
            }
            // R12 (B1-2, Astra 2, Neon 1 F2): everything the OLD instance's
            // shells earned — their verification, completion state, the
            // nested-episode marker and the inner-CLI key — is invalidated in
            // THIS transition, the one whose save changes (or stops naming)
            // the instance. Only the token candidates authentication needs
            // stay (the shells' hook tokens, the typed token, the creation
            // candidate). R11 withheld them from the live store only: the
            // record kept them beside the new instance, so a second reattach
            // (same instance now) or the next certification credited the old
            // instance's evidence to shells that never earned it.
            //
            // R13 (B2, Astra 4): ...and so is what the old instance OWNED
            // beyond evidence — on both lanes:
            //  - its offsets: the typed launch point `typed_start` (a
            //    markless splice point into the tab journal — the old
            //    instance's: kept, a reload that then sees "the same
            //    instance" cut the tab's journal at it and replaced the
            //    bytes after it with the NEW holder's image);
            //  - its DEEPER registrations: the shells nested inside the old
            //    instance's (`sudo su` …). What authentication still needs —
            //    the outer token (Pulse lane), the token at the typed depth
            //    and the creation candidate (`typed_alt` / `pending_token`) —
            //    stays a candidate; nothing deeper is restored as a live
            //    scope, now or after a reload. Those shells (if the new
            //    instance even has them) are hooked again by their own
            //    injection.
            if !same_inst && !info.created {
                rt.file.verified_tokens.clear();
                rt.file.hooks_verified = false;
                rt.file.comp_shells.clear();
                rt.file.nested_open = false;
                rt.file.cli_block = None;
                // R15 (B4, Astra 8, Neon 2 R14-3): and the LIVE CLI key this
                // daemon kept for the old instance (link loss retains it) —
                // in this same guarded transition (persist → cli_blocks, a
                // leaf). R14 cleared only the record's: the retained key was
                // captured later as the new instance's and saved.
                old_cli_key = self.cli_blocks.lock().remove(&id);
                rt.file.typed_start = None;
                let keep = typed.as_ref().map_or(0, |(depth, _)| *depth);
                rt.file.nested_tokens.truncate(keep);
                rt.shells_gen += 1;
            }
            // R10: the token the typed shell at its depth is KNOWN to carry
            // (what held input is released to): the created shell's own;
            // on a reattach the recorded one — and, when the found holder
            // is not the recorded instance and an earlier promotion's
            // attach may have created it unseen, that creation's token as
            // the alternative its first hook adopts. The creation token
            // stays on disk until then.
            //
            // R11 (B1-1): "may have created it" = the creation token was
            // READ from the record (an earlier, unsettled creation chose
            // it), never one this promotion minted. And while that
            // candidate is unresolved the record keeps naming the RECORDED
            // instance, the found one beside it (`pending_inst`): R10
            // stamped the found instance here, so a second reattach of the
            // same holder (idle, or in a TUI: no hook came) saw "same
            // instance", dropped the candidate and cleared its token from
            // the disk for good — every hook of the live shell rejected.
            let mut alt_kept = false;
            if let Some((depth, _)) = typed.as_ref() {
                if info.created {
                    rt.typed_slot = rt.typed_new_token.clone();
                    rt.typed_alt.clear();
                } else {
                    let slot = typed_subtree(&file_then, *depth).first().cloned().unwrap_or_default();
                    let alt = !same_inst && rt.typed_new_recorded && !rt.typed_new_token.is_empty() && rt.typed_new_token != slot;
                    rt.typed_alt = if alt { rt.typed_new_token.clone() } else { String::new() };
                    rt.typed_slot = slot;
                    alt_kept = alt;
                }
            }
            // R16 (B1, Neon 1 F2, Neon 2 N15-1, Astra 3): the attach candidates
            // this settle leaves UNRESOLVED (Pulse lane). A reattach of a
            // reused unsettled incarnation (`created:false`) assumes the first
            // candidate as the found shell's token (`assumed`, the rotation
            // below) and keeps the others; a settled reattach of the same
            // instance keeps those the record still holds (a restart came
            // between the settle and the shell's first hook). Kept in the
            // runtime AND the record (`pending_alts`) until a real hook
            // selects one (`persist_before_hook`). Anything else (a creation,
            // another instance, the typed lane): none.
            let reattach_pending = !info.created && rt.reused_pending;
            let mut cands = rt.attach_tokens.clone().into_iter();
            let assumed = if reattach_pending && typed.is_none() { cands.next() } else { None };
            rt.attach_alts = if typed.is_some() || info.created {
                Vec::new()
            } else if reattach_pending {
                cands.collect()
            } else if same_inst {
                let outer = rt.file.outer_token.clone();
                rt.attach_tokens.iter().filter(|t| **t != outer).cloned().collect()
            } else {
                Vec::new()
            };
            if alt_kept {
                rt.file.pending_inst = info.inst.clone();
            } else {
                rt.file.inst = info.inst.clone();
                rt.file.pending_inst.clear();
                rt.file.pending_token.clear();
                rt.file.pending_alts = rt.attach_alts.clone();
            }
            rt.file.session_live = true;
            rt.file.pending = false;
            // Server-supplied: only a hex build name is kept (and never
            // sliced inside a multi-byte character).
            if let Some(b) = info.build.get(..12).filter(|b| b.bytes().all(|c| c.is_ascii_hexdigit())) {
                rt.file.holder_build = b.to_string();
            }
            if info.persist == "killed-on-logout" && !rt.file.linger_explained {
                rt.file.linger_explained = true;
                killed_on_logout = true;
            }
            // Reattach: everything a FRESH shell would have needed is
            // dropped — the shells are alive and already set up.
            // A session of ANOTHER holder instance that this launch did not
            // expect to reattach is new to this terminal (the pipe lane
            // created it a moment ago and fell back): its shell runs this
            // launch's rc and token — commit the staging as for `created`.
            // (Never a reused unsettled incarnation: one that exists runs
            // the shell ITS creation started — a reattach, see below.)
            let fresh_to_us = !same_inst && !rt.expect_reattach && !rt.reused_pending && rt.typed.is_none();
            // A reused unsettled incarnation that EXISTED: its shell carries
            // the creation token of the EARLIER launch that made it — R15
            // (B2): one of the attach candidates (`attach_tokens`), never
            // this launch's own rc token — so the rotation applies with that
            // token (`assumed`, the first; R16: a hook of another candidate
            // retargets it, `persist_before_hook`, from `attach_alts`);
            // nothing a fresh shell would need is typed. No candidate (an
            // older record): no rotation — its hooks stay unaccepted.
            let staged = rt.staged.take().and_then(|st| {
                if info.created || fresh_to_us {
                    Some(st)
                } else if reattach_pending {
                    let rotation = st.rotation.and_then(|(_, abs)| assumed.clone().map(|t| (t, abs)));
                    Some(Staged { rotation, f2: None, notices: Vec::new() })
                } else {
                    None
                }
            });
            // J5: the shell this attach settles carries the staged (creation)
            // token — recorded as its outer token in the SAME save that clears
            // the pending one (a power cut before its first hook must not
            // leave a checkpoint naming no token at all).
            if let Some((tok, _)) = staged.as_ref().and_then(|st| st.rotation.as_ref()) {
                if typed.is_none() {
                    rt.file.outer_token = tok.clone();
                    rt.file.nested_tokens.clear();
                    rt.file.hooks_verified = false;
                    rt.file.verified_tokens.clear();
                    rt.shells_gen += 1;
                }
            }
            if !info.created {
                rt.replaying = Some(Instant::now());
                rt.connecting = None;
                // No mark asked for, and this very instance's shells are
                // known (their tokens were checkpointed): the re-delivered
                // hooks are its whole past, already superseded.
                rt.history_hooks_off = !info.since_found && same_inst && !file_then.outer_token.is_empty();
            }
            deferred = Some(SaveJob::of(id, rt));
            let file = if typed.is_some() && !info.created { file_then } else { rt.file.clone() };
            (info.created || fresh_to_us, staged, cut, file, rt.launch_off, typed, same_inst, attach_only_created)
        };
        if attach_only_created {
            log::warn!("terminal {id}: an attach-only promotion reports a created session — its holder does not honour attach-only");
        }
        // R16 (B6, Astra 8): the incarnation changed — the old one's resume-
        // sidecar reservation ends with it (an M0 listing still in flight
        // saves nothing; the sidecar it left names the old incarnation and
        // is no basis for this one, `remote_probe::sidecar_valid`). R15
        // removed only the live CLI key.
        if !same_inst {
            super::remote_probe::end_reservation(id);
        }
        if let Some(k) = old_cli_key {
            log::info!("terminal {id}: another holder instance was found — the CLI block {k:?} of the old one is no longer this terminal's");
        }
        if let Some(j) = deferred {
            let _ = self.persist_run(j);
        }
        // Only an attach that settled its own runtime proves the link (R10:
        // a superseded one returned above, before touching the ladder) —
        // and only for its own spawn's supervision (R-C1: the spawn may
        // have died since the settle above, its death starting a new one).
        //
        // R11 (B1-4): from here on the persist lock is released, and the
        // runtime may be replaced at any point (a drain that timed out lets
        // this ingest finish late, after a relaunch installed a successor).
        // EVERY effect below is on behalf of runtime `epoch` and judged
        // against it in the same hold that applies it: the journal splice
        // (journal → persist), the store/completion/marker restore and the
        // chain/injection steps (under persist), status (state → persist),
        // the staged launch effects (`persist_commit_staged`). R10 checked
        // once, above, then acted by terminal id.
        #[cfg(test)]
        super::testpoint::hit_for("attach-settled", id);
        self.resolve_reconnect_for(id, spawn_gen);
        self.probe_rt.clear_auth_dead(id);
        // E3: look for this PC's orphans once the attach recorded the build
        // the host runs (the listing goes through it).
        self.persist_orphan_scan(id);
        if info.persist == "scope-failed" {
            // Linger is on, but the server's systemd user manager could not
            // be reached (no user bus), so the holder runs outside a scope.
            self.persist_status_for(id, epoch, |s| {
                set_note(s, "the server's systemd user manager was unreachable (no user bus), so this session \
                          may end when you log out there"
                    .into());
            });
        } else if killed_on_logout {
            self.persist_status_for(id, epoch, |s| {
                set_note(s, "this server ends background sessions at logout (systemd KillUserProcesses); \
                          to keep sessions running while you are away, run once on the server: \
                          loginctl enable-linger $USER"
                    .into());
            });
        }
        if typed.is_some() {
            let map = self.persist.lock();
            if rt_is(&map, id, epoch) {
                typed_promotion_done(id);
            }
        }
        if created {
            let replaces_absent = absent_recreate_take(id);
            if replaces_absent || file.mark.is_some() || self.persist.lock().get(&id).is_some_and(|r| r.epoch == epoch && r.expect_reattach) {
                log::info!(
                    "terminal {id}: the held session was gone (server restarted or session ended) — a new one started; re-establishing as before"
                );
            } else {
                log::info!("terminal {id}: new held session (holder pid {}, {})", info.pid, info.inst);
            }
            if let Some(mut st) = staged {
                // The user already typed into this connection: no chain may
                // type behind (or into) what they typed (H1).
                if self.persist.lock().get(&id).is_some_and(|r| r.epoch == epoch && r.typed_ahead) && st.f2.take().is_some() {
                    log::info!("terminal {id}: you typed while it connected — the nested chain is not re-typed");
                }
                self.persist_commit_staged(id, epoch, st);
            }
            // R14 (B4): a new session's live maps are its own from here (the
            // staged rotation replaced them; with none, nothing of a dead
            // tree was carried into them).
            self.persist_identity_restored(id, epoch);
            self.persist_release_input(id, epoch, "new held session", true);
            self.persist_status_for(id, epoch, |s| {
                s.held = true;
                s.elsewhere = false;
                s.retry = false;
            });
            return 0;
        }
        // A reused unsettled incarnation that existed: its shell carries
        // this launch's (= its recorded creation) token — only that
        // rotation is committed (the staging carries nothing else here).
        if let Some(st) = staged {
            self.persist_commit_staged(id, epoch, st);
        }
        if let Some((depth, _)) = typed {
            // Phase 2 typed reattach. The shells inside the holder still
            // carry the tokens they were hooked with — the promoted login
            // shell's AND every shell nested in it (`sudo su` …): restore
            // the WHOLE subtree from the checkpoint (the tab's own hook
            // lifecycle truncated it when the link died). Then splice the
            // episode's part of the tab journal, as on the Pulse ssh lane.
            log::info!(
                "terminal {id}: REATTACHED the typed ssh session (shell pid {}, {} B produced while away, {} hook(s) re-delivered)",
                info.pid,
                info.since_bytes,
                info.hooks
            );
            let pre = self.block_store_preload(id);
            let chain = {
                let mut map = self.persist.lock();
                if !rt_is(&map, id, epoch) {
                    log_after(map, || log::info!("terminal {id}: the typed reattach's runtime was replaced — its restore is dropped"));
                    return 0;
                }
                // R14 (B4): the live maps are replaced in THIS hold.
                if let Some(rt) = map.get_mut(&id) {
                    rt.identity_restoring = false;
                }
                let bepoch = {
                    let mut blocks = self.blocks.lock();
                    let store = blocks.entry(id).or_insert_with(|| pre.unwrap_or_else(blocks::BlockStore::empty));
                    let (_, mut nested) = store.tokens();
                    nested.truncate(depth - 1);
                    let mut saved = typed_subtree(&file, depth);
                    // R13 (B2, Astra 4): another instance's shells are not
                    // the recorded subtree — the candidate at the typed depth
                    // only, nothing deeper registered (`file` is the record
                    // as it was: the transition above dropped them from it).
                    if !same_inst {
                        saved.truncate(1);
                    }
                    nested.extend(saved);
                    // J3/K12: the tab's own shell stays exactly as live as it
                    // was (never cleared by the remote subtree's state); the
                    // held subtree is verified when its shells were verified
                    // before. R11 (B1-1): only when the found holder IS the
                    // recorded instance — another instance's shells (a
                    // creation made unseen, or a record with a stale
                    // instance) are not the ones that verification, that
                    // completion state or those markers were earned by:
                    // they are verified, and automated, by their own hooks.
                    let top = typed_subtree(&file, depth).first().cloned().unwrap_or_default();
                    let verified = if same_inst { file.verified_for(&top) } else { Vec::new() };
                    store.restore_subtree(nested, depth, &verified);
                    store.epoch
                };
                if same_inst && !file.comp_shells.is_empty() {
                    let inner = file.comp_shells.iter().map(|c| c.0).max().unwrap_or(depth);
                    self.comp_restore(id, bepoch, inner, &file.comp_shells);
                }
                // INVARIANT 1, typed lane: the nested-death replay re-types
                // the chain (`ssh host`, then `sudo su`, …) and waits on this
                // promotion before its next step. The chain is ALIVE inside
                // the holder — stop it before releasing the wait. (A session
                // that was gone reports `created` instead, and the chain then
                // continues exactly as today.)
                let chain = self.reestablish.lock().remove(&id);
                self.nesthook_on_init(id, depth);
                // R12 (B1-2): the marker is the recorded INSTANCE's (as its
                // completion state above).
                if same_inst && file.nested_open {
                    self.nested_open.lock().insert(id);
                }
                chain
            };
            if let Some(e) = chain {
                log::info!("terminal {id}: nested chain re-establish stopped — reattached to the held typed session — the rest of the chain is alive in it");
                self.push_resume_hint(id, &e);
            }
            // The splice point: the checkpoint's mark; with none usable, the
            // start of this very session in the tab (the image then carries
            // everything since — when it is complete and the journal has not
            // been rewritten since). Either way only when the range holds
            // nothing but this episode and reconnects to its host.
            let start = file
                .typed_start
                // ...and only when the holder PROVES the image rebuilds the
                // session from its first byte (`complete`): without a mark,
                // `gap` says nothing about history scrolled out of the
                // image, an evicted ring start or the replay window.
                .filter(|(_, r)| *r == rev && file.inst == info.inst && !info.gap && !info.since_found && info.complete)
                .map(|(o, _)| (o, false));
            let delta = match cut.or(start) {
                Some((c, c_alt)) if self.typed_splice_allowed(id, c, &file) => self.persist_splice(id, epoch, c, abs, c_alt, true),
                other => {
                    if other.is_none() {
                        log::info!("terminal {id}: typed reattach with no usable splice point — what the held session shows (up to its whole retained history) repeats once in this tab");
                    }
                    // F1, the real duplication bound: with no splice (local
                    // commands ran since, no usable checkpoint, no proven
                    // left-off point) NOTHING already in the tab is
                    // replaced — the holder's image is appended after it.
                    // Per refused reattach that is everything since the last
                    // checkpoint (with none: the retained history, up to the
                    // holder's 10 000 lines) plus the screen; repeated refused
                    // reattaches can add further copies. None of the tab's
                    // existing local bytes is lost.
                    self.typed_keep_screen(id, epoch);
                    0
                }
            };
            self.persist_status_for(id, epoch, |s| {
                s.held = true;
                s.elsewhere = false;
                s.retry = false;
            });
            return delta;
        }
        // REATTACH. Nothing is typed, nothing rotated, the open block stays
        // open: the shells inside the holder are the same processes.
        log::info!(
            "terminal {id}: REATTACHED to the held session (shell pid {}, {} B produced while away, {} hook(s) re-delivered, image built in {} ms{})",
            info.pid,
            info.since_bytes,
            info.hooks,
            info.build_ms,
            if info.gap { ", some detached output was not kept" } else { "" }
        );
        // The checkpoint's tokens belong to THIS holder instance whenever
        // it is the same instance — with or without a usable splice point
        // (a gapped image, a mark gone from the ring, no checkpoint mark).
        let same_inst_tokens = same_inst && !file.outer_token.is_empty();
        let pre = self.block_store_preload(id);
        // R14 (B5, Astra 8): the record's CLI key, when this restore finds it
        // naming a record that has ENDED — its removal from the checkpoint,
        // saved before the repaired block sidecar (either crash order then
        // leaves nothing that reinstates it).
        let mut cli_unrecorded: Option<SaveJob> = None;
        let (repaired, cli_closed) = {
            let mut map = self.persist.lock();
            if !rt_is(&map, id, epoch) {
                log_after(map, || log::info!("terminal {id}: the reattach's runtime was replaced — its restore is dropped"));
                return 0;
            }
            // R14 (B4, Astra 7): the live maps are replaced in THIS hold —
            // from here a snapshot of them is this runtime's shells.
            if let Some(rt) = map.get_mut(&id) {
                rt.identity_restoring = false;
            }
            // R13 (CD-2): a markless reattach's history adoption normalizes
            // the open records (and persists them) when its replay ends; a
            // marked one adopts no history, so its restore does.
            let markless = map.get(&id).is_some_and(|r| r.history_hooks_off);
            let (bepoch, repaired, open_keys) = {
                let mut blocks = self.blocks.lock();
                let store = blocks.entry(id).or_insert_with(|| pre.unwrap_or_else(blocks::BlockStore::empty));
                let (outer, nested) = store.tokens();
                // The checkpoint's tokens are the reattached instance's own
                // (`cut` exists only for the same holder instance): they win
                // over whatever this daemon's store carries now.
                // J3: live at once only when these are this instance's shells'
                // own, verified tokens (an idle reattach re-delivers no hook);
                // never for unknown identity (an adopted orphan, a cut before
                // any init, an empty token — G2).
                if same_inst_tokens || outer.is_empty() {
                    let verified = if same_inst_tokens { file.verified_for(&file.outer_token) } else { Vec::new() };
                    store.restore_tokens(file.outer_token.clone(), file.nested_tokens.clone(), &verified);
                } else if same_inst {
                    store.restore_tokens(outer, nested, &[]);
                } else {
                    // R13 (B2, Astra 4): another holder instance — this
                    // daemon's deeper registrations (the old instance's
                    // nested shells) are not restored as live scopes.
                    store.restore_tokens(outer, Vec::new(), &[]);
                }
                // R13 (CD-2, Astra 12b): ONE command in front. The repaired
                // store is snapshotted in this hold (its save is sequenced by
                // it) and written after every lock is released.
                let closed = if markless {
                    store.restore_open();
                    Vec::new()
                } else {
                    store.restore_one_open()
                };
                let repaired = (!closed.is_empty()).then(|| (store.snapshot(), closed));
                // R15 (B4, Neon 2 R14-3, Astra 8): the records still OPEN in
                // the repaired store — the only commands a CLI key may name
                // (a marked restore leaves one in front, a markless one keeps
                // every open record until its history adoption).
                (store.epoch, repaired, store.recs.iter().filter(|r| r.end_off.is_none()).map(|r| (r.epoch, r.start_off)).collect::<Vec<_>>())
            };
            // R12 (B1-2): the recorded instance's own state only (the attach
            // cleared it from the record across an instance change).
            if same_inst && !file.comp_shells.is_empty() {
                let inner = file.comp_shells.iter().map(|c| c.0).max().unwrap_or(0);
                self.comp_restore(id, bepoch, inner, &file.comp_shells);
            }
            if same_inst && file.nested_open {
                self.nested_open.lock().insert(id);
            }
            // R13 (CD-2): the CLI key of a record the restore closed goes
            // with it — compared and removed in this persist hold, as a
            // history adoption's closes do (`persist_history_adopt`).
            //
            // R14 (B5, Astra 8): on EVERY restore, not only on the one whose
            // repair closed it: the record's key is reinstated only while it
            // names no ENDED record (`ended_keys`: every record of the
            // repaired store that has an end — this restore's closes and any
            // an earlier restore persisted), and a key that does is removed
            // from the checkpoint too, in this hold (saved below). R13
            // compared with this restore's closes only and left the record
            // naming the key: a crash after its repair, and the next restore
            // — finding the repaired single open record, closing nothing —
            // reinstated the closed command's key (its resume offered again).
            //
            // R15 (B4, Neon 2 R14-3, Astra 8): judged POSITIVELY — a key is
            // valid only while it names a record that is still OPEN in the
            // repaired store (`open_keys`). A key naming no record at all (the
            // record evicted, spliced away, or a sidecar that never had it) is
            // stale like one naming an ended record: never reinstated, the
            // live key removed, and the record's cleared (and saved). R14
            // rejected only keys of ENDED records: a missing one was
            // reinstated and never cleared.
            let stale = |k: &(u32, u64)| !open_keys.contains(k);
            let recorded = file.cli_block.filter(|_| same_inst);
            let cli_closed = {
                let mut cli = self.cli_blocks.lock();
                if let Some(k) = recorded.filter(|k| !stale(k)) {
                    cli.entry(id).or_insert(k);
                }
                match cli.get(&id).copied() {
                    Some(k) if stale(&k) => {
                        cli.remove(&id);
                        Some(k)
                    }
                    Some(_) => None,
                    // The record's own key named a stale command and was not
                    // reinstated: its follow-ons are still owed (owner-
                    // checked: `cli_block_ended`).
                    None => recorded.filter(|k| stale(k)),
                }
            };
            if let Some(k) = file.cli_block.filter(|k| stale(k)) {
                if let Some(rt) = map.get_mut(&id).filter(|r| r.file.cli_block == Some(k)) {
                    rt.file.cli_block = None;
                    rt.shells_gen += 1;
                    cli_unrecorded = Some(SaveJob::of(id, rt));
                }
            }
            (repaired.map(|(s, _)| s), cli_closed)
        };
        if let Some(j) = cli_unrecorded {
            if let Err(e) = self.persist_run(j) {
                log::warn!("terminal {id}: the ended command's CLI key could not be removed from the checkpoint ({e}) — the next restore drops it again");
            }
        }
        if let Some(key) = cli_closed {
            // The removal above was this record's own: its follow-ons are too
            // (the same follow-ons as a history adoption's) — R13
            // (integration, r13-b's B3): versioned by that key, never by id.
            #[cfg(test)]
            super::testpoint::hit_for("restore-cli-closed", id);
            self.cli_block_ended(id, key);
        }
        if let Some(s) = repaired {
            s.save(id);
            log::info!("terminal {id}: the reattach left one command in front — the older open record(s) ended where the next began");
            self.notify_blocks_if_current(id, epoch, &s);
        }
        let (cut, cut_alt) = match cut {
            Some(c) => c,
            None => {
                log::info!(
                    "terminal {id}: no durable mark matches this holder — splicing at the launch point (some lines may repeat)"
                );
                (launch_off, false)
            }
        };
        let delta = self.persist_splice(id, epoch, cut, abs, cut_alt, false);
        self.persist_status_for(id, epoch, |s| {
            s.held = true;
            s.elsewhere = false;
            s.retry = false;
            if note_reason(&s.note).starts_with("attached elsewhere") || note_reason(&s.note).starts_with("not persistent") || note_reason(&s.note).starts_with(UNCONFIRMED_NOTE) {
                set_note(s, String::new());
            }
        });
        delta
    }

    /// R16 (B6, Astra 8): the HOLDER INCARNATION terminal `id` runs now —
    /// `<remote session id>:<holder instance>` — or empty when it runs none
    /// (no held session, a launch not attached yet, a plain fallback shell).
    /// From the live runtime when one is attached; else from the record (a
    /// link that died keeps naming its live session). A probe sidecar is
    /// bound to it (`remote_probe::ProbeSidecar::holder`).
    pub(super) fn persist_holder_incarnation(&self, id: Uuid) -> String {
        let live = self
            .persist
            .lock()
            .get(&id)
            .map(|r| (r.attached.is_some() && r.hexit.is_none(), r.file.hold_id_or(r.file_id), rt_instance(r).to_string()));
        let (sid, inst) = match live {
            Some((true, sid, inst)) => (sid, inst),
            Some((false, ..)) => return String::new(),
            None => {
                let f = PersistFile::load(id);
                if !f.session_live {
                    return String::new();
                }
                (f.hold_id_or(id), f.inst)
            }
        };
        if inst.is_empty() {
            String::new()
        } else {
            format!("{sid}:{inst}")
        }
    }

    /// R16 (B3, Astra 4): runtime `epoch`'s attach arrived after its launch
    /// authorization was revoked (judged in the settling hold, `map`). It is
    /// not settled: the record stays the ENDED one (`end_revoked`, saved), the
    /// input held for the connection is discarded, the exit is the
    /// deliberate end (no reconnect), and a session this revoked launch
    /// CREATED — after the End's kill found nothing, or ended the old
    /// instance — is ended by a kill qualified with exactly the instance the
    /// attach reported. (A found session, `created:false`, is the End's own
    /// target: its kill is already on its way.)
    fn persist_attach_revoked(
        &self,
        id: Uuid,
        epoch: u64,
        mut map: parking_lot::MutexGuard<'_, HashMap<Uuid, PersistRt>>,
        info: &verbs::AttachInfo,
    ) -> i64 {
        let Some(rt) = map.get_mut(&id) else { return 0 };
        rt.attached = Some(info.created);
        end_revoked(rt);
        rt.staged = None;
        let kill = (info.created && kill_inst_ok(&info.inst)).then(|| KillTarget {
            sid: rt.file.hold_id_or(rt.file_id),
            inst: info.inst.clone(),
            file: rt.file.clone(),
            program: rt.program.clone(),
            args: rt.args.clone(),
            typed: rt.typed.as_ref().map(|_| id),
        });
        let job = SaveJob::of(id, rt);
        drop(map);
        #[cfg(test)]
        super::testpoint::hit_for("attach-revoked", id);
        let _ = self.persist_run(job);
        log::info!(
            "terminal {id}: the session this launch was authorized for was ended (or its record removed) before its attach settled — {}",
            if info.created { "the session it created is ended too" } else { "it is not kept" }
        );
        self.persist_release_input(id, epoch, "the session was ended", false);
        self.persist_status_for(id, epoch, |s| {
            s.held = false;
            set_note(s, "not persistent this time: the session was ended".into());
        });
        if let Some(t) = kill {
            let entry = host_get(&host_key(&t.program, &t.args));
            let (hashes, _) = Self::usable_hashes(entry.as_ref(), &t.file);
            let _ = std::thread::Builder::new().name(format!("holder-kill-{}", t.sid)).spawn(move || end_remote_now(&t, &hashes));
        }
        0
    }

    /// Journal splice + preface rebuild + block fixup + client resync. See
    /// `Journal::splice` and `pulse_hold::engine` for the rule.
    ///
    /// R11 (B1-4): on behalf of held runtime `epoch` only. The journal is
    /// cut under its own lock with the runtime judged INSIDE that hold
    /// (journal → persist): `cut`/`from` are offsets of the attach that
    /// decided them — R10 applied them to whatever journal state the
    /// terminal had by then (a successor's). The block fixup, the history
    /// scratch and the preface are judged the same way, each in its hold.
    fn persist_splice(&self, id: Uuid, epoch: u64, cut: u64, from: u64, cut_alt: bool, typed: bool) -> i64 {
        // A markless reattach's hooks are history (J2): the records the
        // splice removes are rebuilt from the history's tail, nothing else.
        let history = self.persist.lock().get(&id).is_some_and(|r| r.epoch == epoch && r.history_hooks_off);
        // R14 (B6, Neon 2 F3, Astra lock audit): the session this splice
        // publishes into — its generation, mirror and preface — is read
        // HERE, before the terminal's runtime ownership is taken: `sessions`
        // ranks before `RT_OWNERS` and is never acquired under it (R13 took
        // it under the owner, the documented order reversed). Its
        // generation travels to the publication, which happens only while
        // the runtime is still bound to that very spawn.
        let (rows, arcs) = self
            .sessions
            .lock()
            .get(&id)
            .map(|s| {
                use alacritty_terminal::grid::Dimensions;
                (s.term.lock().screen_lines() as u16, Some((s.gen, s.term.clone(), s.preface.clone())))
            })
            .unwrap_or((24, None));
        #[cfg(test)]
        super::testpoint::hit_for("splice-session-read", id);
        // R15 (B5, Astra 9): the runtime must be bound to EXACTLY the spawn
        // read above (its generation, never 0 — not bound yet — and a
        // session must exist) — judged BEFORE the first durable mutation
        // (the journal rewrite below), and again at the publication, both
        // inside the ownership held throughout. R14 checked only the epoch
        // here: a mismatched spawn's journal, revision, blocks and sidecar
        // were rewritten before the late generation check dropped the
        // publication.
        //
        // R16 (B7, Astra 9): and that session must still be in the map —
        // never removed by its exit since it was read (`session_present`,
        // recorded in the `sessions` hold that removes it). The whole
        // judgement is an ADMISSION established before the journal is even
        // opened: a cold open recovers durable state (the repaired blocks
        // sidecar), so a mismatched operation never cold-opens it
        // (`journal_admitted`). R15 opened the journal first.
        let sgen = arcs.as_ref().map(|(g, _, _)| *g);
        let bound = |r: &PersistRt| r.epoch == epoch && sgen.is_some_and(|g| r.gen != 0 && r.gen == g && session_present(id, g));
        let admitted = || self.persist.lock().get(&id).is_some_and(bound);
        if !admitted() {
            super::nesthook::emit_log(log::Level::Info, format!("terminal {id}: a session runtime's journal splice dropped before it began (not bound to the session's live spawn)"));
            return 0;
        }
        let Ok(journal) = self.journal_admitted(id, &admitted) else { return 0 };
        // R13 (B3, Astra 5): the whole splice — its journal rewrite, its
        // judgement and its publication — inside this terminal's runtime
        // ownership boundary (see `RT_OWNERS`): no successor is installed
        // between the judgement and the publication.
        #[cfg(test)]
        super::testpoint::hit_for("splice-enter", id);
        let owner = rt_owner(id);
        let owned = own(&owner, id);
        // R12: the journal revision this splice produced — the transition the
        // preface, the mirror and the client reset below belong to.
        let (new_from, pre_bytes, spliced_rev) = {
            let mut j = journal.lock();
            #[cfg(test)]
            super::testpoint::hit_for("splice-journal", id);
            if !self.persist.lock().get(&id).is_some_and(bound) {
                // R15 (Astra lock audit): logged after the journal AND the
                // terminal's ownership are released.
                drop(j);
                drop(owned);
                super::nesthook::emit_log(log::Level::Info, format!("terminal {id}: a replaced session runtime's journal splice dropped (not bound to the session's spawn)"));
                return 0;
            }
            // The kept bytes themselves say whether they end inside a TUI's
            // screen (a checkpoint taken in one, the TUI gone by now): then
            // the prefix must leave that screen first, whatever the recorded
            // flag says.
            let kept_alt = cut_alt || pulse_hold::engine::ends_in_alt(&j.tail_upto(cut));
            let prefix = if typed {
                typed_splice_prefix(kept_alt, rows)
            } else {
                pulse_hold::engine::splice_prefix(kept_alt)
            };
            let res = j.splice(cut, from, &prefix);
            match res {
                Ok(nf) => {
                    let pre = j.tail_upto(nf);
                    (nf, pre, j.revision())
                }
                Err(e) => {
                    drop(j);
                    drop(owned);
                    super::nesthook::emit_log(log::Level::Warn, format!("terminal {id}: journal splice refused ({e}) — keeping the journal as received"));
                    return 0;
                }
            }
        };
        let delta = new_from as i64 - from as i64;
        // Records after the cut re-open/re-arrive through the re-delivered
        // hooks; records before it (claude's still-open block) are kept.
        let snap = {
            let mut pmap = self.persist.lock();
            let Some(rt) = pmap.get_mut(&id).filter(|r| bound(r)) else { return delta };
            let (snap, scratch) = {
                let mut map = self.blocks.lock();
                match map.get_mut(&id) {
                    Some(s) if history => {
                        s.splice_history(cut);
                        (Some(s.snapshot()), Some(s.history_scratch()))
                    }
                    Some(s) => (s.splice_at(cut).then(|| s.snapshot()), None),
                    None => (None, None),
                }
            };
            if let Some(store) = scratch {
                rt.history = Some(HistoryScratch { epoch, store });
            }
            snap
        };
        if let Some(s) = snap {
            s.save(id);
        }
        // The preface (older content shown above the live mirror) must end
        // at the cut: what followed it is in the image now (`arcs`, read
        // before the owner — see above).
        // R12 (B1-4, Astra 6): the mirror reset, the preface and the clients'
        // reset are published as part of THIS splice's terminal transition —
        // in one journal hold that re-checks both the runtime (`epoch`) and
        // the journal revision the splice produced (journal → term → preface
        // → clients → persist, all forward). R11 assigned the preface and
        // removed the attached clients with no owner, after an expensive
        // serialization: a successor that took the terminal (and spliced its
        // own journal) in that window got a predecessor's preface and an
        // unasked-for client reset. The preface is serialized before, with
        // no lock held.
        let built = arcs.as_ref().map(|(_, term, _)| {
            let (cols, rows) = {
                use alacritty_terminal::grid::Dimensions;
                let t = term.lock();
                (t.columns() as u16, t.screen_lines() as u16)
            };
            serialize::preface_with_alt_fix(&pre_bytes, cols, rows).0
        });
        let j = journal.lock();
        #[cfg(test)]
        super::testpoint::hit_for("splice-publish", id);
        // R14 (B6): and the session read before the owner is still the one
        // this runtime is bound to — R15 (B5): exactly (`bound`, above).
        if j.revision() != spliced_rev || !self.persist.lock().get(&id).is_some_and(bound) {
            drop(j);
            drop(owned);
            super::nesthook::emit_log(log::Level::Info, format!("terminal {id}: a replaced session runtime's splice publication dropped"));
            return delta;
        }
        // R13: past the final comparison — the regression barrier of B3.
        #[cfg(test)]
        super::testpoint::hit_for("splice-publish-judged", id);
        if let (Some((_, term, preface)), Some(p)) = (arcs, built) {
            // The mirror has parsed exactly up to the attach verb (the ingest
            // splits its chunks at holder verbs). What it keeps in HISTORY
            // is journal content before `from`: the part before the cut is
            // the preface now, the rest (the dead link's tail, the
            // reconnect's noise) was spliced out. A typed tab's mirror holds
            // the whole local session — keeping that history would show the
            // episode's lines twice (#21). Its screen is repainted by the
            // image right after.
            let mut t = term.lock();
            // A mirror left inside a TUI's screen (the link died in it)
            // leaves it first, exactly like the journal's prefix: the
            // image that follows paints the PRIMARY screen.
            if t.mode().contains(alacritty_terminal::term::TermMode::ALT_SCREEN) {
                super::ImmediateProcessor::new().advance(&mut *t, b"\x1b[?1049l");
            }
            t.grid_mut().clear_history();
            *preface.lock() = p;
        }
        // Discard-and-replace for every attached client (they re-attach on
        // Reset at their real size — the proto-12 contract). R14 (CD-1,
        // Astra 10a): each is unsubscribed and sent its Reset, carrying its
        // desired-subscription generation, in one hold — a Detach is never
        // left behind a Reset that re-subscribes it.
        self.reset_attached(id);
        drop(j);
        drop(owned);
        delta
    }

    /// Close the re-delivery window: deliver input held during it.
    #[cfg(test)]
    pub(super) fn persist_end_replay(&self, id: Uuid, epoch: u64, why: &str) {
        self.persist_end_replay_window(id, epoch, why, None);
    }

    /// `persist_end_replay` of the replay window `only` (None: whichever is
    /// open) — see `HoldWindow`.
    pub(super) fn persist_end_replay_window(&self, id: Uuid, epoch: u64, why: &str, only: Option<HoldWindow>) {
        // The replay's end: its COMPLETION is the reattached session's own
        // shells speaking (confirmed); its TIMEOUT proves nothing about what
        // is in front — N2: the input is discarded (R8 typed it).
        if !self.persist_release_window(id, epoch, why, why != "timeout", only) {
            return;
        }
        // J15: completion and a timeout are told apart (a probe waits for
        // the completion line only).
        if why == "timeout" {
            log::info!("terminal {id}: the reattach's re-delivery window closed by timeout");
        } else {
            log::info!("terminal {id}: the reattach's re-delivery is complete ({why})");
        }
    }

    /// Stop holding input (attach completed, re-delivery done, the plain
    /// fresh shell spoke, or a timeout) and deliver what was held — under
    /// the PTY writer lock, so it lands as one write ahead of anything typed
    /// after it.
    ///
    /// M1: the release is bound to the spawn the input was held for (the
    /// runtime's generation, re-checked under the writer) and, for a typed
    /// runtime, to its episode still standing (the promoted shell's token
    /// at its depth). `confirmed`: the target shell itself just spoke (its
    /// hook, the replay's end, the holder's attach). A release that cannot
    /// establish the target — a timeout — DISCARDS the input (said in the
    /// log), it never types a raw buffer into whatever shell is in front.
    ///
    /// N2: bound to the RUNTIME it was decided for (`epoch`): a release of
    /// a runtime that was replaced meanwhile touches nothing of its
    /// successor — not its hold, its buffer, its history or its flags.
    pub(super) fn persist_release_input(&self, id: Uuid, epoch: u64, why: &str, confirmed: bool) {
        self.persist_release_window(id, epoch, why, confirmed, None);
    }

    /// `persist_release_input` of the hold window `only` (None: whichever
    /// is open). R10: a timer or a mark that closes ONE window passes the
    /// instant it opened at; when another window is open by then (the
    /// connect window became the replay window), nothing is touched.
    /// Returns whether a window of this runtime was closed.
    ///
    /// R10: a typed runtime's input goes only to the shell carrying EXACTLY
    /// the token its attach settled (`typed_slot` — R9 accepted any of
    /// three at the slot), inside the held session (at its depth or
    /// deeper), with the episode's transport positively alive (unknown —
    /// a WSL tab — never is). Its spawn must be exactly the runtime's.
    pub(super) fn persist_release_window(&self, id: Uuid, epoch: u64, why: &str, confirmed: bool, only: Option<HoldWindow>) -> bool {
        let is_open = |rt: &PersistRt| match only {
            None => rt.replaying.is_some() || rt.connecting.is_some(),
            Some(HoldWindow::Connecting(t)) => rt.connecting == Some(t),
            Some(HoldWindow::Replaying(t)) => rt.replaying == Some(t),
        };
        let writer = self.sessions.lock().get(&id).map(|s| (s.writer.clone(), s.gen));
        #[cfg(test)]
        super::testpoint::hit_for("release-selected", id);
        let Some((writer, _)) = writer else {
            let scratch = self.persist.lock().get_mut(&id).filter(|rt| rt.epoch == epoch && is_open(rt)).map(|rt| {
                rt.replaying = None;
                rt.history_hooks_off = false;
                rt.connecting = None;
                // R14 (Astra 14): no writer, nothing delivered — said, not
                // cleared silently (R13).
                (std::mem::take(&mut rt.held), rt.history.take())
            });
            let closed = scratch.is_some();
            let (held, history) = scratch.unwrap_or_default();
            if !held.is_empty() {
                super::nesthook::note_discard(id, &held, super::nesthook::DiscardEp::Reattach(epoch), super::nesthook::reason::NO_WRITER);
                log::info!("terminal {id}: {} byte(s) of input typed while (re)attaching DISCARDED ({why}) — the session is gone", held.len());
            }
            self.flush_undelivered_notice(id);
            self.persist_history_adopt(id, history);
            return closed;
        };
        // R13 (Astra lock table): what is logged under the writer is written
        // after it (declared before the writer guard: dropped after it).
        let defer = super::nesthook::LogDefer::new();
        let mut w = writer.lock();
        // Under the writer: is the session the one selected — still the
        // runtime's spawn?
        let now_gen = self.sessions.lock().get(&id).map(|s| s.gen);
        let (held, scratch, rt_gen, typed, slot, transport) = {
            let mut map = self.persist.lock();
            let Some(rt) = map.get_mut(&id) else { return false };
            if rt.epoch != epoch {
                super::nesthook::emit_log(log::Level::Info, format!("terminal {id}: a release for a replaced session runtime ignored ({why})"));
                return false;
            }
            if !is_open(rt) {
                return false;
            }
            rt.replaying = None;
            rt.history_hooks_off = false;
            rt.connecting = None;
            (
                std::mem::take(&mut rt.held),
                rt.history.take(),
                rt.gen,
                rt.typed.clone(),
                rt.typed_slot.clone(),
                rt.typed_transport.clone(),
            )
        };
        super::nesthook::emit_log(log::Level::Debug, format!("terminal {id}: held-session input released ({why})"));
        let same_spawn = rt_gen != 0 && Some(rt_gen) == now_gen && writer_is(&writer, &self.sessions.lock(), id);
        let episode = match &typed {
            None => true,
            Some((depth, _)) => {
                let nested = self.blocks.lock().get(&id).map(|s| s.tokens().1).unwrap_or_default();
                let ours = nested.len() >= *depth && nested.get(depth.wrapping_sub(1)).is_some_and(|t| !t.is_empty() && *t == slot);
                ours && self.nested_open.lock().contains(&id) && transport.proves(now_gen)
            }
        };
        let owned = confirmed && same_spawn && episode;
        let ep = super::nesthook::DiscardEp::Reattach(epoch);
        if !held.is_empty() && !owned {
            #[cfg(test)]
            TEST_RELEASE_DISCARDED.lock().get_or_insert_with(HashMap::new).insert(id, held.len());
            // R12 (Opus A N4): said on the tab, not only in the log.
            super::nesthook::note_discard(id, &held, ep, super::nesthook::reason::REATTACH);
            super::nesthook::emit_log(log::Level::Info, format!(
                "terminal {id}: {} byte(s) of input typed while (re)attaching DISCARDED ({why}) — the shell they were typed for is not established in front",
                held.len()
            ));
        } else if !held.is_empty() {
            // The user typed while the connection came up: that is the user
            // driving the shell — no chain re-establish may type after it
            // (today's rule for input typed after a spawn).
            self.cancel_reestablish(id, "input typed while connecting");
            // R14 (Astra 4c): a nested injection's reader exposed in its
            // reads (or quarantined), or a wait for its shell's
            // acknowledgement, admits these bytes exactly as it admits
            // typed input — held behind it or discarded and said, never
            // written through (R13 checked the quarantine only).
            if self.nesthook_admit_locked(id, &held, &mut **w) {
                #[cfg(test)]
                TEST_RELEASE_WRITTEN.lock().get_or_insert_with(HashMap::new).insert(id, false);
                super::nesthook::emit_log(log::Level::Info, format!("terminal {id}: {} byte(s) of input typed while (re)attaching handed to the nested injection in flight ({why})", held.len()));
            } else {
                // R11 (Astra 4): the write's outcome, not an assumption — a
                // failed write or flush is said, never logged as delivered.
                // R15 (Astra 11): and only what is KNOWN unsent is counted
                // (a prefix the writer took may have run).
                let wrote = super::nesthook::write_counted(&mut **w, &held);
                #[cfg(test)]
                TEST_RELEASE_WRITTEN.lock().get_or_insert_with(HashMap::new).insert(id, wrote.ok());
                if wrote.ok() {
                    super::nesthook::emit_log(log::Level::Info, format!("terminal {id}: {} byte(s) of input typed while (re)attaching delivered ({why})", held.len()));
                } else {
                    super::nesthook::note_discard_keys(id, wrote.unsent_keys(&held), ep, super::nesthook::reason::WRITE_FAILED);
                    super::nesthook::emit_log(log::Level::Warn, format!(
                        "terminal {id}: {} byte(s) of input typed while (re)attaching could NOT be delivered ({why}): {wrote:?}",
                        held.len()
                    ));
                }
            }
        }
        drop(w);
        drop(defer);
        self.flush_undelivered_notice(id);
        self.persist_history_adopt(id, scratch);
        true
    }

    /// Input arriving while the connection comes up or inside the
    /// re-delivery window is held (called with the PTY writer held — the
    /// v0.1.22 single input path). True = held.
    pub(super) fn persist_hold_locked(&self, id: Uuid, bytes: &[u8]) -> bool {
        let gen = self.sessions.lock().get(&id).map(|s| s.gen);
        if inband_hold(id, gen, bytes) {
            return true;
        }
        let mut map = self.persist.lock();
        let Some(rt) = map.get_mut(&id) else { return false };
        // Anything the user types before the session is attached is the
        // user driving it: a fresh shell's chain must not type after that,
        // whether or not these bytes are held.
        if rt.attached.is_none() {
            rt.typed_ahead = true;
        }
        if rt.replaying.is_none() && rt.connecting.is_none() {
            return false;
        }
        rt.held.extend_from_slice(bytes);
        rt.typed_ahead = true;
        true
    }

    /// A journal is durable up to `upto` (fsync returned): the newest mark
    /// at or before it becomes the checkpoint — never one ahead of the disk.
    /// Commit the checkpoint for bytes durable up to `upto`. CALLERS HOLD
    /// THE JOURNAL LOCK from the fsync that certified `upto` through this
    /// call (`persist_certify`, the flush tick): no splice or compaction can
    /// rewrite the file in between. The candidate is chosen and committed
    /// under ONE persist-lock hold, on the runtime it was chosen from.
    /// (Lock order: journal → persist / blocks / completion — never back.)
    ///
    /// R15 (B6): `live` None — the runtime is restoring its identity: the
    /// mark is certified, no shell identity is committed.
    pub(super) fn persist_on_durable(&self, id: Uuid, upto: u64, live: Option<(HeldShells, ShellsVer)>) -> Option<SaveJob> {
        // Probe hook (isolated data dirs only): no checkpoint is ever taken
        // — the premise of the no-checkpoint probes, enforced, not hoped for.
        if probe_flag("test-no-checkpoint") {
            return None;
        }
        let mut map = self.persist.lock();
        let rt = map.get_mut(&id)?;
        if rt.replaying.is_some() || rt.attached.is_none() || rt.hexit.is_some() {
            return None;
        }
        // R11 (B1-1): no checkpoint mark while the found holder's identity is
        // unresolved — a mark is per INSTANCE, and the record still names the
        // recorded one (`pending_inst`): R10 stamped the found instance here
        // on an idle mark, which made a second reattach drop the creation
        // candidate. (Identity changes are still written: `persist_sync_held`.)
        // R12 (B1-2): the RECORD's own word too (`pending_inst`), not only
        // this runtime's copy of it.
        if !rt.typed_alt.is_empty() || !rt.file.pending_inst.is_empty() {
            return None;
        }
        let m = checkpoint_candidate(rt.last_mark.as_ref(), upto, rt.file.mark)?;
        if m.inst != rt.inst {
            return None; // a mark of another holder instance never names this one's bytes
        }
        rt.file.inst = m.inst;
        rt.file.mark = Some(m.m);
        rt.file.mark_off = Some(m.off);
        rt.file.mark_alt = m.alt;
        // The shells' identity only from a snapshot that is still current:
        // one written since (a nested shell registered while the journal
        // was syncing) is newer and stays. K4: a certification that CHANGES
        // the identity is a writer like any other — it advances the
        // generation, so an older snapshot elsewhere (shutdown's) can never
        // commit over it.
        let current = live.and_then(|(l, ver)| ((rt.epoch, rt.shells_gen) == ver).then_some(l));
        if let Some(shells) = rt.held_shells.clone().or(current) {
            // (`commit_shells` itself refuses while restoring.)
            commit_shells(rt, &shells);
        }
        // The disk write happens after every lock is released (its order
        // against other saves of this file is kept by the sequence number).
        Some(SaveJob::of(id, rt))
    }

    /// The held shells' identity just CHANGED (a nested shell's hook token
    /// registered — before Pulse types it — or the completion lane proved a
    /// shell): write it into the checkpoint now, mark or no mark. A power
    /// cut, a Shutdown or a reboot a moment later must still find it — the
    /// shells carry that token whether or not a quiet mark ever reached the
    /// disk. (Frozen captures are left alone: they are newer.)
    ///
    /// J4: the snapshot commits only against the identity generation it was
    /// read at — a writer that committed a NEWER identity in between (a
    /// nested shell registering while shutdown syncs) makes it re-read, never
    /// overwrite. Returns whether the shells' current identity is on disk
    /// (unchanged, or written); false when the write failed (J5: an
    /// injection then must not type a token the checkpoint does not carry).
    ///
    /// K3: true means ON DISK — the runtime's identity generation that
    /// carries the live shells was written successfully (by this call or an
    /// earlier one). Equality in memory is not enough: after a failed write
    /// the next call writes again. A frozen capture (the local side retired
    /// the shells) is not the live identity: false.
    pub(super) fn persist_sync_held(&self, id: Uuid) -> bool {
        for _ in 0..16 {
            let Some((live, ver)) = self.persist_live_shells_gen(id) else { return true };
            #[cfg(test)]
            super::testpoint::hit_for("sync-snapshot", id);
            let job = {
                let mut map = self.persist.lock();
                let Some(rt) = map.get_mut(&id) else { return true };
                // R14 (B4, Astra 7): the live maps are not this runtime's
                // shells yet — their identity is not on disk (and is not
                // written: see `PersistRt::identity_restoring`).
                if rt.held_shells.is_some() || rt.identity_restoring {
                    return false;
                }
                if (rt.epoch, rt.shells_gen) != ver {
                    continue; // a newer identity was committed since: re-read
                }
                commit_shells(rt, &live);
                if rt.synced_gen >= rt.shells_gen {
                    return true;
                }
                SaveJob::of(id, rt)
            };
            return self.persist_run(job).is_ok();
        }
        log::warn!("terminal {id}: the held shells' identity kept changing — its checkpoint is written by the next change");
        false
    }

    /// K12: the depth of the shells terminal `id`'s held runtime holds: its
    /// typed depth, or 0 (the tab's own shell, on the Pulse ssh lane).
    fn persist_held_depth(&self, id: Uuid) -> usize {
        self.persist.lock().get(&id).and_then(|r| r.typed.as_ref().map(|t| t.0)).unwrap_or(0)
    }

    /// The held shells' identity generation now (read BEFORE their tokens
    /// by a caller that commits a snapshot of them).
    pub(super) fn persist_shells_gen(&self, id: Uuid) -> Option<ShellsVer> {
        self.persist.lock().get(&id).map(|r| (r.epoch, r.shells_gen))
    }

    /// Run a checkpoint write (no lock held). K3: on success, the identity
    /// generation it carried is recorded as on disk — for the runtime it
    /// was taken from only.
    pub(super) fn persist_run(&self, job: SaveJob) -> std::io::Result<()> {
        job.write()?;
        if let Some(rt) = self.persist.lock().get_mut(&job.tid) {
            if rt.epoch == job.ver.0 && rt.file_id == job.fid {
                rt.synced_gen = rt.synced_gen.max(job.ver.1);
            }
        }
        Ok(())
    }

    /// The live held shells' state of a terminal whose held runtime could
    /// take a checkpoint — read with NO journal lock held (its leaf locks
    /// — blocks, completion, nested_open, cli_blocks — rank below the
    /// journal and are never taken inside it). None: nothing to certify.
    /// Always with the identity generation it was read at (read BEFORE the
    /// shells: a write after it bumps it) — every commit of the snapshot
    /// validates it (J4).
    pub(super) fn persist_live_shells_gen(&self, id: Uuid) -> Option<(HeldShells, ShellsVer)> {
        // R14 (B4): none while the attach's restore has not replaced the
        // live maps (`identity_restoring`).
        let gen = self
            .persist
            .lock()
            .get(&id)
            .filter(|r| r.attached.is_some() && r.hexit.is_none() && !r.identity_restoring)
            .map(|r| (r.epoch, r.shells_gen))?;
        self.persist_live_shells_read(id).map(|s| (s, gen))
    }

    fn persist_live_shells_read(&self, id: Uuid) -> Option<HeldShells> {
        // K12: a typed runtime's shells are the subtree at its depth — their
        // own hooks verify them, never the local tab's.
        let depth = self.persist_held_depth(id);
        // N6: the exact verified tokens; of a typed runtime, only its
        // subtree's (depth and in) — never the local tab's own.
        let (outer, nested, verified) = self
            .blocks
            .lock()
            .get(&id)
            .map(|s| {
                let (o, n) = s.tokens();
                let mut v = s.verified_tokens();
                if depth > 0 {
                    let sub: Vec<&String> = n.iter().skip(depth - 1).collect();
                    v.retain(|t| sub.contains(&t));
                }
                (o, n, v)
            })
            .unwrap_or_default();
        // K14: one leaf at a time — each read is its own statement (a
        // guard in a struct initializer lives to the end of it).
        let comp = self.comp_snapshot(id);
        let nested_open = self.nested_open.lock().contains(&id);
        let cli_block = self.cli_blocks.lock().get(&id).copied();
        Some(HeldShells { outer, nested, verified, comp, nested_open, cli_block })
    }

    /// fsync the journal and commit the checkpoint it certifies, as ONE
    /// transaction (`certify_journal`). Returns the durable length (0 when
    /// nothing was certified). The checkpoint file is written last, with no
    /// lock held.
    pub(super) fn persist_certify(&self, id: Uuid) -> u64 {
        let Ok(journal) = self.journal(id) else { return 0 };
        self.certify_and_checkpoint(id, &journal, true)
    }

    /// The flush tick's per-journal step: the same transaction, gated by
    /// the journal's burst/age rule.
    pub(super) fn flush_journal(&self, id: Uuid, journal: &Mutex<super::journal::Journal>) -> u64 {
        self.certify_and_checkpoint(id, journal, false)
    }

    /// LOCK ORDER (see `Core`): the held shells' state is read FIRST, with
    /// no journal held; under the journal only the persist lock is taken;
    /// the checkpoint file is written after every lock is released.
    pub(super) fn certify_and_checkpoint(&self, id: Uuid, journal: &Mutex<super::journal::Journal>, now_please: bool) -> u64 {
        let live = self.persist_live_shells_gen(id);
        // R15 (B6, Opus A L3): a runtime whose attach settled but whose live
        // maps are not its shells yet (`identity_restoring`) still certifies
        // its BYTE MARK — with no shell identity committed. R14 certified
        // nothing then: a created held shell that never spoke a hook (its rc
        // `exec`s tmux or zsh) kept the flag for its whole life, and every
        // later reattach of it was markless.
        let mark_only = live.is_none()
            && self.persist.lock().get(&id).is_some_and(|r| r.identity_restoring && r.attached.is_some() && r.hexit.is_none());
        // TEST ONLY: the contested point — between the snapshot and the
        // commit (a competing identity write is injected here).
        #[cfg(test)]
        if let Some(f) = TEST_AFTER_SNAPSHOT.lock().take() {
            f();
        }
        let mut job = None;
        let upto = certify_journal(journal, now_please, |upto| {
            if live.is_some() || mark_only {
                job = self.persist_on_durable(id, upto, live);
            }
        });
        if let Some(job) = job {
            let _ = self.persist_run(job);
        }
        upto
    }

    /// A typed episode's link died while a full-screen program had the
    /// screen: that screen belongs to the dead remote program. Leave it, so
    /// the local shell (and the reconnect's hook injection, which never
    /// types into a "full-screen program") are on the primary screen again.
    ///
    /// R12 (B1-4, Astra 6): on behalf of typed runtime `epoch` only — judged
    /// in the journal hold that appends (`persist_append_for`). R11 called
    /// it before comparing the epoch: a successor's full-screen program was
    /// thrown off its screen by its predecessor's retirement.
    fn typed_leave_dead_screen(&self, id: Uuid, epoch: u64) {
        let left = self.persist_append_for(id, epoch, |alt, _| alt.then(|| b"\x1b[?1049l".to_vec()));
        if left {
            log::info!("terminal {id}: the typed ssh link died inside a full-screen program — left its screen");
        }
    }

    /// A typed reattach that does not splice: the holder's image repaints
    /// from a cleared screen — push the tab's screen into its history first
    /// (journal and mirror alike), so local rows on it (another host's
    /// session, a local command) are kept, not erased. R12: for runtime
    /// `epoch` only, judged in the appending journal hold (R11's residual:
    /// checked right before, in another hold).
    fn typed_keep_screen(&self, id: Uuid, epoch: u64) {
        self.persist_append_for(id, epoch, |alt, rows| Some(typed_splice_prefix(alt, rows)));
    }

    /// R12 (B1-4): daemon-authored bytes into a tab's stream (journal,
    /// mirror, attached clients — exactly as `ingest`) on behalf of held
    /// runtime `epoch` ONLY: the runtime is judged inside the terminal's
    /// `Journal` hold that appends them (journal → persist, released), and
    /// the bytes are chosen from the mirror's state read in that same hold
    /// (`bytes(alt, rows)`; None = nothing to write). Everything a successor
    /// writes to this stream goes through that journal lock, so nothing of
    /// a successor's can come between the judgement and the append. Returns
    /// whether bytes were appended.
    fn persist_append_for(&self, id: Uuid, epoch: u64, bytes: impl FnOnce(bool, u16) -> Option<Vec<u8>>) -> bool {
        // R15 (B5, Astra 9): the mirror AND the spawn generation it belongs
        // to, read before the ownership (`sessions` never under it).
        let Some((sgen, term)) = self.sessions.lock().get(&id).map(|s| (s.gen, s.term.clone())) else { return false };
        #[cfg(test)]
        super::testpoint::hit_for("append-session-read", id);
        // R16 (B7, Astra 9): bound to that spawn, whose session is still in
        // the map (`session_present`) — an admission established BEFORE the
        // journal is opened (a cold open recovers durable state), and judged
        // again under the ownership before the append.
        let bound = |r: &PersistRt| r.epoch == epoch && r.gen != 0 && r.gen == sgen && session_present(id, sgen);
        let admitted = || self.persist.lock().get(&id).is_some_and(bound);
        if !admitted() {
            return false;
        }
        let Ok(journal) = self.journal_admitted(id, &admitted) else { return false };
        // R13 (B3, Astra 5): judged and appended inside this terminal's
        // runtime ownership boundary (see `RT_OWNERS`) — no successor is
        // installed between the judgement and the append.
        let owner = rt_owner(id);
        let owned = own(&owner, id);
        let (new_base, new_error, b, chunk_off) = {
            let mut j = journal.lock();
            #[cfg(test)]
            super::testpoint::hit_for("append-for-journal", id);
            // R15 (B5, Astra 9): the runtime is bound to exactly that spawn
            // (never 0: not bound yet), judged before the append — the first
            // durable mutation. R14 compared the epoch only: a runtime bound
            // to another spawn appended into this one's stream.
            if !self.persist.lock().get(&id).is_some_and(bound) {
                return false;
            }
            #[cfg(test)]
            super::testpoint::hit_for("append-for-judged", id);
            let chunk_off = j.absolute_len();
            let b = {
                use alacritty_terminal::grid::Dimensions;
                let mut t = term.lock();
                let Some(b) = bytes(serialize::is_alt_screen(&t), t.screen_lines() as u16) else { return false };
                super::ImmediateProcessor::new().advance(&mut *t, &b);
                b
            };
            let new_base = j.append(&b);
            let new_error = j.take_new_error();
            self.fanout(id, &b);
            (new_base, new_error, b, chunk_off)
        };
        drop(owned);
        // As `ingest`: compaction's eviction and the output waiters with the
        // journal released.
        if let Some(base) = new_base {
            self.on_journal_compact(id, base);
        }
        if self.waiter_count.load(Ordering::Relaxed) > 0 {
            self.feed_output_waiters(id, &b, chunk_off);
        }
        if new_error {
            self.report_error("terminal output could not be journaled (disk full?)");
        }
        true
    }

    /// The LOCAL side is about to retire the held shells' state (`tokens`
    /// = the store's outer/nested tokens right now): capture it into the
    /// runtime first. `typed_only`: the outer local shell spoke — that
    /// detaches a typed episode, but on a Pulse ssh terminal it is the
    /// remote shell itself retiring a nested one (not ours to capture).
    ///
    /// R10 (Neon 2 N9-3): `verified` = the store's verified tokens, read
    /// TOGETHER with `tokens` (one blocks hold, before the store retires
    /// them). R9 re-read the verification here, after the caller's
    /// `pop_nested_below(0)` had already cleared it with the tokens: a typed
    /// episode's retirement always captured "nothing verified".
    pub(super) fn persist_capture_held(
        &self,
        id: Uuid,
        tokens: (String, Vec<String>),
        verified: Vec<String>,
        read_gen: Option<ShellsVer>,
        typed_only: bool,
    ) {
        #[cfg(test)]
        super::testpoint::hit_for("capture", id);
        let eligible = |r: &PersistRt| {
            r.attached.is_some() && r.hexit.is_none() && r.held_shells.is_none() && (!typed_only || r.typed.is_some())
        };
        if !self.persist.lock().get(&id).is_some_and(eligible) {
            return;
        }
        let depth = self.persist_held_depth(id);
        // N6: the exact verified tokens (of a typed runtime: its subtree's
        // — the depth-and-in part of the tokens read with them).
        let mut verified = verified;
        if depth > 0 {
            let sub: Vec<&String> = tokens.1.iter().skip(depth - 1).collect();
            verified.retain(|t| sub.contains(&t));
        }
        // K14: one leaf at a time (see `persist_live_shells_read`).
        let comp = self.comp_snapshot(id);
        let nested_open = self.nested_open.lock().contains(&id);
        let cli_block = self.cli_blocks.lock().get(&id).copied();
        let shells = HeldShells { outer: tokens.0, nested: tokens.1, verified, comp, nested_open, cli_block };
        let mut deferred: Option<SaveJob> = None;
        if let Some(rt) = self.persist.lock().get_mut(&id) {
            if !eligible(rt) {
                // M3: re-checked under the final guard (the runtime may have
                // exited, been captured or replaced since the first look).
            } else if read_gen.map(|v| v.0) != Some(rt.epoch) {
                // M3: these tokens were read from ANOTHER runtime (a
                // replaced one): they never freeze, or commit into, this
                // one (R7 froze the successor's identity).
                log::info!("terminal {id}: a retirement capture of a replaced runtime is dropped");
            } else if rt.identity_restoring || read_gen != Some((rt.epoch, rt.shells_gen)) {
                // J4: a NEWER identity was committed after these tokens were
                // read — it is what the shells carry: freeze that one.
                // R14 (B4, Astra 7): so is the record's while the attach's
                // restore has not replaced the live maps — what they hold is
                // not this runtime's shells.
                rt.held_shells = Some(HeldShells {
                    outer: rt.file.outer_token.clone(),
                    nested: rt.file.nested_tokens.clone(),
                    verified: rt.file.verified_tokens.clone(),
                    comp: rt.file.comp_shells.clone(),
                    nested_open: rt.file.nested_open,
                    cli_block: rt.file.cli_block,
                });
            } else {
                // Into the checkpoint NOW, not only with the next mark: the
                // tokens are which hooks to accept, not a byte position — the
                // shells carry them whether or not a newer mark ever made it
                // to disk before the link died.
                commit_shells(rt, &shells);
                deferred = Some(SaveJob::of(id, rt));
                rt.held_shells = Some(shells);
            }
        }
        if let Some(j) = deferred {
            let _ = self.persist_run(j);
        }
    }

    /// on_exit's first step for a held spawn that attached: let its final
    /// output be ingested before anything is decided. ssh can exit while
    /// `hexit`/`hkick` are still between the reader and the ingest thread;
    /// deciding first is how a deliberate `exit 3` came back, and a kick
    /// ping-ponged. Bounded (1.5 s). A kicked attach client exits 4: that
    /// alone says "elsewhere".
    pub(super) fn persist_exit_settle(&self, id: Uuid, gen: u64, code: Option<u32>, drained: bool) {
        let held = self
            .persist
            .lock()
            .get(&id)
            .is_some_and(|r| (r.gen == gen || r.gen == 0) && r.attached.is_some() && r.typed.is_none());
        if !held {
            return;
        }
        if !drained {
            log::info!("terminal {id}: the held session's final output was not all seen — its end cannot be confirmed (no automatic reconnect; Retry reattaches if it still runs)");
        }
        if code == Some(4) {
            let mut map = self.persist.lock();
            if let Some(rt) = map.get_mut(&id).filter(|r| r.hexit.is_none() && r.kicked.is_none()) {
                rt.kicked = Some("another device".into());
                drop(map);
                log::info!("terminal {id}: the attach client was handed off (taken over elsewhere) — not reconnecting");
                self.mark_expected_exit(id);
                self.persist_status(id, |s| {
                    s.held = false;
                    s.elsewhere = true;
                    s.retry = true;
                    set_note(s, "attached elsewhere — Retry reattaches here".into());
                });
            }
        }
    }

    /// A held spawn exited and its output pipeline did NOT drain (timeout,
    /// reader or ingest death): whether it ended on purpose is unknown.
    /// True when that applies (an attached held runtime of this spawn with
    /// no verdict of its own): the caller must not reconnect on its own.
    ///
    /// R11 (B1-5): "attached" is not required of a runtime BOUND to this
    /// spawn: its failed drain may be exactly what hid the `hattach` and the
    /// `hexit` behind it (a held pipe's early output) — a deliberately ended
    /// session must not be recreated on the strength of output never seen.
    /// (A runtime not yet bound — generation 0 — counts only once attached:
    /// before that no remote session of it is known to exist.)
    pub(super) fn persist_unconfirmed_exit(&self, id: Uuid, gen: u64) -> bool {
        let epoch = self.persist.lock().get(&id).filter(|r| unconfirmed_applies(r, gen)).map(|r| r.epoch);
        let applies = epoch.is_some();
        if let Some(epoch) = epoch {
            log::info!("terminal {id}: the held session's end could not be confirmed — not reconnecting on its own (Retry reattaches if it is still there)");
            self.persist_status_for(id, epoch, |s| {
                s.held = false;
                s.elsewhere = false;
                s.retry = true;
                set_note(s, UNCONFIRMED_NOTE.into());
            });
        }
        applies
    }

    /// on_exit's question: what kind of exit was this? Called with the
    /// journal fsynced and the checkpoint committed by `persist_certify`
    /// (the last durable mark becomes the checkpoint before the runtime
    /// goes away).
    ///
    /// R14 (B6, Astra 9): the runtime is retired inside the terminal's
    /// runtime ownership boundary (owner → persist), as it is installed: a
    /// splice that passed its judgement publishes first.
    pub(super) fn persist_on_exit(&self, id: Uuid, gen: u64) -> HeldExit {
        let owner = rt_owner(id);
        let owned = own(&owner, id);
        let mut map = self.persist.lock();
        let Some(rt) = map.get(&id) else { return HeldExit::Ordinary };
        if rt.gen != gen && rt.gen != 0 {
            return HeldExit::Ordinary;
        }
        let verdict = if rt.typed.is_some() {
            HeldExit::Ordinary
        } else if rt.hexit.is_some() {
            HeldExit::Ended
        } else if rt.kicked.is_some() {
            HeldExit::Elsewhere
        } else if rt.attached.is_some() {
            HeldExit::Alive
        } else {
            HeldExit::Ordinary
        };
        let epoch = rt.epoch;
        #[cfg(test)]
        super::testpoint::note_gen("rt-retired", id, epoch);
        map.remove(&id);
        drop(map);
        drop(owned);
        if verdict == HeldExit::Alive {
            self.persist_status_after(id, epoch, |s| s.held = false);
        }
        verdict
    }

    /// Kill/Delete: end the remote session too (background; never blocks a
    /// conn thread). The session's PTY is closed by its holder, which hangs
    /// up everything on it.
    pub(super) fn persist_end_remote(&self, id: Uuid, forget: bool) {
        let meta = self.state.lock().terminal(id).cloned();
        // The live runtime first: an on_exit checkpoint racing this must
        // not write "alive" back over the Kill.
        //
        // R15 (B1, Astra 5): the holder instance the runtime runs is read in
        // the same hold, before it is cleared — the kill below is for THAT
        // instance (R14 sent Kill/Delete's kill unqualified). R15 (B3, Astra
        // 7): and the launch that installed it loses its authorization here:
        // its holder's credential read is refused from now on, so it can
        // neither attach nor create the session this Kill ends.
        let live: Option<(Uuid, Uuid, String)> = self.persist.lock().get_mut(&id).map(|rt| {
            let seen = (rt.file_id, rt.file.hold_id_or(rt.file_id), rt_instance(rt).to_string());
            rt.file.session_live = false;
            rt.file.pending = false;
            rt.file.mark = None;
            rt.file.mark_off = None;
            rt.file.inst.clear();
            rt.hexit = Some(0);
            revoke_launches(rt.file_id);
            seen
        });
        // This terminal's own held session, and every typed session it owns
        // (one per host it promoted) — whatever the persistence toggle says
        // NOW: a session that is live is ended with its terminal.
        // (file id, file, program, args) of every checkpoint this terminal
        // owns: its own (a Pulse ssh terminal), and one per host it promoted.
        let mut owned: Vec<(Uuid, PersistFile, String, Vec<String>)> = Vec::new();
        if file_path(id).exists() {
            let own = PersistFile::load(id);
            let (p, a) = meta.as_ref().map(|m| (m.program.clone(), m.args.clone())).unwrap_or_default();
            owned.push((id, own, p, a));
        }
        for (sid, f) in PersistFile::typed_of(id) {
            let (p, a) = (f.typed_program.clone(), f.typed_args.clone());
            owned.push((sid, f, p, a));
        }
        // Each live incarnation is ended on ITS OWN remote id — a successor
        // launched before this kill lands has another id and cannot be hit.
        // R15 (B1, Astra 5): and as the holder INSTANCE it runs — the
        // runtime's (read above) when it runs that very file and id, else
        // the record's (empty: never learned — resolved by a fresh listing
        // at kill time, `end_remote_now`, `pending_kill_run`).
        let targets: Vec<KillTarget> = owned
            .iter()
            .filter(|(_, f, p, a)| end_targets(f) && !p.is_empty() && crate::state::ssh_destination(a).is_some())
            .map(|(fid, f, p, a)| {
                let sid = f.hold_id_or(*fid);
                let inst = match &live {
                    Some((lf, ls, li)) if lf == fid && *ls == sid && !li.is_empty() => li.clone(),
                    _ => f.inst.clone(),
                };
                KillTarget { sid, inst, file: f.clone(), program: p.clone(), args: a.clone(), typed: (*fid != id).then_some(id) }
            })
            .collect();
        #[cfg(test)]
        super::testpoint::hit_for("end-remote-loaded", id);
        // Record the end before anything else can read the files.
        //
        // R14 (B3, Astra 6): as a read-modify-write of each file NOW
        // (`update_now`), on the incarnation this Kill loaded and is ending
        // — the same remote id, still a target — never by saving the loaded
        // copy whole: R13 wrote it over whatever a successor's launch had
        // recorded since the load (its id and secret lost; its session
        // left running with no checkpoint naming it).
        // R16 (B2, Neon 1 F3, Neon 2 N15-2, Astra 5): Delete tombstones this
        // terminal's own record ALWAYS, with no file yet too: a first
        // launch's plan, paused after it read genuine absence, must never
        // write one for the deleted terminal. R15 deleted only a file that
        // existed.
        if forget && !owned.iter().any(|(fid, ..)| *fid == id) {
            PersistFile::delete(id);
        }
        for (fid, f, _, _) in owned {
            if forget {
                PersistFile::delete(fid);
            } else if end_targets(&f) {
                let sid = f.hold_id_or(fid);
                // R16 (B4, Astra 6): the INSTANCE this Kill observed for the
                // incarnation (the runtime's, else the record's as loaded) is
                // compared too. A replacement under the same remote id (a
                // reconnect that found the session gone and created another,
                // after this load) is not ended locally while the qualified
                // kill leaves it running. R15 compared `hold_id` only. An
                // incarnation never seen attached (empty) is the unsettled
                // creation itself: whichever instance it settled to is it.
                let observed: Vec<String> = targets.iter().filter(|t| t.sid == sid).map(|t| t.inst.clone()).chain(std::iter::once(f.inst.clone())).collect();
                let res = PersistFile::update_now(fid, |g| {
                    let same_inst = observed.iter().any(|i| i.is_empty() || *i == g.inst);
                    if !(end_targets(g) && g.hold_id_or(fid) == sid && same_inst) {
                        return false;
                    }
                    g.session_live = false;
                    g.pending = false;
                    g.mark = None;
                    g.mark_off = None;
                    g.inst.clear();
                    // R15 (B3, Astra 7): in the same commit-guard hold as the
                    // write — a plan that read the record before it holds an
                    // authorization this revokes; one that reads it after
                    // decides on the ended record.
                    revoke_launches(fid);
                    true
                });
                if let Err(e) = res {
                    log::warn!("terminal {id}: the ended remote session {sid} could not be recorded in its checkpoint ({e})");
                }
            }
        }
        #[cfg(test)]
        super::testpoint::hit_for("end-remote-recorded", id);
        for t in targets {
            let entry = host_get(&host_key(&t.program, &t.args));
            let (hashes, _) = Self::usable_hashes(entry.as_ref(), &t.file);
            let _ = std::thread::Builder::new().name(format!("holder-kill-{}", t.sid)).spawn(move || end_remote_now(&t, &hashes));
        }
    }

    /// Phase 2: a nested shell just reported its hooks. When it is the
    /// remote login shell of a TYPED `ssh host` in a pwsh/cmd/WSL tab (depth
    /// 1, bash) and the user allowed persistence for that host, promote it
    /// into a session holder; with no answer yet, ask (once per host).
    pub(super) fn typed_on_nested_init(&self, id: Uuid, depth: usize, shell: &str) {
        if depth != 1 || shell != "bash" || !bundled() {
            return;
        }
        let Some(meta) = self.state.lock().terminal(id).cloned() else { return };
        let fam = crate::state::shell_family(&meta.kind, &meta.program, &meta.args);
        if !matches!(
            fam,
            crate::state::ShellFamily::Pwsh | crate::state::ShellFamily::Cmd | crate::state::ShellFamily::WslShell { .. }
        ) {
            return; // a Pulse ssh terminal's `sudo su` is never "promoted"
        }
        // R13: the experimental typed lane is off unless opted in — a typed
        // ssh stays exactly the v0.1.22 one (nested hooks only). Nothing of
        // the lane runs: no question, no promotion, no shell recorded.
        if !typed_lane_on(id) {
            if meta.nested_chain.as_ref().and_then(|c| c.cmds.first()).is_some_and(|o| tracker::typed_ssh_argv(o).is_some()) {
                log::info!("terminal {id}: typed ssh — the typed-ssh persistence lane is off (experimental; {TYPED_LANE_ENV}=1 opts in): plain ssh, nested hooks only");
            }
            return;
        }
        if self.persist.lock().get(&id).is_some_and(|r| r.typed.is_some()) {
            return; // the promoted shell's own init (or one still in flight)
        }
        // R10: a promotion's FALLBACK shell (settled before this hook was
        // classified — `typed_candidate_spoke`) is never promoted again.
        if self.typed_fellback_at(id, depth) {
            return;
        }
        let Some(opener) = meta.nested_chain.as_ref().and_then(|c| c.cmds.first().cloned()) else { return };
        let Some((program, args)) = tracker::typed_ssh_argv(&opener) else { return };
        let key = host_key(&program, &args);
        let host = crate::state::ssh_destination(&args).unwrap_or("").to_string();
        // This depth-1 shell is a hooked BASH login shell: the one shape a
        // promotion may replace (a later consent answer checks for it).
        if let Some(token) = self.blocks.lock().get(&id).and_then(|s| s.tokens().1.first().cloned()) {
            hooked_bash_set(id, &token);
        }
        match consent_get(&key) {
            Some(false) => typed_promotion_done(id),
            None => {
                typed_promotion_done(id);
                log::info!("terminal {id}: typed ssh to {host} could be kept running while the PC is off — asking once");
                let ep = self.typed_episode(id, depth);
                self.persist_ask_about(id, &host, &key, false, ep);
            }
            Some(true) => match self.typed_episode(id, depth) {
                Some(ep) => self.typed_promote(ep),
                None => typed_promotion_done(id),
            },
        }
    }

    /// Called right BEFORE the injected shell's init flips the injection to
    /// Hooked: if this init will start a promotion, flag it now (see
    /// `nesthook_state`).
    pub(super) fn typed_promotion_precheck(&self, id: Uuid, depth: usize, shell: &str) {
        if !typed_lane_on(id) || depth != 1 || shell != "bash" || !bundled() {
            return;
        }
        let Some(meta) = self.state.lock().terminal(id).cloned() else { return };
        if !matches!(
            crate::state::shell_family(&meta.kind, &meta.program, &meta.args),
            crate::state::ShellFamily::Pwsh | crate::state::ShellFamily::Cmd | crate::state::ShellFamily::WslShell { .. }
        ) {
            return;
        }
        if self.persist.lock().get(&id).is_some_and(|r| r.typed.is_some()) {
            return;
        }
        if self.typed_fellback_at(id, depth) {
            return;
        }
        let Some(opener) = meta.nested_chain.as_ref().and_then(|c| c.cmds.first().cloned()) else { return };
        let Some((program, args)) = tracker::typed_ssh_argv(&opener) else { return };
        if consent_get(&host_key(&program, &args)) == Some(true) {
            typed_promotion_begin(id);
        }
    }

    /// R10: is the shell at `depth` of terminal `id` a promotion's fallback
    /// shell (it carries the creation token the fallback ran under)?
    fn typed_fellback_at(&self, id: Uuid, depth: usize) -> bool {
        let at = self.blocks.lock().get(&id).and_then(|s| s.tokens().1.get(depth.wrapping_sub(1)).cloned());
        at.is_some_and(|t| typed_fellback_is(id, &t))
    }

    /// A promotion is due or in flight for terminal `id`.
    pub(super) fn typed_promotion_pending(&self, id: Uuid) -> bool {
        typed_promotion_is_pending(id)
    }

    /// The nested injection stood down at a password prompt: the one
    /// stand-down a consented typed ssh re-arms after (once answered).
    pub(super) fn typed_note_credential_standdown(&self, id: Uuid) {
        if !typed_lane_on(id) {
            return; // v0.1.22: a credential stand-down is final
        }
        cred_standdown_set(id);
    }

    /// The episode a promotion is for, captured NOW: the session, the
    /// depth, the hook token at that depth, the opener and the host.
    fn typed_episode(&self, id: Uuid, depth: usize) -> Option<Episode> {
        let gen = self.sessions.lock().get(&id).map(|s| s.gen)?;
        let token = self.blocks.lock().get(&id).and_then(|s| s.tokens().1.get(depth.checked_sub(1)?).cloned())?;
        let meta = self.state.lock().terminal(id).cloned()?;
        let opener = meta.nested_chain.as_ref().and_then(|c| c.cmds.first().cloned())?;
        let (program, args) = tracker::typed_ssh_argv(&opener)?;
        let key = host_key(&program, &args);
        let login_root = crate::state::ssh_destination(&args)
            .and_then(|d| d.split_once('@').map(|(u, _)| u == "root"))
            .unwrap_or(false)
            || args.windows(2).any(|w| w[0] == "-l" && w[1] == "root");
        Some(Episode { id, gen, depth, token, opener, program, args, key, login_root })
    }

    /// Is `ep` still the episode in front of the user? (Everything the
    /// promotion and the upload do re-checks this before acting.)
    fn typed_episode_check(&self, id: Uuid, ep: &Episode) -> Result<(), String> {
        // R13: every promotion install, kill phase, requeue and upload start
        // passes here.
        if !typed_lane_on(id) {
            return Err(TYPED_LANE_OFF.into());
        }
        if self.sessions.lock().get(&id).map(|s| s.gen) != Some(ep.gen) {
            return Err("the terminal restarted".into());
        }
        if consent_get(&ep.key) != Some(true) {
            return Err("persistence is not allowed for this host".into());
        }
        let opener = self
            .state
            .lock()
            .terminal(id)
            .and_then(|t| t.nested_chain.as_ref().and_then(|c| c.cmds.first().cloned()));
        if opener.as_deref() != Some(ep.opener.as_str()) {
            return Err("another ssh episode".into());
        }
        self.typed_episode_current(id, ep.depth, &ep.token)
    }

    /// The guard a late payload for the depth-`depth` shell (carrying
    /// `token`) of terminal `id` is armed with: the episode as it is NOW
    /// (callers have just validated it).
    pub(super) fn payload_guard(&self, id: Uuid, depth: usize, token: String, opener: &str) -> Option<super::nesthook::PayloadGuard> {
        // R13: every late payload (promotion, kill phase, upload step) is
        // armed through here — off, none is.
        if !typed_lane_on(id) {
            return None;
        }
        let (gen, root) = self.sessions.lock().get(&id).map(|s| (s.gen, s.root_pid))?;
        let (program, args) = tracker::typed_ssh_argv(opener)?;
        let (since, win32) = {
            let state = self.state.lock();
            let t = state.terminal(id)?;
            let win32 = matches!(crate::state::shell_family(&t.kind, &t.program, &t.args), crate::state::ShellFamily::Pwsh | crate::state::ShellFamily::Cmd);
            (episode_opener(t).map_or(0, |(_, at)| at), win32)
        };
        // R11 (Astra lock row): the consent verdict the writer-time check
        // reads from memory is loaded HERE, with no lock held.
        let _ = consent_get(&host_key(&program, &args));
        // The transport evidence (a process-table walk) with no lock held.
        // R11 (Astra 4): the episode's OWN ssh. A pwsh/cmd tab reaches the
        // host only through it: none running (it ended), or no telling which
        // one it is — the episode is not identifiable, nothing is armed.
        // (Elsewhere — a WSL tab, or a shell whose process is not known —
        // none is observable: not judged.)
        let ssh = episode_ssh_watch(id, root, opener, since).unwrap_or_default();
        if win32 && root.is_some() && ssh.len() != 1 {
            // R12 (Opus A N4): never silent — the tab says why this typed
            // ssh is not kept running.
            self.persist_status(id, |s| set_note(s, UNIDENTIFIED_SSH_NOTE.into()));
            return None;
        }
        Some(super::nesthook::PayloadGuard {
            gen,
            ssh,
            depth,
            token,
            opener: opener.trim().to_string(),
            key: host_key(&program, &args),
        })
    }

    /// The writer-lock-time check of a late payload: the WHOLE episode it
    /// was armed for is still the one in front — same spawn, same opener,
    /// persistence still allowed for that host, and the depth/token/running
    /// program check of `typed_episode_current`.
    pub(super) fn payload_guard_check(&self, id: Uuid, g: &super::nesthook::PayloadGuard) -> Result<(), String> {
        if !typed_lane_on(id) {
            return Err(TYPED_LANE_OFF.into());
        }
        let now_gen = self.sessions.lock().get(&id).map(|s| s.gen);
        let now_opener = self
            .state
            .lock()
            .terminal(id)
            .and_then(|t| t.nested_chain.as_ref().and_then(|c| c.cmds.first().cloned()));
        // R11 (Astra lock row): called under the terminal's writer — the
        // consent verdict comes from memory only, never from disk.
        guard_episode_verdict(g, now_gen, now_opener.as_deref(), consent_cached(&g.key))?;
        // J7: the same transport evidence an upload write needs.
        if !transport_alive(&g.ssh) {
            return Err("the episode's ssh client is gone".into());
        }
        self.typed_episode_current(id, g.depth, &g.token)
    }

    /// The writer-lock-time check a late payload's guard runs: the nested
    /// episode is still open, still exactly `depth` deep, the shell there
    /// still carries `token`, and nothing is running in it.
    pub(super) fn typed_episode_current(&self, id: Uuid, depth: usize, token: &str) -> Result<(), String> {
        if !self.nested_open.lock().contains(&id) {
            return Err("the ssh episode ended".into());
        }
        // One lock at a time (state, then blocks — never nested).
        let opener = self
            .state
            .lock()
            .terminal(id)
            .and_then(|t| t.nested_chain.as_ref().and_then(|c| c.cmds.first().cloned()))
            .unwrap_or_default();
        let (nested, open_cmd) = {
            let map = self.blocks.lock();
            let Some(store) = map.get(&id) else { return Err("no hooks".into()) };
            let open = store.open.and_then(|i| store.recs.get(i)).map(|r| r.cmd.clone());
            (store.tokens().1, open)
        };
        episode_verdict(depth, token, &nested, open_cmd.as_deref(), &opener)
    }

    /// A line was submitted in terminal `id`. A typed ssh to a password
    /// host never gets Pulse's hooks today: the injection stands down at the
    /// password prompt (it never types into one) and, once the user typed
    /// there, for good. For a host whose persistence the user ALLOWED, the
    /// injection is re-armed after the answer (it still types only at a
    /// prompt-shaped row, and stands down again at another password row) —
    /// at most `TYPED_REARMS` times per episode. A host never asked about
    /// gets the question instead (nothing is typed); a declined one, nothing.
    pub(super) fn typed_after_submit(&self, id: Uuid) {
        // Any line submitted after the question was asked (about an
        // unhooked shell) means the shell in front may no longer be the
        // login shell: a later "Allow" must not type into it.
        ask_window_close(id);
        // R13: off, nothing of this runs — no question, no re-arm (v0.1.22:
        // a stand-down at a password prompt is final).
        if !typed_lane_on(id) || !bundled() || !self.nested_open.lock().contains(&id) || self.nesthooks.lock().contains_key(&id) {
            return;
        }
        // Only after the injection stood down at a PASSWORD prompt — never
        // after the user simply started typing (that stand-down is final).
        if !cred_standdown_is_set(id) {
            return;
        }
        // The credential window is exactly THIS submit (the answer to the
        // password row the injection stood down at): any later line may
        // already be `sudo su`, psql, claude — never re-armed into. (A
        // second credential row stands the injection down again.)
        cred_standdown_clear(id);
        if self.persist.lock().get(&id).is_some_and(|r| r.typed.is_some()) || uploads().contains_key(&id) {
            return;
        }
        let Some(meta) = self.state.lock().terminal(id).cloned() else { return };
        let fam = crate::state::shell_family(&meta.kind, &meta.program, &meta.args);
        if !matches!(
            fam,
            crate::state::ShellFamily::Pwsh | crate::state::ShellFamily::Cmd | crate::state::ShellFamily::WslShell { .. }
        ) {
            return;
        }
        let Some(opener) = meta.nested_chain.as_ref().and_then(|c| c.cmds.first().cloned()) else { return };
        let Some((program, args)) = tracker::typed_ssh_argv(&opener) else { return };
        let token = {
            let map = self.blocks.lock();
            let Some(store) = map.get(&id) else { return };
            let (_, nested) = store.tokens();
            if nested.len() != 1 {
                return;
            }
            nested[0].clone()
        };
        let key = host_key(&program, &args);
        match consent_get(&key) {
            Some(false) => {}
            None => {
                if asked_get(id).is_none_or(|a| a.key != key) {
                    let host = crate::state::ssh_destination(&args).unwrap_or("").to_string();
                    log::info!("terminal {id}: typed ssh to {host} could be kept running while the PC is off — asking once");
                    // Right after the password answer, nothing else typed:
                    // the shell in front is still the login shell. An
                    // "Allow" may hook it until the next submitted line.
                    self.persist_ask(id, &host, &key, true);
                }
            }
            Some(true) => {
                if !typed_rearm_take(id) {
                    return;
                }
                log::info!("terminal {id}: re-arming the hook injection after the password prompt (persistence allowed for this host)");
                let _ = self.arm_nesthook_with(id, 1, bootstrap::nested_injection(&token), &opener, Some(token.clone()));
            }
        }
    }

    /// The user answered the once-per-host question for the typed ssh in
    /// terminal `id`. `host` = the host the question named (None: the
    /// question this tab is asking now). An answer about another host than
    /// the one in front is rejected — never applied to the current one.
    /// Allowing promotes the live episode right away when its shell was
    /// identified (hooked bash); an unidentified shell is hooked first only
    /// while the question is fresh (nothing submitted since it was asked);
    /// otherwise the answer is recorded and takes effect on the next typed
    /// ssh to that host — nothing is typed now.
    pub(super) fn persist_set_host_consent(
        &self,
        id: Uuid,
        allow: bool,
        host: Option<&str>,
        nonce: Option<u64>,
    ) -> Result<(), (&'static str, String)> {
        // R13: off, there is no question to answer and no answer is
        // recorded (a stale question from an opted-in run is withdrawn).
        if !typed_lane_on(id) {
            self.persist_ask_forget(id);
            return Err(("typed_lane_off", TYPED_LANE_OFF.into()));
        }
        let Some(meta) = self.state.lock().terminal(id).cloned() else {
            return Err(("not_found", format!("no terminal {id}")));
        };
        let typed = meta
            .nested_chain
            .as_ref()
            .and_then(|c| c.cmds.first())
            .and_then(|o| tracker::typed_ssh_argv(o));
        let current = typed.as_ref().map(|(p, a)| host_key(p, a));
        let current_dest = typed.as_ref().and_then(|(_, a)| crate::state::ssh_destination(a)).unwrap_or("").to_string();
        let shown = meta.persist.as_ref().map_or(0, |p| p.ask_nonce);
        // TEST ONLY: the contested point (a teardown lands here).
        #[cfg(test)]
        if let Some(f) = TEST_BEFORE_CLAIM.lock().take() {
            f();
        }
        // G12: the question is validated AND consumed in one step, under
        // the table's lock — a teardown (which withdraws through the same
        // table) either happened before (nothing to answer) or after (the
        // answer was first). Never validated on a detached copy.
        let (asked, claimed) = {
            let mut g = ASKED.lock();
            let m = g.get_or_insert_with(HashMap::new);
            let v = consent_answer_verdict(m.get(&id), shown, nonce, host, current.as_deref());
            let taken = if v.is_ok() { m.remove(&id) } else { None };
            (m.get(&id).cloned().or_else(|| taken.clone()), v.map(|w| (taken, w)))
        };
        let mut asked_ep: Option<Episode> = None;
        let mut asked_shell: Option<(u64, String)> = None;
        let (key, asked_host, window) = match claimed {
            Ok((Some(a), window)) => {
                asked_ep = a.ep;
                asked_shell = a.shell;
                (a.key, a.host, window)
            }
            Ok((None, _)) => return Err(("stale_answer", "nothing asked".into())),
            // "Don't keep sessions on this host" needs no question: it can
            // only take persistence away — from the transport in front.
            // (A nonce-less request — `pulse-ctl` — only: a GUI answer
            // names its question, and a withdrawn question is no question.)
            Err(_) if !allow && nonce.is_none() && asked.is_none() && current.is_some() && host.is_none_or(|h| h == current_dest) => {
                (current.clone().unwrap_or_default(), current_dest.clone(), false)
            }
            Err(why) => {
                log::info!("terminal {id}: persistence answer rejected — {why}");
                // A question that no longer describes this tab's ssh is
                // withdrawn (never left to be answered about another one).
                if asked.as_ref().is_some_and(|a| Some(a.key.as_str()) != current.as_deref()) {
                    self.persist_ask_forget(id);
                }
                return Err(("stale_answer", why));
            }
        };
        let opener = meta.nested_chain.as_ref().and_then(|c| c.cmds.first().cloned()).unwrap_or_default();
        consent_set(&key, allow);
        log::info!("terminal {id}: typed-ssh persistence {} for this host", if allow { "allowed" } else { "declined" });
        // The answer is per transport: every tab asking about THAT one has
        // its answer (a tab asking about another transport to the same
        // destination keeps its own question).
        let same_host: Vec<Uuid> = asked_all()
            .into_iter()
            .filter(|(_, a)| a.key == key)
            .map(|(t, _)| t)
            .chain(std::iter::once(id))
            .collect();
        for t in same_host {
            self.persist_ask_forget(t);
        }
        if !allow {
            return Ok(());
        }
        #[cfg(test)]
        super::testpoint::hit_for("consent-claimed", id);
        let token = self.blocks.lock().get(&id).and_then(|s| {
            let (_, nested) = s.tokens();
            (nested.len() == 1).then(|| nested[0].clone())
        });
        let Some(token) = token else { return Ok(()) };
        // J10: the answer acts only on the shell its question was asked in
        // front of (the same spawn, the same depth-1 token) — a successor
        // that arrived since gets nothing typed on this question's word.
        let gen_now = self.sessions.lock().get(&id).map(|s| s.gen);
        let same_shell = asked_shell.as_ref().is_some_and(|(g, t)| Some(*g) == gen_now && *t == token);
        // (Read into a local: a lock guard in the match scrutinee would live
        // through the arms, and arming takes the same lock.)
        let armed = self.nesthooks.lock().contains_key(&id);
        match late_consent_action(hooked_bash_is(id, &token), window, armed) {
            ConsentAct::Promote => {
                // The depth-1 shell reported its hooks as bash: promote THE
                // episode the question was about (G12) — only if it is still
                // the one in front; never one re-discovered now.
                match asked_ep.filter(|ep| ep.token == token && self.typed_episode_check(id, ep).is_ok()) {
                    Some(ep) => {
                        typed_promotion_begin(id);
                        self.typed_promote(ep);
                    }
                    None => log::info!(
                        "terminal {id}: persistence allowed for {asked_host} — the episode it was asked about is not the one in front; nothing is typed now"
                    ),
                }
            }
            ConsentAct::HookFirst if same_shell => {
                // Never promote a shell nobody has identified (it may be
                // zsh): inject the hooks first — their init decides, through
                // the ordinary gate. Only while the question is fresh: the
                // shell in front is still the login shell then.
                log::info!("terminal {id}: hooking the typed ssh first (its shell was never identified)");
                let _ = self.arm_nesthook_with(id, 1, bootstrap::nested_injection(&token), &opener, Some(token.clone()));
            }
            ConsentAct::HookFirst => {
                log::info!(
                    "terminal {id}: persistence allowed for {asked_host} — the shell it was asked about is not the one in front; nothing is typed now"
                );
            }
            ConsentAct::RecordOnly => {
                log::info!(
                    "terminal {id}: persistence allowed for {asked_host} — it takes effect on the next typed ssh there \
                     (the shell in front now was never identified; nothing is typed into it)"
                );
            }
        }
        Ok(())
    }

    /// Deliver (if needed, off-thread) and arm the promotion payload for
    /// episode `ep` (re-validated before anything is typed).
    ///
    /// R11 (B1-2): the promotion is RESERVED first (`typed_reserve`) — one
    /// per terminal, and none while a typed runtime is there — and the
    /// reservation travels with the delivery into `typed_arm_reserved`,
    /// which reads and saves the checkpoint only while holding it. A second
    /// caller (the consent answer, the hook-driven promotion, a delivery
    /// completion racing each other) returns before touching the sidecar.
    fn typed_promote(&self, ep: Episode) {
        let id = ep.id;
        if !typed_lane_on(id) {
            typed_promotion_done(id);
            return;
        }
        let Some(res) = self.typed_reserve(&ep) else {
            log::info!("terminal {id}: a typed-ssh promotion is already under way — this one is not started");
            return;
        };
        let key = ep.key.clone();
        let entry = host_get(&key);
        let current_ok = entry
            .as_ref()
            .is_some_and(|e| bin_for_machine(&e.arch).is_some_and(|b| b.sha == e.sha && e.ok_ms > 0));
        if !current_ok {
            if entry.as_ref().is_some_and(|e| recently_failed(e, now_ms())) {
                if entry.as_ref().is_some_and(|e| e.no_key_auth) {
                    // The user is past the password prompt in this very
                    // session: install through it. (Its completion arms
                    // through `typed_arm`, which reserves again.)
                    drop(res);
                    self.typed_requeue(id);
                    self.inband_start(ep);
                    return;
                }
                let why = entry.map(|e| e.fail).unwrap_or_default();
                typed_promotion_done(id);
                drop(res);
                self.persist_status(id, |s| set_note(s, format!("not persistent: {why}")));
                self.typed_requeue(id);
                return;
            }
            let _ = std::thread::Builder::new()
                .name(format!("holder-deliver-typed-{id}"))
                .spawn(move || {
                    let reservation = res;
                    let res = deliver(&ep.program, &ep.args);
                    let (ok, no_key) = (res.is_ok(), matches!(res, Err(DeliverErr::NoKeyAuth(_))));
                    record_delivery(&ep.key, res);
                    let Some(core) = SHUTDOWN_CORE.get() else { return };
                    core.typed_delivered(ep, reservation, ok, no_key);
                });
            return;
        }
        self.typed_arm_reserved(ep, res);
    }

    /// R12 (B1-6, agreed with A4): the promotion's own report that it did
    /// NOT exec the attach client (`{"kind":"promo","text":<why>}`, stamped
    /// with the attach nonce — the only token the script knows): `undecoded`
    /// (its packed rc failed to decode — no gzip/base64, a damaged line),
    /// `no-holder`, `not-run`. Trusted ONLY for a typed runtime of the
    /// current spawn whose attach client never ran (no `hauth`, no
    /// `hattach`): exactly that runtime is retired, by its epoch, with the
    /// pending promotion, in one persist hold. Any other `promo` note is
    /// inert. Returns whether the note was a `promo` one (consumed).
    ///
    /// R11 left the installed runtime in place: it rejected every later
    /// promotion of the tab until the outer prompt returned.
    fn typed_promo_note(&self, id: Uuid, gen: u64, token: &str, json: &[u8]) -> bool {
        let v: serde_json::Value = serde_json::from_slice(json).unwrap_or_default();
        if v.get("kind").and_then(|k| k.as_str()) != Some("promo") {
            return false;
        }
        let why = match v.get("text").and_then(|t| t.as_str()) {
            Some("undecoded") => "its setup could not be unpacked on the host (gzip/base64)",
            Some("no-holder") => "no usable session holder on the host",
            Some("not-run") => "the shell in front could not run it",
            _ => "it did not start",
        };
        let epoch = self
            .persist
            .lock()
            .get(&id)
            .filter(|r| (r.gen == gen || r.gen == 0) && !token.is_empty() && token == r.nonce)
            .map(|r| r.epoch);
        match epoch {
            Some(epoch) => {
                if self.typed_retire_unconfirmed(id, epoch, why) {
                    log::info!("terminal {id}: the typed-ssh promotion did not start the session holder ({why}) — not persistent this time");
                }
            }
            None => log::debug!("terminal {id}: a promotion report for another runtime ignored"),
        }
        true
    }

    /// R12 (B1-6): retire typed runtime `epoch` of terminal `id` if — judged
    /// in the persist hold that removes it — its attach client never ran
    /// (`hauth_seen`, `attached` unset): the promotion payload failed or
    /// timed out before it. The pending-promotion flag goes in that hold;
    /// the status is published for that runtime only. Returns whether it
    /// was retired.
    fn typed_retire_unconfirmed(&self, id: Uuid, epoch: u64, why: &str) -> bool {
        let removed = {
            // R14 (B6): retired inside the ownership boundary (owner → persist).
            let owner = rt_owner(id);
            let _owned = own(&owner, id);
            let mut map = self.persist.lock();
            let unconfirmed = map
                .get(&id)
                .is_some_and(|r| r.epoch == epoch && r.typed.is_some() && r.attached.is_none() && !r.hauth_seen && r.auth == AuthState::Open);
            if unconfirmed {
                typed_promotion_done(id);
                map.remove(&id).is_some()
            } else {
                false
            }
        };
        if removed {
            self.persist_status_after(id, epoch, |s| {
                s.held = false;
                set_generic_note(s, format!("not persistent this time: the session holder could not start ({why})"));
            });
        }
        removed
    }

    /// The holder delivery for episode `ep` (on its own thread, holding the
    /// promotion's reservation) finished: arm it, install in-band, or give
    /// up — the reservation is released on every path and an episode it
    /// turned away meanwhile is re-evaluated (R12, `typed_requeue`).
    fn typed_delivered(&self, ep: Episode, reservation: ArmReservation, ok: bool, no_key: bool) {
        let id = ep.id;
        if ok {
            self.typed_arm_reserved(ep, reservation);
        } else if no_key {
            drop(reservation);
            self.typed_requeue(id);
            self.inband_start(ep);
        } else {
            typed_promotion_done(id);
            drop(reservation);
            self.typed_requeue(id);
        }
    }

    /// R11 (B1-2): reserve terminal `id`'s promotion — judged against the
    /// runtime map in the same hold (persist → the reservation table): none
    /// while a typed runtime is installed or another promotion holds it.
    ///
    /// R12 (B1-5, Astra "slow promotion"): a DIFFERENT episode turned away by
    /// another episode's reservation is not lost — it is remembered (the
    /// latest one) and re-evaluated when that reservation is released
    /// (`typed_requeue`). R11 dropped it: its one login init was consumed
    /// while a slow delivery for an episode no longer in front held the
    /// terminal-wide reservation, and that one's completion then cleared the
    /// pending flag. The same episode asking twice is still one promotion.
    fn typed_reserve(&self, ep: &Episode) -> Option<ArmReservation> {
        let id = ep.id;
        let map = self.persist.lock();
        if map.get(&id).is_some_and(|r| r.typed.is_some()) {
            return None;
        }
        let mut g = TYPED_ARMING.lock();
        let m = g.get_or_insert_with(HashMap::new);
        if let Some(a) = m.get_mut(&id) {
            if a.ep != episode_key(ep) {
                a.waiting = Some(ep.clone());
            }
            return None;
        }
        let serial = ARM_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        m.insert(id, Arming { serial, ep: episode_key(ep), waiting: None });
        Some(ArmReservation { id, serial })
    }

    /// R12 (B1-5): a reservation of terminal `id` was released — re-evaluate
    /// the episode it turned away, if any (re-validated before anything is
    /// typed: `typed_promote` → `typed_episode_check`). Called by every
    /// path that releases a reservation, with no lock held.
    fn typed_requeue(&self, id: Uuid) {
        let ep = TYPED_REQUEUE.lock().as_mut().and_then(|m| m.remove(&id));
        let Some(ep) = ep else { return };
        if let Err(why) = self.typed_episode_check(id, &ep) {
            log::info!("terminal {id}: a typed-ssh promotion that waited for another is not started — {why}");
            return;
        }
        log::info!("terminal {id}: re-evaluating a typed-ssh promotion that waited for another one to finish");
        typed_promotion_begin(id);
        self.typed_promote(ep);
    }

    /// Arm the promotion of episode `ep` now (a kill phase's "done", an
    /// in-band upload's end): reserved here, see `typed_arm_reserved`.
    fn typed_arm(&self, ep: Episode) {
        let Some(res) = self.typed_reserve(&ep) else {
            log::info!("terminal {}: a typed-ssh promotion is already under way — this arm is dropped", ep.id);
            return;
        };
        self.typed_arm_reserved(ep, res);
    }

    /// `typed_arm_reserved_inner`, then the reservation's release hand-over
    /// (R12: an episode it turned away is re-evaluated).
    fn typed_arm_reserved(&self, ep: Episode, res: ArmReservation) {
        let id = ep.id;
        self.typed_arm_reserved_inner(ep, res);
        self.typed_requeue(id);
    }

    fn typed_arm_reserved_inner(&self, ep: Episode, res: ArmReservation) {
        let id = ep.id;
        debug_assert_eq!(res.id, id);
        // Still THE episode this was started for (a slow delivery may come
        // back to another host's ssh, or to a `sudo su` on top of it)?
        if let Err(why) = self.typed_episode_check(id, &ep) {
            log::info!("terminal {id}: typed-ssh promotion dropped — {why}");
            typed_promotion_done(id);
            return;
        }
        let opener = self
            .state
            .lock()
            .terminal(id)
            .and_then(|t| t.nested_chain.as_ref().and_then(|c| c.cmds.first().cloned()))
            .unwrap_or_default();
        // Kills that could not get through the side lane (password-only
        // host) are carried out by this interactive connection FIRST, as a
        // payload of their own; its "done" note promotes (re-entering
        // `typed_arm`, with the kills then in flight and not handed again).
        let kills = pending_hand_interactive(&ep.key);
        if !kills.is_empty() {
            let sid = typed_session_id(id, &ep.key);
            let entry = host_get(&ep.key);
            let (hashes, _) = Self::usable_hashes(entry.as_ref(), &PersistFile::load(sid));
            let ack = bootstrap::mint_token();
            let script = bootstrap::typed_kill_script(&hashes, &kills, &ack, ep.login_root);
            if !script.is_empty() {
                log::info!("terminal {id}: ending {} queued remote session(s) of this host in-band first", kills.len());
                KILL_PHASE.lock().get_or_insert_with(HashMap::new).insert(id, (ack, kills, ep.clone()));
                let armed = bootstrap::nested_payload_for(&ep.token, &script)
                    .is_some_and(|inj| self.arm_nesthook_with(id, ep.depth, inj, &opener, Some(ep.token.clone())));
                if armed {
                    // (The reservation ends here; the "done" reserves anew.)
                    return;
                }
                // Not armed: no kill phase is waiting for a "done" that can
                // never come (the kills stay queued); promote without it.
                if let Some(m) = KILL_PHASE.lock().as_mut() {
                    m.remove(&id);
                }
            }
        }
        let Episode { gen, depth, token, program, args, key, login_root, .. } = ep;
        // One checkpoint file per (tab, host): switching hosts in a tab
        // never overwrites another host's live session.
        let sid = typed_session_id(id, &key);
        let mut file = PersistFile::load(sid);
        #[cfg(test)]
        super::testpoint::hit_for("typed-arm-loaded", id);
        if file.typed_host != key {
            file = PersistFile { v: 1, ..Default::default() };
        }
        // R12 (B1-1): a fallback retirement whose save failed is applied to
        // what the disk says BEFORE any token is chosen from it.
        let owed = retire_due_get(sid);
        for d in &owed {
            d.apply(&mut file);
        }
        file.owner = Some(id);
        file.typed_host = key.clone();
        file.typed_program = program.clone();
        file.typed_args = args.clone();
        file.typed_depth = depth;
        // K2: what `next_incarnation` reuses (exactly its condition).
        let had_pending = file.pending && file.hold_id.is_some() && file.secret_bytes().is_some();
        let (disk_typed, disk_pending) = (file.typed_token.clone(), file.pending_token.clone());
        let retired = file.retired_tokens.clone();
        let (hold_id, live) = file.next_incarnation(sid);
        let recorded = live || had_pending;
        // R10 (B1): the token a CREATION by this promotion's attach gives its
        // new shell is chosen HERE, BEFORE the save, and the save records it
        // (`pending_token`): a crash, a power cut or a dropped link between
        // the holder's creation and Pulse settling its `hattach` leaves it on
        // disk, so the next attach accepts that shell's hooks (R9 minted it
        // after the save — only the login token was recorded, and the live
        // shell's hooks were rejected for good).
        //  - a new incarnation: a fresh token, which IS its shell's token;
        //  - a reused unsettled one: the token recorded for its creation
        //    (it may exist and carry it) — a file from before R10 recorded
        //    only `typed_token`; that one, unless it is this episode's login
        //    token (never a creation's);
        //  - a live one: the found shell keeps its recorded `typed_token`; a
        //    creation (the session was gone) uses the token an earlier,
        //    unsettled creation recorded, or a fresh one — recorded beside
        //    the live token (either incarnation may be the one found).
        // R11 (B1-6): never a RETIRED token — one a fallback shell consumed
        // (`typed_candidate_spoke`): each shell incarnation runs its own.
        let reusable = |t: &str| !t.is_empty() && t != token && !retired.iter().any(|r| r == t);
        let (created, created_on_disk) = if had_pending && !live && reusable(&disk_pending) {
            (disk_pending.clone(), true)
        } else if had_pending && !live && reusable(&disk_typed) {
            (disk_typed.clone(), true)
        } else if live && reusable(&disk_pending) {
            (disk_pending.clone(), true)
        } else {
            (bootstrap::mint_token(), false)
        };
        file.pending_token = created.clone();
        if !live {
            // A brand-new session runs this episode's new shell — whatever
            // the file said before (L: a corrupt `pending` without an
            // identity is a new incarnation too).
            file.typed_token = created.clone();
        }
        let secret = match file.secret_bytes() {
            Some(s) => s,
            None => {
                let s = new_secret();
                file.secret = pulse_hold::hex(&s);
                s
            }
        };
        // J5: no typed holder is created with an identity nobody recorded.
        // K2: a LIVE or unsettled session is already recorded (and may run
        // its claude on the host): a failed rewrite never abandons it.
        //
        // R11 (B1-2): after a failed save, attach-only recovery is told apart
        // from permission to create:
        //  - the creation token is the one the disk already names
        //    (`created_on_disk`): the promotion goes ahead as planned — the
        //    same id, secret and token are on disk as in the payload;
        //  - a LIVE record whose creation token was minted now (on no disk):
        //    the promotion only REATTACHES (`attach_only`, no `--create`).
        //    If the session is gone, nothing is created;
        //  - anything else is not made persistent (nothing is recorded).
        //
        // R12 (B1-1, Astra 1, Neon 1 F3, Neon 2 N11-3): the attach-only rc
        // carries the token minted NOW — a throwaway no disk names and no
        // other shell runs — never the live shell's own (R11 put
        // `disk_typed` there: a refusal's fallback then ran a second shell
        // under the live session's identity, and its first hook RETIRED the
        // live token). A reattach never reads the rc's token (the found
        // shell keeps its recorded one, `typed_slot`); the holder side (A)
        // never runs that rc in attach-only mode (rc 8) — and if an older
        // holder does, its shell is an incarnation of its own.
        let mut attach_only = false;
        let saved = file.save_checked(sid);
        if saved.is_ok() {
            retire_due_settle(sid, &owed);
        }
        if let Err(e) = saved {
            if recorded && created_on_disk {
                log::warn!("terminal {id}: the typed checkpoint could not be rewritten ({e}) — attaching the recorded session anyway");
            } else if live && reusable(&disk_typed) {
                log::warn!("terminal {id}: the typed checkpoint could not be rewritten ({e}) — reattaching the live session only (no new session can be recorded)");
                attach_only = true;
                file.pending_token.clear();
            } else {
                log::warn!("terminal {id}: typed ssh not made persistent — its checkpoint could not be written ({e})");
                typed_promotion_done(id);
                let why = if recorded {
                    format!("not persistent this time: the session could not be recorded ({e}); the recorded one is kept for next time")
                } else {
                    format!("not persistent this time: the session could not be recorded ({e})")
                };
                self.persist_status(id, |s| set_note(s, why));
                return;
            }
        }
        vault_put(hold_id, &file.secret, &key);
        let entry = host_get(&key);
        let (hashes, _) = Self::usable_hashes(entry.as_ref(), &file);
        let spawn = bootstrap::HeldSpawn {
            id: hold_id,
            htok: bootstrap::mint_token(),
            since: file.since(),
            hashes,
            reap_days: REAP_DAYS,
        };
        let extras = bootstrap::TypedExtras { login_root, attach_only };
        // N7: a NEW held shell is its own incarnation — hooked with its own
        // token (`created`, recorded above; installed at its depth on
        // `hattach created`); a REATTACH finds a shell that still carries
        // its creation token (restored on hattach).
        let script = bootstrap::typed_promotion_script(&token, &created, &spawn, &extras);
        if script.is_empty() {
            typed_promotion_done(id);
            return;
        }
        // K5: it runs only in the shell carrying the episode's token (the
        // script checks that itself — see `typed_promotion_script`).
        let inj = bootstrap::nested_injection_with(&script);
        let launch_off = self.journal(id).map(|j| j.lock().absolute_len()).unwrap_or(0);
        let expect_reattach = file.session_live;
        // R10: the episode's transport, captured now (its ssh is running:
        // its remote shell is hooked) with no lock held.
        let transport = self.typed_transport_evidence(id, gen);
        let plan = PersistPlan {
            spawn,
            secret,
            file,
            program,
            args,
            expect_reattach,
            staged: Staged::default(),
            rc_token: String::new(),
            reused_pending: false,
            attach_tokens: Vec::new(),
            auth: None,
        };
        // R10: the runtime is built whole and installed in ONE hold, and
        // every later step names it by its epoch. R11: the reservation held
        // since before the checkpoint was read makes this the only arm of
        // the terminal (the map check stays as a belt).
        let mut rt = PersistRt::from_plan(id, gen, plan, launch_off);
        rt.typed = Some((depth, key));
        rt.typed_new_token = created.clone();
        rt.typed_new_recorded = created_on_disk;
        rt.typed_attach_only = attach_only;
        rt.typed_login_token = token.clone();
        rt.typed_transport = transport;
        rt.staged = None;
        rt.file_id = sid;
        let epoch = rt.epoch;
        if !self.rt_install(id, rt, |map| map.get(&id).is_none_or(|r| r.typed.is_none())) {
            return;
        }
        drop(res);
        self.persist_installed_status(id);
        // R12 (B1-6): the runtime this promotion's payload is for — retired
        // by that epoch if the payload stops unanswered (`persist_payload_
        // stopped`).
        PROMO_ARMED.lock().get_or_insert_with(HashMap::new).insert(id, epoch);
        if !self.arm_nesthook_with(id, depth, inj, &opener, Some(token)) {
            // Never armed: nothing will attach — no runtime (THIS one), no
            // pending promotion, an honest note.
            let removed = {
                // R14 (B6): retired inside the ownership boundary (owner → persist).
                let owner = rt_owner(id);
                let _owned = own(&owner, id);
                let mut map = self.persist.lock();
                if rt_is(&map, id, epoch) {
                    typed_promotion_done(id);
                    map.remove(&id).is_some()
                } else {
                    false
                }
            };
            if removed {
                self.persist_status_after(id, epoch, |s| {
                    s.held = false;
                    set_generic_note(s, "not persistent this time: the session holder could not be started".into());
                });
            }
        }
    }

    /// R10: the typed episode's transport evidence for terminal `id`'s
    /// spawn `gen` (a process-table walk — call with no lock held): a
    /// pwsh/cmd tab reaches the host through a Win32 ssh.exe below its
    /// shell; a WSL tab's ssh cannot be observed.
    fn typed_transport_evidence(&self, id: Uuid, gen: u64) -> nesthook::Evidence {
        let family = self.state.lock().terminal(id).map(|t| crate::state::shell_family(&t.kind, &t.program, &t.args));
        match family {
            Some(crate::state::ShellFamily::Pwsh | crate::state::ShellFamily::Cmd) => {
                let root = self.sessions.lock().get(&id).and_then(|s| s.root_pid);
                let Some((opener, since)) = self.state.lock().terminal(id).and_then(episode_opener) else {
                    return nesthook::Evidence::Unknown;
                };
                // R11 (Astra 4): the episode's OWN ssh — ambiguous: Unknown.
                // R12: a binding that is not final, or whose process ended,
                // is an empty watch (`proves` nothing); ambiguity and a
                // first look too late to bind are Unknown. Neither ever
                // authorizes a credential or a raw-input release.
                match episode_ssh_watch(id, root, &opener, since) {
                    Some(w) => nesthook::Evidence::Watched(gen, w),
                    None => nesthook::Evidence::Unknown,
                }
            }
            _ => nesthook::Evidence::Unknown,
        }
    }

    /// Phase 2: the OUTER shell's prompt returned — the typed episode (and
    /// its attach client) is over; the held session itself lives on.
    /// Returns true when the held session ENDED on purpose (its `hexit`
    /// came in before this prompt): the caller must not replay the ssh —
    /// whatever exit code ssh passed on (`exit 255` included).
    pub(super) fn persist_on_outer_pre(&self, id: Uuid) -> bool {
        // An in-band kill phase whose shell is gone never promotes (its
        // kills stay queued unless acknowledged).
        if let Some(m) = KILL_PHASE.lock().as_mut() {
            m.remove(&id);
        }
        typed_rearm_reset(id);
        cred_standdown_clear(id);
        hooked_bash_clear(id);
        typed_promotion_done(id);
        let upload = uploads().get(&id).map(|u| u.tok.clone());
        if let Some(tok) = upload {
            // The remote shell is gone: nothing may be written for it any
            // more, and what the user typed for it never goes to this one.
            self.inband_finish(id, &tok, "the ssh session ended during the upload", false, false);
        }
        // The local tab's own shell is in front again: whatever it showed
        // for the typed episode — a host question, a set-up/failure note, a
        // taken-over note with a Retry this local shell does not have — is
        // over. (Only for tabs that can carry a typed episode: on a Pulse
        // ssh terminal the outer shell IS the remote one.)
        let typed_tab = self.state.lock().terminal(id).is_some_and(|t| {
            matches!(
                crate::state::shell_family(&t.kind, &t.program, &t.args),
                crate::state::ShellFamily::Pwsh | crate::state::ShellFamily::Cmd | crate::state::ShellFamily::WslShell { .. }
            )
        });
        // R11 (B1-4): the typed runtime this prompt retires — by its epoch:
        // only IT is checkpointed with this left-off point and removed (R10
        // removed whatever runtime the terminal had by then).
        let Some(epoch) = self.persist.lock().get(&id).filter(|r| r.typed.is_some()).map(|r| r.epoch) else {
            // R13: lane off, a tab with no persistence status gets none (the
            // v0.1.22 tab); one an opted-in run left is still cleared.
            if typed_tab && (typed_lane_on(id) || self.state.lock().terminal(id).is_some_and(|t| t.persist.is_some())) {
                self.persist_ask_forget(id);
                self.persist_status(id, clear_typed_status);
            }
            return false;
        };
        // The last durable mark becomes the checkpoint BEFORE the runtime
        // goes (fewer lines repeated, and the splice point for next time) —
        // one transaction with the fsync that certifies it. The held shells'
        // state was captured before this prompt's hook retired it.
        self.persist_certify(id);
        #[cfg(test)]
        super::testpoint::hit_for("outer-pre-certified", id);
        self.typed_leave_dead_screen(id, epoch);
        // Where the local tab took over again (in this journal revision):
        // what the remote ran is before it.
        let left_off = self.journal(id).ok().map(|j| {
            let g = j.lock();
            (g.absolute_len(), g.revision())
        });
        let mut deferred: Option<SaveJob> = None;
        let ended = {
            // R14 (B6): retired inside the ownership boundary (owner → persist).
            let owner = rt_owner(id);
            let _owned = own(&owner, id);
            let mut map = self.persist.lock();
            if !rt_is(&map, id, epoch) {
                log_after(map, || log::info!("terminal {id}: the typed runtime this prompt retires was replaced meanwhile — left as it is"));
                return false;
            }
            let Some(rt) = map.get_mut(&id) else { return false };
            let ended = rt.hexit.is_some() || rt.kicked.is_some();
            if !ended && left_off.is_some() {
                rt.file.typed_left_off = left_off;
                deferred = Some(SaveJob::of(id, rt));
            }
            map.remove(&id);
            ended
        };
        if let Some(j) = deferred {
            let _ = self.persist_run(j);
        }
        self.persist_ask_forget(id);
        self.persist_status_after(id, epoch, clear_typed_status);
        ended
    }

    /// Phase 3: the held sessions on the host terminal `id` connects to.
    /// Blocking side lane (≤25s) — ctl conn threads only.
    pub(super) fn persist_remote_sessions(
        &self,
        id: Uuid,
    ) -> Result<RemoteListing, (&'static str, String)> {
        let Transport { program, args, file } = self.remote_transport(id)?;
        let host = crate::state::ssh_destination(&args).unwrap_or("").to_string();
        // Every session id Pulse owns → the terminal owning it (typed
        // sessions are keyed by their own id, not the tab's).
        let local = self.local_sessions();
        let entry = host_get(&host_key(&program, &args));
        let (hashes, _) = Self::usable_hashes(entry.as_ref(), &file);
        let lines = remote_ls(&program, &args, &hashes).map_err(|e| ("remote", e))?;
        let key = host_key(&program, &args);
        // (R15, B1: the instance each listed row shows travels with an End
        // of that row — `C2D::RemoteEnd::inst` — never through a host-wide
        // cache another client's listing could have refreshed.)
        let queued = pending_ids();
        let listing = remote_listing(host, &key, &lines, &local, |sid| !queued.contains(&sid), now_ms());
        if !listing.incomplete.is_empty() {
            log::info!("terminal {id}: the host's session list is incomplete — no kept secret is dropped on it");
        }
        Ok(listing)
    }

    /// Every remote session id a local checkpoint names → its terminal.
    fn local_sessions(&self) -> HashMap<Uuid, Uuid> {
        let tabs: Vec<Uuid> = self.state.lock().terminals.iter().map(|t| t.id).collect();
        let mut m: HashMap<Uuid, Uuid> = HashMap::new();
        for t in tabs {
            m.insert(PersistFile::load(t).hold_id_or(t), t);
            for (sid, f) in PersistFile::typed_of(t) {
                m.insert(f.hold_id_or(sid), t);
            }
        }
        m
    }

    /// E3: once per host and run, after a held attach, look for sessions
    /// THIS PC made that no terminal owns any more (a lost checkpoint) —
    /// possibly a root shell with claude still in it, which nothing else
    /// would ever show. Each one is surfaced once, on this tab, until the
    /// user opens the host's session list. Background; nothing locked
    /// across the ssh.
    pub(super) fn persist_orphan_scan(&self, id: Uuid) {
        let Ok(Transport { program, args, .. }) = self.remote_transport(id) else { return };
        let key = host_key(&program, &args);
        if !ORPHAN_SCANNED.lock().get_or_insert_with(HashSet::new).insert(key.clone()) {
            return;
        }
        let _ = std::thread::Builder::new().name(format!("holder-orphans-{id}")).spawn(move || {
            let Some(core) = SHUTDOWN_CORE.get() else { return };
            let listing = core.persist_remote_sessions(id);
            // Transient, or (K10) an incomplete enumeration: the next attach
            // to this host looks again — what this one saw is still shown.
            if !orphan_scan_settled(&listing) {
                if let Some(s) = ORPHAN_SCANNED.lock().as_mut() {
                    s.remove(&key);
                }
            }
            let Ok(RemoteListing { host, list, .. }) = listing else { return };
            let fresh = vault_note(list.iter().filter(|s| s.adoptable).filter_map(|s| Uuid::parse_str(&s.session).ok()));
            if fresh > 0 {
                log::info!("terminal {id}: {fresh} earlier session(s) of this PC still run on {host} with no terminal — surfaced once");
                core.persist_status(id, |s| s.orphans = fresh);
            }
        });
    }

    /// E2: attach an orphan THIS PC made, in a new terminal: its secret
    /// (kept apart from the lost checkpoint) goes into the new terminal's
    /// checkpoint as a live session, and the launch reattaches it.
    pub(super) fn persist_remote_adopt(self: &Arc<Self>, id: Uuid, session: &str) -> Result<Uuid, (&'static str, String)> {
        let (spec, file) = self.persist_adopt_plan(id, session)?;
        let sid = file.hold_id.unwrap_or_default();
        // K2: the recovered session's record must be on disk before its
        // first launch plans; a failed write adopts nothing.
        let nid = self
            .create_terminal_inner_with(spec, move |nid| file.save_checked(nid).map_err(|e| e.to_string()))
            .map_err(|e| ("io", format!("the recovered session could not be recorded: {e}")))?;
        log::info!("terminal {nid}: recovering the orphaned session {sid}");
        Ok(nid)
    }

    /// What adopting orphan `session` from terminal `id`'s host creates: the
    /// new terminal (the same transport) and its checkpoint — the orphan's
    /// own id and kept secret, as a LIVE session, so its first launch
    /// reattaches exactly that session. Refused for a session a terminal
    /// here owns, or one whose secret this PC does not have.
    pub(super) fn persist_adopt_plan(
        &self,
        id: Uuid,
        session: &str,
    ) -> Result<(crate::state::NewTerminal, PersistFile), (&'static str, String)> {
        let Ok(sid) = Uuid::parse_str(session) else {
            return Err(("usage", "session must be a session id".into()));
        };
        let Transport { program, args, .. } = self.remote_transport(id)?;
        let key = host_key(&program, &args);
        if let Some(owner) = self.local_sessions().get(&sid) {
            return Err(("owned", format!("it belongs to terminal {owner} here")));
        }
        let secret = vault_secret(sid, &key).ok_or((
            "elsewhere",
            "this session was made on another PC: it can be ended here, attached only where it was made".to_string(),
        ))?;
        let host = crate::state::ssh_destination(&args).unwrap_or("").to_string();
        let folder = self.state.lock().terminal(id).and_then(|t| t.folder);
        let spec = crate::state::NewTerminal {
            name: format!("{host} (recovered)"),
            folder,
            kind: crate::state::TermKind::Shell,
            program,
            args,
            cwd: Default::default(),
            already_launched: false,
            shell_cfg: None,
        };
        Ok((spec, PersistFile { v: 1, secret, hold_id: Some(sid), session_live: true, ..Default::default() }))
    }

    /// The ssh transport terminal `id` reaches a host with: its own command
    /// for a Pulse ssh terminal, or the live typed ssh in a pwsh/cmd tab.
    /// (terminal, program, args, the checkpoint that names its builds)
    fn remote_transport(&self, id: Uuid) -> Result<Transport, (&'static str, String)> {
        let meta = self
            .state
            .lock()
            .terminal(id)
            .cloned()
            .ok_or(("not_found", format!("no terminal {id}")))?;
        if matches!(
            crate::state::shell_family(&meta.kind, &meta.program, &meta.args),
            crate::state::ShellFamily::Ssh { .. }
        ) {
            return Ok(Transport { program: meta.program.clone(), args: meta.args.clone(), file: PersistFile::load(id) });
        }
        // R13: a typed tab's sessions (the list, end, adopt and the orphan
        // surface) belong to the experimental typed lane.
        if !typed_lane_on(id) {
            return Err(("typed_lane_off", TYPED_LANE_OFF.into()));
        }
        let typed = meta
            .nested_chain
            .as_ref()
            .and_then(|c| c.cmds.first())
            .and_then(|o| tracker::typed_ssh_argv(o));
        match typed {
            Some((p, a)) => {
                let sid = typed_session_id(id, &host_key(&p, &a));
                Ok(Transport { program: p, args: a, file: PersistFile::load(sid) })
            }
            None => Err(("not_ssh", "remote sessions are for ssh terminals (or a tab running a typed ssh)".into())),
        }
    }

    /// Phase 3: end one held session on that host (orphans included).
    ///
    /// R15 (B1, Astra 5, Neon 2 R14-2, Neon 1 F7): `selected` is the holder
    /// INSTANCE of the row the user clicked (`C2D::RemoteEnd::inst`) — the
    /// kill is for exactly that one. With none (an older GUI row, `pulse-ctl`):
    /// the instance this PC's records name; with none of those either (an
    /// orphan, an unsettled creation), the host is listed NOW — listed with
    /// an instance: that one; a COMPLETE listing without the id: absent,
    /// settled locally with NO kill sent; incomplete or unknown: nothing is
    /// ended (fail closed). Never an unqualified kill. R14 took the
    /// instance from a host-wide cache any client's listing refreshed (a
    /// click on A's row could end B), and sent an unqualified kill when a
    /// fresh listing did not name the id.
    pub(super) fn persist_remote_end(&self, id: Uuid, session: &str, selected: Option<&str>) -> Result<(), (&'static str, String)> {
        let Ok(sid) = Uuid::parse_str(session) else {
            return Err(("usage", "session must be a session id".into()));
        };
        if selected.is_some_and(|i| !kill_inst_ok(i)) {
            return Err(("usage", "inst must be a holder instance".into()));
        }
        let Transport { program, args, file } = self.remote_transport(id)?;
        let key = host_key(&program, &args);
        let entry = host_get(&key);
        let (hashes, _) = Self::usable_hashes(entry.as_ref(), &file);
        // R13 (B4): what this end is FOR is fixed before the kill — the
        // records naming `sid` and the instance each runs now.
        let ended = self.remote_end_identities(sid);
        let expect = match selected {
            Some(i) => i.to_string(),
            None => match end_instance(&ended) {
                Err(why) => return Err(("remote", why)),
                Ok(Some(i)) => i,
                Ok(None) => match listed_now(&program, &args, &hashes, sid) {
                    Listed::Inst(i) => i,
                    Listed::Absent => {
                        log::info!("terminal {id}: remote session {sid} is not running on the host (a complete listing) — recorded ended, no kill sent");
                        self.persist_remote_ended(sid, &ended);
                        return Ok(());
                    }
                    Listed::Unknown(why) => return Err(("remote", format!("{why} — nothing was ended"))),
                },
            },
        };
        #[cfg(test)]
        super::testpoint::hit_for("remote-end-sent", sid);
        let ack = remote_kill_for(&program, &args, sid, &hashes, &expect).map_err(|e| ("remote", e.text()))?;
        // The local records it ended: the instance the holder ENDED (all of
        // them on a proven absence — nothing runs under the id). A record
        // that never learned its instance (an unsettled creation) is the
        // id's incarnation either way.
        let done: Vec<EndedInc> = match &ack {
            KillAck::Absent | KillAck::Ended(None) => ended,
            KillAck::Ended(Some(actual)) => ended.into_iter().filter(|e| e.inst == *actual || e.inst.is_empty()).collect(),
        };
        self.persist_remote_ended(sid, &done);
        Ok(())
    }

    /// R13 (B4, Astra 6): every local record of remote incarnation `sid`
    /// (a terminal's own checkpoint or a typed session's) with the holder
    /// instance it runs NOW — the live runtime's (its attach's) when one
    /// owns that file and runs `sid`, else the record's. Taken before the
    /// kill: the end is about exactly these.
    pub(super) fn remote_end_identities(&self, sid: Uuid) -> Vec<EndedInc> {
        let tabs: Vec<Uuid> = self.state.lock().terminals.iter().map(|t| t.id).collect();
        let mut out = Vec::new();
        for tab in tabs {
            let mut files = vec![(tab, PersistFile::load(tab))];
            files.extend(PersistFile::typed_of(tab));
            for (fid, f) in files {
                if !(end_targets(&f) && f.hold_id_or(fid) == sid) {
                    continue;
                }
                let live = self
                    .persist
                    .lock()
                    .get(&tab)
                    .filter(|r| r.file_id == fid && r.file.hold_id_or(fid) == sid)
                    .map(|r| rt_instance(r).to_string());
                out.push(EndedInc { tab, fid, inst: live.unwrap_or(f.inst) });
            }
        }
        out
    }

    /// Remote incarnation `sid` was ended (its kill acknowledged): if it was
    /// one of ours (the live incarnation of a terminal's own checkpoint, or
    /// of a typed session's), it is gone now — the next launch starts a new
    /// incarnation.
    ///
    /// R12 (B1-4, Astra 6): each checkpoint file is changed only as THAT
    /// incarnation's record, never over a successor's:
    ///  - a runtime owns the file: the change goes into the runtime (its
    ///    record is the authority) only when it runs that incarnation
    ///    (`remote_end_hits`), saved in sequence with its other saves; a
    ///    successor's runtime (another remote id) is left exactly as it is,
    ///    and so is its file;
    ///  - no runtime owns it: the file is re-read and compared (the remote
    ///    id, still a target, the instance seen) and rewritten under its own
    ///    per-file commit guard, with a save sequence taken BEFORE the
    ///    judgement (in the persist hold that saw no owner) — a successor
    ///    that installs after it saves with a newer sequence and wins.
    ///
    /// R11 loaded the file, cleared it and saved the stale copy with a NEW
    /// sequence: a successor that saved between the load and the save lost
    /// its checkpoint for good.
    ///
    /// R13 (B4, Astra 6): `ended` (from `remote_end_identities`, taken
    /// before the kill) carries the holder INSTANCE each record ran, through
    /// BOTH branches: the live runtime is ended only while it still runs
    /// that instance, the file only while it still names it. R12 compared
    /// the remote id alone on the live branch (and on disk the instance
    /// read after the kill): a replacement holder under the same id lost its
    /// checkpoint and was treated as deliberately ended.
    pub(super) fn persist_remote_ended(&self, sid: Uuid, ended: &[EndedInc]) {
        for EndedInc { tab, fid, inst } in ended.iter().cloned() {
            let seen_inst = inst;
            #[cfg(test)]
            super::testpoint::hit_for("remote-end-loaded", fid);
            let (job, seq) = {
                let mut map = self.persist.lock();
                match map.get_mut(&tab).filter(|r| r.file_id == fid) {
                    Some(rt) if remote_end_hits(rt, fid, sid, &seen_inst) => {
                        rt.file.session_live = false;
                        rt.file.pending = false;
                        rt.file.mark = None;
                        rt.file.mark_off = None;
                        rt.file.inst.clear();
                        rt.hexit = Some(0);
                        // R15 (B3, Astra 7): no launch authorized on this
                        // record attaches or creates it from now on.
                        revoke_launches(fid);
                        (Some(SaveJob::of(tab, rt)), None)
                    }
                    // A successor's runtime: its record is its own.
                    Some(_) => (None, None),
                    None => (None, Some(next_save_seq())),
                }
            };
            if let Some(j) = job {
                let _ = self.persist_run(j);
            }
            let Some(seq) = seq else { continue };
            #[cfg(test)]
            super::testpoint::hit_for("remote-end-decided", fid);
            let res = PersistFile::update_ordered(fid, seq, |f| {
                if !(end_targets(f) && f.hold_id_or(fid) == sid && f.inst == seen_inst) {
                    return false;
                }
                f.session_live = false;
                f.pending = false;
                f.mark = None;
                f.mark_off = None;
                f.inst.clear();
                // R15 (B3, Astra 7): in the commit-guard hold of this write
                // (see `LAUNCH_REV`) — a plan that read the record before it
                // can no longer attach or create the ended session.
                revoke_launches(fid);
                true
            });
            if let Err(e) = res {
                log::warn!("terminal {tab}: the ended remote session {sid} could not be recorded in its checkpoint ({e})");
            }
        }
    }

    /// The 250ms tick: close re-delivery windows whose mark never came, and
    /// retry queued remote kills now and then.
    pub(super) fn pump_persist(&self) {
        // N2: each timeout is bound to the runtime it was found on — and
        // (R10) to the very WINDOW that timed out: by the time its release
        // runs, the same runtime may have moved on to another window (the
        // attach that ends the connect window opens the replay window),
        // which this timeout does not close.
        // R12 (CD-5): this lane's terminals only (`io_mine`); the shared
        // upkeep below on the dispatcher (`io_shared`).
        let stale: Vec<(Uuid, u64, Instant)> = self
            .persist
            .lock()
            .iter()
            .filter(|(id, _)| super::io_mine(**id))
            .filter_map(|(id, r)| r.replaying.filter(|t| t.elapsed() >= REPLAY_MAX).map(|t| (*id, r.epoch, t)))
            .collect();
        for (id, epoch, opened) in stale {
            self.persist_end_replay_window(id, epoch, "timeout", Some(HoldWindow::Replaying(opened)));
        }
        let slow: Vec<(Uuid, u64, Instant)> = self
            .persist
            .lock()
            .iter()
            .filter(|(id, _)| super::io_mine(**id))
            .filter_map(|(id, r)| r.connecting.filter(|t| t.elapsed() >= CONNECT_HOLD_MAX).map(|t| (*id, r.epoch, t)))
            .collect();
        for (id, epoch, opened) in slow {
            #[cfg(test)]
            super::testpoint::hit_for("connect-timeout-selected", id);
            // M1: nothing established the target: discarded, not typed.
            self.persist_release_window(id, epoch, "the connection took too long", false, Some(HoldWindow::Connecting(opened)));
        }
        // R10: each overdue upload is ended by its own token — never one
        // that replaced it meanwhile.
        let owned = self.test_upload_scope();
        let late: Vec<(Uuid, String)> = uploads()
            .iter()
            .filter(|(id, u)| super::io_mine(**id) && owned.as_ref().is_none_or(|o| o.contains(*id)) && u.started.elapsed() >= INBAND_MAX)
            .map(|(id, u)| (*id, u.tok.clone()))
            .collect();
        for (id, tok) in late {
            self.inband_finish(id, &tok, "the upload took too long", true, true);
        }
        if super::io_shared() {
            typed_promotion_expire();
            pending_kill_pump();
            PersistFile::delete_retry();
        }
    }
}

/// INVARIANT 3's power-cut rule: the checkpoint may only ever name a mark
/// whose bytes the journal has fsynced past (`durable_upto`). A mark beyond
/// it waits for the next sync — after a power cut the journal is cut back
/// to the checkpoint and the holder re-sends everything after it, so a
/// checkpoint ahead of the disk would be a gap.
fn checkpoint_candidate(last: Option<&MarkRec>, durable_upto: u64, current: Option<u64>) -> Option<MarkRec> {
    last.filter(|m| m.off <= durable_upto && current != Some(m.m)).cloned()
}

// ─────────────────────────── Phase 2: typed ssh ───────────────────────────

/// Per-host answer to "keep typed ssh sessions on this host running while
/// the PC is off?" — asked once per host, OFF until the user accepts
/// (promotion replaces the remote login shell with the attach client: a
/// visible behaviour change).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct ConsentStore {
    hosts: HashMap<String, bool>,
}

static CONSENT: Mutex<Option<ConsentStore>> = Mutex::new(None);

fn consent_path() -> std::path::PathBuf {
    crate::state::data_dir().join("holder-consent.json")
}

/// R11 (Astra lock row): the consent verdict from MEMORY only — never a
/// disk read, never a wait on a disk write (callers hold a terminal's
/// writer). Not loaded yet: unknown (None — fail closed); `consent_get`
/// loads it, with no writer held.
pub(crate) fn consent_cached(key: &str) -> Option<bool> {
    CONSENT.lock().as_ref().and_then(|c| c.hosts.get(key).copied())
}

/// R11: orders the consent store's disk writes (each writes the snapshot
/// taken under it, so the last write carries the newest store).
///
/// R12 (Astra lock table, documentation corrected): the order is
/// `CONSENT_SAVE → CONSENT` — a save changes the store under `CONSENT`
/// alone (released), then takes `CONSENT_SAVE` and, inside it, `CONSENT`
/// briefly for the snapshot it writes; `CONSENT` is released BEFORE the
/// disk write, which runs under `CONSENT_SAVE` alone. Nothing else is ever acquired under either, and
/// `CONSENT` is never held while `CONSENT_SAVE` is taken (R11 said "never
/// held with `CONSENT`", which the save itself contradicted). So a reader
/// of `CONSENT` (`consent_cached`, under a terminal's writer) never waits on
/// a disk write.
static CONSENT_SAVE: Mutex<()> = Mutex::new(());

pub(crate) fn consent_get(key: &str) -> Option<bool> {
    if CONSENT.lock().is_none() {
        // R11: the cold load reads the disk with NO lock held (a
        // writer-time `consent_cached` never waits on it); the first load
        // to finish wins, a later one is dropped.
        let loaded: ConsentStore = std::fs::read(consent_path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        CONSENT.lock().get_or_insert(loaded);
    }
    consent_cached(key)
}

pub(crate) fn consent_set(key: &str, allow: bool) {
    let _ = consent_get(key);
    {
        let mut g = CONSENT.lock();
        let c = g.get_or_insert_with(ConsentStore::default);
        c.hosts.insert(key.to_string(), allow);
    }
    // R11 (Astra lock row): the verdict is in memory NOW; the disk write
    // runs without `CONSENT` held (a writer-time check never waits on it).
    let _save = CONSENT_SAVE.lock();
    #[cfg(test)]
    super::testpoint::hit_for("consent-saving", consent_tp(key));
    let data = CONSENT.lock().as_ref().and_then(|c| serde_json::to_vec(c).ok());
    if let Some(data) = data {
        if let Err(e) = super::privfile::write_durable(&consent_path(), &data, false) {
            log::warn!("persistence consent not saved: {e}");
        }
    }
}

/// TEST ONLY: the testpoint id of consent key `key`'s save.
#[cfg(test)]
pub(super) fn consent_tp(key: &str) -> Uuid {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    Uuid::from_u128(h.finish() as u128)
}

/// The typed session's id: stable per (terminal, host), so a reconnect of
/// the same episode reattaches the same session.
pub(crate) fn typed_session_id(terminal: Uuid, host_key: &str) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(terminal.as_bytes());
    h.update(host_key.as_bytes());
    let d = h.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    b[6] = (b[6] & 0x0f) | 0x50; // version nibble (name-based)
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    Uuid::from_bytes(b)
}

/// INVARIANT 3 through ConPTY: a checkpoint must be a mark at which the
/// local screen provably equals the holder's — a quiet one.
fn accept_as_checkpoint(m: &verbs::MarkInfo) -> bool {
    m.idle
}

fn record_delivery(key: &str, res: Result<HolderBin, DeliverErr>) {
    let now = now_ms();
    host_put(key, |e| match res {
        Ok(b) => {
            e.arch = b.arch.into();
            e.sha = b.sha.into();
            e.ok_ms = now;
            e.fail.clear();
            e.sticky = false;
            e.no_key_auth = false;
        }
        Err(err) => {
            e.fail = err.text().to_string();
            e.fail_ms = now;
            e.sticky = matches!(err, DeliverErr::Sticky(_) | DeliverErr::NoKeyAuth(_));
            e.no_key_auth = matches!(err, DeliverErr::NoKeyAuth(_));
        }
    });
}

/// True when `bytes` carry an Enter key-DOWN in win32-input-mode encoding
/// (`ESC [ Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`, Vk 13, Kd 1) — how a ConPTY tab
/// in that mode receives Enter, where no bare `\r` ever arrives.
pub(crate) fn win32_enter_down(bytes: &[u8]) -> bool {
    let mut rest = bytes;
    while let Some(at) = rest.windows(2).position(|w| w == b"\x1b[") {
        let body = &rest[at + 2..];
        let Some(end) = body.iter().position(|b| !(b.is_ascii_digit() || *b == b';')) else { return false };
        if body[end] == b'_' {
            let fields: Vec<&[u8]> = body[..end].split(|b| *b == b';').collect();
            if fields.first() == Some(&&b"13"[..]) && fields.get(3) == Some(&&b"1"[..]) {
                return true;
            }
        }
        rest = &body[end..];
    }
    false
}

/// A typed-ssh episode, captured when its promotion starts: everything a
/// late step re-checks before typing anything.
#[derive(Debug, Clone)]
struct Episode {
    id: Uuid,
    gen: u64,
    depth: usize,
    token: String,
    opener: String,
    program: String,
    args: Vec<String>,
    key: String,
    login_root: bool,
}

/// Is the shell a late payload was made for still the one in front (pure)?
/// `nested` = the hook tokens by depth now, `open_cmd` = the command whose
/// block is open, `opener` = the episode's opener.
pub(crate) fn episode_verdict(depth: usize, token: &str, nested: &[String], open_cmd: Option<&str>, opener: &str) -> Result<(), String> {
    if nested.len() != depth {
        return Err(format!("now {} shell(s) deep, not {depth}", nested.len()));
    }
    if depth == 0 || nested.get(depth - 1).map(String::as_str) != Some(token) {
        return Err("a different shell".into());
    }
    // A block opened INSIDE the episode (claude, psql, a build) is running
    // there: its prompt-shaped row is not a shell prompt. Pulse's OWN
    // injected reader (an in-band step reporting back from inside it) is
    // no user program: the next payload waits for its prompt anyway.
    if let Some(cmd) = open_cmd {
        if cmd.trim() != opener.trim() && !bootstrap::is_nested_reader(cmd) {
            return Err(format!("`{}` is running", cmd.chars().take(40).collect::<String>()));
        }
    }
    Ok(())
}

/// Per-terminal flags of the typed lane (small, process-lifetime maps).
static PROMO_PENDING: Mutex<Option<HashMap<Uuid, Instant>>> = Mutex::new(None);
/// R12 (B1-6): the typed runtime (epoch) whose promotion payload is armed,
/// per terminal (see `persist_payload_stopped`). A leaf.
static PROMO_ARMED: Mutex<Option<HashMap<Uuid, u64>>> = Mutex::new(None);
static CRED_STANDDOWN: Mutex<Option<HashSet<Uuid>>> = Mutex::new(None);
static HOOKED_BASH: Mutex<Option<HashMap<Uuid, String>>> = Mutex::new(None);

fn typed_promotion_begin(id: Uuid) {
    PROMO_PENDING.lock().get_or_insert_with(HashMap::new).insert(id, Instant::now());
}
fn typed_promotion_done(id: Uuid) {
    if let Some(m) = PROMO_PENDING.lock().as_mut() {
        m.remove(&id);
    }
}
fn typed_promotion_is_pending(id: Uuid) -> bool {
    PROMO_PENDING.lock().as_ref().is_some_and(|m| m.contains_key(&id))
}
/// A promotion that never resolved (no answer from the host) stops
/// holding the chain re-establish back.
fn typed_promotion_expire() {
    if let Some(m) = PROMO_PENDING.lock().as_mut() {
        m.retain(|_, t| t.elapsed() < INBAND_MAX + Duration::from_secs(60));
    }
}
/// A tab's pending persistence question: the transport it is about (the
/// full `host_key` — program and every connection option, so `-p 2222`
/// and `-p 2223` to one destination are two questions), the destination
/// it names, its nonce (shown in the status; a GUI answer must carry it),
/// and whether it is still FRESH (asked about an unhooked login shell,
/// nothing submitted since: an "Allow" may hook that shell).
#[derive(Debug, Clone)]
pub(crate) struct Asked {
    pub nonce: u64,
    pub key: String,
    pub host: String,
    pub window: bool,
    /// G12: the episode the question was asked about, captured then (None
    /// when its shell was not identified yet). An Allow promotes exactly
    /// THIS episode — never one re-discovered later.
    ep: Option<Episode>,
    /// J10: the shell the question was asked in front of — the spawn and the
    /// depth-1 token — captured even before that shell was identified. An
    /// Allow acts on THAT shell only (hooking it first included).
    shell: Option<(u64, String)>,
}

static ASKED: Mutex<Option<HashMap<Uuid, Asked>>> = Mutex::new(None);

/// Host keys whose orphans were looked for in this run (E3).
static ORPHAN_SCANNED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// E2/E3: a copy of each incarnation's secret, kept apart from its
/// checkpoint — so a session whose checkpoint was lost can still be
/// attached from this PC (the holder never hands its secret out: any
/// same-user process could take a root shell over otherwise). In the
/// user-private data dir, like the checkpoints. Entries go when the host
/// no longer lists the session, or after a year.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct VaultEntry {
    secret: String,
    key: String,
    at_ms: u64,
}
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Vault {
    sessions: HashMap<Uuid, VaultEntry>,
    /// Orphans already surfaced once (E3).
    noted: Vec<Uuid>,
}
static VAULT: Mutex<Option<Vault>> = Mutex::new(None);
/// A kept secret younger than this is never pruned (its launch may still be
/// creating the session the listing has not seen yet).
const VAULT_GRACE_MS: u64 = 10 * 60 * 1000;

fn vault_path() -> std::path::PathBuf {
    crate::state::data_dir().join("holder-secrets.json")
}

/// `f` on the vault (loaded on first use); `save` writes it back. A leaf
/// lock (like HOSTS / CONSENT): nothing is acquired under it.
fn vault_with<R>(save: bool, f: impl FnOnce(&mut Vault) -> R) -> R {
    let mut g = VAULT.lock();
    let v = g.get_or_insert_with(|| {
        std::fs::read(vault_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    });
    let r = f(v);
    if save {
        if let Ok(data) = serde_json::to_vec(&*v) {
            // Secrets: owner-only (an explicit protected DACL, whatever the
            // data dir grants) and durable (a power cut never empties it).
            if let Err(e) = super::privfile::write_durable(&vault_path(), &data, true) {
                log::warn!("kept holder secrets not saved: {e}");
            }
        }
    }
    r
}

pub(crate) fn vault_put(hold: Uuid, secret: &str, key: &str) {
    if secret.is_empty() {
        return;
    }
    vault_with(true, |v| {
        v.sessions.insert(hold, VaultEntry { secret: secret.to_string(), key: key.to_string(), at_ms: now_ms() });
    });
}

/// The kept secret of session `hold`, only for the transport that made it.
pub(crate) fn vault_secret(hold: Uuid, key: &str) -> Option<String> {
    vault_with(false, |v| v.sessions.get(&hold).filter(|e| e.key == key).map(|e| e.secret.clone()))
}

/// Which kept secrets an AUTHORITATIVE listing of `key`'s host lets go
/// (pure, G9): only of that host, not listed, not young (a launch may be
/// creating it right now), not named by a local checkpoint. Never by age.
pub(crate) fn vault_keeps(id: &Uuid, e_key: &str, at_ms: u64, key: &str, listed: &HashSet<Uuid>, named: &HashSet<Uuid>, now: u64) -> bool {
    e_key != key || listed.contains(id) || named.contains(id) || now.saturating_sub(at_ms) < VAULT_GRACE_MS
}

/// J11: the kept secrets after a listing of `key`'s host (`lines` as the
/// holder printed them, `list` their classification). An incomplete
/// enumeration proves nothing about absence: nothing is pruned (false).
pub(crate) fn vault_after_listing(
    key: &str,
    lines: &[String],
    list: &[crate::protocol::CtlRemoteSession],
    named: &HashSet<Uuid>,
    now: u64,
) -> bool {
    if !listing_complete(lines) {
        return false;
    }
    let listed: HashSet<Uuid> = list.iter().filter_map(|s| Uuid::parse_str(&s.session).ok()).collect();
    vault_prune(key, &listed, named, now);
    true
}

fn vault_prune(key: &str, listed: &HashSet<Uuid>, named: &HashSet<Uuid>, now: u64) {
    vault_with(true, |v| {
        v.sessions.retain(|id, e| vault_keeps(id, &e.key, e.at_ms, key, listed, named, now));
        let live: HashSet<Uuid> = v.sessions.keys().copied().collect();
        v.noted.retain(|id| live.contains(id));
    });
}

/// Record `ids` as surfaced; how many were not before.
fn vault_note(ids: impl Iterator<Item = Uuid>) -> u32 {
    vault_with(true, |v| {
        let mut fresh = 0;
        for id in ids {
            if !v.noted.contains(&id) {
                v.noted.push(id);
                fresh += 1;
            }
        }
        fresh
    })
}

fn asked_get(id: Uuid) -> Option<Asked> {
    ASKED.lock().as_ref().and_then(|m| m.get(&id).cloned())
}
fn asked_all() -> Vec<(Uuid, Asked)> {
    ASKED.lock().as_ref().map(|m| m.iter().map(|(k, v)| (*k, v.clone())).collect()).unwrap_or_default()
}
fn ask_window_close(id: Uuid) {
    if let Some(a) = ASKED.lock().as_mut().and_then(|m| m.get_mut(&id)) {
        a.window = false;
    }
}
/// A fresh, unguessable, non-zero question nonce.
fn new_nonce() -> u64 {
    let s = new_secret();
    u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]).max(1)
}

impl Core {
    /// Ask the once-per-transport question in terminal `id`.
    pub(super) fn persist_ask(&self, id: Uuid, host: &str, key: &str, window: bool) {
        self.persist_ask_about(id, host, key, window, None);
    }

    /// `persist_ask` about a captured episode (its shell identified).
    fn persist_ask_about(&self, id: Uuid, host: &str, key: &str, window: bool, ep: Option<Episode>) {
        if !typed_lane_on(id) {
            return; // R13: no question while the lane is off
        }
        let nonce = new_nonce();
        // One lock at a time: the spawn, then its depth-1 shell's token.
        let gen = self.sessions.lock().get(&id).map(|s| s.gen);
        let token = self.blocks.lock().get(&id).and_then(|s| {
            let (_, nested) = s.tokens();
            (nested.len() == 1).then(|| nested[0].clone())
        });
        let shell = gen.zip(token);
        ASKED.lock().get_or_insert_with(HashMap::new).insert(
            id,
            Asked { nonce, key: key.to_string(), host: host.to_string(), window, ep, shell },
        );
        let host = host.to_string();
        self.persist_status(id, |s| {
            s.ask_host = host;
            s.ask_nonce = nonce;
        });
    }

    /// Withdraw terminal `id`'s question (answered, torn down, or no longer
    /// about the ssh in front): no answer can land on it any more.
    pub(super) fn persist_ask_forget(&self, id: Uuid) {
        let had = ASKED.lock().as_mut().and_then(|m| m.remove(&id)).is_some();
        let shown = self.state.lock().terminal(id).and_then(|t| t.persist.as_ref()).is_some_and(|p| !p.ask_host.is_empty() || p.ask_nonce != 0);
        if had || shown {
            self.persist_status(id, |s| {
                s.ask_host.clear();
                s.ask_nonce = 0;
            });
        }
    }
}

/// Does a persistence answer apply (pure)? `asked` = the tab's pending
/// question, `shown` = the nonce its status shows, `nonce` = the one the
/// answer carries (None: a `pulse-ctl` answer, about the question pending
/// now), `host` = the destination the answer names, `current` = the
/// transport of the tab's ssh in front now. Ok(fresh window).
pub(crate) fn consent_answer_verdict(
    asked: Option<&Asked>,
    shown: u64,
    nonce: Option<u64>,
    host: Option<&str>,
    current: Option<&str>,
) -> Result<bool, String> {
    let Some(a) = asked else { return Err("this tab is not asking".into()) };
    if shown != a.nonce {
        return Err("the question was withdrawn".into());
    }
    if nonce.is_some_and(|n| n != a.nonce) {
        return Err("the answer is to an earlier question".into());
    }
    if let Some(h) = host.filter(|h| *h != a.host) {
        return Err(format!("the answer is about {h}, but the question is about {}", a.host));
    }
    if current != Some(a.key.as_str()) {
        return Err(format!("the question was about the ssh to {}, which is not the one in front now", a.host));
    }
    Ok(a.window)
}

/// What an "Allow" does to the episode in front (pure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConsentAct {
    /// Its shell reported its hooks as bash: promote it now.
    Promote,
    /// Unidentified, but the question is fresh (the login shell is still
    /// in front): hook it first; its init decides.
    HookFirst,
    /// Record the consent only: nothing is typed into a shell Pulse cannot
    /// identify (it may be a root shell, psql, claude by now).
    RecordOnly,
}

pub(crate) fn late_consent_action(hooked_bash: bool, fresh_question: bool, injection_armed: bool) -> ConsentAct {
    if hooked_bash {
        ConsentAct::Promote
    } else if fresh_question && !injection_armed {
        ConsentAct::HookFirst
    } else {
        ConsentAct::RecordOnly
    }
}

fn cred_standdown_set(id: Uuid) {
    CRED_STANDDOWN.lock().get_or_insert_with(HashSet::new).insert(id);
}
fn cred_standdown_clear(id: Uuid) {
    if let Some(s) = CRED_STANDDOWN.lock().as_mut() {
        s.remove(&id);
    }
}
fn cred_standdown_is_set(id: Uuid) -> bool {
    CRED_STANDDOWN.lock().as_ref().is_some_and(|s| s.contains(&id))
}
fn hooked_bash_set(id: Uuid, token: &str) {
    HOOKED_BASH.lock().get_or_insert_with(HashMap::new).insert(id, token.to_string());
}
fn hooked_bash_is(id: Uuid, token: &str) -> bool {
    HOOKED_BASH.lock().as_ref().is_some_and(|m| m.get(&id).is_some_and(|t| t == token))
}
fn hooked_bash_clear(id: Uuid) {
    if let Some(m) = HOOKED_BASH.lock().as_mut() {
        m.remove(&id);
    }
    // The episode is over: so is its fallback shell.
    if let Some(m) = TYPED_FELLBACK.lock().as_mut() {
        m.remove(&id);
    }
}

/// R10: per terminal, the token of the shell a typed promotion FELL BACK to
/// (the plain shell the attach client exec'd with the promotion's rc): it
/// is never promoted again in its episode.
static TYPED_FELLBACK: Mutex<Option<HashMap<Uuid, String>>> = Mutex::new(None);

fn typed_fellback_set(id: Uuid, token: &str) {
    TYPED_FELLBACK.lock().get_or_insert_with(HashMap::new).insert(id, token.to_string());
}

fn typed_fellback_is(id: Uuid, token: &str) -> bool {
    TYPED_FELLBACK.lock().as_ref().is_some_and(|m| m.get(&id).is_some_and(|t| t == token))
}

/// The hook tokens of the promoted shell and everything nested in it, as
/// checkpointed (index 0 = the promoted shell at `depth`): the whole
/// subtree, or the creation token alone when no checkpoint recorded more.
fn typed_subtree(file: &PersistFile, depth: usize) -> Vec<String> {
    let saved: Vec<String> = file.nested_tokens.iter().skip(depth - 1).cloned().collect();
    if saved.first().is_some_and(|t| *t == file.typed_token) || (file.typed_token.is_empty() && !saved.is_empty()) {
        return saved;
    }
    if file.typed_token.is_empty() {
        Vec::new()
    } else {
        vec![file.typed_token.clone()]
    }
}

/// Re-arms of a typed episode's hook injection after a password prompt.
const TYPED_REARMS: u32 = 3;
static REARMS: Mutex<Option<HashMap<Uuid, u32>>> = Mutex::new(None);

/// Count one re-arm for `id`'s live episode: false once the budget is spent.
fn typed_rearm_take(id: Uuid) -> bool {
    let mut g = REARMS.lock();
    let n = g.get_or_insert_with(HashMap::new).entry(id).or_insert(0);
    *n += 1;
    *n <= TYPED_REARMS
}

/// The episode ended: its re-arm budget goes with it.
fn typed_rearm_reset(id: Uuid) {
    if let Some(m) = REARMS.lock().as_mut() {
        m.remove(&id);
    }
}

// ──────────────── Phase 5: the pipe lane ────────────────

/// After a failed pipe handshake a host rides the tty lane this long.
const PIPE_RETRY: u64 = 6 * 3600 * 1000;

thread_local! {
    /// Set on the worker threads that run launches (`probe_aware_launch`):
    /// only there may a spawn wait on a pipe handshake.
    static PIPE_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with pipe-lane handshakes allowed on this thread.
pub(super) fn with_pipe_lane<R>(f: impl FnOnce() -> R) -> R {
    PIPE_HERE.with(|c| c.set(true));
    let r = f();
    PIPE_HERE.with(|c| c.set(false));
    r
}

/// The pipe lane is opt-in (`PULSE_PIPE_LANE=1` in the daemon's
/// environment): the tty lane already meets every invariant, and switching
/// the transport of every persistent terminal is a call for its reviewers.
pub(super) fn pipe_lane_enabled() -> bool {
    std::env::var("PULSE_PIPE_LANE").is_ok_and(|v| v == "1")
}

// ──────────────── the typed lane's gate (R13, experimental) ────────────────

/// The environment variable that opts the daemon into the EXPERIMENTAL
/// typed-ssh persistence lane (an `ssh host` typed inside a pwsh, cmd or
/// WSL tab promoted into a session holder).
///
/// R13 (the user's decision, 2026-12-02): the lane ships OFF. A credential
/// typed into a shared PTY can never be bound to its reader (the typed ssh
/// can exit between Pulse's check and its write — Astra R12-1), so unless
/// the daemon runs with `PULSE_TYPED_LANE=1` a typed ssh behaves exactly
/// as in v0.1.22: a plain ssh, with nested-hook injection only. Nothing is
/// promoted, no question is asked, nothing is uploaded, no `hauth` of a
/// typed runtime is answered, and no typed session is listed or adopted.
/// Persistence for Pulse ssh terminals (their own `ssh.exe`) is unaffected.
pub(crate) const TYPED_LANE_ENV: &str = "PULSE_TYPED_LANE";

/// The opt-in verdict for a raw value of `PULSE_TYPED_LANE` (pure): only
/// exactly `1` turns the lane on — unset, empty, `0`, `true`, ` 1` are off.
pub(crate) fn typed_lane_flag(raw: Option<&str>) -> bool {
    raw == Some("1")
}

/// TEST ONLY: the raw `PULSE_TYPED_LANE` value terminal `id`'s checks see
/// (`None` = unset). The environment is process-wide and tests run in
/// parallel threads, so the switch is per terminal; a terminal with no
/// entry sees the flag SET — the experimental lane's own tests keep running
/// against it (they must not rot), and the gate's tests unset it.
#[cfg(test)]
pub(super) static TEST_TYPED_LANE_ENV: Mutex<Option<HashMap<Uuid, Option<String>>>> = Mutex::new(None);

/// TEST ONLY: terminal `id` sees `PULSE_TYPED_LANE` as `raw` (None: unset).
#[cfg(test)]
pub(super) fn test_typed_lane_env(id: Uuid, raw: Option<&str>) {
    TEST_TYPED_LANE_ENV.lock().get_or_insert_with(HashMap::new).insert(id, raw.map(str::to_string));
}

fn typed_lane_raw(_id: Uuid) -> Option<String> {
    #[cfg(test)]
    {
        if let Some(v) = TEST_TYPED_LANE_ENV.lock().as_ref().and_then(|m| m.get(&_id)) {
            return v.clone();
        }
        Some("1".into())
    }
    #[cfg(not(test))]
    std::env::var(TYPED_LANE_ENV).ok()
}

/// THE predicate of the typed lane: may terminal `id` do anything of the
/// typed-ssh persistence lane? Every entry point checks it — the consent
/// question and its answer, the promotion (and its delivery, kill phase
/// and re-arm), the in-band upload, every late payload's guard (armed and
/// at writer time), the `hauth` answer for a typed runtime, and the typed
/// session list / orphan surface. Cheap (one env read); no lock is held.
pub(crate) fn typed_lane_on(id: Uuid) -> bool {
    typed_lane_flag(typed_lane_raw(id).as_deref())
}

/// Why a typed-lane request is refused while the lane is off.
pub(crate) const TYPED_LANE_OFF: &str =
    "typed-ssh persistence is off (experimental: set PULSE_TYPED_LANE=1 for the daemon to opt in)";

impl Core {
    /// Would a launch of `id` try the pipe lane (so it must be worker-routed)?
    ///
    /// R11 (B1-7): the terminal's metadata is COPIED under `state`, and the
    /// host store (which may read its file, or wait behind a durable write
    /// of it) is consulted after `state` is released — R10 held the global
    /// `state` lock across that lookup on a connection thread.
    pub(super) fn pipe_lane_wanted(&self, id: Uuid) -> bool {
        pipe_lane_enabled() && self.pipe_lane_host_due(id)
    }

    /// `pipe_lane_wanted` past its switch: eligible, and the host's record
    /// allows the lane.
    fn pipe_lane_host_due(&self, id: Uuid) -> bool {
        let meta = self.state.lock().terminal(id).filter(|m| Self::persist_eligible(m)).cloned();
        meta.is_some_and(|m| pipe_host_ok(&m))
    }

    /// In `session::spawn`: try the pipe lane for this held spawn now?
    pub(super) fn pipe_lane_due(&self, meta: &TerminalMeta) -> bool {
        pipe_lane_enabled() && PIPE_HERE.with(|c| c.get()) && pipe_host_ok(meta)
    }

    /// The remote command (a sandbox-only knob forces a handshake failure,
    /// to prove the fallback).
    pub(super) fn pipe_lane_command(&self, body: String) -> String {
        if crate::state::data_dir_overridden() && std::env::var("PULSE_PIPE_FORCE_FAIL").is_ok_and(|v| v == "1") {
            return "echo forced-pipe-failure".into();
        }
        body
    }

    /// Connect the pipe lane, or say why not (None = the tty lane, now).
    pub(super) fn pipe_lane_connect(
        &self,
        id: Uuid,
        program: &str,
        args: &[String],
        held: Option<&bootstrap::HeldSpawn>,
        size: portable_pty::PtySize,
    ) -> Option<super::pipelane::PipeConn> {
        held?;
        // R15 (B3, Astra 7): never a HELLO (the secret) for a launch whose
        // authorization an End, Kill or Delete revoked — the tty lane's
        // credential read is then refused too.
        //
        // R16 (B3, Astra 4): the OPERATION's identity — the runtime (epoch)
        // whose secret this HELLO carries — is captured with it and carried
        // through the (blocking) connect to its completion: every outcome
        // below applies to exactly that runtime, never to whatever runtime
        // the terminal id names by then (a relaunch, or a revoked launch's
        // successor). R15 updated the runtime by terminal id.
        let (secret, htok, epoch) = self
            .persist
            .lock()
            .get(&id)
            .filter(|r| r.launch_auth.is_none_or(|a| a.valid()))
            .map(|r| (r.secret, r.htok.clone(), r.epoch))?;
        #[cfg(test)]
        super::testpoint::hit_for("pipe-hello-captured", id);
        let hello = pulse_hold::wire::pipe::PipeHello {
            secret: pulse_hold::hex(&secret),
            cols: size.cols,
            rows: size.rows,
            term: "xterm-256color".into(),
            htok,
        };
        let key = self.state.lock().terminal(id).map(|m| host_key(&m.program, &m.args))?;
        match super::pipelane::connect(program, args, &hello, size, super::pipelane::HANDSHAKE) {
            Ok(pc) => {
                log::info!("terminal {id}: connected over the pipe lane (ssh -T, no ConPTY)");
                if let Some(rt) = self.persist.lock().get_mut(&id).filter(|r| r.epoch == epoch) {
                    // No tty, so no `hauth` to answer: the secret rode HELLO.
                    rt.auth = AuthState::Answered;
                }
                Some(pc)
            }
            Err(super::pipelane::PipeFail::Fallback { why, hello_sent }) => {
                log::info!("terminal {id}: pipe lane unavailable ({why}) — using the tty lane");
                host_put(&key, |e| e.pipe_fail_ms = now_ms());
                if hello_sent {
                    // The holder had the HELLO: it may have started a NEW
                    // session for it (the old one was gone) before the lane
                    // broke. The tty attach then finds that session, not the
                    // checkpointed one — and it runs this launch's rc and
                    // token, so its staged rotation must be committed:
                    // nothing here is a reattach the launch can count on.
                    if let Some(rt) = self.persist.lock().get_mut(&id).filter(|r| r.epoch == epoch) {
                        rt.expect_reattach = false;
                    }
                }
                None
            }
            Err(super::pipelane::PipeFail::Ended { code }) => {
                // The session ENDED as the pipe connected: honored. The tty
                // lane would have created a fresh shell in its place.
                log::info!("terminal {id}: the remote session ended (exit {code}) as the pipe lane connected — no reconnect");
                self.mark_expected_exit(id);
                let mut deferred: Option<SaveJob> = None;
                {
                    let mut map = self.persist.lock();
                    if let Some(rt) = map.get_mut(&id).filter(|r| r.epoch == epoch) {
                        rt.hexit = Some(code);
                        rt.file.session_live = false;
                        rt.file.pending = false;
                        rt.file.mark = None;
                        rt.file.mark_off = None;
                        rt.file.inst.clear();
                        deferred = Some(SaveJob::of(id, rt));
                    }
                }
                if let Some(j) = deferred {
                    let _ = self.persist_run(j);
                }
                self.persist_status_for(id, epoch, |s| {
                    s.held = false;
                    set_note(s, String::new());
                });
                Some(super::pipelane::finished(code.max(0) as u32, size))
            }
            Err(super::pipelane::PipeFail::Kicked { by }) => {
                // Taken over before this client attached: "elsewhere" — not
                // a transport failure, and never taken back by the tty lane.
                let by = if by.is_empty() { "another device".to_string() } else { by };
                log::info!("terminal {id}: the remote session was taken over by {by} as the pipe lane connected — not reconnecting");
                self.mark_expected_exit(id);
                if let Some(rt) = self.persist.lock().get_mut(&id).filter(|r| r.epoch == epoch) {
                    rt.kicked = Some(by.clone());
                }
                self.persist_status_for(id, epoch, |s| {
                    s.held = false;
                    s.elsewhere = true;
                    s.retry = true;
                    set_note(s, format!("attached elsewhere ({by}) — Retry reattaches here"));
                });
                Some(super::pipelane::finished(4, size))
            }
        }
    }
}

/// The host has the current holder (key auth proven by the side lane) and
/// no recent pipe failure.
fn pipe_host_ok(meta: &TerminalMeta) -> bool {
    #[cfg(test)]
    super::testpoint::hit_for("pipe-host-lookup", meta.id);
    let Some(e) = host_get(&host_key(&meta.program, &meta.args)) else { return false };
    let delivered = bin_for_machine(&e.arch).is_some_and(|b| b.sha == e.sha && e.ok_ms > 0);
    delivered && (e.pipe_fail_ms == 0 || now_ms().saturating_sub(e.pipe_fail_ms) >= PIPE_RETRY)
}

// ──────────────── Phase 2: in-band upload (no key auth) ────────────────

/// One upload in flight per terminal: the platform question, then the
/// stream, under a per-upload token (printed holder verbs from anything
/// else are inert). Every write it causes is made under the terminal's
/// writer lock AFTER checking, under that same lock, that this very upload
/// (`tok`) still owns the remote tty.
struct Upload {
    tok: String,
    ep: Episode,
    phase: UpPhase,
    /// Input typed while the stream owns the tty (delivered after — or,
    /// when the remote shell is gone, never: it was meant for it).
    held: Vec<u8>,
    started: Instant,
    /// Stream lines the host's reader has acknowledged consuming (it sends
    /// an `ack` note every `INBAND_ACK_EVERY` lines). The stream never runs
    /// more than `INBAND_WINDOW` lines ahead of it: should the ssh die, at
    /// most that much is still queued for the tty — and then reaches the
    /// LOCAL shell (as comment lines: nothing runs).
    acked: usize,
    /// Stream lines actually written — acknowledgements never count past it.
    sent: usize,
    /// The episode's transport as the upload found it: the Win32 ssh.exe
    /// processes below the tab's shell when it started, watched by handle.
    /// Liveness is judged against THESE only (a zero-timeout wait — never a
    /// snapshot under a lock); none found (a WSL tab, a wrapper or MSYS ssh)
    /// = no process evidence: the shell-token verdict alone decides whether
    /// a stream line is written, and held input is never released on it
    /// after a failure (J7).
    ssh_pids: Vec<Arc<super::procinfo::ProcWatch>>,
}

/// The host's reader acknowledges every this many stream lines.
pub(crate) const INBAND_ACK_EVERY: usize = 8;
/// Stream lines in flight beyond the last acknowledgement, at most.
pub(crate) const INBAND_WINDOW: usize = 32;

/// May stream line `next` be written, with `acked` lines acknowledged
/// (pure)?
pub(crate) fn inband_window_open(next: usize, acked: usize) -> bool {
    next < acked + INBAND_WINDOW
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpPhase {
    /// Waiting for `uname`/tools.
    Arch,
    /// The upload script is being typed; waiting for its `ready`.
    Ready(&'static str),
    /// The base64 stream is being written; waiting for `up`.
    Sending(&'static str),
}

/// R11 (Astra 6): which step of an upload an injection carries — the
/// phase that step answers (the platform probe answers `Arch`; the upload
/// script answers `Ready`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UpStep {
    Arch,
    Script,
}

/// R11 (Astra 6): is upload `tok` of terminal `id` still waiting for
/// `step`, of spawn `gen` (the step's guard; None: not judged here)? The
/// upload table is a leaf: callers may hold the injection map.
pub(super) fn inband_step_current(id: Uuid, tok: &str, step: UpStep, gen: Option<u64>) -> bool {
    uploads().get(&id).is_some_and(|u| {
        u.tok == tok
            && gen.is_none_or(|g| u.ep.gen == g)
            && matches!((step, u.phase), (UpStep::Arch, UpPhase::Arch) | (UpStep::Script, UpPhase::Ready(_)))
    })
}

static UPLOADS: Mutex<Option<HashMap<Uuid, Upload>>> = Mutex::new(None);

/// A lock on the upload table (lazily created).
struct UploadsGuard(parking_lot::MutexGuard<'static, Option<HashMap<Uuid, Upload>>>);

impl std::ops::Deref for UploadsGuard {
    type Target = HashMap<Uuid, Upload>;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("initialized by the constructor")
    }
}

impl std::ops::DerefMut for UploadsGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("initialized by the constructor")
    }
}

/// TEST ONLY: an attached held runtime for `id` (spawn `gen`).
/// TEST ONLY: where terminal `id`'s held spawn started in its journal.
#[cfg(test)]
pub(super) fn test_set_launch_off(core: &super::Core, id: Uuid, off: u64) {
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.launch_off = off;
    }
}

#[cfg(test)]
pub(super) fn test_install_held(core: &super::Core, id: Uuid, gen: u64) {
    let plan = PersistPlan {
        spawn: bootstrap::HeldSpawn { id, htok: "0123456789abcdef".into(), since: None, hashes: vec![], reap_days: 0 },
        secret: new_secret(),
        file: PersistFile::default(),
        program: "ssh".into(),
        args: vec!["u@h".into()],
        expect_reattach: false,
        staged: Staged::default(),
        rc_token: "0123456789abcdef".into(),
        reused_pending: false,
        attach_tokens: Vec::new(),
        auth: None,
    };
    let mut rt = PersistRt::from_plan(id, gen, plan, 0);
    rt.attached = Some(false);
    rt.inst = "i1".into();
    // As production installs it: inside the runtime ownership boundary.
    core.rt_install(id, rt, |_| true);
}

/// TEST ONLY: an in-band upload of spawn `gen` streaming for the depth-1
/// shell carrying `token`. Returns its upload token.
#[cfg(test)]
pub(super) fn test_start_upload(id: Uuid, gen: u64, token: &str) -> String {
    let tok = "fedcba9876543210".to_string();
    let ep = Episode {
        id,
        gen,
        depth: 1,
        token: token.into(),
        opener: "ssh u@h".into(),
        program: "ssh".into(),
        args: vec!["u@h".into()],
        key: host_key("ssh", &["u@h".to_string()]),
        login_root: false,
    };
    uploads().insert(id, Upload { tok: tok.clone(), ep, phase: UpPhase::Sending("x86_64"), held: Vec::new(), started: Instant::now(), acked: 0, sent: 0, ssh_pids: Vec::new() });
    tok
}

#[cfg(test)]
pub(super) fn test_end_upload(id: Uuid) {
    uploads().remove(&id);
}

/// TEST ONLY (R13 B2): terminal `id`'s upload started past `INBAND_MAX`
/// (the persist tick's overdue check ends it).
#[cfg(test)]
pub(super) fn test_upload_overdue(id: Uuid) {
    if let Some(u) = uploads().get_mut(&id) {
        u.started = Instant::now().checked_sub(INBAND_MAX + Duration::from_secs(1)).expect("an instant past the upload bound");
    }
}

/// TEST ONLY (R11): terminal `id`'s upload in flight as the step its
/// current phase waits for.
#[cfg(test)]
pub(super) fn test_upload_step(id: Uuid) -> Option<(String, UpStep)> {
    uploads().get(&id).map(|u| (u.tok.clone(), if matches!(u.phase, UpPhase::Arch) { UpStep::Arch } else { UpStep::Script }))
}

/// TEST ONLY: the token of terminal `id`'s upload in flight.
#[cfg(test)]
pub(super) fn test_upload_tok(id: Uuid) -> Option<String> {
    uploads().get(&id).map(|u| u.tok.clone())
}

/// TEST ONLY: the held runtime of terminal `id` is a typed episode's.
#[cfg(test)]
pub(super) fn test_make_typed(core: &super::Core, id: Uuid) {
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.typed = Some((1, host_key("ssh", &["u@h".to_string()])));
    }
}

/// TEST ONLY: edit the checkpoint terminal `id`'s held runtime carries.
#[cfg(test)]
pub(super) fn test_edit_file(core: &super::Core, id: Uuid, f: impl FnOnce(&mut PersistFile)) {
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        f(&mut rt.file);
    }
}

/// TEST ONLY: terminal `id` has a typed held runtime (a promotion armed).
#[cfg(test)]
pub(super) fn test_is_typed(core: &super::Core, id: Uuid) -> bool {
    core.persist.lock().get(&id).is_some_and(|r| r.typed.is_some())
}

/// TEST ONLY: where checkpoint `id` lives on disk.
#[cfg(test)]
pub(super) fn test_checkpoint_path(id: Uuid) -> std::path::PathBuf {
    file_path(id)
}

/// TEST ONLY: terminal `id`'s checkpoint as the runtime holds it.
#[cfg(test)]
pub(super) fn test_file(core: &super::Core, id: Uuid) -> PersistFile {
    core.persist.lock().get(&id).map(|r| r.file.clone()).unwrap_or_default()
}

/// M1: is `w` still the writer of terminal `id`'s session (the selected
/// one, not a replacement)?
fn writer_is(w: &std::sync::Arc<Mutex<Box<dyn std::io::Write + Send>>>, sessions: &HashMap<Uuid, super::session::Session>, id: Uuid) -> bool {
    sessions.get(&id).is_some_and(|s| std::sync::Arc::ptr_eq(&s.writer, w))
}

/// TEST ONLY: terminal `id`'s held runtime is replaying (its re-delivery
/// window opened `ago`), holding `held`.
#[cfg(test)]
pub(super) fn test_hold_replaying(core: &super::Core, id: Uuid, held: &[u8], ago: Duration) {
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.replaying = Some(Instant::now() - ago);
        rt.held = held.to_vec();
    }
}

/// TEST ONLY: terminal `id`'s runtime still holds input (connecting or
/// replaying).
#[cfg(test)]
pub(super) fn test_holding(core: &super::Core, id: Uuid) -> bool {
    core.persist.lock().get(&id).is_some_and(|r| r.connecting.is_some() || r.replaying.is_some())
}

/// TEST ONLY: what terminal `id`'s runtime holds.
#[cfg(test)]
pub(super) fn test_held(core: &super::Core, id: Uuid) -> Vec<u8> {
    core.persist.lock().get(&id).map(|r| r.held.clone()).unwrap_or_default()
}

/// TEST ONLY: terminal `id`'s runtime has answered its holder's auth.
#[cfg(test)]
pub(super) fn test_auth_answered(core: &super::Core, id: Uuid) -> bool {
    core.persist.lock().get(&id).is_some_and(|r| r.auth == AuthState::Answered)
}

/// TEST ONLY: terminal `id`'s current runtime epoch (0: none).
#[cfg(test)]
pub(super) fn test_epoch(core: &super::Core, id: Uuid) -> u64 {
    core.persist.lock().get(&id).map_or(0, |r| r.epoch)
}

/// TEST ONLY: held input a persist release discarded (terminal -> bytes).
#[cfg(test)]
pub(super) static TEST_RELEASE_DISCARDED: Mutex<Option<HashMap<Uuid, usize>>> = Mutex::new(None);

/// TEST ONLY (R11): whether a persist release's write of held input (and
/// its flush) succeeded (terminal -> outcome).
#[cfg(test)]
pub(super) static TEST_RELEASE_WRITTEN: Mutex<Option<HashMap<Uuid, bool>>> = Mutex::new(None);

/// TEST ONLY: terminal `id`'s held runtime is connecting, holding `held`.
#[cfg(test)]
pub(super) fn test_hold_connecting(core: &super::Core, id: Uuid, held: &[u8]) {
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.connecting = Some(Instant::now());
        rt.held = held.to_vec();
    }
}

/// TEST ONLY: terminal `id`'s held runtime has frozen its shells (a
/// retirement capture).
#[cfg(test)]
pub(super) fn test_frozen(core: &super::Core, id: Uuid) -> bool {
    core.persist.lock().get(&id).is_some_and(|r| r.held_shells.is_some())
}

/// TEST ONLY: terminal `id`'s held identity generation.
#[cfg(test)]
pub(super) fn test_shells_gen(core: &super::Core, id: Uuid) -> u64 {
    core.persist.lock().get(&id).map(|r| r.shells_gen).unwrap_or(0)
}

/// TEST ONLY: run once by the next consent answer, right before it claims
/// its question.
#[cfg(test)]
pub(super) static TEST_BEFORE_CLAIM: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

/// TEST ONLY: run once by the next certification, between its snapshot of
/// the held shells and its commit.
#[cfg(test)]
pub(super) static TEST_AFTER_SNAPSHOT: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

/// TEST ONLY: a quiet holder mark `m` at journal offset `off` is pending
/// certification for terminal `id`.
#[cfg(test)]
pub(super) fn test_set_mark(core: &super::Core, id: Uuid, m: u64, off: u64) {
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.last_mark = Some(MarkRec { inst: rt.inst.clone(), m, off, alt: false });
    }
}

/// TEST ONLY: terminal `id`'s held runtime was planned as a reattach (its
/// checkpoint said live — as an adopted orphan's does).
#[cfg(test)]
pub(super) fn test_expect_reattach(core: &super::Core, id: Uuid) {
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.expect_reattach = true;
    }
}

/// TEST ONLY: terminal `id`'s depth-1 shell carrying `token` is hooked bash.
#[cfg(test)]
pub(super) fn test_hooked_bash(id: Uuid, token: &str) {
    hooked_bash_set(id, token);
}

/// TEST ONLY: ask terminal `id`'s question about its depth-1 episode as it
/// is now.
#[cfg(test)]
pub(super) fn test_ask_about_episode(core: &super::Core, id: Uuid, host: &str, key: &str) {
    let ep = core.typed_episode(id, 1);
    assert!(ep.is_some(), "premise: an episode to ask about");
    core.persist_ask_about(id, host, key, false, ep);
}

/// TEST ONLY: what terminal `id`'s held runtime saw attach (Some(created)).
#[cfg(test)]
pub(super) fn test_attached(core: &super::Core, id: Uuid) -> Option<bool> {
    core.persist.lock().get(&id).and_then(|r| r.attached)
}

/// TEST ONLY: the holder token terminal `id`'s held runtime trusts.
#[cfg(test)]
pub(super) fn test_htok(core: &super::Core, id: Uuid) -> String {
    core.persist.lock().get(&id).map(|r| r.htok.clone()).unwrap_or_default()
}

/// TEST ONLY: the remote session terminal `id`'s held runtime attaches.
#[cfg(test)]
pub(super) fn test_hold_id(core: &super::Core, id: Uuid) -> Option<Uuid> {
    core.persist.lock().get(&id).and_then(|r| r.file.hold_id)
}

/// TEST ONLY (R15): a fresh daemon process — what this process owes
/// checkpoint `fid` in memory (`RETIRE_DUE`) is gone; only its disk is left.
#[cfg(test)]
pub(super) fn test_retire_due_forget(fid: Uuid) {
    if let Some(m) = RETIRE_DUE.lock().as_mut() {
        m.remove(&fid);
    }
}

/// TEST ONLY (R15): is checkpoint `fid`'s commit guard held right now?
#[cfg(test)]
pub(super) fn test_checkpoint_guard_held(fid: Uuid) -> bool {
    saved_entry(fid).try_lock().is_none()
}

/// TEST ONLY (R15 B6): terminal `id`'s runtime settled a CREATED session of
/// instance `inst` whose identity is still being restored, with the holder
/// mark `m` at journal offset `off` seen.
#[cfg(test)]
pub(super) fn test_created_restoring(core: &super::Core, id: Uuid, inst: &str, m: u64, off: u64) {
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.attached = Some(true);
        rt.identity_restoring = true;
        rt.replaying = None;
        rt.inst = inst.to_string();
        rt.file.inst.clear();
        rt.last_mark = Some(MarkRec { inst: inst.to_string(), m, off, alt: false });
    }
}

/// TEST ONLY: a held spawn plan for terminal `id`.
#[cfg(test)]
pub(super) fn test_plan(id: Uuid) -> PersistPlan {
    PersistPlan {
        spawn: bootstrap::HeldSpawn { id, htok: "0123456789abcdef".into(), since: None, hashes: vec![], reap_days: 0 },
        secret: new_secret(),
        file: PersistFile::default(),
        program: "ssh".into(),
        args: vec!["u@h".into()],
        expect_reattach: false,
        staged: Staged::default(),
        rc_token: "0123456789abcdef".into(),
        reused_pending: false,
        attach_tokens: Vec::new(),
        auth: None,
    }
}

/// TEST ONLY: the host behind `program args` has the current x86_64
/// holder verified (no delivery is due: a plan needs no network).
#[cfg(test)]
pub(super) fn test_host_ok(program: &str, args: &[String]) -> bool {
    let Some(b) = bin_for_machine("x86_64") else { return false };
    host_put(&host_key(program, args), |e| {
        e.arch = "x86_64".into();
        e.sha = b.sha.into();
        e.ok_ms = now_ms();
    });
    true
}

/// TEST ONLY: surface `ids` (E3's once-only record).
#[cfg(test)]
pub(super) fn test_vault_note(ids: &[Uuid]) -> u32 {
    vault_note(ids.iter().copied())
}

/// TEST ONLY: stream lines written for terminal `id`'s upload (and set it).
#[cfg(test)]
pub(super) fn test_upload_sent(id: Uuid, set: Option<usize>) -> Option<usize> {
    let mut map = uploads();
    let u = map.get_mut(&id)?;
    if let Some(n) = set {
        u.sent = n;
    }
    Some(u.sent)
}

/// TEST ONLY: stream lines the host acknowledged for terminal `id`.
#[cfg(test)]
pub(super) fn test_upload_acked(id: Uuid) -> Option<usize> {
    uploads().get(&id).map(|u| u.acked)
}

/// TEST ONLY: the stream reports here each time it blocks on the window
/// (the index of the line it waits to write).
#[cfg(test)]
pub(super) static TEST_WINDOW_WAIT: Mutex<Option<HashMap<Uuid, std::sync::mpsc::Sender<usize>>>> = Mutex::new(None);

#[cfg(test)]
type FinishRecord = (UpOwner, usize, bool);
/// TEST ONLY: each terminal's last upload end — its verdict, how many held
/// bytes it had, and whether they were released.
#[cfg(test)]
pub(super) static TEST_LAST_FINISH: Mutex<Option<HashMap<Uuid, FinishRecord>>> = Mutex::new(None);

/// TEST ONLY: how terminal `id`'s last upload ended — its owner verdict, the
/// held bytes it had, and whether they were released.
#[cfg(test)]
pub(super) fn test_last_finish(id: Uuid) -> Option<(UpOwner, usize, bool)> {
    TEST_LAST_FINISH.lock().as_ref().and_then(|m| m.get(&id).copied())
}

/// TEST ONLY: `bytes` typed while terminal `id`'s upload held the input.
#[cfg(test)]
pub(super) fn test_hold_input(id: Uuid, bytes: &[u8]) {
    if let Some(u) = uploads().get_mut(&id) {
        u.held.extend_from_slice(bytes);
    }
}

/// TEST ONLY: the transport evidence terminal `id`'s upload started with.
#[cfg(test)]
pub(super) fn test_set_upload_dead(id: Uuid) {
    if let Some(u) = uploads().get_mut(&id) {
        u.ssh_pids = vec![Arc::new(super::procinfo::dead_watch())];
    }
}

/// TEST ONLY (R15 integration): terminal `id`'s upload started over a
/// transport that is still alive (this process stands in for its ssh).
#[cfg(test)]
pub(super) fn test_set_upload_alive(id: Uuid) {
    if let Some(u) = uploads().get_mut(&id) {
        u.ssh_pids = vec![Arc::new(super::procinfo::ProcWatch::new(std::process::id()))];
    }
}

/// TEST ONLY: terminal `id`'s upload started with no process evidence.
#[cfg(test)]
pub(super) fn test_upload_pids_empty(id: Uuid) -> bool {
    uploads().get(&id).is_some_and(|u| u.ssh_pids.is_empty())
}

/// TEST ONLY: terminal `id`'s upload was verified by the host (its `up ok`
/// note, through the real holder-verb path).
#[cfg(test)]
pub(super) fn test_upload_verified(core: &super::Core, id: Uuid, tok: &str) {
    if let Some(u) = uploads().get_mut(&id) {
        u.phase = UpPhase::Sending("x86_64");
    }
    let json = r#"{"kind":"up","text":"ok"}"#.to_string();
    core.on_holder_event(
        id,
        7,
        HolderAt { abs: 0, alt: false },
        &super::blocks::BlockEvent { token: tok.into(), verb: super::blocks::HookVerb::Holder { verb: "hnote".into(), json: json.into_bytes() }, offset_in_chunk: 0 },
    );
}

/// TEST ONLY: is an upload of terminal `id` still in the table?
#[cfg(test)]
pub(super) fn test_upload_present(id: Uuid) -> bool {
    uploads().contains_key(&id)
}

/// TEST ONLY: put terminal `id`'s upload back at its first step (waiting
/// for the architecture answer).
#[cfg(test)]
pub(super) fn test_upload_to_arch(id: Uuid) {
    if let Some(u) = uploads().get_mut(&id) {
        u.phase = UpPhase::Arch;
    }
}

/// TEST ONLY: a kill phase and a pending promotion for terminal `id`.
#[cfg(test)]
pub(super) fn test_begin_kill_phase(id: Uuid, gen: u64) {
    let ep = Episode {
        id,
        gen,
        depth: 1,
        token: "T1".into(),
        opener: "ssh u@h".into(),
        program: "ssh".into(),
        args: vec!["u@h".into()],
        key: host_key("ssh", &["u@h".to_string()]),
        login_root: false,
    };
    KILL_PHASE.lock().get_or_insert_with(HashMap::new).insert(id, ("a".repeat(16), vec![Uuid::new_v4()], ep));
    typed_promotion_begin(id);
}

/// TEST ONLY: (kill phase present, promotion pending) for terminal `id`.
#[cfg(test)]
pub(super) fn test_kill_phase_state(id: Uuid) -> (bool, bool) {
    (KILL_PHASE.lock().as_ref().is_some_and(|m| m.contains_key(&id)), typed_promotion_is_pending(id))
}

/// The upload table, locked.
fn uploads() -> UploadsGuard {
    let mut g = UPLOADS.lock();
    g.get_or_insert_with(HashMap::new);
    UploadsGuard(g)
}

/// R12 (CD-5): the terminals with an in-band upload in flight (the
/// terminal-io dispatch gives each its own lane).
pub(super) fn upload_ids() -> Vec<Uuid> {
    uploads().keys().copied().collect()
}

impl super::Core {
    /// TEST ISOLATION (R14 integration): the upload table is a process-wide
    /// static while every test builds its own `Core`, and tests run in
    /// parallel. A core's timer (and its io dispatch) may finish only the
    /// uploads of terminals it RUNS — another test's core, which has no
    /// session for them, "finished" a backdated upload by removing it with
    /// nothing written (the r12_b2 timeout tests' flake). Production has one
    /// core, so this is `None` there: every upload is its own. The core's
    /// session ids are read with no other lock held (`sessions` ranks before
    /// the upload table).
    pub(super) fn test_upload_scope(&self) -> Option<HashSet<Uuid>> {
        #[cfg(test)]
        {
            Some(self.sessions.lock().keys().copied().collect())
        }
        #[cfg(not(test))]
        {
            None
        }
    }
}

/// The whole exchange (two injections + ~0.6 MB through the tty, measured
/// at ~22 KB/s through ConPTY) gets this long before it is abandoned.
const INBAND_MAX: Duration = Duration::from_secs(150);

/// R11 (Astra 4): how long an upload reply's proof that its shell is in
/// front stands (see `inband_finish_as`).
const PROOF_TTL: Duration = Duration::from_secs(2);

/// TEST ONLY: how far terminal `id`'s proof clock runs ahead of real time.
#[cfg(test)]
pub(super) static TEST_PROOF_SKEW: Mutex<Option<HashMap<Uuid, Duration>>> = Mutex::new(None);

/// R12: the clock an upload reply's proof is judged on (an injectable skew
/// in tests: a delayed continuation without a sleep).
fn proof_now(id: Uuid) -> Instant {
    #[cfg(test)]
    if let Some(d) = TEST_PROOF_SKEW.lock().as_ref().and_then(|m| m.get(&id).copied()) {
        return Instant::now() + d;
    }
    let _ = id;
    Instant::now()
}

/// R12 (Opus A N4): the status note of a typed ssh whose own ssh.exe could
/// not be identified — no promotion, upload or credential is armed on it.
pub(crate) const UNIDENTIFIED_SSH_NOTE: &str = "not persistent: Pulse couldn't identify this ssh connection (another ssh with the same arguments, or one it could not read)";

/// The status note of a held session whose exit could not be classified.
/// R12 (B1-3): the status of a typed episode whose credential was withheld.
pub(crate) const AUTH_WITHHELD_NOTE: &str =
    "not persistent this time: Pulse could not confirm the ssh connection the session key would travel through";

pub(crate) const UNCONFIRMED_NOTE: &str ="the remote session's end could not be confirmed — Retry reattaches if it is still running";
/// Base64 characters per line (well under any tty's canonical limit).
const INBAND_LINE: usize = 1000;
/// Lines per PTY write (the writer lock is released between them).
/// Lines per write of the in-band stream. Small: every write is preceded by
/// the ownership + ssh-alive check, and what was already handed to conhost
/// and ssh when ssh dies can no longer be recalled — one batch bounds that.
const INBAND_BATCH: usize = 4;

/// The Win32 ssh.exe processes in `root`'s subtree now (TEST ONLY: a
/// premise check — production binds an episode's OWN ssh, `episode_ssh`).
#[cfg(test)]
pub(super) fn ssh_transport_pids(root: u32) -> Vec<u32> {
    ssh_pids_below(root, &super::procinfo::snapshot_processes())
}

/// R11 (Astra 4): how long before the episode's opener was witnessed its
/// ssh.exe may have been created (the opener's exec hook reaches the daemon
/// AFTER the shell started the process). A process older than that belongs
/// to an earlier command — never to this hop.
const EPISODE_SSH_SLACK_MS: u64 = 3_000;

/// R12 (Astra 4): how long AFTER the opener was witnessed its ssh.exe may
/// still be created. Measured against real OpenSSH in pwsh tabs: the
/// process is created at most ~26 ms after the witness (and at most ~86 ms
/// before it); a ten-fold margin. A same-argv ssh.exe created later than
/// this was started by something else — it is never this hop's.
const EPISODE_SSH_AFTER_MS: u64 = 250;

/// R12 (Astra 4): the FIRST look at an episode's processes must come this
/// soon after its creation window closed. Its own ssh.exe could have ended
/// before a later first look — and a same-argv survivor would then be the
/// sole match, vouching for a shell that is gone. A first look after it
/// binds nothing (Unidentified). The census at the sighting
/// (`episode_census_start`) is that first look in production.
const EPISODE_FIRST_LOOK_MS: u64 = 2_000;

/// One ssh.exe of a tab's process subtree, as the binding judges it.
#[derive(Debug, Clone)]
pub(crate) struct SshRow {
    pub pid: u32,
    pub ppid: u32,
    /// Its command line, split (None: it could not be read).
    pub argv: Option<Vec<String>>,
    /// Its creation time, Unix ms (None: it could not be read).
    pub created_ms: Option<u64>,
}

/// R11 (Astra 4): which ssh.exe is the episode's OWN transport — the one
/// its typed opener spawned for that hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SshPick {
    /// Exactly one: this pid (with its creation time, to bind the handle).
    One(u32, u64),
    /// None (yet): no evidence.
    Pending,
    /// More than one could be it (or one could not be identified): the
    /// attribution is ambiguous — nothing it would vouch for is released.
    Ambiguous,
}

/// R11 (Astra 4), pure: the episode's own ssh among `rows` (every ssh.exe
/// in the tab's subtree) — the one whose argv is the typed opener's
/// (`want`, after the program), created inside the window around the
/// opener's sighting (`since_ms`): no earlier than `EPISODE_SSH_SLACK_MS`
/// before it and (R12, Astra 4) no later than `EPISODE_SSH_AFTER_MS` after
/// it. A background tunnel (other arguments, older or younger) is never it;
/// a wrapper's own ssh.exe child (a shim) collapses into the wrapper. Two
/// candidates, or an ssh.exe that could be the one but cannot be read:
/// ambiguous.
pub(crate) fn pick_episode_ssh(rows: &[SshRow], want: &[String], since_ms: u64) -> SshPick {
    let floor = since_ms.saturating_sub(EPISODE_SSH_SLACK_MS);
    let ceil = since_ms.saturating_add(EPISODE_SSH_AFTER_MS);
    let mut unknown = false;
    let mut cands: Vec<&SshRow> = Vec::new();
    for r in rows {
        match (r.created_ms, &r.argv) {
            (Some(c), _) if c < floor || c > ceil => {}
            (Some(_), Some(argv)) => {
                if argv.get(1..).is_some_and(|a| a == want) {
                    cands.push(r);
                }
            }
            _ => unknown = true,
        }
    }
    // A candidate below another candidate is that one's own child (a shim
    // running the real client): one transport.
    let below = |r: &SshRow, cands: &[&SshRow]| {
        let mut p = r.ppid;
        for _ in 0..16 {
            if cands.iter().any(|c| c.pid == p) {
                return true;
            }
            match rows.iter().find(|x| x.pid == p) {
                Some(x) => p = x.ppid,
                None => return false,
            }
        }
        false
    };
    let tops: Vec<&SshRow> = cands.iter().copied().filter(|r| !below(r, &cands)).collect();
    if unknown {
        return SshPick::Ambiguous;
    }
    match tops.as_slice() {
        [] => SshPick::Pending,
        [one] => SshPick::One(one.pid, one.created_ms.unwrap_or_default()),
        _ => SshPick::Ambiguous,
    }
}

/// R12 (Astra 4): what an episode's own ssh.exe is bound to — ONE record
/// per episode (terminal, opener, sighting), shared by every evidence
/// taker, so no taker can bind a process another one would not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EpisodeBind {
    /// The creation window is still open: the one candidate seen so far
    /// (pid, creation time), if any. Nothing is evidence yet.
    Watching(Option<(u32, u64)>),
    /// Final: this process, and no other, is the episode's transport. When
    /// it ends, the evidence ends with it — never handed to a survivor.
    Bound(u32, u64),
    /// Final: two different candidates were seen (together or one after
    /// another), or one could not be read.
    Ambiguous,
    /// Final: no candidate was seen while the window was open, or the first
    /// look came too late to know that the hop's own process had not
    /// already ended (Astra 4: "vanished before the first lookup").
    Unidentified,
}

/// R12 (Astra 4), pure: one look (`pick`, at episode time `now`) applied
/// to an episode's binding `b` (`first`: no look was taken before).
///
/// The binding is decided over the whole creation window, not by the
/// last look: a candidate seen once stays seen (a second, different one is
/// ambiguity — the B-then-A and A-ended-then-B shapes); the window's close
/// makes it final, and nothing changes a final binding (R11 re-picked at
/// every take: once the foreground ended, a same-argv survivor became the
/// "only" one).
pub(crate) fn episode_bind_step(b: EpisodeBind, first: bool, pick: SshPick, now: u64, since: u64) -> EpisodeBind {
    let close = since.saturating_add(EPISODE_SSH_AFTER_MS);
    let EpisodeBind::Watching(seen) = b else { return b };
    if first && now > close.saturating_add(EPISODE_FIRST_LOOK_MS) {
        return EpisodeBind::Unidentified;
    }
    let seen = match pick {
        SshPick::Ambiguous => return EpisodeBind::Ambiguous,
        SshPick::One(p, c) => match seen {
            Some(s) if s != (p, c) => return EpisodeBind::Ambiguous,
            _ => Some((p, c)),
        },
        SshPick::Pending => seen,
    };
    if now > close {
        seen.map_or(EpisodeBind::Unidentified, |(p, c)| EpisodeBind::Bound(p, c))
    } else {
        EpisodeBind::Watching(seen)
    }
}

/// One episode's binding record (see `EpisodeBind`).
struct BindRec {
    opener: String,
    since: u64,
    looked: bool,
    state: EpisodeBind,
}

/// R12 (Astra 4): the binding of each terminal's current typed episode. A
/// leaf: nothing is taken under it, and it is never held across a process
/// walk or an I/O.
static EPISODE_BINDS: Mutex<Option<HashMap<Uuid, BindRec>>> = Mutex::new(None);

/// TEST ONLY: the episode clock of a terminal (Unix ms), pinned by a test.
#[cfg(test)]
pub(super) static TEST_EPISODE_NOW: Mutex<Option<HashMap<Uuid, u64>>> = Mutex::new(None);

/// The clock an episode's creation window is judged on (Unix ms).
fn episode_now_ms(id: Uuid) -> u64 {
    #[cfg(test)]
    if let Some(t) = TEST_EPISODE_NOW.lock().as_ref().and_then(|m| m.get(&id).copied()) {
        return t;
    }
    let _ = id;
    now_ms()
}

/// TEST ONLY: terminal `id`'s episode binding now.
#[cfg(test)]
pub(super) fn test_episode_bind(id: Uuid) -> Option<EpisodeBind> {
    EPISODE_BINDS.lock().as_ref().and_then(|m| m.get(&id).map(|r| r.state))
}

/// The terminal is going: its binding record goes with it.
fn episode_bind_forget(id: Uuid) {
    if let Some(m) = EPISODE_BINDS.lock().as_mut() {
        m.remove(&id);
    }
}

// R11 section B2's production-path tests (a child of `persist`, as
// `r10_b_tests`: the upload table and the runtime are reached directly).
#[cfg(test)]
#[path = "r11_b2_tests.rs"]
mod r11_b2_tests;

// R12 section B2's production-path tests (a child of `persist` too).
#[cfg(test)]
#[path = "r12_b2_tests.rs"]
mod r12_b2_tests;

/// FILETIME (100 ns since 1601) → Unix ms.
fn filetime_ms(ft: u64) -> u64 {
    (ft / 10_000).saturating_sub(11_644_473_600_000)
}

/// R11 (Astra 4): the typed episode `opener`'s OWN ssh.exe below the tab's
/// shell `root`, the episode opened at `since_ms` (a process-table walk —
/// call with no lock held). Never "any ssh.exe alive": see
/// `pick_episode_ssh`. An opener that is not a typed ssh has none to bind.
///
/// R12 (Astra 4): one LOOK at terminal `id`'s episode binding: the walk's
/// pick is folded into the episode's one record (`episode_bind_step`), and
/// the answer is that record's — `One` only once the binding is final.
pub(super) fn episode_ssh(id: Uuid, root: Option<u32>, opener: &str, since_ms: u64) -> SshPick {
    let Some((_, want)) = tracker::typed_ssh_argv(opener) else { return SshPick::Ambiguous };
    let Some(root) = root else { return SshPick::Pending };
    let procs = super::procinfo::snapshot_processes();
    let rows: Vec<SshRow> = ssh_pids_below(root, &procs)
        .into_iter()
        .map(|pid| SshRow {
            pid,
            ppid: procs.iter().find(|p| p.0 == pid).map_or(0, |p| p.1),
            argv: super::procinfo::read_process_cmdline(pid),
            created_ms: super::procinfo::process_start_filetime(pid).map(filetime_ms),
        })
        // One that could not be read because it has EXITED since the
        // snapshot is no transport at all (not an ambiguity); one that runs
        // but cannot be read stays — it could be the hop's.
        .filter(|r| (r.argv.is_some() && r.created_ms.is_some()) || super::procinfo::process_image(r.pid) != super::procinfo::ProcImage::Gone)
        .collect();
    let pick = pick_episode_ssh(&rows, &want, since_ms);
    let now = episode_now_ms(id);
    let state = {
        let mut g = EPISODE_BINDS.lock();
        let map = g.get_or_insert_with(HashMap::new);
        let opener = opener.trim();
        let rec = map.entry(id).or_insert_with(|| BindRec { opener: String::new(), since: 0, looked: false, state: EpisodeBind::Watching(None) });
        if rec.opener != opener || rec.since != since_ms {
            *rec = BindRec { opener: opener.to_string(), since: since_ms, looked: false, state: EpisodeBind::Watching(None) };
        }
        rec.state = episode_bind_step(rec.state, !rec.looked, pick, now, since_ms);
        rec.looked = true;
        rec.state
    };
    match state {
        EpisodeBind::Bound(p, c) => SshPick::One(p, c),
        EpisodeBind::Watching(_) => SshPick::Pending,
        EpisodeBind::Ambiguous | EpisodeBind::Unidentified => SshPick::Ambiguous,
    }
}

/// R12 (Astra 4): the census — the episode's FIRST look, taken right at the
/// opener's sighting and repeated until its creation window closes (a few
/// short looks, on a thread of its own: no lock is held and nothing waits
/// on it). Every candidate created in the window and alive at any look is
/// seen, so a background ssh with the same arguments makes the binding
/// ambiguous even if the foreground ends before anyone needs the evidence.
pub(super) fn episode_census_start(id: Uuid, root: Option<u32>, opener: &str, since_ms: u64) {
    if root.is_none() || tracker::typed_ssh_argv(opener).is_none() {
        return;
    }
    let opener = opener.trim().to_string();
    let _ = std::thread::Builder::new().name(format!("episode-census-{id}")).spawn(move || {
        for _ in 0..40 {
            let _ = episode_ssh(id, root, &opener, since_ms);
            #[cfg(test)]
            super::testpoint::hit_for("census-looked", id);
            let fin = EPISODE_BINDS
                .lock()
                .as_ref()
                .and_then(|m| m.get(&id))
                .is_none_or(|r| r.opener != opener || r.since != since_ms || !matches!(r.state, EpisodeBind::Watching(_)));
            if fin || episode_now_ms(id) > since_ms.saturating_add(EPISODE_SSH_AFTER_MS + 200) {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    });
}

/// `episode_ssh`, watched: the one process (its handle opened, then its
/// creation time read AGAIN through the pid the open handle pins — a pid
/// reused in between is not it). Pending (or a bound process that ended):
/// an empty list (no evidence); ambiguous: None.
///
/// R12: a look inside the creation window waits for it to close (at most
/// `EPISODE_SSH_AFTER_MS`, no lock held) — only a final binding is ever
/// evidence.
pub(super) fn episode_ssh_watch(id: Uuid, root: Option<u32>, opener: &str, since_ms: u64) -> Option<Vec<Arc<super::procinfo::ProcWatch>>> {
    let mut pick = episode_ssh(id, root, opener, since_ms);
    let close = since_ms.saturating_add(EPISODE_SSH_AFTER_MS);
    let mut waits = (close.saturating_sub(episode_now_ms(id)) / 25 + 2).min(20);
    while pick == SshPick::Pending && root.is_some() && waits > 0 && episode_now_ms(id) <= close + 50 {
        waits -= 1;
        std::thread::sleep(Duration::from_millis(25));
        pick = episode_ssh(id, root, opener, since_ms);
    }
    match pick {
        SshPick::One(pid, created) => {
            let w = super::procinfo::ProcWatch::new(pid);
            let same = super::procinfo::process_start_filetime(pid).map(filetime_ms) == Some(created);
            Some(if same && w.alive() { vec![Arc::new(w)] } else { Vec::new() })
        }
        SshPick::Pending => Some(Vec::new()),
        SshPick::Ambiguous => None,
    }
}

/// The typed episode's opener and when it was witnessed (the chain's first
/// command and its `opened_ms`), for `episode_ssh`.
pub(super) fn episode_opener(meta: &crate::state::TerminalMeta) -> Option<(String, u64)> {
    meta.nested_chain.as_ref().and_then(|c| c.cmds.first().map(|o| (o.clone(), c.opened_ms)))
}

/// Is the upload's transport still there (G5)? No process evidence at its
/// start (`started` empty: a WSL tab, a wrapper/MSYS ssh) = not judged by
/// process — the shell verdict decides. Otherwise one of THOSE ssh.exe
/// processes must still be running (watched by handle: a zero-timeout
/// wait, cheap enough to run under the session's writer).
pub(crate) fn transport_alive(started: &[Arc<super::procinfo::ProcWatch>]) -> bool {
    started.is_empty() || started.iter().any(|w| w.alive())
}

/// R10: POSITIVE transport evidence — what authorizes a write of something
/// that is not Pulse's own inert line (the user's held input, the session
/// secret): the watched process still runs. No process evidence is never
/// evidence (`transport_alive` reads it as "not judged by process", which
/// only Pulse's own comment lines may rely on).
///
/// R11 (Astra 4): the watch is the episode's OWN ssh — exactly one process
/// (`episode_ssh_watch`); a list of several is not attributable to one hop
/// and proves nothing (R10 took `any` alive: a background tunnel vouched for
/// the foreground connection after it ended).
pub(crate) fn transport_proven(started: &[Arc<super::procinfo::ProcWatch>]) -> bool {
    matches!(started, [one] if one.alive())
}

/// Pure: the ssh.exe pids in `root`'s process subtree.
pub(crate) fn ssh_pids_below(root: u32, procs: &[(u32, u32, String)]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut frontier = vec![root];
    let mut seen: HashSet<u32> = HashSet::new();
    while let Some(p) = frontier.pop() {
        if !seen.insert(p) {
            continue;
        }
        for (pid, ppid, exe) in procs {
            if *ppid == p && *pid != p {
                if exe.eq_ignore_ascii_case("ssh.exe") {
                    out.push(*pid);
                }
                frontier.push(*pid);
            }
        }
    }
    out
}

/// Who an upload may still write to (pure). An upload belongs to ONE spawn
/// of the terminal (`ep_gen`) and, inside it, to ONE remote shell (the
/// depth-`depth` shell carrying `token`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpOwner {
    /// Its spawn is gone (the tab was killed, restarted, deleted): nothing
    /// may be written for it, ever — not even into the same terminal id.
    SpawnGone,
    /// Same spawn, but its remote shell is not the one in front any more
    /// (it ended, or another shell is on top): no terminator, no held input.
    ShellGone,
    /// Its shell is still the one in front.
    Owns,
}

pub(crate) fn upload_owner(session_gen: Option<u64>, ep_gen: u64, nested_open: bool, nested: &[String], depth: usize, token: &str) -> UpOwner {
    if session_gen != Some(ep_gen) {
        return UpOwner::SpawnGone;
    }
    if !nested_open || depth == 0 || nested.len() != depth || nested.get(depth - 1).map(String::as_str) != Some(token) {
        return UpOwner::ShellGone;
    }
    UpOwner::Owns
}

/// The episode half of a late payload's writer-time check (pure): the same
/// spawn, the same opener, and persistence still allowed for its host.
pub(super) fn guard_episode_verdict(
    g: &super::nesthook::PayloadGuard,
    now_gen: Option<u64>,
    now_opener: Option<&str>,
    consent: Option<bool>,
) -> Result<(), String> {
    if now_gen != Some(g.gen) {
        return Err("the terminal restarted".into());
    }
    if now_opener.map(str::trim) != Some(g.opener.as_str()) {
        return Err("another ssh episode".into());
    }
    if consent != Some(true) {
        return Err("persistence is not allowed for this host any more".into());
    }
    Ok(())
}

/// While the stream owns the remote tty, keystrokes would land in it:
/// hold them (called under the PTY writer lock of the spawn `gen` the
/// input is for). An upload of another spawn never holds this spawn's
/// input — it is dropped as the orphan it is.
fn inband_hold(id: Uuid, gen: Option<u64>, bytes: &[u8]) -> bool {
    let mut map = uploads();
    let Some(u) = map.get_mut(&id) else { return false };
    if gen != Some(u.ep.gen) {
        let u = map.remove(&id);
        drop(map);
        if let Some(u) = u {
            log::info!(
                "terminal {id}: a holder install of an earlier spawn was still registered — dropped ({} held byte(s) discarded)",
                u.held.len()
            );
            typed_promotion_done(id);
        }
        return false;
    }
    match u.phase {
        UpPhase::Ready(_) | UpPhase::Sending(_) => {
            u.held.extend_from_slice(bytes);
            true
        }
        UpPhase::Arch => false,
    }
}

/// The base64 lines of the gzip of `bin` (+ the end line), CR-terminated
/// as typed: `#<base64>` + [`bootstrap::INBAND_TAIL`] — whole, a comment;
/// any remainder of it, a syntax error (nothing in it runs).
pub(crate) fn inband_lines(bytes: &[u8]) -> Vec<String> {
    use std::io::Write as _;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let _ = gz.write_all(bytes);
    let packed = gz.finish().unwrap_or_default();
    let b64 = bootstrap::base64_encode(&packed);
    let mut out: Vec<String> = b64
        .as_bytes()
        .chunks(INBAND_LINE)
        .map(|c| format!("#{}{}\r", String::from_utf8_lossy(c), bootstrap::INBAND_TAIL))
        .collect();
    out.push(format!("{}{}\r", bootstrap::INBAND_END, bootstrap::INBAND_TAIL));
    out
}

/// What the platform probe said (pure): the holder to send, or why not.
pub(crate) fn inband_arch_verdict(text: &str, login_root: bool) -> Result<HolderBin, String> {
    let mut parts = text.split('|');
    let uname = parts.next().unwrap_or("");
    let tools = parts.next().unwrap_or("");
    let uid = parts.next().unwrap_or("").strip_prefix("uid").unwrap_or("");
    if uid == "0" && !login_root {
        return Err("the shell in front is root (a holder never runs as root for a non-root login)".into());
    }
    if tools != "tools" {
        return Err("the host lacks base64, gzip or an awk with fflush".into());
    }
    let mut it = uname.split_whitespace();
    let (os, machine) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    bin_for_machine(machine)
        .filter(|_| os == "Linux")
        .ok_or_else(|| format!("{uname:?} is not supported yet (Linux x86_64/aarch64)"))
}

impl Core {
    /// Begin the in-band upload into the typed session of episode `ep`.
    fn inband_start(&self, ep: Episode) {
        let id = ep.id;
        // R13 (r13-b): the in-band upload is the typed lane's — off, it never
        // starts (nothing armed, nothing typed, no upload registered).
        if !typed_lane_on(id) {
            typed_promotion_done(id);
            return;
        }
        if self.persist.lock().get(&id).is_some_and(|r| r.typed.is_some()) {
            return;
        }
        if let Err(why) = self.typed_episode_check(id, &ep) {
            log::info!("terminal {id}: in-band holder install dropped — {why}");
            typed_promotion_done(id);
            return;
        }
        let tok = bootstrap::mint_token();
        let (depth, token) = (ep.depth, ep.token.clone());
        // The transport evidence (a process-table walk) is taken with NO
        // lock held — never under the upload table (J1).
        let root = self.sessions.lock().get(&id).and_then(|s| s.root_pid);
        let (since, win32) = {
            let state = self.state.lock();
            let t = state.terminal(id);
            (
                t.and_then(episode_opener).map_or(0, |(_, at)| at),
                t.is_some_and(|t| matches!(crate::state::shell_family(&t.kind, &t.program, &t.args), crate::state::ShellFamily::Pwsh | crate::state::ShellFamily::Cmd)),
            )
        };
        // R11 (Astra 4): the episode's OWN ssh (ambiguous: no evidence).
        // R12 (Astra 4, Opus A N4): a pwsh/cmd tab reaches the host only
        // through it — none bound (ambiguous, ended, or never identified)
        // starts nothing, and the tab says why (an upload without it would
        // be judged by the shell token alone).
        let ssh_pids = episode_ssh_watch(id, root, &ep.opener, since).unwrap_or_default();
        if win32 && root.is_some() && ssh_pids.len() != 1 {
            log::info!("terminal {id}: in-band holder install not started — the episode's ssh client could not be identified");
            typed_promotion_done(id);
            self.persist_status(id, |s| s.note = UNIDENTIFIED_SSH_NOTE.into());
            return;
        }
        {
            let mut map = uploads();
            if map.contains_key(&id) {
                return; // one at a time
            }
            map.insert(
                id,
                Upload { tok: tok.clone(), ep, phase: UpPhase::Arch, held: Vec::new(), started: Instant::now(), acked: 0, sent: 0, ssh_pids },
            );
        }
        log::info!("terminal {id}: this host has no key auth — installing the session holder through the ssh session (one-time)");
        self.persist_status(id, |s| s.note = "setting up: keep running when this PC is off (one-time)".into());
        let script = bootstrap::inband_arch_script(&tok);
        self.inband_inject_for(id, &tok, UpStep::Arch, depth, &script, token);
    }

    /// `inband_inject_for` the upload in flight now (its token and the step
    /// its phase waits for, read once, here).
    #[cfg(test)]
    pub(super) fn inband_inject(&self, id: Uuid, depth: usize, script: &str, token: String) {
        let Some((tok, step)) = test_upload_step(id) else { return };
        self.inband_inject_for(id, &tok, step, depth, script, token);
    }

    /// Arm the next step of upload `tok` (R10: the step carries the upload's
    /// token — its stand-down, or its failure to arm, ends THAT upload).
    ///
    /// R11 (Astra 6): the step is `step` — what the upload's phase must
    /// still be waiting for. An upload that is gone (a timeout or a
    /// cancellation ended it since the note that led here) ENDS this
    /// callback: nothing is armed (R10 fell through to the arm when the
    /// upload was missing). The installation re-checks token, phase and
    /// spawn in the injection map's hold, and the writer-time send again.
    fn inband_inject_for(&self, id: Uuid, tok: &str, step: UpStep, depth: usize, script: &str, token: String) {
        // Its spawn only (the full episode is re-checked under the writer
        // lock right before the step is typed — see `PayloadGuard`).
        let Some(ep_gen) = uploads().get(&id).filter(|u| u.tok == tok).map(|u| u.ep.gen) else {
            log::info!("terminal {id}: an install step for an upload that has ended — not armed");
            return;
        };
        if Some(ep_gen) != self.sessions.lock().get(&id).map(|s| s.gen) {
            self.inband_on_teardown(id, Some(ep_gen));
            return;
        }
        #[cfg(test)]
        super::testpoint::hit_for("step-arming", id);
        let opener = self
            .state
            .lock()
            .terminal(id)
            .and_then(|t| t.nested_chain.as_ref().and_then(|c| c.cmds.first().cloned()))
            .unwrap_or_default();
        // K5: the step runs only in the shell carrying the episode's token.
        let armed = bootstrap::nested_payload_for(&token, script)
            .is_some_and(|inj| self.arm_nesthook_tagged(id, depth, inj, &opener, Some(token), Some((tok.to_string(), step))));
        if !armed {
            // A step that is never typed never answers: the upload (and the
            // input it holds) ends now, not at the 150 s timeout.
            self.inband_finish(id, tok, "an install step could not be typed", false, true);
        }
    }

    /// A LATE payload (kill phase, promotion, upload step) was stopped
    /// before it ran (cancelled, superseded with a reason, the user typed):
    /// whatever was waiting for its answer is released now — the kill
    /// phase (its kills stay queued) and the pending promotion that holds
    /// the chain re-establish back.
    ///
    /// R12 (B1-6, Astra "decoder failure"): a PROMOTION payload that stops
    /// unanswered (its init never came — the packed rc failed to decode,
    /// or the shell in front never ran it) retires exactly the runtime that
    /// promotion installed (by the epoch recorded when it was armed), and
    /// only while its attach client never ran. R11 cleared the flags and
    /// left the runtime: every later promotion of the tab was rejected.
    pub(super) fn persist_payload_stopped(&self, id: Uuid) {
        if KILL_PHASE.lock().as_mut().and_then(|m| m.remove(&id)).is_some() {
            log::info!("terminal {id}: the in-band kill phase was stopped before it ran — its kills stay queued");
        }
        let promo = PROMO_ARMED.lock().as_mut().and_then(|m| m.remove(&id));
        if let Some(epoch) = promo {
            if self.typed_retire_unconfirmed(id, epoch, "the promotion never reported back") {
                log::info!("terminal {id}: the typed-ssh promotion stopped unanswered — its session runtime is retired (not persistent this time)");
            }
        }
        typed_promotion_done(id);
    }

    /// The injection carrying an upload step stood down (it will never
    /// answer): end the upload now — its held input goes back to the
    /// remote shell, which is still the one in front.
    #[cfg(test)]
    pub(super) fn inband_injection_stopped(&self, id: Uuid) {
        let tok = uploads().get(&id).map(|u| u.tok.clone());
        if let Some(tok) = tok {
            self.inband_injection_stopped_for(id, &tok);
        }
    }

    /// The injection carrying a step of upload `tok` stood down: that
    /// upload — and no other — ends now, when it still waits for a step.
    pub(super) fn inband_injection_stopped_for(&self, id: Uuid, tok: &str) {
        let pending = uploads().get(&id).is_some_and(|u| u.tok == tok && matches!(u.phase, UpPhase::Arch | UpPhase::Ready(_)));
        if pending {
            self.inband_finish(id, tok, "its injection stood down", false, true);
        }
    }

    /// An `hnote` arrived: true when it was this terminal's upload talking.
    fn inband_note(&self, id: Uuid, token: &str, json: &[u8]) -> bool {
        // R12 (Astra medium): the moment the reply was OBSERVED — its proof
        // that the shell is in front is about this instant, and every
        // continuation carries it (R11 started the clock in the finisher,
        // after the decode and the phase change: a delayed continuation
        // got a fresh two seconds for an old reply).
        let seen = proof_now(id);
        let Some(Verb::Note(note)) = verbs::decode(verbs::HNOTE, json) else { return false };
        let step = {
            let mut map = uploads();
            let Some(u) = map.get_mut(&id) else { return false };
            if token.is_empty() || u.tok != token {
                return false;
            }
            if matches!(u.phase, UpPhase::Sending(_)) && note.kind == "ack" {
                // Never more than what was sent (a forged or repeated ack
                // must not open the window past it).
                u.acked = (u.acked + INBAND_ACK_EVERY).min(u.sent);
                return true;
            }
            match (u.phase, note.kind.as_str()) {
                (UpPhase::Arch, "arch") => match inband_arch_verdict(&note.text, u.ep.login_root) {
                    Ok(bin) => {
                        u.phase = UpPhase::Ready(bin.arch);
                        Ok(Some((
                            u.ep.depth,
                            bootstrap::inband_upload_script(&u.tok, bin.h12(), bin.sha),
                            u.ep.token.clone(),
                        )))
                    }
                    Err(why) => Err(why),
                },
                (UpPhase::Ready(arch), "ready") => {
                    u.phase = UpPhase::Sending(arch);
                    Ok(None)
                }
                (UpPhase::Sending(_), "up") if note.text == "ok" => Err(String::new()),
                (_, "up") => Err("the upload did not verify".to_string()),
                _ => return true, // ours, out of order: ignore
            }
        };
        // R10: every consequence acts on the upload this note was validated
        // for (its token), never on whichever upload the id has by then.
        #[cfg(test)]
        super::testpoint::hit_for("note-checked", id);
        match step {
            Ok(Some((depth, script, shell_token))) => self.inband_inject_for(id, token, UpStep::Script, depth, &script, shell_token),
            Ok(None) => self.inband_stream(id, token),
            Err(why) if why.is_empty() => self.inband_done(id, token, seen),
            Err(why) => {
                self.inband_finish_as(id, token, &why, false, true, Some(seen));
            }
        }
        true
    }

    /// Write the stream off-thread, batch by batch. Each batch: take the
    /// writer, THEN check this upload still owns the tty, write, release —
    /// so a cancellation (which takes the writer too) can never be
    /// overtaken by a batch already past its check.
    fn inband_stream(&self, id: Uuid, tok: &str) {
        let (arch, tok, gen) = match uploads().get(&id).filter(|u| u.tok == tok).map(|u| (u.phase, u.tok.clone(), u.ep.gen)) {
            Some((UpPhase::Sending(a), t, g)) => (a, t, g),
            _ => return,
        };
        let Some(bin) = bins().into_iter().find(|b| b.arch == arch) else { return };
        log::info!("terminal {id}: streaming the session holder through the ssh session (spawn {gen})");
        let _ = std::thread::Builder::new().name(format!("holder-inband-{id}")).spawn(move || {
            let lines = inband_lines(bin.bytes);
            let Some(core) = SHUTDOWN_CORE.get() else { return };
            // Every write — each batch and the final Enter — passes the SAME
            // full ownership verdict under the writer lock of the upload's
            // own spawn (`inband_write_owned`): its spawn, its shell (token
            // and depth), its upload, and its ssh still running. The final
            // Enter: the console input path holds a last carriage return
            // back until more input follows (the host's reader otherwise
            // never sees the end line); on the host it is an empty line for
            // the shell after the reader quit — nothing runs.
            if !core.inband_stream_lines(id, gen, &tok, &lines) {
                return;
            }
            core.inband_final_enter(id, gen, &tok, lines.len());
        });
    }

    /// The stream's final Enter, under the same verdict as every line. L: a
    /// refused one ends the upload NOW (its input hold must not last to the
    /// timeout), exactly as a refused line does.
    pub(super) fn inband_final_enter(&self, id: Uuid, gen: u64, tok: &str, lines: usize) {
        if self.inband_write_owned(id, gen, tok, b"\r") {
            log::info!("terminal {id}: the holder stream is written ({lines} lines) — waiting for the host to verify it");
        } else {
            self.inband_finish(id, tok, "the upload lost its shell before its final line", false, true);
        }
    }

    /// The flow-controlled stream of an upload: batch by batch, never more
    /// than INBAND_WINDOW lines beyond what the host acknowledged, every
    /// write under the full ownership verdict. False = it stopped (the
    /// upload ended, or lost its shell — then it is ended here).
    pub(super) fn inband_stream_lines(&self, id: Uuid, gen: u64, tok: &str, lines: &[String]) -> bool {
        let mut stalled_once = false;
        for (i, batch) in lines.chunks(INBAND_BATCH).enumerate() {
            let last = i * INBAND_BATCH + batch.len() - 1;
            let mut told = false;
            let mut waits = 0u32;
            loop {
                // Read into a local: a scrutinee's guard would hold the
                // upload table through the arm (its 15 ms wait, and the
                // ownership check that takes the table again).
                let acked = uploads().get(&id).filter(|u| u.tok == tok).map(|u| u.acked);
                match acked {
                    None => return false,
                    Some(acked) if inband_window_open(last, acked) => break,
                    Some(acked) => {
                        // J7: while it waits (a stalled or dead ssh sends no
                        // acks) the upload's ownership is re-checked: a lost
                        // shell or transport ends it now, not at the 150 s
                        // timeout (a cmd tab has no prompt hook to say so).
                        if waits % 16 == 15 && self.inband_owner_now(id, tok) != UpOwner::Owns {
                            self.inband_finish(id, tok, "the upload lost its shell", false, true);
                            return false;
                        }
                        waits += 1;
                        #[cfg(test)]
                        if !told {
                            if let Some(tx) = TEST_WINDOW_WAIT.lock().as_ref().and_then(|m| m.get(&id)) {
                                let _ = tx.send(last);
                            }
                        }
                        if !stalled_once {
                            stalled_once = true;
                            log::info!(
                                "terminal {id}: the holder stream waits at its window ({} line(s) sent, {acked} acknowledged)",
                                last + 1 - batch.len()
                            );
                        }
                        told = true;
                        std::thread::sleep(Duration::from_millis(15));
                    }
                }
            }
            let _ = told;
            if !self.inband_write_owned(id, gen, tok, batch.concat().as_bytes()) {
                // Cancelled, or no longer its shell: nothing more is
                // written, and the upload ends NOW (its input hold must not
                // last to the timeout). Held input goes only to the shell
                // it was typed for — the verdict decides.
                self.inband_finish(id, tok, "the upload lost its shell", false, true);
                return false;
            }
            if let Some(u) = uploads().get_mut(&id).filter(|u| u.tok == tok) {
                u.sent = last + 1;
            }
        }
        true
    }

    /// Verified on the host: record it and promote as with a side-lane
    /// delivery.
    ///
    /// R10: of upload `tok` only — its verification never ends (or grants
    /// its `proven` verdict to) an upload that replaced it.
    fn inband_done(&self, id: Uuid, tok: &str, seen: Instant) {
        let Some((ep, phase)) = uploads().get(&id).filter(|u| u.tok == tok).map(|u| (u.ep.clone(), u.phase)) else { return };
        if !self.inband_finish_as(id, tok, "", false, true, Some(seen)) {
            return;
        }
        if let UpPhase::Sending(arch) = phase {
            if let Some(bin) = bins().into_iter().find(|b| b.arch == arch) {
                record_delivery(&ep.key, Ok(bin));
            }
        }
        log::info!("terminal {id}: the session holder was installed through the ssh session");
        self.persist_status(id, |s| s.note.clear());
        self.typed_arm(ep);
    }

    /// The ownership verdict of terminal `id`'s upload — called with the
    /// writer of the spawn it belongs to held (so nothing can change it
    /// between this verdict and the write it gates).
    /// One write of an upload stream, only while the upload OWNS the tty:
    /// taken under the writer lock of its spawn (lock order: writer, then
    /// the leaves the verdict reads — the sessions guard used to find the
    /// writer is gone before the writer is taken), with the full verdict —
    /// its spawn, its remote shell in front (token and depth), the upload
    /// itself still streaming — and the episode's ssh client still alive (a
    /// dead ssh hands the tty back to the LOCAL shell before its prompt
    /// tells Pulse so). False = nothing written, stop.
    pub(super) fn inband_write_owned(&self, id: Uuid, gen: u64, tok: &str, bytes: &[u8]) -> bool {
        let found = self.sessions.lock().get(&id).filter(|s| s.gen == gen).map(|s| s.writer.clone());
        let Some(writer) = found else { return false };
        #[cfg(test)]
        super::testpoint::hit_for("writer", id);
        // The verdict runs under THIS session's writer only (J1): nothing
        // shared with ingest is held across the PTY write below, so a
        // blocked write stalls this tab's input alone, never another
        // terminal's hooks — and a retirement never waits on it. A shell
        // retirement observed after this verdict cannot recall the bytes
        // (output is observed after the fact anyway): every stream line is
        // a comment whose remainder is a syntax error.
        let mut w = writer.lock();
        // R15 integration (B2's closing contract): nothing more of the
        // stream for a terminal being deleted.
        if super::nesthook::closing(id) {
            return false;
        }
        // The upload map is a leaf: copy out, release, then judge.
        let owns = uploads()
            .get(&id)
            .filter(|u| u.tok == tok && u.ep.gen == gen && matches!(u.phase, UpPhase::Sending(_)))
            .map(|u| (u.ep.gen, u.ep.depth, u.ep.token.clone(), u.ssh_pids.clone()));
        let Some((ep_gen, depth, token, pids)) = owns else { return false };
        if self.upload_verdict(id, ep_gen, depth, &token, &pids) != UpOwner::Owns {
            return false;
        }
        #[cfg(test)]
        super::testpoint::hit_for("upload-write", id);
        w.write_all(bytes).and_then(|_| w.flush()).is_ok()
    }

    /// THE ownership verdict of an upload (G5) — every write Pulse makes for
    /// it (batches, the terminator, the held input's release) passes it,
    /// under the writer of the spawn it belongs to: its spawn, its remote
    /// shell in front (token and depth), and its transport still there.
    fn upload_verdict(&self, id: Uuid, ep_gen: u64, depth: usize, token: &str, pids: &[Arc<super::procinfo::ProcWatch>]) -> UpOwner {
        let session_gen = self.sessions.lock().get(&id).map(|s| s.gen);
        let nested_open = self.nested_open.lock().contains(&id);
        let nested = self.blocks.lock().get(&id).map(|s| s.tokens().1).unwrap_or_default();
        match upload_owner(session_gen, ep_gen, nested_open, &nested, depth, token) {
            UpOwner::Owns if transport_alive(pids) => UpOwner::Owns,
            UpOwner::Owns => UpOwner::ShellGone,
            other => other,
        }
    }

    /// The ownership verdict of terminal `id`'s upload `tok` now (no writer
    /// needed: nothing is written on it).
    fn inband_owner_now(&self, id: Uuid, tok: &str) -> UpOwner {
        let u = uploads().get(&id).filter(|u| u.tok == tok).map(|u| (u.ep.gen, u.ep.depth, u.ep.token.clone(), u.ssh_pids.clone()));
        match u {
            Some((gen, depth, token, pids)) => self.upload_verdict(id, gen, depth, &token, &pids),
            None => UpOwner::SpawnGone,
        }
    }

    fn inband_owner_locked(&self, id: Uuid, u: &Upload) -> UpOwner {
        self.upload_verdict(id, u.ep.gen, u.ep.depth, &u.ep.token, &u.ssh_pids)
    }

    /// End the upload. Under the writer lock of the upload's OWN spawn, in
    /// this order: the upload is removed (no batch can write after this),
    /// then the end line that releases the remote `sed`, then the user's
    /// held input. What may be written is decided by the ownership verdict
    /// taken under that lock — never by the caller: nothing at all once the
    /// spawn is gone (a restarted tab's new shell is never written to), no
    /// terminator and no held input once its remote shell is not the one
    /// in front. `unblock` / `deliver` only ever narrow that further (an
    /// upload that verified or failed has no `sed` left to release).
    ///
    /// R10: of upload `tok` ONLY — the token the caller's decision was made
    /// for (an overdue upload, a refused line, a note): an upload that
    /// replaced it meanwhile is never ended, written for, or credited.
    fn inband_finish(&self, id: Uuid, tok: &str, why: &str, unblock: bool, deliver: bool) {
        self.inband_finish_as(id, tok, why, unblock, deliver, None);
    }

    /// `inband_finish`; `proven`: the remote shell itself just answered this
    /// upload (its verification, its platform reply) — it is in front.
    /// Otherwise (a timeout, a stood-down step, a refused write) held input
    /// is released only on POSITIVE transport evidence (J7): an upload with
    /// no process evidence (a WSL tab) after an ambiguous failure never
    /// releases what the user typed for the remote shell — it may be the
    /// local shell in front by now.
    ///
    /// R10: the end line's write is checked — when it fails, nothing held is
    /// released (the remote `sed` may still be reading: the held bytes would
    /// go into the upload). Returns whether THIS upload was ended here.
    ///
    /// R11 (Astra 4): `proven` is a claim about the moment the reply was
    /// read, not about later. It EXPIRES when the writer had to be waited
    /// for (someone else wrote to the tty meanwhile — the user's typing, a
    /// blocked write — and the shell in front may have changed) or when
    /// more than `PROOF_TTL` passed before the held bytes are written; the
    /// release then needs positive process evidence like any other.
    ///
    /// R12 (Astra medium): `proven` is the instant the reply was observed
    /// at ingest (`inband_note`), carried here — the proof's age counts
    /// from THEN.
    ///
    /// R12 (Astra 5): the upload's step injection is retired in the SAME
    /// writer hold, before anything held is written: a reader already typed
    /// (the shell parked in its reads, waiting for a payload this upload
    /// will never send) gets its neutral completion first — after a timeout
    /// in `Arch`/`Ready` too, not only a `Sending` terminator (R11 wrote the
    /// held bytes into the parked reads, then removed the entry).
    fn inband_finish_as(&self, id: Uuid, tok: &str, why: &str, unblock: bool, deliver: bool, proven: Option<Instant>) -> bool {
        let Some(gen) = uploads().get(&id).filter(|u| u.tok == tok).map(|u| u.ep.gen) else { return false };
        let writer = self.sessions.lock().get(&id).filter(|s| s.gen == gen).map(|s| s.writer.clone());
        let spawn_live = writer.is_some();
        // The writer is taken only when something may be written (J1): an
        // ending that writes nothing (the shell retired — called from the
        // hook ingest) never waits on a PTY write in progress. Stream writes
        // re-check the upload table under their writer, so its removal
        // below stops them either way.
        let mut waited = false;
        // R13 (Astra lock table): what is logged under the writer is written
        // after it (declared before the writer guard: dropped after it).
        let defer = super::nesthook::LogDefer::new();
        let mut guard = if unblock || deliver {
            writer.as_ref().map(|w| {
                w.try_lock().unwrap_or_else(|| {
                    waited = true;
                    #[cfg(test)]
                    super::testpoint::hit_for("finish-writer-contended", id);
                    w.lock()
                })
            })
        } else {
            None
        };
        // R15 integration (B2's closing contract): a terminal being deleted
        // gets neither the end line nor the held bytes — the writer is let
        // go unused (the upload still ends below; what it held is said).
        if guard.is_some() && super::nesthook::closing(id) {
            guard = None;
        }
        let fresh = |proven: Option<Instant>| proven.is_some_and(|at| !waited && proof_now(id).saturating_duration_since(at) <= PROOF_TTL);
        if proven.is_some() && !fresh(proven) {
            super::nesthook::emit_log(log::Level::Info, format!("terminal {id}: the remote shell's reply no longer vouches for it — the writer was busy since (held input needs process evidence now)"));
        }
        // Only the upload this was called for: one that replaced it while
        // the writer was awaited is not ended by it.
        let u = {
            let mut map = uploads();
            if map.get(&id).is_some_and(|u| u.tok == tok) {
                map.remove(&id)
            } else {
                None
            }
        };
        let Some(u) = u else { return false };
        #[cfg(test)]
        super::testpoint::hit_for("finish-upload-removed", id);
        let owner = if spawn_live { self.inband_owner_locked(id, &u) } else { UpOwner::SpawnGone };
        // R12 (Astra 5): the step goes first, in this writer hold (its
        // parked reader completed neutrally): nothing written after it can
        // be read as a payload line.
        let mut step_done = true;
        if let (Some(w), true) = (guard.as_mut(), owner != UpOwner::SpawnGone) {
            step_done = self.complete_upload_step_locked(id, tok, &mut ***w);
        }

        let evidenced = fresh(proven) || transport_proven(&u.ssh_pids);
        let deliver = deliver && evidenced;
        let mut delivered = false;
        if let (Some(w), UpOwner::Owns) = (guard.as_mut(), owner) {
            // The remote `sed` is released by the end line; a failed write
            // of it means the stream may still be reading the tty.
            let mut terminated = true;
            // R12 (Astra 5): in `Ready` the upload script may already be
            // reading for the stream too (its `ready` not yet observed):
            // its end line releases that read; at a prompt it is an inert
            // comment-plus-syntax-error line (`INBAND_TAIL`).
            // R13 (Astra 9): never after a reader whose completion failed
            // (`step_done` false: it is quarantined, its reads may still be
            // taking lines) — the end line's `\r` would be one of them.
            if unblock && step_done && matches!(u.phase, UpPhase::Sending(_) | UpPhase::Ready(_)) {
                terminated = w
                    .write_all(format!("\r{}{}\r", bootstrap::INBAND_END, bootstrap::INBAND_TAIL).as_bytes())
                    .and_then(|_| w.flush())
                    .is_ok();
                #[cfg(test)]
                super::testpoint::hit_for("upload-terminator-sent", id);
            }
            // (The stage after the end line, written or not.)
            #[cfg(test)]
            super::testpoint::hit_for("upload-terminator-written", id);
            // N2: judged AGAIN after the terminator's (blocking) write: the
            // held bytes go only to a shell still established in front.
            let still = self.inband_owner_locked(id, &u) == UpOwner::Owns && (fresh(proven) || transport_proven(&u.ssh_pids));
            if !u.held.is_empty() && deliver && still && terminated && step_done {
                delivered = w.write_all(&u.held).and_then(|_| w.flush()).is_ok();
                if delivered {
                    super::nesthook::emit_log(log::Level::Info, format!("terminal {id}: {} byte(s) typed during the holder install delivered", u.held.len()));
                }
            } else if !terminated || !step_done {
                super::nesthook::emit_log(log::Level::Info, format!("terminal {id}: the holder stream's end line could not be written (or a nested reader is quarantined) — nothing held is released after it"));
            }
            let _ = w.flush();
        }
        #[cfg(test)]
        {
            TEST_LAST_FINISH.lock().get_or_insert_with(HashMap::new).insert(id, (owner, u.held.len(), delivered));
        }
        if !u.held.is_empty() && !delivered {
            if owner != UpOwner::SpawnGone {
                super::nesthook::note_undelivered(id, &u.held);
            }
            super::nesthook::emit_log(log::Level::Info, format!(
                "terminal {id}: {} byte(s) typed for the remote shell during the holder install dropped — that shell is not in front ({owner:?})",
                u.held.len()
            ));
        }
        drop(guard);
        drop(defer);
        if owner == UpOwner::SpawnGone {
            // Its spawn is gone: the id's flags, status and injection (if
            // any) are a successor's now — none of them is touched.
            log::info!("terminal {id}: in-band holder install of an ended spawn dropped{}", if why.is_empty() { String::new() } else { format!(": {why}") });
            return true;
        }
        if !why.is_empty() {
            log::info!("terminal {id}: in-band holder install stopped: {why}");
            typed_promotion_done(id);
            let why = why.to_string();
            self.persist_status(id, |s| s.note = format!("not persistent: {why}"));
            // Its own step's injection only (R10: never another one in flight).
            self.remove_upload_step(id, tok);
        }
        // R12 (Opus A N4): what was not delivered is said — after the
        // stop's own status line, which it joins.
        self.flush_undelivered_notice(id);
        true
    }

    /// The spawn `gen` of terminal `id` is being torn down (exit, kill,
    /// restart, delete; `None` = the terminal itself is going): its upload,
    /// in any phase, ends NOW — nothing more is written for it, its held
    /// input is discarded (it was meant for a remote shell that is gone),
    /// and its stream worker stops at its next batch.
    pub(super) fn inband_on_teardown(&self, id: Uuid, gen: Option<u64>) {
        // The typed lane's per-spawn state ends with the spawn (a stale
        // exit of an older spawn never gets here with a successor live —
        // on_exit returns first): its kill phase, pending promotion and
        // open question.
        let current = self.sessions.lock().get(&id).map(|s| s.gen);
        if gen.is_none() {
            // The terminal itself is going: its episode binding with it.
            episode_bind_forget(id);
        }
        if gen.is_none() || current.is_none() || current == gen {
            self.persist_payload_stopped(id);
            self.persist_ask_forget(id);
        }
        let u = {
            let mut map = uploads();
            if map.get(&id).is_some_and(|u| gen.is_none_or(|g| u.ep.gen == g)) {
                map.remove(&id)
            } else {
                None
            }
        };
        let Some(u) = u else { return };
        log::info!(
            "terminal {id}: in-band holder install ended with its session ({} held byte(s) discarded)",
            u.held.len()
        );
        // Only this spawn's flags: a successor already running under the id
        // has its own.
        if self.sessions.lock().get(&id).is_none_or(|s| s.gen == u.ep.gen) {
            typed_promotion_done(id);
            self.persist_status(id, |s| {
                if s.note.starts_with("setting up") {
                    s.note.clear();
                }
            });
        }
    }

    /// J7: an upload step's payload found its episode gone (its guard
    /// failed under the writer): the upload ends now whatever it holds — the
    /// held input was for that remote shell and is discarded. Never writes
    /// (the caller holds the writer).
    ///
    /// R10: `upload` = the token of the upload the failed payload was a step
    /// of (None: not an upload step) — that upload only.
    ///
    /// R13 (Neon 1 F5): split at the writer. `inband_guard_failed_locked`
    /// ends the upload under the caller's writer hold (nothing logged, no
    /// status); `inband_guard_failed_after` says it and stands the payload
    /// down once no writer is held (`nesthook::AfterWriter::GuardFailed`).
    pub(super) fn inband_guard_failed_locked(&self, id: Uuid, upload: Option<&str>) -> Option<usize> {
        let u = {
            let mut map = uploads();
            if map.get(&id).is_some_and(|u| upload == Some(u.tok.as_str()) && matches!(u.phase, UpPhase::Arch | UpPhase::Ready(_))) {
                map.remove(&id)
            } else {
                None
            }
        };
        u.map(|u| {
            // (Said once the caller released the writer.)
            super::nesthook::note_undelivered(id, &u.held);
            u.held.len()
        })
    }

    /// R13 (Neon 1 F5): the rest of a failed guard, with NO writer held
    /// (`removed`: the held bytes of the upload `inband_guard_failed_locked`
    /// ended, if it ended one).
    pub(super) fn inband_guard_failed_after(&self, id: Uuid, removed: Option<usize>, why: &str) {
        if let Some(n) = removed {
            log::info!("terminal {id}: in-band holder install stopped: {why} ({n} held byte(s) discarded)");
            typed_promotion_done(id);
            let why = why.to_string();
            self.persist_status(id, |s| s.note = format!("not persistent: {why}"));
        }
        self.persist_payload_stopped(id);
    }

    /// The user typed at the prompt before an upload step's injection was
    /// typed (the injection stood down for good, under the writer lock):
    /// end the upload now instead of leaving its hold and its pending
    /// promotion to the timeout. Never writes (the caller holds the writer).
    ///
    /// R10: `upload` = the token of the upload the abandoned payload was a
    /// step of (None: not an upload step) — that upload only.
    ///
    /// R13 (Neon 1 F5): split at the writer — this part ends the upload
    /// under the caller's writer hold and returns whether it did;
    /// `inband_abandoned_after` says it and stands the payload down once
    /// no writer is held (`nesthook::AfterWriter::Abandoned`). R12 ran
    /// `persist_payload_stopped` → a status broadcast under the writer.
    pub(super) fn inband_abandoned_locked(&self, id: Uuid, upload: Option<&str>) -> bool {
        let mut map = uploads();
        if map.get(&id).is_some_and(|u| upload == Some(u.tok.as_str()) && matches!(u.phase, UpPhase::Arch | UpPhase::Ready(_)) && u.held.is_empty()) {
            map.remove(&id).is_some()
        } else {
            false
        }
    }

    /// R13 (Neon 1 F5): the rest of `inband_abandoned_locked`, with NO
    /// writer held.
    pub(super) fn inband_abandoned_after(&self, id: Uuid, removed: bool) {
        #[cfg(test)]
        super::testpoint::hit_for("abandoned-after", id);
        if removed {
            log::info!("terminal {id}: in-band holder install stopped: you typed at the prompt before it started");
            self.persist_status(id, |s| s.note = "not persistent: you typed at the prompt before the install started".into());
        }
        // A late payload (promotion, upload step, re-arm, kill phase) stood
        // down: its kill phase and pending promotion go (G5).
        self.persist_payload_stopped(id);
    }

    /// May the typed reattach splice the tab journal at `cut`? Only when
    /// every outer-scope command started since the cut is the episode's own
    /// opener (its replay by the reconnect, or the user re-typing it): the
    /// range then holds only the dead link's tail and the reconnect's noise.
    /// Anything else the user ran in the tab meanwhile stays.
    fn typed_splice_allowed(&self, id: Uuid, cut: u64, file: &PersistFile) -> bool {
        if file.typed_host.is_empty() {
            return false;
        }
        // `left_off` is a journal offset: meaningful only in the revision it
        // was taken in (a splice or compaction since moved every offset).
        let rev = self.journal(id).map(|j| j.lock().revision()).ok();
        let left_off = file.typed_left_off.filter(|(_, r)| Some(*r) == rev).map(|(o, _)| o);
        let map = self.blocks.lock();
        let Some(store) = map.get(&id) else { return false };
        let ok = typed_range_clean(store.recs.iter().map(|r| (r.start_off, r.cmd.as_str())), cut, left_off, &file.typed_host);
        if !ok {
            let seen: Vec<String> = store
                .recs
                .iter()
                .filter(|r| r.start_off >= cut)
                .map(|r| format!("{}@{}", r.cmd.chars().take(30).collect::<String>(), r.start_off))
                .collect();
            log::info!("terminal {id}: typed reattach keeps the tab as it is — the tab ran other commands since the checkpoint: {seen:?}");
        }
        ok
    }
}

// ─────────────────────────── pending remote kills ───────────────────────────

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct PendingKill {
    program: String,
    args: Vec<String>,
    id: Uuid,
    hashes: Vec<String>,
    at_ms: u64,
    tries: u32,
    /// The host refused BatchMode: NEVER retried on a timer (repeated
    /// failed logins get an IP banned). It is carried out in-band by the
    /// next interactive (typed) connection to the same host.
    #[serde(default)]
    interactive: bool,
    /// Earliest next try (exponential backoff for the others).
    #[serde(default)]
    next_ms: u64,
    /// When an interactive connection last carried it in-band. In flight
    /// is not done: it stays queued until that connection's authenticated
    /// acknowledgement ("killed"/"absent") arrives.
    #[serde(default)]
    handed_ms: u64,
    /// R15 (B1, Astra 5): the holder instance this kill is for (empty:
    /// never learned — resolved by a fresh, complete listing when it runs,
    /// `end_remote_now`, `pending_kill_run`). Every retry is qualified with it.
    #[serde(default)]
    inst: String,
    /// R15 (B1, Opus A nit): a typed session's kill (the tab that owned
    /// it) — never run while the experimental typed lane is off; it stays
    /// queued.
    #[serde(default)]
    typed: Option<Uuid>,
    /// R16 (B4, Astra 6): the entry's format. 0: written before R16 — its
    /// origin (typed or not) is unrecorded and is classified when the queue
    /// is read (`pending_classify`), never assumed.
    #[serde(default)]
    v: u32,
    /// R16 (B4, Astra 6): the entry's revision, minted when it is queued and
    /// replaced when its instance is resolved. Its identity is (host, remote
    /// id, instance) — immutable; a worker's outcome is merged only into the
    /// entry of the same identity AND revision (a newer entry of the same
    /// session, or of a replacement under the same id, is never touched).
    #[serde(default)]
    rev: u64,
}

/// R16 (B4): the queue entries' current format.
const PENDING_V: u32 = 1;

/// R16 (B4, Astra 6): a queued kill's immutable identity — (host, remote
/// session id, holder instance; empty: never learned).
type PendingKey = (String, Uuid, String);

fn pending_key(p: &PendingKill) -> PendingKey {
    (host_key(&p.program, &p.args), p.id, p.inst.clone())
}

/// R16 (B4): a fresh queue-entry revision (never 0).
fn pending_rev() -> u64 {
    (Uuid::new_v4().as_u128() as u64) | 1
}

/// R15 (B1): one remote incarnation a Kill/Delete ends.
#[derive(Clone)]
pub(super) struct KillTarget {
    sid: Uuid,
    /// The holder instance it runs (empty: never learned).
    inst: String,
    file: PersistFile,
    program: String,
    args: Vec<String>,
    /// A typed session's: the tab that owned it (the experimental lane).
    typed: Option<Uuid>,
}

/// When a failed kill is tried again (pure): 10 min, doubling, at most 6 h.
pub(crate) fn pending_backoff_ms(tries: u32) -> u64 {
    (600_000u64 << tries.min(6)).min(6 * 3600 * 1000)
}

/// Run one kill now; on an ambiguous outcome queue it — never on a timer
/// for an auth refusal.
///
/// R15 (B1, Astra 5): for the holder instance the target ran (or, never
/// learned, the one a fresh complete listing shows — `end_remote_now`, `pending_kill_run`):
/// never an unqualified kill. A typed session's kill is only queued while
/// the experimental typed lane is off.
fn end_remote_now(t: &KillTarget, hashes: &[String]) {
    let (program, args, sid) = (t.program.as_str(), t.args.as_slice(), t.sid);
    if t.typed.is_some_and(|tab| !typed_lane_on(tab)) {
        log::info!("remote session {sid}: a typed session — {TYPED_LANE_OFF}; its end is queued");
        pending_kill_add(t, hashes, false);
        return;
    }
    // Probe hook (isolated data dirs only): a slow kill, so a probe can
    // restart the terminal while this kill is still on its way.
    if crate::state::data_dir_overridden() {
        if let Some(ms) = std::fs::read_to_string(crate::state::data_dir().join("test-kill-delay-ms"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            std::thread::sleep(Duration::from_millis(ms.min(60_000)));
        }
    }
    // R16 (B4, Astra 6): an instance never learned (an unsettled creation)
    // is resolved by a fresh, complete listing FIRST — and the resolved
    // instance is QUEUED (persisted) before the kill is attempted: a
    // transient failure then retries exactly that instance, never whatever
    // a later listing shows under the id (a replacement). R15 resolved it
    // in a local only, and queued the empty instance.
    let mut t = t.clone();
    let mut queued: Option<u64> = None;
    if t.inst.is_empty() {
        match listed_now(program, args, hashes, sid) {
            Listed::Inst(i) => {
                t.inst = i;
                queued = Some(pending_kill_add(&t, hashes, false));
                #[cfg(test)]
                super::testpoint::hit_for("kill-inst-queued", sid);
            }
            Listed::Absent => {
                log::info!("remote session {sid} ended (the host lists no such session)");
                #[cfg(test)]
                super::testpoint::hit_for("end-remote-done", sid);
                return;
            }
            Listed::Unknown(why) => {
                log::info!("remote session {sid}: could not end it now ({why}) — queued");
                pending_kill_add(&t, hashes, false);
                #[cfg(test)]
                super::testpoint::hit_for("end-remote-done", sid);
                return;
            }
        }
    }
    let key: PendingKey = (host_key(program, args), sid, t.inst.clone());
    match remote_kill_for(program, args, sid, hashes, &t.inst) {
        Ok(_) => {
            log::info!("remote session {sid} ended");
            if let Some(rev) = queued {
                pending_settle(&key, rev, |_| None);
            }
        }
        // The instance it ran is gone (another runs under the id): nothing
        // of this incarnation is left to end.
        Err(KillErr::Replaced(other)) => {
            log::info!("remote session {sid}: already gone (instance {other} runs under the id now — left alone)");
            if let Some(rev) = queued {
                pending_settle(&key, rev, |_| None);
            }
        }
        Err(KillErr::NoKeyAuth) => {
            log::info!(
                "remote session {sid}: the host needs a password — it will be ended the next time you ssh there from Pulse (never retried in the background)"
            );
            match queued {
                Some(rev) => pending_settle(&key, rev, |mut p| {
                    p.interactive = true;
                    Some(p)
                }),
                None => {
                    pending_kill_add(&t, hashes, true);
                }
            }
        }
        Err(e) => {
            log::info!("remote session {sid}: could not end it now ({}) — queued", e.text());
            if queued.is_none() {
                pending_kill_add(&t, hashes, false);
            }
        }
    }
    #[cfg(test)]
    super::testpoint::hit_for("end-remote-done", sid);
}

/// R16 (B4, Astra 6): settle queue entry `key` at revision `rev` — `f`
/// maps it to its new state (None: done, removed). An entry of another
/// identity or revision (re-queued, resolved or acknowledged meanwhile) is
/// left exactly as it is.
fn pending_settle(key: &PendingKey, rev: u64, f: impl FnOnce(PendingKill) -> Option<PendingKill>) {
    let _g = PENDING_LOCK.lock();
    let mut v = pending_load();
    let Some(pos) = v.iter().position(|p| pending_key(p) == *key && p.rev == rev) else { return };
    if let Some(p) = f(v.remove(pos)) {
        v.insert(pos, p);
    }
    pending_save(&v);
}

/// R16 (B4, Astra 6): a queued kill whose instance was never learned is
/// resolved (instance `inst`, from a fresh complete listing) — persisted
/// in the queue BEFORE the kill is attempted, as a new revision of the
/// entry. None: the entry changed or went meanwhile (it is no longer this
/// worker's to run), or another entry already carries that instance.
fn pending_resolve(p: &PendingKill, inst: &str) -> Option<u64> {
    let _g = PENDING_LOCK.lock();
    let mut v = pending_load();
    let key = pending_key(p);
    let pos = v.iter().position(|q| pending_key(q) == key && q.rev == p.rev)?;
    let resolved: PendingKey = (key.0.clone(), key.1, inst.to_string());
    if v.iter().any(|q| pending_key(q) == resolved) {
        // Already queued for that very instance: this one is a duplicate.
        v.remove(pos);
        pending_save(&v);
        return None;
    }
    let rev = pending_rev();
    v[pos].inst = inst.to_string();
    v[pos].rev = rev;
    pending_save(&v);
    Some(rev)
}

static PENDING_NEXT: Mutex<Option<Instant>> = Mutex::new(None);

fn pending_path() -> std::path::PathBuf {
    crate::state::data_dir().join("holder-pending-kills.json")
}

/// The remote ids with a kill queued (their end is already in hand).
fn pending_ids() -> HashSet<Uuid> {
    let _g = PENDING_LOCK.lock();
    pending_load().into_iter().map(|p| p.id).collect()
}

fn pending_load() -> Vec<PendingKill> {
    let mut v: Vec<PendingKill> = std::fs::read(pending_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if v.iter().any(|p| p.v < PENDING_V) {
        let records = pending_local_records();
        for p in v.iter_mut().filter(|p| p.v < PENDING_V) {
            pending_classify(p, &records);
        }
    }
    v
}

/// R16 (B4, Astra 6): the typed-or-not origin a local checkpoint gives
/// each remote id it names — (hold id → the owning tab for a typed
/// session's record, None for a Pulse ssh terminal's).
fn pending_local_records() -> HashMap<Uuid, Option<Uuid>> {
    let Ok(rd) = std::fs::read_dir(crate::state::journals_dir()) else { return HashMap::new() };
    rd.flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let fid = Uuid::parse_str(n.strip_suffix(".remote.json")?).ok()?;
            let f = PersistFile::load(fid);
            let typed = (!f.typed_host.is_empty()).then(|| f.owner.unwrap_or(Uuid::nil()));
            Some((f.hold_id_or(fid), typed))
        })
        .collect()
}

/// R16 (B4, Astra 6): a queue entry written before R16 records neither its
/// origin nor its instance. Migrated EXPLICITLY (pure but for `records`):
/// a local checkpoint that names its remote id says whether it is a typed
/// session's (its tab) or a Pulse ssh terminal's; with none (its record
/// deleted with its terminal), its origin is UNKNOWN — classified as a
/// typed session's (`Uuid::nil()`, no tab), so it waits while the
/// experimental typed lane is off, as a typed session's kill does. R15's
/// `typed.is_none_or(..)` ran every unclassified entry. Its instance stays
/// unlearned: resolved, and persisted, by a complete listing before any
/// kill (`pending_kill_run`). Its revision is minted here.
fn pending_classify(p: &mut PendingKill, records: &HashMap<Uuid, Option<Uuid>>) {
    if p.typed.is_none() {
        p.typed = match records.get(&p.id) {
            Some(origin) => *origin,
            None => Some(Uuid::nil()),
        };
    }
    if p.rev == 0 {
        p.rev = pending_rev();
    }
    p.v = PENDING_V;
}

fn pending_save(v: &[PendingKill]) {
    if v.is_empty() {
        let _ = std::fs::remove_file(pending_path());
        return;
    }
    if let Ok(data) = serde_json::to_vec(v) {
        if let Err(e) = super::privfile::write_durable(&pending_path(), &data, false) {
            log::warn!("queued remote kills not saved: {e}");
        }
    }
}

static PENDING_LOCK: Mutex<()> = Mutex::new(());

/// TEST ONLY: the queue file is shared by every test of this process —
/// tests that run the pump (or make entries due) hold this for their whole
/// run, so no other one's pump runs their entries (or theirs another's).
#[cfg(test)]
pub(super) static TEST_QUEUE_LOCK: Mutex<()> = Mutex::new(());

/// Queue the kill of `t` (its identity: host, remote id, instance) and
/// return the new entry's revision. R16 (B4, Astra 6): it replaces only an
/// entry of the SAME identity — R15 replaced any entry of the remote id, so
/// a replacement's kill dropped (or was dropped by) its predecessor's.
fn pending_kill_add(t: &KillTarget, hashes: &[String], interactive: bool) -> u64 {
    let _g = PENDING_LOCK.lock();
    let mut v = pending_load();
    let key: PendingKey = (host_key(&t.program, &t.args), t.sid, t.inst.clone());
    v.retain(|p| pending_key(p) != key);
    let rev = pending_rev();
    v.push(PendingKill {
        program: t.program.clone(),
        args: t.args.clone(),
        id: t.sid,
        hashes: hashes.to_vec(),
        at_ms: now_ms(),
        tries: 0,
        interactive,
        next_ms: now_ms() + pending_backoff_ms(0),
        handed_ms: 0,
        inst: t.inst.clone(),
        typed: t.typed,
        v: PENDING_V,
        rev,
    });
    pending_save(&v);
    rev
}

/// A queued kill was acknowledged (the holder said it ended the session,
/// or that no such session exists): done.
fn pending_ack(id: Uuid) -> bool {
    let _g = PENDING_LOCK.lock();
    if !pending_path().exists() {
        return false;
    }
    let mut v = pending_load();
    let n = v.len();
    v.retain(|p| p.id != id);
    let hit = v.len() != n;
    if hit {
        pending_save(&v);
    }
    hit
}

/// How long an in-band kill handed to one connection waits for its
/// acknowledgement before another connection may carry it again.
const HAND_AGAIN_MS: u64 = 10 * 60 * 1000;

/// Which queued kills an interactive connection to `key`'s host carries
/// in-band, and the queue to save afterwards (pure). Handed kills STAY in
/// that queue: only an acknowledgement removes one.
/// Most kills one in-band kill phase carries (its script is one line, and
/// a nested payload line has a hard limit): more wait for the next phase,
/// which the "done" of this one starts.
pub(crate) const KILLS_PER_PAYLOAD: usize = 6;

fn pending_hand(mut v: Vec<PendingKill>, key: &str, now: u64) -> (Vec<PendingKill>, Vec<Uuid>) {
    let ids = v
        .iter_mut()
        .filter(|p| p.interactive && host_key(&p.program, &p.args) == key && now.saturating_sub(p.handed_ms) >= HAND_AGAIN_MS)
        .take(KILLS_PER_PAYLOAD)
        .map(|p| {
            p.handed_ms = now;
            p.id
        })
        .collect();
    (v, ids)
}

/// Kills waiting for an interactive connection to `key`'s host, handed to
/// that connection — still queued until acknowledged.
fn pending_hand_interactive(key: &str) -> Vec<Uuid> {
    let _g = PENDING_LOCK.lock();
    if !pending_path().exists() {
        return Vec::new();
    }
    let (queue, ids) = pending_hand(pending_load(), key, now_ms());
    if !ids.is_empty() {
        pending_save(&queue);
    }
    ids
}

/// Retry queued kills every 10 minutes. A kill stays queued until it is
/// acknowledged ("killed") or verified absent — never dropped by age: the
/// holder's idle reap does not end a session with a program running.
fn pending_kill_pump() {
    {
        let mut next = PENDING_NEXT.lock();
        let now = Instant::now();
        if next.is_some_and(|n| now < n) {
            return;
        }
        *next = Some(now + Duration::from_secs(60));
    }
    if !pending_path().exists() {
        return; // nothing queued: no thread
    }
    if PUMP_RUNNING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return; // the previous run is still on its way
    }
    let _ = std::thread::Builder::new()
        .name("holder-pending-kills".into())
        .spawn(|| {
            pending_pump_run(pending_kill_run);
            PUMP_RUNNING.store(false, std::sync::atomic::Ordering::Release);
        });
}

static PUMP_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// One queued kill's try: R15 (B1, Astra 5) — for the instance it was
/// queued for (never learned: resolved by a fresh complete listing), never
/// unqualified.
///
/// R16 (B4, Astra 6): an instance never learned is resolved by a complete
/// listing and PERSISTED in the entry (a new revision, `pending_resolve`)
/// before the kill: every later retry is for exactly that instance. `p`
/// carries the resolved identity and revision back to the merge.
fn pending_kill_run(p: &mut PendingKill) -> Result<(), KillErr> {
    if p.inst.is_empty() {
        match listed_now(&p.program, &p.args, &p.hashes, p.id) {
            Listed::Inst(i) => match pending_resolve(p, &i) {
                Some(rev) => {
                    p.inst = i;
                    p.rev = rev;
                    #[cfg(test)]
                    super::testpoint::hit_for("kill-inst-queued", p.id);
                }
                // Not this run's entry any more: nothing is sent.
                None => return Err(KillErr::Failed("the queued kill changed meanwhile".into())),
            },
            Listed::Absent => {
                log::info!("queued remote session {} ended (the host lists no such session)", p.id);
                return Ok(());
            }
            Listed::Unknown(why) => return Err(KillErr::Failed(why)),
        }
    }
    let res = remote_kill_for(&p.program, &p.args, p.id, &p.hashes, &p.inst).map(|_| ());
    match &res {
        Ok(()) => log::info!("queued remote session {} ended", p.id),
        Err(KillErr::NoHolder) => log::info!("queued remote session {}: no holder build known for the host yet — kept", p.id),
        Err(_) => {}
    }
    res
}

/// One run of the queue: choose the due kills UNDER `PENDING_LOCK`, run
/// them (`kill`: blocking ssh, up to 25 s each) with NO lock held, merge
/// the outcomes back under the lock. Nothing else in Pulse ever waits on
/// an ssh because of the queue. A kill stays queued until it is
/// acknowledged or verified absent — never dropped for age (the holder
/// never reaps a session with something running in it).
fn pending_pump_run(kill: impl Fn(&mut PendingKill) -> Result<(), KillErr>) {
    let now = now_ms();
    let due: Vec<PendingKill> = {
        let _g = PENDING_LOCK.lock();
        pending_load().into_iter().filter(|p| pending_due(p, now)).collect()
    };
    if due.is_empty() {
        return;
    }
    let mut outcomes = Vec::new();
    for mut p in due {
        // The builds the host is known to have NOW (a later delivery may
        // have put one there since the kill was queued).
        let entry = host_get(&host_key(&p.program, &p.args));
        let (fresh, _) = super::Core::usable_hashes(entry.as_ref(), &PersistFile::default());
        if !fresh.is_empty() {
            p.hashes = fresh;
        }
        let res = kill(&mut p);
        #[cfg(test)]
        super::testpoint::hit_for("pending-kill-ran", p.id);
        outcomes.push((pending_key(&p), p.rev, pending_after(p, res, now)));
    }
    let _g = PENDING_LOCK.lock();
    let mut v = pending_load();
    if pending_merge(&mut v, outcomes) {
        pending_save(&v);
    }
}

/// Fold a run's outcomes into the queue as it is NOW (pure): an entry
/// acknowledged, removed or re-handed meanwhile keeps that newer state;
/// None = done (removed). True = the queue changed.
///
/// R16 (B4, Astra 6): an outcome is for exactly the entry it ran — the same
/// identity (host, remote id, instance) AND revision. R15 matched the remote
/// id alone: the outcome for instance A removed or overwrote a newer entry
/// for B queued under the same id meanwhile.
fn pending_merge(v: &mut Vec<PendingKill>, outcomes: Vec<(PendingKey, u64, Option<PendingKill>)>) -> bool {
    let mut changed = false;
    for (key, rev, out) in outcomes {
        let Some(pos) = v.iter().position(|p| pending_key(p) == key && p.rev == rev) else { continue };
        changed = true;
        match out {
            None => {
                v.remove(pos);
            }
            Some(mut p) => {
                p.handed_ms = p.handed_ms.max(v[pos].handed_ms);
                p.interactive |= v[pos].interactive;
                v[pos] = p;
            }
        }
    }
    changed
}

/// May a queued kill be tried on the timer now? (pure) Never one the host
/// refused for want of key auth: repeated failed logins get an IP banned.
///
/// R15 (B1, Opus A nit): never a typed session's while the experimental
/// typed lane is off (it stays queued for a run that opts in).
fn pending_due(p: &PendingKill, now: u64) -> bool {
    !p.interactive && p.next_ms <= now && p.typed.is_none_or(typed_lane_on)
}

/// What a queued kill becomes after one try (pure): None = done — only a
/// positive answer (the holder ended it, or verified there is no such
/// session). Not knowing a holder build for the host proves nothing about
/// the session: it stays queued, backing off.
fn pending_after(mut p: PendingKill, res: Result<(), KillErr>, now: u64) -> Option<PendingKill> {
    match res {
        Ok(()) => None,
        Err(KillErr::NoKeyAuth) => {
            p.interactive = true; // never again on a timer
            Some(p)
        }
        // R15 (B1): the instance this kill was for is gone — another runs
        // under the id, and was left alone: nothing of it is left to end.
        Err(KillErr::Replaced(_)) => None,
        Err(KillErr::Failed(_) | KillErr::NoHolder | KillErr::OldBuild) => {
            p.tries += 1;
            p.next_ms = now + pending_backoff_ms(p.tries);
            Some(p)
        }
    }
}

#[cfg(test)]
#[path = "r10_b_tests.rs"]
mod r10_b_tests;
#[cfg(test)]
#[path = "r11_b1_tests.rs"]
mod r11_b1_tests;
#[cfg(test)]
#[path = "r12_b1_tests.rs"]
mod r12_b1_tests;
#[cfg(test)]
#[path = "r13_b_tests.rs"]
mod r13_b_tests;
#[cfg(test)]
#[path = "r14_b_tests.rs"]
mod r14_b_tests;
#[cfg(test)]
#[path = "r15_b_tests.rs"]
mod r15_b_tests;
#[cfg(test)]
#[path = "r16_b_tests.rs"]
mod r16_b_tests;
#[cfg(test)]
#[path = "r16_int_tests.rs"]
mod r16_int_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_args_put_batchmode_first_and_force_no_tty() {
        let a = side_args(
            &["-o".into(), "BatchMode=no".into(), "-t".into(), "-p".into(), "2222".into(), "u@h".into()],
            "sh -c 'x'",
        );
        let bm = a.iter().position(|x| x == "BatchMode=yes").unwrap();
        let user_bm = a.iter().position(|x| x == "BatchMode=no").unwrap();
        assert!(bm < user_bm, "ours first: ssh keeps the FIRST occurrence");
        let t = a.iter().position(|x| x == "-t").unwrap();
        let tt = a.iter().position(|x| x == "-T").unwrap();
        assert!(tt > t, "-T after the user's -t: the last tty flag wins");
        assert!(a.contains(&"RequestTTY=no".to_string()));
        assert_eq!(&a[a.len() - 2..], &["u@h".to_string(), "sh -c 'x'".to_string()]);
    }

    #[test]
    fn machine_names_map_to_bundled_arches_only() {
        for m in ["sparc64", "armv7l", "i686", ""] {
            assert!(bin_for_machine(m).is_none(), "{m}");
        }
        // x86_64/aarch64 resolve when bundled (a build without the holder
        // simply has none).
        if bundled() {
            assert!(bin_for_machine("x86_64").is_some() || bin_for_machine("aarch64").is_some());
        }
        // A release build (PULSE_REQUIRE_HOLDERS=1 at compile time) carries
        // BOTH, and each manifest entry is the hash of the embedded bytes.
        if option_env!("PULSE_REQUIRE_HOLDERS") == Some("1") {
            for b in bins() {
                assert!(!b.bytes.is_empty(), "{} holder missing from a release build", b.arch);
                assert_eq!(pulse_hold::sha256_hex(b.bytes), b.sha, "{} manifest disagrees with its bytes", b.arch);
            }
        }
        for b in bins().iter().filter(|b| !b.bytes.is_empty()) {
            assert_eq!(pulse_hold::sha256_hex(b.bytes), b.sha);
        }
    }

    #[test]
    fn checkpoint_file_round_trips_and_names_the_since() {
        let mut f = PersistFile { v: 1, ..Default::default() };
        assert_eq!(f.since(), None);
        f.inst = "ab12".into();
        f.mark = Some(9);
        assert_eq!(f.since().as_deref(), Some("ab12:9"));
        let s = new_secret();
        f.secret = pulse_hold::hex(&s);
        assert_eq!(f.secret_bytes(), Some(s));
        let back: PersistFile = serde_json::from_slice(&serde_json::to_vec(&f).unwrap()).unwrap();
        assert_eq!(back, f);
        // An older/newer file (missing/extra fields) still loads.
        let old: PersistFile = serde_json::from_str(r#"{"secret":"00","future":1}"#).unwrap();
        assert!(old.secret_bytes().is_none() && !old.session_live);
    }

    /// INVARIANT 3 (power cut): never checkpoint a mark the disk does not
    /// hold yet.
    #[test]
    fn checkpoint_never_ahead_of_durable_bytes() {
        let m = MarkRec { inst: "ab".into(), m: 7, off: 5000, alt: false };
        assert_eq!(checkpoint_candidate(Some(&m), 4999, None), None, "not durable yet");
        assert_eq!(checkpoint_candidate(Some(&m), 5000, None), Some(m.clone()), "durable exactly");
        assert_eq!(checkpoint_candidate(Some(&m), 9000, Some(6)), Some(m.clone()));
        assert_eq!(checkpoint_candidate(Some(&m), 9000, Some(7)), None, "already the checkpoint");
        assert_eq!(checkpoint_candidate(None, 9000, None), None);
        // Streaming-time marks never become checkpoints (ConPTY may paint
        // output across them); quiet ones do.
        assert!(!accept_as_checkpoint(&verbs::MarkInfo { m: 1, idle: false }));
        assert!(accept_as_checkpoint(&verbs::MarkInfo { m: 2, idle: true }));
    }

    /// INVARIANT 6 (+1): the held remote command carries the holder token and
    /// the session id — never the session secret (that is typed after
    /// `hauth`, inside the encrypted stream) — keeps the bootstrap's
    /// login-shell-safe charset, and falls through to EXACTLY today's body.
    #[test]
    fn held_bootstrap_never_carries_the_secret_and_falls_through_to_today() {
        let rc = b"# rc\n__TC_TOK='abc'\n";
        let held = bootstrap::HeldSpawn {
            id: Uuid::nil(),
            htok: "0123456789abcdef".into(),
            since: Some("a1b2c3:42".into()),
            hashes: vec!["eba6ee0c157d".into(), "1111aaaa2222".into()],
            reap_days: 14,
        };
        // The REAL runtime of this spawn: its secret and its holder token
        // must appear nowhere on the remote command line (argv is world-
        // readable); only the one-shot nonce does.
        let plan = PersistPlan {
            spawn: held.clone(),
            secret: new_secret(),
            file: PersistFile::default(),
            program: "ssh".into(),
            args: vec!["h".into()],
            expect_reattach: false,
            staged: Staged::default(),
            rc_token: String::new(),
            reused_pending: false,
            attach_tokens: Vec::new(),
            auth: None,
        };
        let rt = PersistRt::from_plan(Uuid::nil(), 1, plan, 0);
        let cmd = bootstrap::ssh_remote_command_held(rc, &held);
        assert!(!cmd.contains(&pulse_hold::hex(&rt.secret)), "the secret is never on argv");
        assert!(!cmd.contains(&rt.htok), "the verb token is never on argv");
        assert!(cmd.contains(&rt.nonce) && rt.nonce != rt.htok, "argv carries only the nonce");
        assert!(cmd.find("__phok \"$h\"").unwrap() < cmd.find("exec \"$h\" attach").unwrap(), "the path is trusted before the exec");
        // Round 2 (A2): nothing ever asks the host to end "whatever holds
        // this id" — a new session gets a new id instead.
        assert!(!cmd.contains("--fresh"));
        assert!(cmd.starts_with("sh -c '") && cmd.ends_with('\''));
        let body = &cmd[7..cmd.len() - 1];
        assert!(!body.contains('\'') && !body.contains('!') && !body.contains('\\'));
        assert!(body.contains("PULSE_HTOK=0123456789abcdef"));
        assert!(body.contains("--since a1b2c3:42"));
        assert!(body.contains("attach --id 00000000-0000-0000-0000-000000000000 --create"));
        let first = body.find("eba6ee0c157d").unwrap();
        assert!(first < body.find("1111aaaa2222").unwrap(), "current build first");
        // Without a holder the body is today's, verbatim, after the branch.
        let today = bootstrap::ssh_bootstrap_body(rc);
        let tail = today.split_once("2>/dev/null; ").unwrap().1;
        assert!(body.ends_with(tail), "held body must end with today's fallback");
        // Unsafe ids/hashes never reach the shell.
        let bad = bootstrap::HeldSpawn {
            hashes: vec!["x;rm -rf ~".into()],
            ..held
        };
        let b = bootstrap::ssh_bootstrap_body_held(rc, &bad);
        assert!(!b.contains("rm -rf") && !b.contains("attach --id"));
    }

    /// Phase 2: the typed lane's pure pieces — the opener argv (the father's
    /// `ssh -i "C:\...\hosting.pem" ubuntu@host` shape included), the stable
    /// per-(terminal, host) session id, and a promotion payload that fits
    /// the reader's canonical-mode line limit, carries the session secret
    /// nowhere, and keeps the injected token.
    #[test]
    fn typed_lane_pieces() {
        let (prog, args) =
            tracker::typed_ssh_argv(r#"ssh -i "C:\Users\dad\keys\hosting.pem" ubuntu@3.1.2.3"#).unwrap();
        assert_eq!(prog, "ssh");
        assert_eq!(args, vec!["-i".to_string(), r"C:\Users\dad\keys\hosting.pem".into(), "ubuntu@3.1.2.3".into()]);
        assert!(tracker::typed_ssh_argv("ssh host uptime").is_none(), "a remote command is not a login");
        assert!(tracker::typed_ssh_argv("sudo su").is_none());
        let t = Uuid::new_v4();
        let a = typed_session_id(t, "ssh\u{1f}h1");
        assert_eq!(a, typed_session_id(t, "ssh\u{1f}h1"), "stable across reconnects");
        assert_ne!(a, typed_session_id(t, "ssh\u{1f}h2"));
        assert_ne!(a, typed_session_id(Uuid::new_v4(), "ssh\u{1f}h1"));
        let held = bootstrap::HeldSpawn {
            id: a,
            htok: "0123456789abcdef".into(),
            since: Some("ab12:3".into()),
            hashes: vec!["eba6ee0c157d".into()],
            reap_days: 14,
        };
        let plan = PersistPlan {
            spawn: held.clone(),
            secret: new_secret(),
            file: PersistFile::default(),
            program: "ssh".into(),
            args: vec!["h".into()],
            expect_reattach: false,
            staged: Staged::default(),
            rc_token: String::new(),
            reused_pending: false,
            attach_tokens: Vec::new(),
            auth: None,
        };
        let rt = PersistRt::from_plan(a, 1, plan, 0);
        let extras = bootstrap::TypedExtras { login_root: false, ..Default::default() };
        let script = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &held, &extras);
        // N7: a NEW held shell is hooked with its OWN token, never the
        // login shell's (whose counter its records would share).
        assert!(script.contains("__TC_TOK='c0ffee00c0ffee00'"), "the created shell carries its own token");
        assert!(!script.contains("__TC_TOK='feedfacecafebeef'"), "never the login shell's");
        assert!(bootstrap::typed_promotion_script("feedfacecafebeef", "feedfacecafebeef", &held, &extras).is_empty(), "no promotion reuses the login token");
        assert!(script.contains(&format!("attach --id {a} --create")));
        assert!(script.contains("--since ab12:3"));
        assert!(!script.contains(&pulse_hold::hex(&rt.secret)), "the real secret is nowhere in the payload");
        assert!(!script.contains(&rt.htok), "nor the verb token");
        assert!(script.contains(r#"[ "$(id -u)" != 0 ] || [ -n "" ]"#), "a root shell is not promoted for a non-root login");
        assert!(script.find("__phok \"$__h\"").unwrap() < script.find("exec \"$__h\"").unwrap());
        assert!(
            script.contains(r#"[ -z "${PULSE_HOLD_ID-}" ]"#),
            "a shell already inside a holder is never promoted again"
        );
        // K5 (found by the probes): the REATTACH promotion is the longest —
        // it carries `--since` and both builds. Its token-guarded payload
        // must fit too, at the longest values it can have.
        let worst = bootstrap::HeldSpawn {
            id: a,
            htok: "0123456789abcdef".into(),
            since: Some(format!("{}:{}", "f".repeat(12), u64::MAX)),
            hashes: vec!["eba6ee0c157d".into(), "0123456789ab".into()],
            reap_days: 14,
        };
        let long = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &worst, &bootstrap::TypedExtras { login_root: true, ..Default::default() });
        // M5: NOTHING runs before the token check — not the trust helpers'
        // definitions, not the final `unset` — and it is silent under `set -u`.
        for s in [&script, &long] {
            assert!(s.starts_with(r#"if [ "${__TC_TOK-}" = feedfacecafebeef ]; then "#), "M5: the promotion starts with its own shell's check: {s}");
            assert!(s.ends_with(&format!("unset __pr __h; {}\nfi\n", bootstrap::SH_TRUST_END)), "M5: everything, the final unset included, is inside the check");
            // (found by the M5 live check) the temp file is the LAST
            // condition: a root shell refused promotion created it and
            // never reached the branch that removes it.
            let mk = s.find("&& __pr=$(mktemp 2>/dev/null); then\n").expect("mktemp is the last condition");
            assert!(s.find("[ -z \"${PULSE_HOLD_ID-}\" ]").unwrap() < mk && s.find("[ \"$(id -u)\" != 0 ]").unwrap() < mk, "every refusal is decided before the temp file exists");
            let trust = s.find("__ppt()").expect("the trust helpers");
            assert!(trust > s.find("; then ").unwrap(), "M5: the helpers are defined only inside the check");
            for user_name in [" pt()", "\npt()", " hok()", "\nhok()", "{ pt ", " hok \""] {
                assert!(!s.contains(user_name), "M5: no un-namespaced helper ({user_name:?}) clobbers a user function");
            }
        }
        let linj = bootstrap::nested_injection_with(&long);
        assert!(
            linj.within_line_limit(),
            "the reattach promotion must fit the reader's line limit: {:?} (max {})",
            linj.payload_lines().iter().map(|l| l.len()).collect::<Vec<_>>(),
            bootstrap::NESTED_LINE_MAX
        );
        let inj = bootstrap::nested_injection_with(&script);
        assert!(
            inj.within_line_limit(),
            "promotion must fit the reader's line limit: {:?}",
            inj.payload_lines().iter().map(|l| l.len()).collect::<Vec<_>>()
        );
        // Round 2 (A12): kills the side lane could not do run in-band in a
        // payload of their OWN (the promotion fills the line budget), each
        // acknowledged under its one-shot token ("killed"/"absent" only), and
        // the payload ends with "done" — the cue to promote.
        let killed: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
        let ks = bootstrap::typed_kill_script(&held.hashes, &killed, "a1a2a3a4a5a6a7a8", false);
        for k in &killed {
            assert!(ks.contains(&format!("kill --id {k}")));
            let ack = pulse_hold::hex(format!(r#"{{"kind":"kill","text":"killed {k}"}}"#).as_bytes());
            assert!(ks.contains(&format!("7717;a1a2a3a4a5a6a7a8;hnote;{ack}")), "a kill is acknowledged under the ack token");
        }
        let done = pulse_hold::hex(r#"{"kind":"kill","text":"done"}"#.as_bytes());
        assert!(ks.contains(&format!("hnote;{done}")), "the kill phase says when it is done");
        assert!(ks.find("__phok \"$__h\"").unwrap() < ks.find("kill --id").unwrap(), "trusted before it runs");
        assert!(bootstrap::nested_injection_with(&ks).within_line_limit(), "the kill phase fits the line budget");
        assert!(bootstrap::typed_kill_script(&held.hashes, &killed, "", false).is_empty(), "no unacknowledgeable kills");
        assert!(!script.contains("kill --id"), "the promotion itself carries no kills");
        // #25: the reader line is scrubbed from the history BEFORE anything
        // else runs (the promotion ends in exec).
        let body = String::from_utf8(base64_decode_for_test(&inj.bash_b64)).unwrap();
        assert!(body.starts_with("if [ \"${__TC_TOK-}\" = feedfacecafebeef ]; then __tc_hscrub()"), "the history scrub runs first (R10: inside the guard)");
        let none = bootstrap::HeldSpawn { hashes: vec![], ..held };
        assert!(bootstrap::typed_promotion_script("t", "c", &none, &bootstrap::TypedExtras::default()).is_empty());
        // M7 (refuted, pinned): a typed ssh with a remote command after the
        // destination is not a login and is never promoted.
        assert!(tracker::typed_ssh_argv("ssh -t host sudo -i").is_none());
    }

    /// Round 1 (#9): a late promotion/upload step types only into the very
    /// shell it was made for — not one `sudo su` deeper, not a newer shell
    /// at the same depth, not while a program runs in it.
    /// Round 1 (#21): a typed reattach splices away the image's duplicate
    /// even when the user was running commands in the REMOTE shell when the
    /// link died — only commands typed in the local tab afterwards (other
    /// than the opener's replay) keep the journal as it is.
    #[test]
    fn typed_splice_ignores_the_episodes_own_commands() {
        let opener = "ssh u@h";
        let host = host_key("ssh", &["u@h".to_string()]);
        // cut 100; remote `make` at 150; link died, local prompt back at 300.
        let remote = [(150u64, "make"), (320, opener)];
        assert!(typed_range_clean(remote, 100, Some(300), &host), "the remote's own command blocked the splice");
        assert!(typed_range_clean([(320u64, "ssh u@h")], 100, None, &host));
        let local = [(150u64, "make"), (310, "dir"), (320, opener)];
        assert!(!typed_range_clean(local, 100, Some(300), &host), "a local command typed after the death");
        // A stale offset from an older death never widens the window.
        assert!(!typed_range_clean([(150u64, "dir")], 100, Some(50), &host));
        // The reconnect's own hook injection (Pulse typed it) is its noise.
        let reader = " stty -echo 2>/dev/null;__pulse_h=;IFS= read -r __pulse_b;case $__pulse_b in";
        assert!(typed_range_clean([(320u64, opener), (330, reader)], 100, Some(300), &host), "Pulse's own injection blocked the splice");
        assert!(!bootstrap::is_nested_reader(" stty -echo"), "too short to be the reader");
        // Round 2 (A8): an ssh to ANOTHER host in between is that host's
        // whole session — never spliced away with this episode's tail.
        let aba = [(310u64, "ssh v@other"), (330, opener)];
        assert!(!typed_range_clean(aba, 100, Some(300), &host), "host B's session would be erased");
        assert!(!typed_range_clean([(310u64, "ssh u@h2")], 100, Some(300), &host));
    }

    /// Round 1 (#21): a typed tab's spliced preface keeps the LOCAL screen
    /// it had at the cut (the holder's image cannot restore it); the Pulse
    /// ssh lane's prefix erases that screen.
    #[test]
    fn typed_splice_keeps_the_local_screen() {
        let raw = b"PS C:\\> echo LOCAL0\r\nLOCAL0\r\nPS C:\\> ssh h\r\nuser@h:~$ ".to_vec();
        let mut keep = raw.clone();
        keep.extend(typed_splice_prefix(false, 24));
        let (p, _) = serialize::preface_with_alt_fix(&keep, 80, 24);
        let text = String::from_utf8_lossy(&p.bytes).into_owned();
        assert!(text.contains("LOCAL0") && text.contains("ssh h"), "the local screen was lost: {text:?}");
        let mut erase = raw;
        erase.extend(pulse_hold::engine::splice_prefix(false));
        let (p2, _) = serialize::preface_with_alt_fix(&erase, 80, 24);
        assert!(!String::from_utf8_lossy(&p2.bytes).contains("LOCAL0"), "the ssh-lane prefix erases the screen");
    }

    /// Round 2 (A7): an upload writes only into the spawn it was started in
    /// — a restarted tab (same id, new gen) is never written to — and its
    /// terminator / held input only while its own remote shell is in front.
    #[test]
    fn uploads_belong_to_their_spawn_and_shell() {
        let t = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(upload_owner(Some(4), 4, true, &t(&["T1"]), 1, "T1"), UpOwner::Owns);
        assert_eq!(upload_owner(Some(5), 4, true, &t(&["T1"]), 1, "T1"), UpOwner::SpawnGone, "restarted tab");
        assert_eq!(upload_owner(None, 4, true, &t(&["T1"]), 1, "T1"), UpOwner::SpawnGone, "deleted / exited tab");
        assert_eq!(upload_owner(Some(4), 4, false, &t(&["T1"]), 1, "T1"), UpOwner::ShellGone, "the ssh ended");
        assert_eq!(upload_owner(Some(4), 4, true, &t(&["T1", "R2"]), 1, "T1"), UpOwner::ShellGone, "sudo su on top");
        assert_eq!(upload_owner(Some(4), 4, true, &t(&["T9"]), 1, "T1"), UpOwner::ShellGone, "another shell");
    }

    /// Round 2 (A10): a late payload's writer-time check covers the whole
    /// episode — spawn, opener (host) and consent — not just depth/token.
    #[test]
    fn late_payload_guard_checks_the_whole_episode() {
        let g = super::super::nesthook::PayloadGuard {
            gen: 3,
            ssh: Vec::new(),
            depth: 1,
            token: "T1".into(),
            opener: "ssh u@a".into(),
            key: "ssh\u{1f}u@a".into(),
        };
        assert!(guard_episode_verdict(&g, Some(3), Some("ssh u@a"), Some(true)).is_ok());
        assert!(guard_episode_verdict(&g, Some(4), Some("ssh u@a"), Some(true)).is_err(), "restarted");
        assert!(guard_episode_verdict(&g, Some(3), Some("ssh u@b"), Some(true)).is_err(), "another host");
        assert!(guard_episode_verdict(&g, Some(3), None, Some(true)).is_err(), "the episode ended");
        assert!(guard_episode_verdict(&g, Some(3), Some("ssh u@a"), Some(false)).is_err(), "consent withdrawn");
        assert!(guard_episode_verdict(&g, Some(3), Some("ssh u@a"), None).is_err(), "consent unknown");
    }

    /// Round 2 (A10): an answer is applied only to the host its question
    /// named; and a late "Allow" never arms an injection into a shell Pulse
    /// never identified once anything was submitted after the question.
    #[test]
    fn consent_answers_bind_to_their_host_and_question() {
        let q = Asked { nonce: 7, key: "ssh\u{1f}a".into(), host: "a".into(), window: true, ep: None, shell: None };
        assert_eq!(consent_answer_verdict(Some(&q), 7, Some(7), Some("a"), Some("ssh\u{1f}a")), Ok(true));
        assert!(consent_answer_verdict(None, 0, None, Some("a"), Some("ssh\u{1f}a")).is_err(), "nothing asked");
        assert!(consent_answer_verdict(Some(&q), 7, Some(7), Some("b"), Some("ssh\u{1f}a")).is_err(), "about another host");
        assert!(consent_answer_verdict(Some(&q), 7, Some(7), None, Some("ssh\u{1f}b")).is_err(), "another transport in front");
        assert!(consent_answer_verdict(Some(&q), 7, Some(6), None, Some("ssh\u{1f}a")).is_err(), "an earlier question");
        assert!(consent_answer_verdict(Some(&q), 0, None, None, Some("ssh\u{1f}a")).is_err(), "withdrawn");
        assert_eq!(consent_answer_verdict(Some(&q), 7, None, None, Some("ssh\u{1f}a")), Ok(true), "ctl: the pending one");
        assert_eq!(late_consent_action(true, false, false), ConsentAct::Promote);
        assert_eq!(late_consent_action(false, true, false), ConsentAct::HookFirst);
        assert_eq!(late_consent_action(false, false, false), ConsentAct::RecordOnly, "stale question: type nothing");
        assert_eq!(late_consent_action(false, true, true), ConsentAct::RecordOnly);
    }

    #[test]
    fn late_payloads_type_only_into_their_own_shell() {
        let t = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let opener = "ssh u@h";
        assert!(episode_verdict(1, "T1", &t(&["T1"]), Some(opener), opener).is_ok());
        assert!(episode_verdict(1, "T1", &t(&["T1"]), None, opener).is_ok());
        assert!(episode_verdict(1, "T1", &t(&["T1", "R2"]), Some(opener), opener).is_err(), "sudo su in front");
        assert!(episode_verdict(1, "T1", &t(&["T9"]), Some(opener), opener).is_err(), "another ssh episode");
        assert!(episode_verdict(1, "T1", &t(&["T1"]), Some("claude"), opener).is_err(), "a program runs there");
        assert!(episode_verdict(1, "T1", &t(&[]), None, opener).is_err(), "the episode ended");
        // Pulse's own in-band step reporting from inside its reader line is
        // not a user program (the promotion after an in-band install).
        let reader = " stty -echo 2>/dev/null;__pulse_h=;IFS= read -r __pulse_b;case $__pulse_b in";
        assert!(episode_verdict(1, "T1", &t(&["T1"]), Some(reader), opener).is_ok(), "Pulse's own reader blocked the promotion");
    }

    /// Round 1 (#17): `hauth` — and only `hauth` — is accepted under the
    /// argv-visible nonce; every other verb needs the real token.
    #[test]
    fn only_hauth_rides_the_argv_nonce() {
        for v in [verbs::HEXIT, verbs::HKICK, verbs::HATTACH, verbs::HNOTE, verbs::HMARK] {
            assert!(!holder_token_ok(v, "nonce1", "realtok", "nonce1"), "{v} under the nonce must be inert");
            assert!(holder_token_ok(v, "realtok", "realtok", "nonce1"));
        }
        assert!(holder_token_ok(verbs::HAUTH, "nonce1", "realtok", "nonce1"));
        assert!(!holder_token_ok(verbs::HAUTH, "", "realtok", ""));
    }

    /// Round 1 (#14): a kill counts only with exit 0 AND the holder's
    /// positive answer for exactly this session.
    #[test]
    fn kill_needs_a_positive_answer() {
        let id = Uuid::new_v4();
        assert!(kill_verdict(Some(0), &format!("killed {id}\n"), id).is_ok());
        assert!(kill_verdict(Some(0), &format!("absent {id}\n"), id).is_ok());
        assert!(kill_verdict(Some(1), "", id).is_err(), "the watchdog's TerminateProcess(…, 1)");
        assert!(kill_verdict(Some(-1), "", id).is_err());
        assert!(kill_verdict(None, "", id).is_err());
        assert!(kill_verdict(Some(0), "nohold\n", id).is_err());
        assert!(kill_verdict(Some(0), &format!("killed {}\n", Uuid::new_v4()), id).is_err(), "another session's answer");
        assert!(kill_verdict(Some(3), &format!("error {id}: timeout\n"), id).is_err());
        assert_eq!(pending_backoff_ms(0), 600_000);
        assert!(pending_backoff_ms(1) > pending_backoff_ms(0));
        assert_eq!(pending_backoff_ms(40), 6 * 3600 * 1000, "capped");
        // The fail2ban rule: an auth refusal is NEVER retried on a timer.
        let p = PendingKill {
            program: "ssh".into(),
            args: vec!["h".into()],
            id,
            hashes: vec![],
            at_ms: 0,
            tries: 0,
            interactive: false,
            next_ms: 0,
            handed_ms: 0,
            inst: String::new(),
            typed: None,
            ..Default::default()
        };
        assert!(pending_due(&p, 1));
        let refused = pending_after(p.clone(), Err(KillErr::NoKeyAuth), 1).unwrap();
        assert!(refused.interactive);
        for later in [1u64, 3_600_000, 30 * 86_400_000] {
            assert!(!pending_due(&refused, later), "an auth refusal must never come due on a timer");
        }
        let failed = pending_after(p.clone(), Err(KillErr::Failed("timeout".into())), 1000).unwrap();
        assert!(!pending_due(&failed, 1000) && pending_due(&failed, 1000 + pending_backoff_ms(1)), "backs off");
        assert!(pending_after(p.clone(), Ok(()), 1).is_none());
        // Round 2 (A12): not knowing a holder build proves nothing about the
        // session — it stays queued.
        assert!(pending_after(p, Err(KillErr::NoHolder), 1).is_some(), "NoHolder is not proof the session ended");
    }

    /// Round 2/3 (A5, F2), on a REAL journal through the production
    /// `certify_journal`: the commit runs INSIDE the journal-lock hold that
    /// certified it, for exactly the synced length; a failed fsync commits
    /// nothing; a rewrite landing while the fsync ran (no lock held then)
    /// commits nothing either.
    #[test]
    fn certify_commits_inside_the_journal_lock_only_on_success() {
        let dir = std::env::temp_dir().join(format!("pulse-certify-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let open = |name: &str| {
            let mut j = super::super::journal::Journal::open_path(dir.join(name), 0).unwrap();
            let _ = j.append(b"0123456789");
            Mutex::new(j)
        };
        let journal = open("a.log");
        let seen = std::cell::Cell::new(None);
        let n = certify_journal(&journal, true, |upto| {
            assert!(journal.try_lock().is_none(), "the commit ran with the journal unlocked — a splice could interleave");
            seen.set(Some(upto));
        });
        assert_eq!((n, seen.get()), (10, Some(10)));
        assert!(!journal.lock().is_dirty(), "the fsync covered the bytes");
        // Injected fsync failure.
        let failing = open("b.log");
        failing.lock().fail_sync_for_test = true;
        let committed = std::cell::Cell::new(false);
        assert_eq!(certify_journal(&failing, true, |_| committed.set(true)), 0);
        assert!(!committed.get(), "a failed fsync certified a checkpoint");
        assert!(failing.lock().is_dirty(), "a failed fsync leaves the bytes to retry");
        // A rewrite between the unlocked fsync and the commit.
        let rewritten = open("c.log");
        rewritten.lock().rewrite_during_sync_for_test = true;
        let committed = std::cell::Cell::new(false);
        assert_eq!(certify_journal(&rewritten, true, |_| committed.set(true)), 0);
        assert!(!committed.get(), "a watermark from before a rewrite certified a checkpoint");
        // J9 (was G8): a splice that fails part-way (after the kept bytes
        // were copied, after a partial write) leaves the journal EXACTLY as
        // received — bytes on disk, length, revision — and appends keep
        // landing in the journal file.
        for (mode, name) in [(1u8, "d.log"), (2u8, "e.log")] {
            let j = open(name);
            let _ = j.lock().append(b"ABCDEFGHIJ");
            let (rev0, end0, bytes0) = {
                let g = j.lock();
                (g.revision(), g.absolute_len(), std::fs::read(dir.join(name)).unwrap())
            };
            j.lock().fail_splice_for_test = mode;
            assert!(j.lock().splice(5, end0, b"--INSERTED--").is_err(), "premise: the splice failed (mode {mode})");
            {
                let g = j.lock();
                assert_eq!(std::fs::read(dir.join(name)).unwrap(), bytes0, "the journal's bytes are as received (mode {mode})");
                assert_eq!((g.absolute_len(), g.revision()), (end0, rev0), "length and revision as received (mode {mode})");
            }
            let _ = j.lock().append(b"KL");
            assert!(std::fs::read(dir.join(name)).unwrap().ends_with(b"ABCDEFGHIJKL"), "appends still land in the journal (mode {mode})");
            let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(name) && n.ends_with(".tmp")).collect();
            assert!(left.is_empty(), "no splice file left behind (mode {mode}): {left:?}");
        }
        // A splice that succeeds: the new bytes, the handle appends after them.
        let j = open("f.log");
        let _ = j.lock().append(b"ABCDEFGHIJ");
        let end0 = j.lock().absolute_len();
        let orig = std::fs::read(dir.join("f.log")).unwrap();
        assert_eq!(j.lock().splice(5, end0, b"--X--").expect("splice"), 10);
        let _ = j.lock().append(b"Z");
        let mut want = orig[..5].to_vec();
        want.extend_from_slice(b"--X--Z");
        assert_eq!(std::fs::read(dir.join("f.log")).unwrap(), want, "the spliced journal, appended to");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// K3: a NEWER save that FAILED never makes an older one claim success
    /// without writing: the older one writes, and says so truthfully.
    #[test]
    fn an_older_save_writes_after_a_newer_one_failed() {
        let id = Uuid::new_v4();
        crate::daemon::lockorder_tests::test_data_dir();
        let older = SaveJob { tid: id, fid: id, file: PersistFile { v: 1, outer_token: "ROOT".into(), ..Default::default() }, seq: next_save_seq(), ver: (0, 0) };
        let newer = SaveJob { tid: id, fid: id, file: PersistFile { v: 1, outer_token: "ROOT".into(), mark: Some(9), ..Default::default() }, seq: next_save_seq(), ver: (0, 0) };
        crate::daemon::privfile::test_fail_writes(&file_path(id), true);
        assert!(newer.write().is_err(), "premise: the newer write failed");
        crate::daemon::privfile::test_fail_writes(&file_path(id), false);
        assert!(!file_path(id).exists(), "premise: nothing on disk");
        assert!(older.write().is_ok());
        assert_eq!(PersistFile::load(id).outer_token, "ROOT", "Ok means on disk: the older save wrote");
        PersistFile::delete(id);
    }

    /// L: a checkpoint save decided BEFORE a delete (its sequence older)
    /// never writes the deleted file back.
    #[test]
    fn a_delete_is_never_undone_by_an_older_save() {
        let id = Uuid::new_v4();
        crate::daemon::lockorder_tests::test_data_dir();
        let f = PersistFile { v: 1, secret: "ab".repeat(32), ..Default::default() };
        let first = SaveJob { tid: id, fid: id, file: f.clone(), seq: next_save_seq(), ver: (0, 0) };
        // A save decided before the delete, still in flight when it lands.
        let job = SaveJob { tid: id, fid: id, file: f.clone(), seq: next_save_seq(), ver: (0, 0) };
        assert!(first.write().is_ok() && file_path(id).exists(), "premise: saved");
        PersistFile::delete(id);
        assert!(job.write().is_err(), "K3: a save decided before the delete is not a success");
        assert!(!file_path(id).exists(), "an older save resurrected a deleted checkpoint");
        // R16 (B2): and a NEWER one never writes either — a deleted record
        // is gone for good (terminal ids are never reused).
        f.save(id);
        assert!(!file_path(id).exists(), "a save after the delete resurrected it");
    }

    /// J6: a certifier that finds nothing to START (the previous one cleared
    /// `dirty` and is still syncing outside the lock) certifies only what a
    /// COMPLETED sync covers — never the bytes still in flight, which may
    /// yet fail. Two production certifiers; the first is held after its
    /// fsync call, before it records the result; with success and failure.
    #[test]
    fn a_concurrent_certify_never_certifies_a_sync_still_in_flight() {
        for fail in [false, true] {
            let path = std::env::temp_dir().join(format!("pulse-j6-{}-{fail}.log", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let mut j = crate::daemon::journal::Journal::open_path(path.clone(), 0).expect("journal");
            let before = j.synced_len();
            let _ = j.append(b"bytes not yet durable\r\n");
            let (at_tx, at_rx) = std::sync::mpsc::channel();
            let (go_tx, go_rx) = std::sync::mpsc::channel();
            j.sync_gate_for_test = Some((at_tx, go_rx));
            j.fail_sync_for_test = fail;
            let len = j.absolute_len();
            let j = std::sync::Arc::new(Mutex::new(j));
            let first = {
                let j = j.clone();
                std::thread::spawn(move || {
                    let got = std::sync::Arc::new(Mutex::new(None));
                    let g2 = got.clone();
                    certify_journal(&j, true, move |u| *g2.lock() = Some(u));
                    let r = *got.lock();
                    r
                })
            };
            at_rx.recv_timeout(Duration::from_secs(10)).expect("premise: the first certifier's sync is in flight");
            assert!(!j.lock().is_dirty(), "premise: nothing left to start — the in-flight sync cleared dirty");
            // A TICK certifier (no sync of its own to start).
            let second = std::cell::Cell::new(None);
            certify_journal(&j, false, |u| second.set(Some(u)));
            assert!(
                second.get().is_none_or(|u| u <= before),
                "the second certifier certified {:?} while only {before} was durable (fail={fail})",
                second.get()
            );
            go_tx.send(()).expect("release");
            let first = first.join().expect("first");
            assert_eq!(first, if fail { None } else { Some(len) }, "the first certifies its own sync's bytes only on success");
            let _ = std::fs::remove_file(&path);
        }
    }

    /// K11: a certification whose journal handle cannot be duplicated syncs
    /// under the lock (degraded) — and certifies what that sync made
    /// durable (R6 read `clean` before the sync and certified nothing).
    #[test]
    fn a_degraded_sync_is_certified() {
        let path = std::env::temp_dir().join(format!("pulse-k11d-{}.log", Uuid::new_v4()));
        let mut j = crate::daemon::journal::Journal::open_path(path.clone(), 0).expect("journal");
        let _ = j.append(b"bytes to make durable\r\n");
        j.fail_clone_for_test = true;
        let len = j.absolute_len();
        assert!(j.is_dirty(), "premise: dirty");
        let j = Mutex::new(j);
        let got = std::cell::Cell::new(None);
        let upto = certify_journal(&j, true, |u| got.set(Some(u)));
        assert_eq!((upto, got.get()), (len, Some(len)), "the degraded sync's bytes are certified");
        drop(j);
        let _ = std::fs::remove_file(&path);
    }

    /// K11: a shutdown certification (`now_please`) while a tick's sync is
    /// still in flight certifies everything on the file — it syncs it
    /// itself, never certifying less (R6: the older watermark) and never
    /// certifying the other sync's bytes before a sync of them completed.
    #[test]
    fn a_shutdown_certify_covers_bytes_another_sync_has_in_flight() {
        let path = std::env::temp_dir().join(format!("pulse-k11s-{}.log", Uuid::new_v4()));
        let mut j = crate::daemon::journal::Journal::open_path(path.clone(), 0).expect("journal");
        let before = j.synced_len();
        let _ = j.append(b"bytes a tick is syncing\r\n");
        let (at_tx, at_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        j.sync_gate_for_test = Some((at_tx, go_rx));
        let len = j.absolute_len();
        let j = std::sync::Arc::new(Mutex::new(j));
        let tick = {
            let j = j.clone();
            std::thread::spawn(move || certify_journal(&j, true, |_| {}))
        };
        at_rx.recv_timeout(Duration::from_secs(10)).expect("premise: the tick's sync is in flight");
        assert!(!j.lock().is_dirty() && j.lock().synced_len() == before, "premise: nothing dirty, nothing newer certified yet");
        let got = std::cell::Cell::new(None);
        certify_journal(&j, true, |u| got.set(Some(u)));
        assert_eq!(got.get(), Some(len), "the shutdown certification covers every byte on the file");
        go_tx.send(()).expect("release");
        let _ = tick.join();
        let _ = std::fs::remove_file(&path);
    }

    /// Round 3 (D0c, D9): the queue runs its kills (blocking ssh, up to
    /// 25 s each) with `PENDING_LOCK` FREE — anything else touching the
    /// queue meanwhile (an in-band acknowledgement on an ingest thread, a
    /// promotion handing kills over, a new kill) never waits on an ssh —
    /// and a run folds its outcomes into the queue as it is THEN (an
    /// acknowledgement that landed meanwhile wins). Nothing is dropped for
    /// age.
    #[test]
    fn the_kill_queue_never_holds_its_lock_across_an_ssh() {
        super::super::lockorder_tests::test_data_dir();
        // R16: the queue is shared with the other queue tests — only this
        // test's own entries are made due, judged and removed.
        let _q = TEST_QUEUE_LOCK.lock();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let old = now_ms().saturating_sub(40 * 86_400_000); // 40 days queued
        let target = |dest: &str, sid: Uuid| KillTarget { sid, inst: String::new(), file: PersistFile::default(), program: "ssh".into(), args: vec![dest.to_string()], typed: None };
        pending_kill_add(&target("u@h1", a), &[], false);
        pending_kill_add(&target("u@h2", b), &[], false);
        {
            let _g = PENDING_LOCK.lock();
            let mut v = pending_load();
            for p in v.iter_mut().filter(|p| p.id == a || p.id == b) {
                p.next_ms = 0; // due now
                p.at_ms = old;
            }
            pending_save(&v);
        }
        let ran = std::sync::atomic::AtomicUsize::new(0);
        pending_pump_run(|p| {
            if ran.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 0 {
                return Err(KillErr::Failed("timeout".into()));
            }
            // Inside the first "ssh": the queue's lock is free, and an ack
            // for the OTHER kill (as an ingest thread would) goes through.
            let other = if p.id == a { b } else { a };
            let t = std::thread::spawn(move || pending_ack(other));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !t.is_finished() {
                assert!(Instant::now() < deadline, "an acknowledgement waited on the queue while a kill's ssh ran");
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = t.join();
            Err(KillErr::Failed("timeout".into()))
        });
        assert!(ran.load(std::sync::atomic::Ordering::Relaxed) >= 1);
        let v: Vec<PendingKill> = pending_load().into_iter().filter(|p| p.id == a || p.id == b).collect();
        // Whichever kill ran first acknowledged the other; the one that ran
        // failed and stays queued (backed off) — not dropped for being 40
        // days old, and not resurrected over the acknowledgement.
        assert_eq!(v.len(), 1, "queue after the run: {:?}", v.iter().map(|p| p.id).collect::<Vec<_>>());
        assert!(v[0].tries == 1 && v[0].next_ms > now_ms(), "the failed kill stays, backing off");
        let _g = PENDING_LOCK.lock();
        let mut all = pending_load();
        all.retain(|p| p.id != a && p.id != b);
        pending_save(&all);
    }

    /// Round 2 (A2): every new session gets a NEW remote id — after a Kill,
    /// after an end, after a lost (defaulted) checkpoint — so no kill aimed at
    /// an earlier incarnation, in flight or queued, can reach it, and nothing
    /// is ever ended blind. A live session keeps its id (reattach).
    #[test]
    fn incarnations_are_never_reused() {
        let fid = Uuid::new_v4();
        let mut f = PersistFile::default();
        let (a, live) = f.next_incarnation(fid);
        assert!(!live && a != fid, "a first session does not run under the file id");
        f.session_live = true;
        f.mark = Some(3);
        assert_eq!(f.next_incarnation(fid), (a, true), "a live session is reattached under its own id");
        f.session_live = false;
        f.pending = false; // Kill / hexit / end
        let (b, live) = f.next_incarnation(fid);
        assert!(!live && b != a, "a session Pulse ended is never reused");
        assert!(f.mark.is_none() && f.nested_tokens.is_empty(), "nothing of the old incarnation carries over");
        // A checkpoint that could not be read is a default file: a new id,
        // never "end whatever runs under the old one".
        let mut lost = PersistFile::default();
        assert_ne!(lost.next_incarnation(fid).0, a);
        // Files from before incarnation ids name their session by file id.
        let legacy = PersistFile { session_live: true, ..Default::default() };
        assert_eq!(legacy.hold_id_or(fid), fid);
    }

    /// Round 2 (A12): a kill handed to an interactive connection stays
    /// queued — in flight is not done — until ITS acknowledgement names it;
    /// it is handed again only after the ack window, and only to its host.
    #[test]
    fn handed_kills_stay_until_acknowledged() {
        let mk = |args: &[&str]| PendingKill {
            program: "ssh".into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            id: Uuid::new_v4(),
            hashes: vec![],
            at_ms: 0,
            tries: 0,
            interactive: true,
            next_ms: 0,
            handed_ms: 0,
            inst: String::new(),
            typed: None,
            ..Default::default()
        };
        let v = vec![mk(&["u@h1"]), mk(&["u@h2"])];
        let key = host_key("ssh", &["u@h1".to_string()]);
        let id0 = v[0].id;
        let (v, first) = pending_hand(v, &key, 1_000_000);
        assert_eq!(first, vec![id0], "only this host's kills");
        assert!(v.iter().any(|p| p.id == id0) && v.len() == 2, "handing over removes nothing from the saved queue");
        let (v, again) = pending_hand(v, &key, 1_000_000 + 1000);
        assert!(again.is_empty(), "not handed twice inside the ack window");
        let (v, later) = pending_hand(v, &key, 1_000_000 + HAND_AGAIN_MS);
        assert_eq!(later, first, "handed again once the window passed");
        // Only an acknowledgement for an id this connection carried retires it.
        let ids = [v[0].id];
        assert_eq!(kill_ack_target(&format!("killed {}", ids[0]), &ids), Some(ids[0]));
        assert_eq!(kill_ack_target(&format!("absent {}", ids[0]), &ids), Some(ids[0]));
        assert_eq!(kill_ack_target(&format!("killed {}", v[1].id), &ids), None, "not one it carried");
        assert_eq!(kill_ack_target(&format!("failed {}", ids[0]), &ids), None, "a failure is no acknowledgement");
        assert_eq!(kill_ack_target("killed", &ids), None);
    }

    /// Round 5 (G9): a kept recovery secret is let go only on an
    /// AUTHORITATIVE listing of its host that lacks it — never a young one,
    /// never one a local checkpoint names, never by age; and a typed
    /// episode's end clears everything it showed (question, orphans).
    #[test]
    fn recovery_secrets_and_typed_status_lifecycle() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let now = 10 * VAULT_GRACE_MS;
        let listed: HashSet<Uuid> = HashSet::new();
        let named: HashSet<Uuid> = [b].into_iter().collect();
        assert!(!vault_keeps(&a, "k", 0, "k", &listed, &named, now), "authoritatively gone: let go");
        assert!(vault_keeps(&a, "k", now - 1000, "k", &listed, &named, now), "young: kept");
        assert!(vault_keeps(&b, "k", 0, "k", &listed, &named, now), "named by a local checkpoint: kept");
        assert!(vault_keeps(&a, "other", 0, "k", &listed, &named, now), "another host's: kept");
        assert!(vault_keeps(&a, "k", 0, "k", &[a].into_iter().collect(), &named, u64::MAX), "listed: kept, whatever its age");
        let mut st = crate::state::PersistStatus { ask_host: "h".into(), ask_nonce: 7, orphans: 2, note: "n".into(), ..Default::default() };
        clear_typed_status(&mut st);
        assert_eq!(st, crate::state::PersistStatus::default());
    }

    /// Round 3 (D9): one in-band kill phase carries at most
    /// KILLS_PER_PAYLOAD kills — and that many, on the longest hashes a
    /// checkpoint can name, always fits the nested payload's line limit (a
    /// phase that cannot be armed would strand the promotion). The rest
    /// are handed to the next phase.
    #[test]
    fn kill_phases_are_capped_to_what_one_payload_line_holds() {
        let mk = |i: u8| PendingKill {
            id: Uuid::new_v4(),
            program: "ssh".into(),
            args: vec!["u@h".into()],
            hashes: vec![],
            at_ms: i as u64,
            tries: 0,
            interactive: true,
            next_ms: 0,
            handed_ms: 0,
            inst: String::new(),
            typed: None,
            ..Default::default()
        };
        let key = host_key("ssh", &["u@h".to_string()]);
        let v: Vec<PendingKill> = (0..15).map(mk).collect();
        let (v, first) = pending_hand(v, &key, 1_000_000);
        assert_eq!(first.len(), KILLS_PER_PAYLOAD, "one phase carries at most the cap");
        let (v, second) = pending_hand(v, &key, 1_000_000);
        assert_eq!(second.len(), KILLS_PER_PAYLOAD, "the next phase carries the next ones");
        assert!(second.iter().all(|k| !first.contains(k)));
        let (_, third) = pending_hand(v, &key, 1_000_000);
        assert_eq!(third.len(), 15 - 2 * KILLS_PER_PAYLOAD);
        let hashes = vec!["x86_64:0123456789ab-0123456789abcdef".to_string(), "aarch64:ba9876543210-fedcba9876543210".to_string()];
        let script = bootstrap::typed_kill_script(&hashes, &first, &bootstrap::mint_token(), true);
        assert!(!script.is_empty());
        assert!(
            bootstrap::nested_payload_for("0123456789abcdef", &script).expect("payload").within_line_limit(),
            "a full kill phase must always fit the payload line limit"
        );
    }

    /// Round 1 (#12): a watermark is durable only after a successful fsync
    /// with no rewrite of the file in between.
    #[test]
    fn durability_needs_success_and_the_same_revision() {
        assert_eq!(durable_watermark(true, 3, 3, 100), Some(100));
        assert_eq!(durable_watermark(false, 3, 3, 100), None, "a failed fsync certifies nothing");
        assert_eq!(durable_watermark(true, 3, 4, 100), None, "a splice/compaction rewrote the file");
    }

    /// Round 1 (#9): the in-band upload refuses a shell that became root
    /// for a non-root login, and anything without base64/gzip.
    #[test]
    fn inband_platform_verdicts() {
        assert!(inband_arch_verdict("Linux x86_64|tools|uid1000", false).is_ok() || !bundled());
        assert!(inband_arch_verdict("Linux x86_64|tools|uid0", false).is_err(), "root for a non-root login");
        assert!(inband_arch_verdict("Linux x86_64||uid1000", false).is_err());
        assert!(inband_arch_verdict("Darwin arm64|tools|uid501", false).is_err());
    }

    /// Round 1 (#6): a typed reattach restores the WHOLE token subtree from
    /// the checkpoint (the promoted shell, then `sudo su`'s, …).
    #[test]
    fn typed_reattach_restores_the_token_subtree() {
        let f = PersistFile {
            typed_token: "T1".into(),
            nested_tokens: vec!["T1".into(), "R2".into(), "R3".into()],
            ..Default::default()
        };
        assert_eq!(typed_subtree(&f, 1), vec!["T1".to_string(), "R2".into(), "R3".into()]);
        let no_ckpt = PersistFile { typed_token: "T1".into(), ..Default::default() };
        assert_eq!(typed_subtree(&no_ckpt, 1), vec!["T1".to_string()]);
        // A checkpoint from another shell (not the promoted one) is not
        // trusted over the creation token.
        let other = PersistFile { typed_token: "T1".into(), nested_tokens: vec!["X1".into(), "X2".into()], ..Default::default() };
        assert_eq!(typed_subtree(&other, 1), vec!["T1".to_string()]);
    }

    /// Round 1 (pipe lane): our keepalives go AFTER the user's flags (theirs
    /// win), BatchMode/no-tty before them (ours win).
    #[test]
    fn pipe_args_let_user_keepalives_win() {
        let a = pipe_args(&[], &["-o".into(), "ServerAliveInterval=60".into(), "u@h".into()], "R");
        let pos = |x: &str| a.iter().position(|s| s == x).unwrap();
        assert!(pos("BatchMode=yes") < pos("ServerAliveInterval=60"));
        assert!(pos("ServerAliveInterval=60") < pos("ServerAliveInterval=30"));
        assert_eq!(a[a.len() - 2], "u@h");
        assert_eq!(a.last().unwrap(), "R");
        // Round 2 (B6): a .cmd/.bat ssh keeps its `cmd.exe /c wrapper` prefix
        // in front of everything, as on the tty lane.
        let w = pipe_args(&["/c".into(), "C:\\bin\\ssh.cmd".into()], &["u@h".into()], "R");
        assert_eq!(&w[..2], &["/c".to_string(), "C:\\bin\\ssh.cmd".to_string()]);
        assert_eq!(w[2], "-o");
    }

    /// Round 1 (#11): every script that runs a holder trusts its path and,
    /// where it can, verifies its bytes BEFORE executing it.
    #[test]
    fn scripts_trust_paths_and_hashes_before_exec() {
        let sha = "ab".repeat(32);
        let up = bootstrap::inband_upload_script("0123456789abcdef", "abababababab", &sha);
        let check = up.find(&format!("[ \"$(__psha \"$__pt\")\" = \"{sha}\" ]")).expect("sha checked");
        assert!(check < up.find("chmod 700").unwrap(), "hash before chmod/exec");
        assert!(up.find("__ppt \"$__pd\"").unwrap() < up.find("mktemp").unwrap(), "the dir is trusted before the temp is made");
        assert!(up.contains("mktemp \"$__pd/.up.XXXXXX\""), "the temp is created exclusively in it");
    }

    /// Phase 2 in-band upload: the typed stream decodes back to exactly
    /// the holder, no line can exceed a tty's canonical limit, the script
    /// only installs after the self-check, and nothing in it is secret.
    #[test]
    fn inband_stream_round_trips_and_installs_only_verified() {
        use std::io::Read as _;
        let bin: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let lines = inband_lines(&bin);
        assert_eq!(lines.last().map(String::as_str), Some("#pulse-up-end ) <\r"));
        let tail = format!("{}\r", bootstrap::INBAND_TAIL);
        assert!(lines.iter().all(|l| l.len() <= INBAND_LINE + 2 + tail.len() && l.ends_with(&tail)));
        assert!(
            lines
                .iter()
                .all(|l| !l[..l.len() - 1].contains(['\r', '\n', '\x03', '\x04', '\x11', '\x13', '\x1a'])),
            "no tty control byte inside the stream"
        );
        assert!(lines.iter().all(|l| l.starts_with('#')), "every streamed line is a comment for any shell it may reach");
        // What the host's reader does (awk): drop the `#`, drop the tail.
        let script = bootstrap::inband_upload_script("0123456789abcdef", "abababababab", &"ab".repeat(32));
        assert!(script.contains("sub(/ [)] <$/,"), "the host's reader strips the tail");
        let b64: String = lines[..lines.len() - 1]
            .iter()
            .map(|l| l.trim_end_matches('\r').trim_start_matches('#').trim_end_matches(bootstrap::INBAND_TAIL))
            .collect();
        let packed = base64_decode_for_test(&b64);
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&packed[..]).read_to_end(&mut out).unwrap();
        assert_eq!(out, bin, "the host gets the holder byte for byte");
        let sha = "ab".repeat(32);
        let s = bootstrap::inband_upload_script("0123456789abcdef", "abababababab", &sha);
        let check = s.find(&format!("self-check {sha}")).expect("verified before install");
        let mv = s.find("\"$__pt\" publish \"$__pd\"").expect("installs (R11: publishes itself under the publish lock)");
        assert!(check < mv, "installed only after the self-check");
        assert!(s.contains("stty -echo"), "the stream is never echoed");
        assert!(s.find("stty -echo").unwrap() < s.find("hnote").unwrap(), "ready only once echo is off");
        assert!(bootstrap::inband_upload_script("0123456789abcdef", "abab; rm", &sha).is_empty());
        assert!(bootstrap::inband_arch_script("x'y").is_empty());
        assert!(bootstrap::inband_arch_script("0123456789abcdef").contains("uname -sm"));
    }

    /// Round 5 (found by the upload-death probe): when the ssh dies with a
    /// streamed line half-read, the rest of the line reaches the local shell
    /// with no `#` in front. Every proper remainder of every line that holds
    /// any word still ends in the syntax-error tail — so no remainder can run.
    #[test]
    fn no_remainder_of_a_streamed_line_can_run_in_a_local_shell() {
        let bin: Vec<u8> = (0..20_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 11) as u8).collect();
        // The syntax-error tail, spelled out (not the constant): a stray `)`
        // then a redirection with no target — rejected by pwsh, Windows
        // PowerShell, cmd, bash, sh and zsh before anything on the line runs.
        let tail = " ) <\r";
        for l in inband_lines(&bin) {
            for cut in 1..l.len() {
                let rest = &l[cut..];
                let words = rest.trim_end_matches('\r').trim();
                if words.is_empty() || words.starts_with(')') || words.starts_with('<') {
                    continue; // only the tail itself: a syntax error on its own
                }
                assert!(rest.ends_with(tail), "a remainder without the tail: {rest:?}");
            }
        }
    }

    fn base64_decode_for_test(s: &str) -> Vec<u8> {
        let val = |c: u8| match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            _ => 63,
        };
        let mut out = Vec::new();
        for chunk in s.as_bytes().chunks(4) {
            let pad = chunk.iter().filter(|&&c| c == b'=').count();
            let n = chunk
                .iter()
                .fold(0u32, |acc, &c| (acc << 6) | if c == b'=' { 0 } else { u32::from(val(c)) });
            let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
            out.extend_from_slice(&bytes[..3 - pad]);
        }
        out
    }

    /// Phase 2: a win32-input-mode Enter counts as a submission (the
    /// password-prompt re-arm keys on it), its key-up and other keys not.
    #[test]
    fn win32_enter_is_a_submission() {
        let enter = crate::win32_input::encode_key(egui::Key::Enter, egui::Modifiers::NONE).unwrap();
        assert!(win32_enter_down(&enter), "{:?}", String::from_utf8_lossy(&enter));
        let mut typed = b"rig-pass".to_vec();
        typed.extend_from_slice(&enter);
        assert!(win32_enter_down(&typed));
        assert!(!win32_enter_down(b"\x1b[13;28;13;0;0;1_"), "key-up is not a press");
        assert!(!win32_enter_down(b"\x1b[65;30;97;1;0;1_"), "another key");
        assert!(!win32_enter_down(b"\x1b[13;28"), "truncated");
        assert!(!win32_enter_down(b"plain text"));
    }

    /// Phase 3: sessions owned by a local terminal vs orphans.
    #[test]
    fn sessions_classify_owner_and_orphans() {
        let mine = Uuid::new_v4();
        let other = Uuid::new_v4();
        let tab = Uuid::new_v4();
        let typed = Uuid::new_v4();
        let dead = Uuid::new_v4();
        let local: HashMap<Uuid, Uuid> = [(mine, mine), (typed, tab)].into_iter().collect();
        let lines = vec![
            format!(r#"{{"id":"{mine}","attached":true,"detached_s":null,"fg_shell":false}}"#),
            format!(r#"{{"id":"{other}","attached":false,"detached_s":120,"fg_shell":true}}"#),
            "garbage".to_string(),
            format!(r#"{{"id":"{typed}","attached":false,"detached_s":5,"fg_shell":false}}"#),
            format!(r#"{{"id":"{dead}","stale":true}}"#),
        ];
        let s = classify_sessions(&lines, &local, |_| false);
        assert_eq!(s.len(), 3, "a stale sidecar is not a session");
        assert_eq!(s[2].owner, Some(tab), "a typed session belongs to its tab, not an orphan");
        assert!(!s[2].orphan);
        assert_eq!(s[0].owner, Some(mine));
        assert!(!s[0].orphan && s[0].attached);
        assert!(s[1].orphan && s[1].owner.is_none());
        assert_eq!(s[1].detached_s, Some(120));
        assert!(s[1].idle_prompt);
    }

    #[test]
    fn failures_back_off_by_kind() {
        let now = 10 * STICKY_RETRY;
        let t = HostEntry { fail_ms: now - FAIL_RETRY / 2, ..Default::default() };
        assert!(recently_failed(&t, now));
        let t = HostEntry { fail_ms: now - FAIL_RETRY - 1, ..Default::default() };
        assert!(!recently_failed(&t, now), "transient: retried after 10 min");
        let s = HostEntry { fail_ms: now - FAIL_RETRY - 1, sticky: true, ..Default::default() };
        assert!(recently_failed(&s, now), "sticky: an hour");
        let ok_after = HostEntry { fail_ms: now - 5, ok_ms: now - 1, ..Default::default() };
        assert!(!recently_failed(&ok_after, now), "a later success clears it");
    }
}
