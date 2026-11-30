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
}

fn file_path(id: Uuid) -> std::path::PathBuf {
    crate::state::journals_dir().join(format!("{id}.remote.json"))
}

impl PersistFile {
    pub fn load(id: Uuid) -> Self {
        std::fs::read(file_path(id))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, id: Uuid) {
        let Ok(data) = serde_json::to_vec(self) else { return };
        let path = file_path(id);
        let tmp = path.with_extension("json.tmp");
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(crate::state::journals_dir())?;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&data)?;
            f.sync_all()?;
            std::fs::rename(&tmp, &path)
        };
        if let Err(e) = write() {
            log::error!("remote checkpoint save failed for {id}: {e}");
        }
    }

    pub fn delete(id: Uuid) {
        let _ = std::fs::remove_file(file_path(id));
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
        let tmp = hosts_path().with_extension("json.tmp");
        if std::fs::write(&tmp, data).is_ok() {
            let _ = std::fs::rename(&tmp, hosts_path());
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
    /// Needs the user: no key auth (BatchMode refused), an untrusted host
    /// key, an unsupported platform, an unsafe `~/.pulse`, noexec home.
    Sticky(String),
    /// Transient (unreachable, timeout): retried soon.
    Transient(String),
}

impl DeliverErr {
    fn text(&self) -> &str {
        match self {
            DeliverErr::Sticky(s) | DeliverErr::Transient(s) => s,
        }
    }
}

fn classify_side_failure(out: &std::process::Output) -> DeliverErr {
    let err = String::from_utf8_lossy(&out.stderr);
    match crate::ssh_transport::classify_conn(&err) {
        crate::ssh_transport::ConnErr::Auth => DeliverErr::Sticky(
            "this host needs a password or 2FA; persistence needs key-based ssh for now".into(),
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

/// Probe + (if needed) upload. Ok = the arch and the full sha now verified
/// on the host.
pub(crate) fn deliver(program: &str, meta_args: &[String]) -> Result<HolderBin, DeliverErr> {
    let probe_body = {
        let checks: Vec<String> = bins()
            .iter()
            .filter(|b| !b.sha.is_empty())
            .map(|b| format!("[ -x $HOME/.pulse/rt/{0}/pulse-hold ] && echo HAVE {0}", b.h12()))
            .collect();
        format!("uname -sm; {}; true", checks.join("; "))
    };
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
    if text.lines().any(|l| l.trim() == format!("HAVE {}", bin.h12())) {
        // Present — but present is not proven: self-check it.
        let body = format!("$HOME/.pulse/rt/{}/pulse-hold self-check {}", bin.h12(), bin.sha);
        let out = crate::ssh_transport::run_hidden(program, &side_args(meta_args, &sh_c(&body)), None, Duration::from_secs(25))
            .map_err(|e| DeliverErr::Transient(format!("ssh: {e}")))?;
        if out.status.success() && String::from_utf8_lossy(&out.stdout).starts_with("ok ") {
            return Ok(bin);
        }
    }
    let body = format!(
        "umask 077; d=$HOME/.pulse/rt/{h}; mkdir -p $d || exit 9; t=$d/pulse-hold.tmp.$$; \
         cat > $t && chmod 700 $t && $t self-check {sha} && mv -f $t $d/pulse-hold; r=$?; rm -f $t; exit $r",
        h = bin.h12(),
        sha = bin.sha
    );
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

/// End a session over the side lane (closes its PTY: everything on it is
/// hung up, root processes included). Ok(true) = ended or already gone.
pub(crate) fn remote_kill(program: &str, meta_args: &[String], id: Uuid, hashes: &[String]) -> Result<bool, String> {
    let tries: Vec<String> = hashes
        .iter()
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|h| format!("[ -x $HOME/.pulse/rt/{h}/pulse-hold ] && exec $HOME/.pulse/rt/{h}/pulse-hold kill --id {id}"))
        .collect();
    if tries.is_empty() {
        return Err("no holder build known".into());
    }
    let body = format!("{}; echo nohold", tries.join("; "));
    let out = crate::ssh_transport::run_hidden(program, &side_args(meta_args, &sh_c(&body)), None, Duration::from_secs(25))
        .map_err(|e| e.to_string())?;
    if out.status.code() == Some(255) {
        return Err(classify_side_failure(&out).text().to_string());
    }
    Ok(true)
}

/// Phase 3: `pulse-hold ls` on the host — one JSON object per session.
pub(crate) fn remote_ls(program: &str, meta_args: &[String], hashes: &[String]) -> Result<Vec<String>, String> {
    let tries: Vec<String> = hashes
        .iter()
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|h| format!("[ -x $HOME/.pulse/rt/{h}/pulse-hold ] && exec $HOME/.pulse/rt/{h}/pulse-hold ls"))
        .collect();
    if tries.is_empty() {
        return Err("no holder build known for this host yet".into());
    }
    let body = format!("{}; echo NOHOLD", tries.join("; "));
    let out = crate::ssh_transport::run_hidden(program, &side_args(meta_args, &sh_c(&body)), None, Duration::from_secs(25))
        .map_err(|e| e.to_string())?;
    if out.status.code() == Some(255) {
        return Err(classify_side_failure(&out).text().to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if text.lines().any(|l| l.trim() == "NOHOLD") {
        return Ok(Vec::new());
    }
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('{'))
        .map(str::to_string)
        .collect())
}

/// Phase 3 (pure): classify `ls` lines against the local terminals.
pub(crate) fn classify_sessions(lines: &[String], local: &HashSet<Uuid>) -> Vec<crate::protocol::CtlRemoteSession> {
    lines
        .iter()
        .filter_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            let session = v["id"].as_str()?.to_string();
            let owner = Uuid::parse_str(&session).ok().filter(|u| local.contains(u));
            Some(crate::protocol::CtlRemoteSession {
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
}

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
    htok: String,
    secret: [u8; 32],
    program: String,
    args: Vec<String>,
    /// Journal length when the launch began (before its seam): the splice
    /// point when no checkpoint exists.
    launch_off: u64,
    expect_reattach: bool,
    staged: Option<Staged>,
    /// `Some(created)` once `hattach` arrived on this spawn.
    attached: Option<bool>,
    inst: String,
    /// The post-splice re-delivery window (image + replayed hooks, until
    /// the holder's next mark): no typing side effects, user input held.
    replaying: Option<Instant>,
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
    auth_answered: bool,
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
        let mut file = PersistFile::load(id);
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
                    s.note = format!("not persistent: {why}");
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
                            s.note = format!("not persistent: {why}");
                        });
                        return None;
                    }
                }
            }
        }
        if hashes.is_empty() {
            return None;
        }
        let secret = match file.secret_bytes() {
            Some(s) => s,
            None => {
                let s = new_secret();
                file.secret = pulse_hold::hex(&s);
                file.v = 1;
                file.save(id);
                s
            }
        };
        let expect_reattach = file.session_live;
        Some(PersistPlan {
            spawn: bootstrap::HeldSpawn {
                id,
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
        })
    }

    /// The held spawn is live: install its runtime (keyed to the session's
    /// generation, so a stale exit can never consume a successor's state).
    pub(super) fn persist_install(&self, id: Uuid, gen: u64, plan: PersistPlan, launch_off: u64) {
        let PersistPlan { spawn, secret, file, program, args, expect_reattach, staged } = plan;
        self.persist.lock().insert(
            id,
            PersistRt {
                gen,
                htok: spawn.htok,
                secret,
                program,
                args,
                launch_off,
                expect_reattach,
                staged: Some(staged),
                attached: None,
                inst: String::new(),
                replaying: None,
                connecting: Some(Instant::now()),
                held: Vec::new(),
                last_mark: None,
                hexit: None,
                kicked: None,
                file,
                auth_answered: false,
            },
        );
        self.persist_status(id, |s| {
            s.held = false;
            s.elsewhere = false;
            if s.note.starts_with("not persistent") || s.note.starts_with("attached elsewhere") {
                s.note.clear();
            }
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
                (None, Some(true)) => Some(Staged { rotation: None, f2, notices }),
                (None, _) => None,
            }
        };
        if let Some(st) = apply_now {
            self.persist_commit_staged(id, st);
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

    /// This terminal's current spawn is held (its hook epoch bump may still
    /// be staged — it is hooked all the same).
    pub(super) fn persist_held_spawn(&self, id: Uuid) -> bool {
        self.persist.lock().contains_key(&id)
    }

    /// The re-delivery window is open (no typing side effects).
    pub(super) fn persist_replaying(&self, id: Uuid) -> bool {
        self.persist.lock().get(&id).is_some_and(|r| r.replaying.is_some())
    }

    /// A shell token-checked hook is about to be processed. If it carries
    /// the STAGED rotation's token, the plain fresh shell spoke (the holder
    /// was missing on the host, or created a new session): commit today's
    /// launch rotation, F2 arming and notices first, exactly as launch()
    /// would have done eagerly.
    pub(super) fn persist_before_hook(&self, id: Uuid, token: &str) {
        let staged = {
            let mut map = self.persist.lock();
            let Some(rt) = map.get_mut(&id) else { return };
            let is_new = rt.staged.as_ref().is_some_and(|s| s.rotation.as_ref().is_some_and(|(t, _)| t == token));
            if !is_new {
                return;
            }
            if rt.attached.is_none() {
                log::info!(
                    "terminal {id}: the fresh shell spoke without a session holder — this connection is not persistent (the holder will be re-checked on the host)"
                );
                let key = host_key(&rt.program, &rt.args);
                host_put(&key, |e| e.ok_ms = 0);
            }
            rt.staged.take()
        };
        if let Some(st) = staged {
            self.persist_commit_staged(id, st);
            self.persist_release_input(id, "the fresh shell spoke");
            if self.persist.lock().get(&id).is_some_and(|r| r.attached.is_none()) {
                self.persist_status(id, |s| {
                    s.held = false;
                    s.note = "not persistent this time: the session holder was missing on the host".into();
                });
            }
        }
    }

    /// Apply launch()'s fresh-shell side effects that a held launch staged.
    fn persist_commit_staged(&self, id: Uuid, st: Staged) {
        if let Some((token, abs)) = st.rotation {
            let snap = {
                let mut map = self.blocks.lock();
                let store = map.entry(id).or_insert_with(|| blocks::BlockStore::load(id));
                store.rotate(token);
                store.close_dangling(abs, now_ms());
                (!store.recs.is_empty() || store.epoch > 1).then(|| store.clone())
            };
            if let Some(s) = snap {
                s.save(id);
                self.notify_blocks(id, s.epoch, true, s.recs.clone());
            }
            // A fresh process tree: the runtime nested-episode marker and
            // the CLI block key belong to the dead one.
            self.nested_open.lock().remove(&id);
            self.cli_blocks.lock().remove(&id);
        }
        if let Some((steps, resume)) = st.f2 {
            self.arm_reestablish(id, steps, resume);
        }
        if !st.notices.is_empty() {
            if let Some(s) = self.sessions.lock().get(&id) {
                let mut p = s.preface.lock();
                for n in &st.notices {
                    for line in n.lines() {
                        p.push_info_line(line);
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
        // Only the CURRENT spawn's holder token is trusted: a `cat` of an old
        // journal, or a program printing holder verbs, is inert.
        let trusted = self
            .persist
            .lock()
            .get(&id)
            .is_some_and(|r| (r.gen == gen || r.gen == 0) && r.htok == token && !token.is_empty());
        if !trusted {
            log::debug!("terminal {id}: holder verb {verb} with an unknown token ignored");
            return 0;
        }
        match verbs::decode(verb, json) {
            Some(Verb::Auth) => {
                self.persist_answer_auth(id);
                0
            }
            Some(Verb::Attach(info)) => self.persist_on_attach(id, abs, info),
            Some(Verb::Mark(m)) => {
                let end_replay = {
                    let mut map = self.persist.lock();
                    let Some(rt) = map.get_mut(&id) else { return 0 };
                    // Only QUIET marks become checkpoint candidates: through
                    // ConPTY, output that followed a mark in the same input
                    // chunk can be painted BEFORE the mark is passed through
                    // (field-found: a streaming-time cut lost a line). A mark
                    // placed after ≥100ms of quiet has nothing to reorder.
                    if accept_as_checkpoint(&m) {
                        rt.last_mark = Some(MarkRec { inst: rt.inst.clone(), m: m.m, off: abs, alt });
                    }
                    rt.replaying.is_some()
                };
                if end_replay {
                    self.persist_end_replay(id, "the holder's post-image mark");
                }
                0
            }
            Some(Verb::Exit(e)) => {
                log::info!("terminal {id}: the remote session ended (exit {}) — no reconnect", e.code);
                // Deliberate: on_exit consumes the stamp, so the dying ssh
                // can never qualify for auto-reconnect.
                self.mark_expected_exit(id);
                {
                    let mut map = self.persist.lock();
                    if let Some(rt) = map.get_mut(&id) {
                        rt.hexit = Some(e.code);
                        rt.file.session_live = false;
                        rt.file.mark = None;
                        rt.file.mark_off = None;
                        rt.file.inst.clear();
                        rt.file.save(id);
                    }
                }
                self.persist_status(id, |s| {
                    s.held = false;
                    s.note.clear();
                });
                0
            }
            Some(Verb::Kick(k)) => {
                let by = if k.by.is_empty() { "another device".to_string() } else { k.by };
                log::info!("terminal {id}: the remote session was taken over by {by} — not reconnecting");
                self.mark_expected_exit(id);
                if let Some(rt) = self.persist.lock().get_mut(&id) {
                    rt.kicked = Some(by.clone());
                }
                self.persist_status(id, |s| {
                    s.held = false;
                    s.elsewhere = true;
                    s.note = format!("attached elsewhere ({by}) — Retry reattaches here");
                });
                0
            }
            Some(Verb::Note(n)) => {
                if !n.text.is_empty() {
                    self.persist_status(id, |s| s.note = n.text.clone());
                }
                0
            }
            None => 0,
        }
    }

    /// `hauth`: type the session secret line. Through the PTY writer lock —
    /// the single serialized input path — so no keystroke can split it.
    fn persist_answer_auth(&self, id: Uuid) {
        let (secret, first) = {
            let mut map = self.persist.lock();
            let Some(rt) = map.get_mut(&id) else { return };
            let first = !rt.auth_answered;
            rt.auth_answered = true;
            (rt.secret, first)
        };
        if !first {
            return;
        }
        let Some(writer) = self.sessions.lock().get(&id).map(|s| s.writer.clone()) else { return };
        let mut w = writer.lock();
        let ok = nesthook::write_line(&mut **w, verbs::secret_line(&secret).trim_end_matches('\r'));
        if !ok {
            log::warn!("terminal {id}: could not answer the session holder's auth request");
        }
    }

    fn persist_on_attach(&self, id: Uuid, abs: u64, info: verbs::AttachInfo) -> i64 {
        self.resolve_reconnect(id);
        self.probe_rt.clear_auth_dead(id);
        let mut killed_on_logout = false;
        let (created, staged, cut, file, launch_off) = {
            let mut map = self.persist.lock();
            let Some(rt) = map.get_mut(&id) else { return 0 };
            rt.attached = Some(info.created);
            let same_inst = rt.file.inst == info.inst;
            rt.inst = info.inst.clone();
            rt.last_mark = None;
            let cut = if !info.created && info.since_found && same_inst {
                rt.file.mark_off.map(|o| (o, rt.file.mark_alt))
            } else {
                None
            };
            if !same_inst {
                rt.file.mark = None;
                rt.file.mark_off = None;
            }
            rt.file.inst = info.inst.clone();
            rt.file.session_live = true;
            if info.build.len() >= 12 {
                rt.file.holder_build = info.build[..12].to_string();
            }
            if info.persist == "killed-on-logout" && !rt.file.linger_explained {
                rt.file.linger_explained = true;
                killed_on_logout = true;
            }
            rt.file.save(id);
            // Reattach: everything a FRESH shell would have needed is
            // dropped — the shells are alive and already set up.
            let staged = rt.staged.take().filter(|_| info.created);
            if !info.created {
                rt.replaying = Some(Instant::now());
                rt.connecting = None;
            }
            (info.created, staged, cut, rt.file.clone(), rt.launch_off)
        };
        if killed_on_logout {
            self.persist_status(id, |s| {
                s.note = "this server ends background sessions at logout (systemd KillUserProcesses); \
                          to keep sessions running while you are away, run once on the server: \
                          loginctl enable-linger $USER"
                    .into();
            });
        }
        if created {
            if file.mark.is_some() || self.persist.lock().get(&id).is_some_and(|r| r.expect_reattach) {
                log::info!(
                    "terminal {id}: the held session was gone (server restarted or session ended) — a new one started; re-establishing as before"
                );
            } else {
                log::info!("terminal {id}: new held session (holder pid {}, {})", info.pid, info.inst);
            }
            if let Some(st) = staged {
                self.persist_commit_staged(id, st);
            }
            self.persist_release_input(id, "new held session");
            self.persist_status(id, |s| {
                s.held = true;
                s.elsewhere = false;
            });
            return 0;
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
        {
            let mut map = self.blocks.lock();
            let store = map.entry(id).or_insert_with(|| blocks::BlockStore::load(id));
            let (outer, _) = store.tokens();
            if outer.is_empty() {
                store.restore_tokens(file.outer_token.clone(), file.nested_tokens.clone());
            } else {
                let nested = store.tokens().1;
                store.restore_tokens(outer, nested);
            }
            store.restore_open();
        }
        if file.nested_open {
            self.nested_open.lock().insert(id);
        }
        if let Some(k) = file.cli_block {
            self.cli_blocks.lock().entry(id).or_insert(k);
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
        let delta = self.persist_splice(id, cut, abs, cut_alt);
        self.persist_status(id, |s| {
            s.held = true;
            s.elsewhere = false;
            if s.note.starts_with("attached elsewhere") || s.note.starts_with("not persistent") {
                s.note.clear();
            }
        });
        delta
    }

    /// Journal splice + preface rebuild + block fixup + client resync. See
    /// `Journal::splice` and `pulse_hold::engine` for the rule.
    fn persist_splice(&self, id: Uuid, cut: u64, from: u64, cut_alt: bool) -> i64 {
        let prefix = pulse_hold::engine::splice_prefix(cut_alt);
        let Ok(journal) = self.journal(id) else { return 0 };
        let (new_from, pre_bytes) = {
            let mut j = journal.lock();
            match j.splice(cut, from, &prefix) {
                Ok(nf) => {
                    let pre = j.tail_upto(nf);
                    (nf, pre)
                }
                Err(e) => {
                    log::warn!("terminal {id}: journal splice refused ({e}) — keeping the journal as received");
                    return 0;
                }
            }
        };
        let delta = new_from as i64 - from as i64;
        // Records after the cut re-open/re-arrive through the re-delivered
        // hooks; records before it (claude's still-open block) are kept.
        let snap = {
            let mut map = self.blocks.lock();
            map.get_mut(&id).and_then(|s| s.splice_at(cut).then(|| s.clone()))
        };
        if let Some(s) = snap {
            s.save(id);
        }
        // The preface (older content shown above the live mirror) must end
        // at the cut: what followed it is in the image now.
        let arcs = self
            .sessions
            .lock()
            .get(&id)
            .map(|s| (s.term.clone(), s.preface.clone()));
        if let Some((term, preface)) = arcs {
            let (cols, rows) = {
                use alacritty_terminal::grid::Dimensions;
                let t = term.lock();
                (t.columns() as u16, t.screen_lines() as u16)
            };
            let (p, _fix) = serialize::preface_with_alt_fix(&pre_bytes, cols, rows);
            *preface.lock() = p;
        }
        // Discard-and-replace for every attached client (they re-attach on
        // Reset at their real size — the proto-12 contract).
        let suspended: Vec<Arc<ClientConn>> = {
            let clients = self.clients.lock();
            clients
                .iter()
                .filter(|c| c.alive.load(Ordering::Relaxed) && c.attached.lock().remove(&id))
                .cloned()
                .collect()
        };
        if let Some(f) = frame_bytes(&D2C::Reset { id }) {
            for c in &suspended {
                c.enqueue(&f);
            }
        }
        delta
    }

    /// Close the re-delivery window: deliver input held during it.
    pub(super) fn persist_end_replay(&self, id: Uuid, why: &str) {
        self.persist_release_input(id, why);
    }

    /// Stop holding input (attach completed, re-delivery done, the plain
    /// fresh shell spoke, or a timeout) and deliver what was held — under
    /// the PTY writer lock, so it lands as one write ahead of anything typed
    /// after it.
    pub(super) fn persist_release_input(&self, id: Uuid, why: &str) {
        let writer = self.sessions.lock().get(&id).map(|s| s.writer.clone());
        let Some(writer) = writer else {
            if let Some(rt) = self.persist.lock().get_mut(&id) {
                rt.replaying = None;
                rt.connecting = None;
                rt.held.clear();
            }
            return;
        };
        let mut w = writer.lock();
        let held = {
            let mut map = self.persist.lock();
            let Some(rt) = map.get_mut(&id) else { return };
            if rt.replaying.is_none() && rt.connecting.is_none() {
                return;
            }
            rt.replaying = None;
            rt.connecting = None;
            std::mem::take(&mut rt.held)
        };
        log::debug!("terminal {id}: held-session input released ({why})");
        if !held.is_empty() {
            let _ = w.write_all(&held);
            let _ = w.flush();
            log::info!("terminal {id}: {} byte(s) of input typed while (re)attaching delivered ({why})", held.len());
        }
    }

    /// Input arriving while the connection comes up or inside the
    /// re-delivery window is held (called with the PTY writer held — the
    /// v0.1.22 single input path). True = held.
    pub(super) fn persist_hold_locked(&self, id: Uuid, bytes: &[u8]) -> bool {
        let mut map = self.persist.lock();
        let Some(rt) = map.get_mut(&id) else { return false };
        if rt.replaying.is_none() && rt.connecting.is_none() {
            return false;
        }
        rt.held.extend_from_slice(bytes);
        true
    }

    /// A journal is durable up to `upto` (fsync returned): the newest mark
    /// at or before it becomes the checkpoint — never one ahead of the disk.
    pub(super) fn persist_on_durable(&self, id: Uuid, upto: u64) {
        let snapshot = {
            let map = self.persist.lock();
            let Some(rt) = map.get(&id) else { return };
            if rt.replaying.is_some() || rt.attached.is_none() || rt.hexit.is_some() {
                return;
            }
            checkpoint_candidate(rt.last_mark.as_ref(), upto, rt.file.mark)
        };
        let Some(m) = snapshot else { return };
        let (tokens, nested_open, cli_block) = {
            let tokens = self.blocks.lock().get(&id).map(|s| s.tokens());
            (tokens, self.nested_open.lock().contains(&id), self.cli_blocks.lock().get(&id).copied())
        };
        let mut map = self.persist.lock();
        let Some(rt) = map.get_mut(&id) else { return };
        rt.file.inst = m.inst;
        rt.file.mark = Some(m.m);
        rt.file.mark_off = Some(m.off);
        rt.file.mark_alt = m.alt;
        if let Some((outer, nested)) = tokens {
            rt.file.outer_token = outer;
            rt.file.nested_tokens = nested;
        }
        rt.file.nested_open = nested_open;
        rt.file.cli_block = cli_block;
        rt.file.save(id);
    }

    /// on_exit's question: what kind of exit was this? (`durable` = the
    /// journal was just fsynced to here: the last mark becomes the
    /// checkpoint before the runtime goes away.)
    pub(super) fn persist_on_exit(&self, id: Uuid, gen: u64, durable: u64) -> HeldExit {
        self.persist_on_durable(id, durable);
        let mut map = self.persist.lock();
        let Some(rt) = map.get(&id) else { return HeldExit::Ordinary };
        if rt.gen != gen && rt.gen != 0 {
            return HeldExit::Ordinary;
        }
        let verdict = if rt.hexit.is_some() {
            HeldExit::Ended
        } else if rt.kicked.is_some() {
            HeldExit::Elsewhere
        } else if rt.attached.is_some() {
            HeldExit::Alive
        } else {
            HeldExit::Ordinary
        };
        map.remove(&id);
        drop(map);
        if verdict == HeldExit::Alive {
            self.persist_status(id, |s| s.held = false);
        }
        verdict
    }

    /// Kill/Delete: end the remote session too (background; never blocks a
    /// conn thread). The session's PTY is closed by its holder, which hangs
    /// up everything on it.
    pub(super) fn persist_end_remote(&self, id: Uuid, forget: bool) {
        let meta = self.state.lock().terminal(id).cloned();
        let file = PersistFile::load(id);
        if forget {
            PersistFile::delete(id);
        } else if file.session_live {
            let mut f = file.clone();
            f.session_live = false;
            f.mark = None;
            f.mark_off = None;
            f.inst.clear();
            f.save(id);
        }
        let Some(meta) = meta else { return };
        if !file.session_live || !Self::persist_eligible(&meta) {
            return;
        }
        let entry = host_get(&host_key(&meta.program, &meta.args));
        let (hashes, _) = Self::usable_hashes(entry.as_ref(), &file);
        let (program, args) = (meta.program.clone(), meta.args.clone());
        let _ = std::thread::Builder::new()
            .name(format!("holder-kill-{id}"))
            .spawn(move || match remote_kill(&program, &args, id, &hashes) {
                Ok(_) => log::info!("terminal {id}: remote session ended"),
                Err(e) => {
                    log::info!("terminal {id}: could not end the remote session now ({e}) — queued for the next connection");
                    pending_kill_add(&program, &args, id, &hashes);
                }
            });
    }

    /// Phase 3: the held sessions on the host terminal `id` connects to.
    /// Blocking side lane (≤25s) — ctl conn threads only.
    pub(super) fn persist_remote_sessions(
        &self,
        id: Uuid,
    ) -> Result<(String, Vec<crate::protocol::CtlRemoteSession>), (&'static str, String)> {
        let (meta, local) = {
            let state = self.state.lock();
            let meta = state
                .terminal(id)
                .cloned()
                .ok_or(("not_found", format!("no terminal {id}")))?;
            let local: HashSet<Uuid> = state.terminals.iter().map(|t| t.id).collect();
            (meta, local)
        };
        let crate::state::ShellFamily::Ssh { host } =
            crate::state::shell_family(&meta.kind, &meta.program, &meta.args)
        else {
            return Err(("not_ssh", "remote sessions are for ssh terminals".into()));
        };
        let entry = host_get(&host_key(&meta.program, &meta.args));
        let (hashes, _) = Self::usable_hashes(entry.as_ref(), &PersistFile::load(id));
        let lines = remote_ls(&meta.program, &meta.args, &hashes).map_err(|e| ("remote", e))?;
        Ok((host, classify_sessions(&lines, &local)))
    }

    /// Phase 3: end one held session on that host (orphans included).
    pub(super) fn persist_remote_end(&self, id: Uuid, session: &str) -> Result<(), (&'static str, String)> {
        let Ok(sid) = Uuid::parse_str(session) else {
            return Err(("usage", "session must be a session id".into()));
        };
        let meta = self
            .state
            .lock()
            .terminal(id)
            .cloned()
            .ok_or(("not_found", format!("no terminal {id}")))?;
        let entry = host_get(&host_key(&meta.program, &meta.args));
        let (hashes, _) = Self::usable_hashes(entry.as_ref(), &PersistFile::load(id));
        remote_kill(&meta.program, &meta.args, sid, &hashes).map_err(|e| ("remote", e))?;
        // If it was one of ours, it is gone now: the next launch starts fresh.
        if self.state.lock().terminal(sid).is_some() {
            let mut f = PersistFile::load(sid);
            if f.session_live {
                f.session_live = false;
                f.mark = None;
                f.mark_off = None;
                f.inst.clear();
                f.save(sid);
            }
        }
        Ok(())
    }

    /// The 250ms tick: close re-delivery windows whose mark never came, and
    /// retry queued remote kills now and then.
    pub(super) fn pump_persist(&self) {
        let stale: Vec<Uuid> = self
            .persist
            .lock()
            .iter()
            .filter(|(_, r)| r.replaying.is_some_and(|t| t.elapsed() >= REPLAY_MAX))
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.persist_end_replay(id, "timeout");
        }
        let slow: Vec<Uuid> = self
            .persist
            .lock()
            .iter()
            .filter(|(_, r)| r.connecting.is_some_and(|t| t.elapsed() >= CONNECT_HOLD_MAX))
            .map(|(id, _)| *id)
            .collect();
        for id in slow {
            self.persist_release_input(id, "the connection took too long");
        }
        pending_kill_pump();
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
        }
        Err(err) => {
            e.fail = err.text().to_string();
            e.fail_ms = now;
            e.sticky = matches!(err, DeliverErr::Sticky(_));
        }
    });
}

// ─────────────────────────── pending remote kills ───────────────────────────

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PendingKill {
    program: String,
    args: Vec<String>,
    id: Uuid,
    hashes: Vec<String>,
    at_ms: u64,
    tries: u32,
}

static PENDING_NEXT: Mutex<Option<Instant>> = Mutex::new(None);

fn pending_path() -> std::path::PathBuf {
    crate::state::data_dir().join("holder-pending-kills.json")
}

fn pending_load() -> Vec<PendingKill> {
    std::fs::read(pending_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn pending_save(v: &[PendingKill]) {
    if v.is_empty() {
        let _ = std::fs::remove_file(pending_path());
        return;
    }
    if let Ok(data) = serde_json::to_vec(v) {
        let tmp = pending_path().with_extension("json.tmp");
        if std::fs::write(&tmp, data).is_ok() {
            let _ = std::fs::rename(&tmp, pending_path());
        }
    }
}

static PENDING_LOCK: Mutex<()> = Mutex::new(());

fn pending_kill_add(program: &str, args: &[String], id: Uuid, hashes: &[String]) {
    let _g = PENDING_LOCK.lock();
    let mut v = pending_load();
    v.retain(|p| p.id != id);
    v.push(PendingKill {
        program: program.into(),
        args: args.to_vec(),
        id,
        hashes: hashes.to_vec(),
        at_ms: now_ms(),
        tries: 0,
    });
    pending_save(&v);
}

/// Retry queued kills every 10 minutes (and drop them after 30 days — the
/// holder's own idle reap covers a host that never comes back).
fn pending_kill_pump() {
    {
        let mut next = PENDING_NEXT.lock();
        let now = Instant::now();
        if next.is_some_and(|n| now < n) {
            return;
        }
        *next = Some(now + Duration::from_secs(600));
    }
    let _ = std::thread::Builder::new()
        .name("holder-pending-kills".into())
        .spawn(|| {
            let _g = PENDING_LOCK.lock();
            let mut v = pending_load();
            if v.is_empty() {
                return;
            }
            let now = now_ms();
            v.retain(|p| now.saturating_sub(p.at_ms) < 30 * 86_400_000);
            let mut keep = Vec::new();
            for mut p in v {
                match remote_kill(&p.program, &p.args, p.id, &p.hashes) {
                    Ok(_) => log::info!("queued remote session {} ended", p.id),
                    Err(_) => {
                        p.tries += 1;
                        keep.push(p);
                    }
                }
            }
            pending_save(&keep);
        });
}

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
        let secret = new_secret();
        let cmd = bootstrap::ssh_remote_command_held(rc, &held);
        assert!(!cmd.contains(&pulse_hold::hex(&secret)));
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

    /// Phase 3: sessions owned by a local terminal vs orphans.
    #[test]
    fn sessions_classify_owner_and_orphans() {
        let mine = Uuid::new_v4();
        let other = Uuid::new_v4();
        let local: HashSet<Uuid> = [mine].into_iter().collect();
        let lines = vec![
            format!(r#"{{"id":"{mine}","attached":true,"detached_s":null,"fg_shell":false}}"#),
            format!(r#"{{"id":"{other}","attached":false,"detached_s":120,"fg_shell":true}}"#),
            "garbage".to_string(),
        ];
        let s = classify_sessions(&lines, &local);
        assert_eq!(s.len(), 2);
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
