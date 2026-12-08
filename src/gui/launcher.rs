//! Terminal selector launcher (selector-ui-spec §3/§4): the split-+ instant
//! spawn and the launcher palette that replace the NewTerminal form modal and
//! the Import modal.
//!
//! Layout of this file: an egui-free candidate core first (`SpawnSpec`,
//! `Candidate`, `build`/`filter`/`uniquify_name`/`spec_for` — unit-testable,
//! spec §12.1) and the egui view (`view`) after it. App wiring (open/close,
//! focus routing, CreateTerminal sends) lives in gui/mod.rs.
//!
//! Doctrine: refuse-over-guess everywhere — an unknown `kind_tag` produces no
//! suggestion row and no spawn; a nonexistent typed path produces no row and
//! no error chrome. Candidates are built at open time only (plus a debounced
//! rebuild on blocks_stamp drift); the per-frame work is grouping ≤~30 cached
//! rows, never a rebuild and never a filesystem touch (§1 inv. 4/7).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::import::FoundSession;
use crate::state::{BlockRec, NewTerminal, SharedState, TermKind};

// ─────────────────────────── core types (§4.3/§10) ───────────────────────────

/// Sticky spawn choice persisted in Prefs (§10). `kind_tag` is a STRING —
/// P6 kinds ("wsl:<distro>", "ssh:<host>") deserialize without lockstep
/// releases; unknown tags are refused at spec time, never guessed into a
/// program (§14.9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpawnSpec {
    pub kind_tag: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

/// One launchable shell (P6's `gui/shells.rs::ShellChoice` will replace this
/// shape; until then the §4.8 degraded set fills it — the section is
/// data-driven either way).
#[derive(Debug, Clone)]
pub struct ShellChoice {
    pub kind_tag: String,
    pub label: String,
    pub detail: String,
}

/// The §4.8 degraded shell set (the environment-independent prefix of
/// `gui::shells::shell_choices()`): PowerShell + cmd. "New Claude session"
/// rides the same section as its own `CandKind::ClaudeNew` row. Test-only
/// since P6a — the app path enumerates through gui/shells.rs.
#[cfg(test)]
pub fn degraded_shells() -> Vec<ShellChoice> {
    vec![
        ShellChoice {
            kind_tag: "powershell".into(),
            label: "PowerShell".into(),
            detail: String::new(),
        },
        ShellChoice {
            kind_tag: "cmd".into(),
            label: "cmd".into(),
            detail: String::new(),
        },
    ]
}

#[derive(Debug, Clone)]
pub enum CandKind {
    Shell(ShellChoice),
    /// Spawn the last-used shell in this directory. (§4.5 typed paths are a
    /// view-level row — `RowRef::Typed` — activated through `dir_spec`, so
    /// they never enter the candidate index.)
    /// `wsl`: a Linux directory of that distro — it opens there in that
    /// distro, whatever last_spawn's shell (`recent_dir_row`).
    RecentDir { cwd: PathBuf, wsl: Option<String> },
    ClaudeSession {
        session_id: Uuid,
        cwd: PathBuf,
        preview: String,
    },
    /// "New Claude session" in last_spawn's cwd.
    ClaudeNew,
    /// Expands the inline ssh editor (P6c §9): freeform host + the
    /// remote-hooks toggle.
    SshTo,
    /// Expands the inline custom editor (§4.6).
    Custom,
    /// A recent (kind+cwd) combo from `Prefs.recent_spawns`.
    Suggestion { spec: SpawnSpec },
}

/// Palette sections, in display order (§4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Suggested,
    Shells,
    RecentDirs,
    ClaudeSessions,
    Custom,
}

pub const SECTION_ORDER: [Section; 5] = [
    Section::Suggested,
    Section::Shells,
    Section::RecentDirs,
    Section::ClaudeSessions,
    Section::Custom,
];

pub fn section_of(kind: &CandKind) -> Section {
    match kind {
        CandKind::Suggestion { .. } => Section::Suggested,
        CandKind::Shell(_) | CandKind::SshTo | CandKind::ClaudeNew => Section::Shells,
        CandKind::RecentDir { .. } => Section::RecentDirs,
        CandKind::ClaudeSession { .. } => Section::ClaudeSessions,
        CandKind::Custom => Section::Custom,
    }
}

fn section_label(s: Section) -> Option<&'static str> {
    match s {
        Section::Suggested => Some("SUGGESTED"),
        Section::Shells => Some("SHELLS"),
        Section::RecentDirs => Some("RECENT DIRECTORIES"),
        Section::ClaudeSessions => Some("CLAUDE SESSIONS"),
        Section::Custom => None, // the row is its own label
    }
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub kind: CandKind,
    pub label: String,
    pub secondary: String,
    pub label_lc: String,
    pub secondary_lc: String,
}

impl Candidate {
    fn new(kind: CandKind, label: String, secondary: String) -> Self {
        // Single-line-ify: claude previews can carry newlines, and a
        // multi-line galley would bleed outside the 34px row.
        let label = label.replace(['\r', '\n'], " ");
        let secondary = secondary.replace(['\r', '\n'], " ");
        let label_lc = label.to_lowercase();
        let secondary_lc = secondary.to_lowercase();
        Self { kind, label, secondary, label_lc, secondary_lc }
    }
}

// ─────────────────────────── tag mapping ───────────────────────────

/// Tags `spec_from_spawn` can turn into a real spawn today. P6a added
/// "wsl:<distro>"; P6c adds "ssh:<host>".
pub fn known_tag(tag: &str) -> bool {
    matches!(tag, "powershell" | "pwsh" | "cmd" | "claude" | "custom")
        || wsl_tag_distro(tag).is_some()
        || ssh_tag_host(tag).is_some()
}

/// "wsl:<distro>" → Some(distro); anything else (including a bare/empty
/// "wsl:") → None. The distro rides the tag so recent/sticky spawns stay
/// self-describing strings (§10).
pub fn wsl_tag_distro(tag: &str) -> Option<&str> {
    tag.strip_prefix("wsl:").filter(|d| !d.is_empty())
}

/// "ssh:<host>" → Some(host) — same self-describing-tag grammar as wsl.
pub fn ssh_tag_host(tag: &str) -> Option<&str> {
    tag.strip_prefix("ssh:").filter(|h| !h.is_empty())
}

/// Human name for a spawn kind, for suggestion rows and the instant-create
/// tooltip preview ("PowerShell · C:\dir").
pub fn display_kind(tag: &str, program: &str) -> String {
    if let Some(distro) = wsl_tag_distro(tag) {
        return format!("{distro} (WSL)");
    }
    if let Some(host) = ssh_tag_host(tag) {
        return format!("{host} (ssh)");
    }
    match tag {
        "powershell" => "PowerShell".into(),
        "pwsh" => "PowerShell 7".into(),
        "cmd" => "cmd".into(),
        "claude" => "Claude".into(),
        "custom" => Path::new(program)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| program.to_string()),
        other => other.to_string(),
    }
}

fn dir_label(cwd: &Path) -> String {
    cwd.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| cwd.to_string_lossy().to_string())
}

/// Auto-name grammar (D5, mirrors the old `default_name`): "Shell · dir",
/// "Claude · dir", "cmd · dir", bare dir for custom commands. An EMPTY dir
/// (a directory-less spec — shouldn't reach here since `win_dir` heals
/// spawn cwds, but poisoned persisted specs exist) drops the " · " suffix
/// instead of rendering a dangling "Ubuntu-24.04 · " header.
pub fn auto_name(tag: &str, cwd: &Path) -> String {
    let dir = dir_label(cwd);
    if let Some(distro) = wsl_tag_distro(tag) {
        return if dir.is_empty() {
            distro.to_string()
        } else {
            format!("{distro} · {dir}")
        };
    }
    if let Some(host) = ssh_tag_host(tag) {
        // ssh terminals have no meaningful Windows cwd — the host IS the
        // identity (the remote cwd arrives later via the hooks).
        return host.to_string();
    }
    if dir.is_empty() {
        return match tag {
            "claude" => "Claude".into(),
            "cmd" => "cmd".into(),
            "custom" => "Custom".into(),
            _ => "Shell".into(),
        };
    }
    match tag {
        "claude" => format!("Claude · {dir}"),
        "cmd" => format!("cmd · {dir}"),
        "custom" => dir,
        _ => format!("Shell · {dir}"),
    }
}

/// Is `s` an absolute WINDOWS directory: `C:\…` / `C:/…`, or UNC `\\…`?
/// (A bare `C:` is drive-relative, never absolute.)
fn win_abs(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'))
        || s.starts_with("\\\\")
}

/// Heal an inherited cwd before it becomes a WINDOWS-namespace spawn
/// (PowerShell, pwsh, cmd, Claude, custom commands). Only an absolute Windows
/// directory passes through verbatim:
///  • EMPTY — an ssh terminal's SpawnSpec carries no directory by design
///    (P6c), and inheriting it verbatim spawned `wsl --cd ""` ⇒
///    Wsl/E_INVALIDARG instant session death (2026-07-04 regression);
///  • a WSL directory — `~` (v0.1.1's WSL default) or a POSIX path from a
///    WSL row / WSL recent. A Windows process cannot start in either: the
///    daemon skipped the cwd and the session silently opened in the home dir
///    while its metadata still said `~`. For a Claude terminal that broke
///    resume outright — the session transcript is looked up under the
///    recorded cwd (`claude_session_file`), never under the home dir Claude
///    really ran in, so every relaunch re-sent `--session-id` for a session
///    that already existed.
///
/// `/mnt/<drive>/…` is that drive's Windows directory, so it maps across
/// (a WSL row in `/mnt/c/dev` followed by a PowerShell row opens `C:\dev`);
/// anything else falls back to the user's home, mirroring `default_spawn`.
fn win_dir(cwd: &Path) -> PathBuf {
    let s = cwd.to_string_lossy();
    if win_abs(&s) {
        return cwd.to_path_buf();
    }
    if let Some(local) = super::complete::posix_to_local(&s, None) {
        return local;
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("C:\\"))
}

/// Namespace-aware cwd heal (v0.1.1, the "WSL starts in /mnt/c/Users/<u>"
/// fix): ssh keeps its by-design empty cwd; a WSL tag heals empty to `~`
/// (the LINUX home — wsl.exe resolves `--cd ~` in-distro, any version, any
/// default user), never to the WINDOWS home like every other family.
/// Explicit Windows directories pass through verbatim for every tag ("open
/// this Windows project in WSL" via /mnt is a feature); a Windows-namespace
/// tag never keeps a WSL directory (`win_dir`).
fn heal_cwd(kind_tag: &str, cwd: &Path) -> PathBuf {
    if ssh_tag_host(kind_tag).is_some() {
        return cwd.to_path_buf();
    }
    if wsl_tag_distro(kind_tag).is_some() {
        return if cwd.as_os_str().is_empty() {
            PathBuf::from("~")
        } else {
            cwd.to_path_buf()
        };
    }
    win_dir(cwd)
}

/// `spec` with the cwd its spawn really uses (`heal_cwd`) — what the sticky
/// prefs should record, so a poisoned spec converges instead of replaying.
pub fn healed_spawn(spec: &SpawnSpec) -> SpawnSpec {
    let mut s = spec.clone();
    s.cwd = heal_cwd(&s.kind_tag, &s.cwd);
    s
}

/// First free " 2"/" 3"/… suffix among `taken` (case-exact, D5/§12.1-1).
pub fn uniquify_name(base: &str, taken: &[&str]) -> String {
    if !taken.contains(&base) {
        return base.to_string();
    }
    let mut n = 2u32;
    loop {
        let cand = format!("{base} {n}");
        if !taken.contains(&cand.as_str()) {
            return cand;
        }
        n += 1;
    }
}

/// The instant-create default when no `last_spawn` exists yet: PowerShell in
/// the user's home dir (§3.1), unless the legacy `Prefs.last_cwd` carries a
/// real customized directory (§9: last_cwd seeds the first spawn's cwd).
pub fn default_spawn(seed_cwd: &str) -> SpawnSpec {
    let seed = seed_cwd.trim();
    let cwd = if !seed.is_empty() && seed != "C:\\" {
        PathBuf::from(seed)
    } else {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from("C:\\"))
    };
    SpawnSpec {
        kind_tag: "powershell".into(),
        program: "powershell.exe".into(),
        args: Vec::new(),
        cwd,
    }
}

/// Tooltip preview of what a spawn spec launches (§3.1: the tooltip IS the
/// name/kind feedback).
/// A directory-less spec (ssh) previews as its kind alone — no dangling
/// " · " separator.
pub fn spawn_preview(s: &SpawnSpec) -> String {
    let kind = display_kind(&s.kind_tag, &s.program);
    if s.cwd.as_os_str().is_empty() {
        kind
    } else {
        format!("{kind} · {}", s.cwd.display())
    }
}

/// Map a `SpawnSpec` to a concrete `NewTerminal` (auto-named + uniquified).
/// Unknown tags ⇒ None — refuse-over-guess (§14.9): a wrong spawn is worse
/// than a missing one.
pub fn spec_from_spawn(
    spec: &SpawnSpec,
    folder: Option<Uuid>,
    taken: &[&str],
) -> Option<NewTerminal> {
    // P6c: hooked ssh — persisted args are `[user flags…, host]` only; the
    // daemon synthesizes the keepalives + one-shot remote bootstrap tail
    // per-spawn (token rotation), exactly like the wsl --cd/--exec tail. The
    // cwd is EMPTY: an ssh terminal has no Windows-side directory, and the
    // daemon treats a non-POSIX cwd as "remote default $HOME" (no cd).
    if let Some(host) = ssh_tag_host(&spec.kind_tag) {
        let args = if spec.args.is_empty() {
            vec![host.to_string()]
        } else {
            spec.args.clone()
        };
        let name = uniquify_name(&auto_name(&spec.kind_tag, &spec.cwd), taken);
        return Some(NewTerminal {
            name,
            folder,
            kind: TermKind::Shell,
            program: "ssh.exe".into(),
            args,
            cwd: PathBuf::new(),
            already_launched: false,
            shell_cfg: None, // remote_hooks default ON; ssh_spec opts out
        });
    }
    let (kind, program, args) = match spec.kind_tag.as_str() {
        "powershell" => (TermKind::Shell, "powershell.exe".to_string(), Vec::new()),
        "pwsh" => (TermKind::Shell, "pwsh.exe".to_string(), Vec::new()),
        // P6b: cmd is a first-class hooked Shell — the daemon injects the
        // PROMPT-env hooks per family (Custom would classify ShellFamily::
        // Other and spawn hookless).
        "cmd" => (TermKind::Shell, "cmd.exe".to_string(), Vec::new()),
        // P6a: hooked WSL bash in the picked distro. Only `-d <distro>` is
        // persisted — the daemon's spawn synthesizes the --cd/--exec tail
        // per-spawn (token rotation), exactly like the pwsh dot-source.
        tag if wsl_tag_distro(tag).is_some() => {
            let distro = wsl_tag_distro(tag).unwrap();
            (
                TermKind::Shell,
                "wsl.exe".to_string(),
                vec!["-d".to_string(), distro.to_string()],
            )
        }
        "claude" => (
            TermKind::Claude { session_id: Uuid::new_v4(), extra_args: spec.args.clone() },
            "claude".to_string(),
            Vec::new(),
        ),
        "custom" => (TermKind::Custom, spec.program.clone(), spec.args.clone()),
        _ => return None,
    };
    // Directory-full spawns only past this point (ssh returned above): an
    // empty persisted cwd (instant-create replaying an ssh-era last_spawn, a
    // poisoned recent) heals to home instead of reaching wsl.exe as --cd ""
    // — v0.1.1: WSL tags heal to the LINUX home (`~`), never the Windows one.
    let cwd = heal_cwd(&spec.kind_tag, &spec.cwd);
    let name = uniquify_name(&auto_name(&spec.kind_tag, &cwd), taken);
    Some(NewTerminal {
        name,
        folder,
        kind,
        program,
        args,
        cwd,
        already_launched: false,
        shell_cfg: None, // P6a defaults (bash); zsh/fish selection is P6a.2
    })
}

/// Directory rows (recents + typed paths): the row's dir with last_spawn's
/// kind (§4.4 "directory rows use the row's dir with last_spawn's shell").
pub fn dir_spec(
    cwd: &Path,
    last: &SpawnSpec,
    folder: Option<Uuid>,
    taken: &[&str],
) -> Option<(NewTerminal, SpawnSpec)> {
    let s = SpawnSpec {
        kind_tag: last.kind_tag.clone(),
        program: last.program.clone(),
        args: last.args.clone(),
        cwd: cwd.to_path_buf(),
    };
    let nt = spec_from_spawn(&s, folder, taken)?;
    Some((nt, s))
}

/// The typed-path CLAUDE row (Shiro report #1: "specify the folder that
/// claude session will run in"): a fresh Claude session in exactly the
/// row's directory — the same §4.5 typed-path affordance shell rows get,
/// as its own row so the choice is explicit, never inferred from
/// last_spawn's kind.
pub fn claude_dir_spec(
    cwd: &Path,
    folder: Option<Uuid>,
    taken: &[&str],
) -> Option<(NewTerminal, SpawnSpec)> {
    let s = SpawnSpec {
        kind_tag: "claude".into(),
        program: "claude".into(),
        args: Vec::new(),
        cwd: cwd.to_path_buf(),
    };
    let nt = spec_from_spawn(&s, folder, taken)?;
    Some((nt, s))
}

/// The typed-path SHELL row's effective sticky base: the row is labeled
/// "Open shell in …", so a claude-kind `last_spawn` (which would silently
/// spawn a Claude session there) heals to the PowerShell default — each
/// typed row spawns exactly what it names, and the claude choice lives on
/// its own row (`claude_dir_spec`).
pub fn shell_last(last: &SpawnSpec) -> SpawnSpec {
    if last.kind_tag == "claude" {
        powershell_at(&last.cwd)
    } else {
        dir_base(last)
    }
}

fn powershell_at(cwd: &Path) -> SpawnSpec {
    SpawnSpec {
        kind_tag: "powershell".into(),
        program: "powershell.exe".into(),
        args: Vec::new(),
        cwd: cwd.to_path_buf(),
    }
}

/// The effective sticky base for a DIRECTORY row (recent dir / typed path):
/// an ssh `last_spawn` has no local directory to open — `spec_from_spawn`
/// ignores the cwd for ssh and would silently connect to the host instead of
/// opening the clicked folder — so it heals to the PowerShell default. Every
/// other kind passes through (directory rows use last_spawn's shell, §4.4).
pub fn dir_base(last: &SpawnSpec) -> SpawnSpec {
    if ssh_tag_host(&last.kind_tag).is_some() {
        powershell_at(&last.cwd)
    } else {
        last.clone()
    }
}

/// Where `open_launcher` must route (field report #2: "the dropdown does
/// nothing on the main screen until we run a session").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenTarget {
    /// The §6.1 empty-state embed IS the launcher — target its query. Only
    /// valid while the embed actually renders: zero terminals AND the
    /// Terminal central view.
    Embed,
    /// Open the floating overlay — including on the DASHBOARD with zero
    /// terminals, where no embed renders and mutating the invisible one
    /// made every entry point a silent no-op.
    Overlay,
}

pub fn open_target(terminals_empty: bool, dashboard: bool) -> OpenTarget {
    if terminals_empty && !dashboard {
        OpenTarget::Embed
    } else {
        OpenTarget::Overlay
    }
}

/// Inline custom-command creation (§4.6). The program field's first token is
/// the program; remaining tokens (both fields, quote-aware) are args.
pub fn custom_spec(
    prog_line: &str,
    args_line: &str,
    cwd: &Path,
    folder: Option<Uuid>,
    taken: &[&str],
) -> Option<(NewTerminal, SpawnSpec)> {
    let mut tokens = split_args(prog_line);
    tokens.extend(split_args(args_line));
    if tokens.first().is_none_or(|p| p.is_empty()) {
        return None; // no program (an empty `""` is no program either)
    }
    let program = tokens.remove(0);
    let s = SpawnSpec {
        kind_tag: "custom".into(),
        program,
        args: tokens,
        // The caller passes last_spawn's cwd — heal an ssh-era empty one.
        cwd: win_dir(cwd),
    };
    let nt = spec_from_spawn(&s, folder, taken)?;
    Some((nt, s))
}

/// Freeform ssh creation (P6c §9): the "ssh to…" expansion's host line is
/// quote-aware-split into `[user flags…, host]` and validated through the
/// SAME destination rule the daemon's classifier applies (host must exist and
/// be last — a trailing remote command would classify Other and never hook).
/// `remote_hooks:false` persists the per-terminal opt-out in ShellCfg; the
/// recorded SpawnSpec carries the tag+args only, so a recent-spawn re-create
/// defaults back to hooks-on (the opt-out lives on the terminal, not the
/// recents ring).
pub fn ssh_spec(
    host_line: &str,
    remote_hooks: bool,
    folder: Option<Uuid>,
    taken: &[&str],
) -> Option<(NewTerminal, SpawnSpec)> {
    let tokens = split_args(host_line);
    let host = crate::state::ssh_destination(&tokens)?.to_string();
    let s = SpawnSpec {
        kind_tag: format!("ssh:{host}"),
        program: "ssh.exe".into(),
        args: tokens,
        cwd: PathBuf::new(),
    };
    let mut nt = spec_from_spawn(&s, folder, taken)?;
    if !remote_hooks {
        nt.shell_cfg = Some(crate::state::ShellCfg {
            remote_hooks: false,
            ..Default::default()
        });
    }
    Some((nt, s))
}

/// Activation mapping (§4.4). Returns the `NewTerminal` to send AND the
/// `SpawnSpec` to record into `last_spawn`/`recent_spawns`. `last` is the
/// effective sticky spawn (caller resolves the first-run default). None for
/// `Custom`/`SshTo` (their expansions have their own paths) and for unknown
/// tags.
pub fn spec_for(
    cand: &Candidate,
    last: &SpawnSpec,
    folder: Option<Uuid>,
    taken: &[&str],
) -> Option<(NewTerminal, SpawnSpec)> {
    match &cand.kind {
        CandKind::Shell(ch) => {
            let mut s = SpawnSpec {
                kind_tag: ch.kind_tag.clone(),
                program: String::new(),
                args: Vec::new(),
                // ssh rows carry no Windows cwd (recents dedupe by
                // (kind_tag, cwd) — keep it stable/empty per host). WSL rows
                // default to the LINUX home (v0.1.1: `~` — wsl.exe resolves
                // it in-distro; the old last_spawn inheritance landed every
                // distro in /mnt/c/Users/<u>, a Windows dir posing as a
                // Linux world). Every OTHER shell inherits last_spawn's dir
                // — healed: an ssh last_spawn's empty cwd must never ride
                // into a pwsh/cmd spawn OR its recorded spec (the --cd ""
                // regression). Explicit-directory rows (RecentDir/typed
                // paths) are untouched — "open this Windows project in WSL"
                // stays a feature.
                cwd: if ssh_tag_host(&ch.kind_tag).is_some() {
                    PathBuf::new()
                } else if wsl_tag_distro(&ch.kind_tag).is_some() {
                    PathBuf::from("~")
                } else {
                    win_dir(&last.cwd)
                },
            };
            let nt = spec_from_spawn(&s, folder, taken)?;
            s.program = nt.program.clone();
            Some((nt, s))
        }
        CandKind::Suggestion { spec } => {
            let nt = spec_from_spawn(spec, folder, taken)?;
            // Re-record the healed cwd (not the persisted one): activating a
            // poisoned empty-cwd recent converges the ring instead of
            // re-poisoning last_spawn. v0.1.1: namespace-aware — a WSL
            // recent's empty cwd heals to `~`, never the Windows home.
            let mut s = spec.clone();
            s.cwd = heal_cwd(&s.kind_tag, &s.cwd);
            Some((nt, s))
        }
        CandKind::RecentDir { cwd, wsl: Some(distro) } => {
            let wsl = SpawnSpec {
                kind_tag: format!("wsl:{distro}"),
                program: "wsl.exe".into(),
                args: Vec::new(),
                cwd: PathBuf::new(),
            };
            dir_spec(cwd, &wsl, folder, taken)
        }
        CandKind::RecentDir { cwd, wsl: None } => dir_spec(cwd, &dir_base(last), folder, taken),
        CandKind::ClaudeNew => {
            let s = SpawnSpec {
                kind_tag: "claude".into(),
                program: "claude".into(),
                args: Vec::new(),
                cwd: win_dir(&last.cwd),
            };
            let nt = spec_from_spawn(&s, folder, taken)?;
            Some((nt, s))
        }
        CandKind::ClaudeSession { session_id, cwd, preview } => {
            // Exactly the old Import spec per session (§4.4/F7), plus name
            // uniquification so pending_create's name join stays exact.
            // r3-07 (Neon #5): named like its launcher row, never by Claude's
            // munged project key ("C--Terminal-Control").
            let base: String = session_title(preview, cwd)
                .chars()
                .take(28)
                .collect::<String>()
                .trim_end()
                .to_string();
            let nt = NewTerminal {
                name: uniquify_name(&base, taken),
                folder,
                kind: TermKind::Claude { session_id: *session_id, extra_args: Vec::new() },
                program: "claude".into(),
                args: Vec::new(),
                cwd: cwd.clone(),
                already_launched: true,
                shell_cfg: None,
            };
            let s = SpawnSpec {
                kind_tag: "claude".into(),
                program: "claude".into(),
                args: Vec::new(),
                cwd: cwd.clone(),
            };
            Some((nt, s))
        }
        CandKind::SshTo | CandKind::Custom => None,
    }
}

// ─────────────────────────── build + filter (§4.3) ───────────────────────────

/// Build the candidate index. Called at open time (and on debounced
/// blocks_stamp drift while open) — NEVER per frame (§1 inv. 7).
/// `blocks` = per-terminal block records (the history corpus already
/// client-side); `sessions` = the open-time `import::scan` result (this fn
/// re-filters already-imported ids against `state` so an import de-lists on
/// the next rebuild without rescanning the filesystem).
/// `last_cwd` = the effective sticky spawn's directory: the New-Claude row
/// displays the directory it would actually open in (Shiro report #1 —
/// the target dir used to be invisible until the session was running).
pub fn build(
    state: &SharedState,
    blocks: &[(Uuid, &[BlockRec])],
    shells: &[ShellChoice],
    sessions: &[FoundSession],
    recents: &[SpawnSpec],
    last_cwd: &Path,
) -> Vec<Candidate> {
    let mut out = Vec::new();

    // Suggested: last 3 distinct spawns (`same_spawn`), MRU-first (§4.3).
    let mut seen: Vec<&SpawnSpec> = Vec::new();
    for s in recents {
        if !known_tag(&s.kind_tag) {
            continue; // refuse-over-guess: no row for tags we can't spawn
        }
        if seen.iter().any(|t| same_spawn(t, s)) {
            continue;
        }
        seen.push(s);
        out.push(Candidate::new(
            CandKind::Suggestion { spec: s.clone() },
            display_kind(&s.kind_tag, &s.program),
            s.cwd.to_string_lossy().into_owned(),
        ));
        if seen.len() == 3 {
            break;
        }
    }

    // Shells: the provided list verbatim (§4.8 degraded set until P6), plus
    // the New-Claude row.
    for ch in shells {
        out.push(Candidate::new(
            CandKind::Shell(ch.clone()),
            ch.label.clone(),
            ch.detail.clone(),
        ));
    }
    // Freeform ssh (P6c §9): always available — config hosts above are a
    // convenience, not a requirement.
    out.push(Candidate::new(
        CandKind::SshTo,
        "ssh to\u{2026}".into(),
        String::new(),
    ));
    // Secondary = the directory the session will actually start in (the
    // same heal `spec_for` applies at activation) — honest, and it makes
    // the row a hit for path-flavored queries.
    out.push(Candidate::new(
        CandKind::ClaudeNew,
        "New Claude session".into(),
        win_dir(last_cwd).to_string_lossy().into_owned(),
    ));

    // Recent directories: union of terminal cwd/live_cwd + block-rec cwds,
    // deduped, MRU by block started_ms, cap 12 (§4.3). Every row must be a
    // directory the launcher can really open (`recent_dir_row`): an ssh
    // terminal's directories are REMOTE paths (and its spawn cwd is empty by
    // design), a POSIX cwd inside a Windows shell is the world of a typed
    // `ssh`/`sudo su` on another machine, and a WSL terminal's Linux
    // directories exist only inside ITS distro. Offered as plain rows those
    // spawned last_spawn's shell "in" a path Windows does not have — the
    // session silently opened in the home dir instead.
    let families: HashMap<Uuid, crate::state::ShellFamily> = state
        .terminals
        .iter()
        .map(|t| (t.id, crate::state::shell_family(&t.kind, &t.program, &t.args)))
        .collect();
    let win_family = crate::state::ShellFamily::Other;
    let mut dirs: HashMap<String, (PathBuf, Option<String>, u64)> = HashMap::new();
    let mut counts: HashMap<String, u32> = HashMap::new();
    for t in state.terminals.iter() {
        let fam = families.get(&t.id).unwrap_or(&win_family);
        let eff = t.live_cwd.as_ref().unwrap_or(&t.cwd);
        if let Some((k, ..)) = recent_dir_row(eff, fam) {
            *counts.entry(k).or_default() += 1;
        }
        for p in [Some(&t.cwd), t.live_cwd.as_ref()].into_iter().flatten() {
            if let Some((k, p, wsl)) = recent_dir_row(p, fam) {
                dirs.entry(k).or_insert((p, wsl, 0));
            }
        }
    }
    for (id, recs) in blocks.iter() {
        let fam = families.get(id).unwrap_or(&win_family);
        for r in recs.iter() {
            let Some(c) = r.cwd.as_ref() else { continue };
            if let Some((k, p, wsl)) = recent_dir_row(c, fam) {
                let e = dirs.entry(k).or_insert((p, wsl, 0));
                e.2 = e.2.max(r.started_ms);
            }
        }
    }
    let mut dir_rows: Vec<(String, PathBuf, Option<String>, u64)> =
        dirs.into_iter().map(|(k, (p, w, m))| (k, p, w, m)).collect();
    dir_rows.sort_by(|a, b| b.3.cmp(&a.3).then(a.0.cmp(&b.0)));
    dir_rows.truncate(12);
    for (k, p, wsl, _) in dir_rows {
        let n = counts.get(&k).copied().unwrap_or(0);
        let count = (n > 1).then(|| format!("{n} terminals"));
        // A Linux directory names the distro it opens in.
        let secondary = match (&wsl, count) {
            (Some(d), Some(c)) => format!("{c} \u{B7} {d} (WSL)"),
            (Some(d), None) => format!("{d} (WSL)"),
            (None, Some(c)) => c,
            (None, None) => String::new(),
        };
        out.push(Candidate::new(
            CandKind::RecentDir { cwd: p.clone(), wsl },
            p.to_string_lossy().into_owned(),
            secondary,
        ));
    }

    // Claude sessions: minus already-imported ids, top 8 by mtime (`scan`
    // already sorts newest-first).
    let imported: HashSet<Uuid> = state
        .terminals
        .iter()
        .filter_map(|t| match &t.kind {
            TermKind::Claude { session_id, .. } => Some(*session_id),
            _ => None,
        })
        .collect();
    for s in sessions
        .iter()
        .filter(|s| !imported.contains(&s.session_id))
        .take(8)
    {
        let label = session_title(&s.preview, &s.cwd);
        let secondary = format!("{} · {}", s.cwd.to_string_lossy(), short_age(s.modified));
        out.push(Candidate::new(
            CandKind::ClaudeSession {
                session_id: s.session_id,
                cwd: s.cwd.clone(),
                preview: s.preview.clone(),
            },
            label,
            secondary,
        ));
    }

    // Custom command… — always last (§4.3).
    out.push(Candidate::new(
        CandKind::Custom,
        "Custom command\u{2026}".into(),
        String::new(),
    ));
    out
}

/// Are two recorded spawns ONE suggestion? Same kind in the same directory —
/// a Windows directory compared the way Windows does (`C:\dev` = `c:\dev\`),
/// any other spelling exactly — and, for a custom command, the same program
/// and arguments: `python bot.py` and `node dash.js` run from one folder are
/// two different things to suggest, not one replacing the other.
pub fn same_spawn(a: &SpawnSpec, b: &SpawnSpec) -> bool {
    let key = |p: &Path| {
        if win_abs(&p.to_string_lossy()) {
            dir_key(p)
        } else {
            p.to_string_lossy().into_owned()
        }
    };
    a.kind_tag == b.kind_tag
        && key(&a.cwd) == key(&b.cwd)
        && (a.kind_tag != "custom" || (a.program == b.program && a.args == b.args))
}

/// Classify one recorded directory of a terminal in `fam` as a launcher row:
/// (dedupe key, the directory, the WSL distro it must open in). None = no
/// row — the directory is not one this machine can open from the launcher.
///  • An absolute Windows directory is a plain row, whatever recorded it
///    (a WSL terminal started in `C:\proj` included).
///  • A POSIX directory of a WSL terminal with a NAMED distro is a row bound
///    to that distro: it opens `wsl -d <distro>` there, never last_spawn's
///    PowerShell. Keyed case-sensitively, per distro (Linux paths are).
///  • A default-distro WSL terminal has no name to bind to: only its
///    `/mnt/<drive>/…` directories survive, as the Windows directory they are.
///  • Everything else — a POSIX cwd under an ssh terminal or under a Windows
///    shell (a typed `ssh host`, `sudo su` on the far side), `~`, relative or
///    empty paths — is skipped.
fn recent_dir_row(
    p: &Path,
    fam: &crate::state::ShellFamily,
) -> Option<(String, PathBuf, Option<String>)> {
    use crate::state::ShellFamily;
    let s = p.to_string_lossy();
    if matches!(fam, ShellFamily::Ssh { .. }) {
        return None;
    }
    if win_abs(&s) {
        return Some((dir_key(p), p.to_path_buf(), None));
    }
    if !s.starts_with('/') {
        return None;
    }
    match fam {
        ShellFamily::WslShell { distro: Some(d) } => {
            let t = s.trim_end_matches('/');
            let t = if t.is_empty() { "/" } else { t };
            Some((format!("wsl:{}:{t}", d.to_lowercase()), p.to_path_buf(), Some(d.clone())))
        }
        ShellFamily::WslShell { distro: None } => {
            let local = super::complete::posix_to_local(&s, None)?;
            Some((dir_key(&local), local, None))
        }
        _ => None,
    }
}

/// Recent-directory dedupe key: case-insensitive, and blind to a trailing
/// separator (`C:\dev` and `C:\dev\` were two rows, splitting the
/// "N terminals" count). A root (`C:\`, `/`) keeps its separator.
fn dir_key(p: &Path) -> String {
    let s = p.to_string_lossy().to_lowercase();
    let t = s.trim_end_matches(['\\', '/']);
    if t.is_empty() || t.ends_with(':') {
        s
    } else {
        t.to_string()
    }
}

/// history::filter's exact rules over label+secondary (§4.3): tokenized
/// AND-substring, case-insensitive, no fuzz. Empty query = identity.
pub fn filter(cands: &[Candidate], query: &str) -> Vec<u32> {
    let toks: Vec<String> = query.split_whitespace().map(|t| t.to_lowercase()).collect();
    cands
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            toks.iter()
                .all(|t| c.label_lc.contains(t.as_str()) || c.secondary_lc.contains(t.as_str()))
        })
        .map(|(i, _)| i as u32)
        .collect()
}

/// Relative age in the app's one vocabulary ("just now", "5m ago": the
/// History popup and the Blocks panel say it the same way). r3-07: the
/// launcher alone said "now" / "1m" / "2d".
fn short_age(t: SystemTime) -> String {
    age_words(SystemTime::now().duration_since(t).unwrap_or_default().as_secs())
}

/// The app's relative-age wording for an age in seconds (pure, unit-tested;
/// gui/mod.rs `time_ago_ms` delegates here so there is one formatter).
pub fn age_words(secs: u64) -> String {
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

/// The title a Claude session row shows. r3-07: a session whose head had no
/// usable prompt showed Claude's munged project key ("C--Terminal-Control"),
/// internal filesystem encoding rather than a name. It now shows the folder
/// the session ran in ("Terminal Control"). A prompt is one line with its
/// whitespace runs collapsed (a pasted multi-line prompt read as gaps), and a
/// quote left open by the 80-char head cut is dropped instead of ending the
/// title on a stray `"`.
pub fn session_title(preview: &str, cwd: &Path) -> String {
    let one = preview.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.is_empty() {
        let leaf = cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !leaf.is_empty() {
            return leaf;
        }
        let whole = cwd.to_string_lossy().into_owned();
        return if whole.is_empty() { "Claude session".into() } else { whole };
    }
    if one.matches('"').count() % 2 == 1 {
        if let Some(i) = one.rfind('"') {
            let mut joined = String::with_capacity(one.len());
            joined.push_str(one[..i].trim_end());
            let rest = one[i + 1..].trim_start();
            if !rest.is_empty() {
                joined.push(' ');
                joined.push_str(rest);
            }
            let joined = joined.trim_end_matches([':', ',', ' ']).to_string();
            if !joined.is_empty() {
                return joined;
            }
        }
    }
    one
}

/// Quote-aware command line splitter (moved from gui/mod.rs with the form
/// modal's deletion — the custom expansion is now its only user).
///
/// r2-09: any whitespace separates (a pasted tab glued `-o\tKey=v` into one
/// broken argument); `"…"` and `'…'` both group, so the ssh line's
/// `-o 'ProxyCommand=ssh -W %h:%p jump' host` stays three arguments instead of
/// five with literal quotes in them; and an explicitly empty `""` / `''` is a
/// real (empty) argument, not nothing. A `'` opens a quote only at the START
/// of an argument: mid-word it is an apostrophe — `C:\Users\O'Brien\tool.exe`
/// is one path.
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_tok = false;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || (c == '\'' && !in_tok) => {
                quote = Some(c);
                in_tok = true;
            }
            None if c.is_whitespace() => {
                if in_tok {
                    out.push(std::mem::take(&mut cur));
                    in_tok = false;
                }
            }
            None => {
                cur.push(c);
                in_tok = true;
            }
        }
    }
    if in_tok {
        out.push(cur);
    }
    out
}

// ─────────────────────────── pending create (§3.2) ───────────────────────────

/// How long a pending create keeps retargeting selection before it silently
/// gives up (daemon refused / raced rename).
pub const PENDING_EXPIRY: Duration = Duration::from_secs(5);

/// Resolve a pending create against this snapshot's NEW terminals:
/// exact-name match, newest `order` wins (§3.2).
pub fn resolve_pending(name: &str, newly: &[(Uuid, &str, i64)]) -> Option<Uuid> {
    newly
        .iter()
        .filter(|(_, n, _)| *n == name)
        .max_by_key(|(_, _, o)| *o)
        .map(|(id, ..)| *id)
}

// ─────────────────────────── key plan (§8, unit-tested) ───────────────────────────

#[derive(Debug, PartialEq, Eq)]
pub enum EscAct {
    CloseFolderMenu,
    CollapseCustom,
    CollapseSsh,
    /// A typed filter is the next layer: the first Esc empties it (the
    /// palette convention), the next one closes.
    ClearQuery,
    Close,
}

/// Esc peels one layer at a time (§4.6/§8): folder menu, then whichever
/// inline expansion is open (custom / ssh — mutually exclusive), then a
/// non-empty query, then the palette itself.
pub fn esc_act(
    folder_menu_open: bool,
    custom_open: bool,
    ssh_open: bool,
    query_nonempty: bool,
) -> EscAct {
    if folder_menu_open {
        EscAct::CloseFolderMenu
    } else if custom_open {
        EscAct::CollapseCustom
    } else if ssh_open {
        EscAct::CollapseSsh
    } else if query_nonempty {
        EscAct::ClearQuery
    } else {
        EscAct::Close
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum EnterAct {
    CreateCustom,
    CreateSsh,
    ActivateSel,
}

/// Enter creates from the open expansion's fields (custom / ssh); otherwise
/// it activates the keyboard-selected row.
pub fn enter_act(custom_open: bool, ssh_open: bool) -> EnterAct {
    if custom_open {
        EnterAct::CreateCustom
    } else if ssh_open {
        EnterAct::CreateSsh
    } else {
        EnterAct::ActivateSel
    }
}

/// Does the query parse as an absolute path (§4.5)? Accepts Explorer's
/// "Copy as path" quotes and forward slashes (`C:/dev`). A UNC path needs
/// its `\\host\share` shape before it counts: a bare `\\host` would send the
/// probe into a network lookup while the user is still typing.
pub fn query_is_pathish(q: &str) -> bool {
    let q = clean_typed_path(q);
    let bytes = q.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || q
            .strip_prefix("\\\\")
            .and_then(|r| r.split_once('\\'))
            .is_some_and(|(host, share)| !host.is_empty() && !share.is_empty())
}

/// The typed query as a path: trimmed, outer quotes dropped, and a drive
/// path's forward slashes turned into backslashes (so the spawned cwd and
/// the recorded recent read like every other Windows directory).
pub fn clean_typed_path(q: &str) -> String {
    let q = q.trim();
    let q = q
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .unwrap_or(q)
        .trim();
    let b = q.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        q.replace('/', "\\")
    } else {
        q.to_string()
    }
}

// ─────────────────────────── state ───────────────────────────

/// §4.5 typed-path probe: one debounced `is_dir` per settled query, never a
/// scan per keystroke (§14.7).
pub struct TypedDir {
    pub q: String,
    pub at: Instant,
    pub checked: bool,
    pub dir: Option<PathBuf>,
    /// A UNC probe running on its own thread: a share on an unreachable host
    /// can take seconds to answer, and `is_dir` on the paint thread froze the
    /// whole window for that long, once per settled keystroke.
    pending: Option<std::sync::mpsc::Receiver<bool>>,
}

/// How long a typed path must sit still before it is probed.
const TYPED_DEBOUNCE: Duration = Duration::from_millis(250);
/// Repaint cadence while a UNC probe is in flight.
const TYPED_POLL: Duration = Duration::from_millis(50);

/// One `is_dir` answer: now, or later from a probe thread.
pub(crate) enum ProbeJob {
    Done(bool),
    Async(std::sync::mpsc::Receiver<bool>),
}

/// The production probe: a local path inline (one cheap stat), a UNC path on
/// a throwaway thread whose answer is polled (`typed_probe`).
fn probe_job(p: PathBuf) -> ProbeJob {
    if !p.to_string_lossy().starts_with("\\\\") {
        return ProbeJob::Done(p.is_dir());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(p.is_dir());
    });
    ProbeJob::Async(rx)
}

/// What the typed-path probe still owes after one advance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeWait {
    /// Repaint after this long (the debounce, or the UNC poll).
    pub repaint: Option<Duration>,
    /// The query is path-shaped and its answer is not in yet.
    pub unresolved: bool,
}

/// Advance the §4.5 typed-path probe. `settle`: answer NOW instead of after
/// the debounce — an Enter is asking for the typed row. Without it, Enter
/// within 250ms of typing a path activated whatever row the half-typed query
/// happened to leave on top (a recent directory under it, a Claude session
/// whose cwd matched, or, with nothing matching, the Custom expansion): the
/// typed row it was meant for did not exist yet. Pure but for `check`, which
/// tests inject.
pub(crate) fn typed_probe(
    st: &mut LauncherState,
    now: Instant,
    settle: bool,
    check: &dyn Fn(PathBuf) -> ProbeJob,
) -> ProbeWait {
    let idle = ProbeWait { repaint: None, unresolved: false };
    if !query_is_pathish(&st.query) {
        st.typed = None;
        return idle;
    }
    if st.typed.as_ref().is_none_or(|t| t.q != st.query) {
        st.typed = Some(TypedDir {
            q: st.query.clone(),
            at: now,
            checked: false,
            dir: None,
            pending: None,
        });
    }
    let Some(td) = st.typed.as_mut() else { return idle };
    if let Some(rx) = &td.pending {
        let answer = match rx.try_recv() {
            Ok(yes) => yes,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                return ProbeWait { repaint: Some(TYPED_POLL), unresolved: true };
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => false,
        };
        td.pending = None;
        td.checked = true;
        td.dir = answer.then(|| PathBuf::from(clean_typed_path(&td.q)));
    }
    if td.checked {
        return idle;
    }
    let elapsed = now.saturating_duration_since(td.at);
    if elapsed < TYPED_DEBOUNCE && !settle {
        return ProbeWait { repaint: Some(TYPED_DEBOUNCE - elapsed), unresolved: true };
    }
    let p = PathBuf::from(clean_typed_path(&td.q));
    match check(p.clone()) {
        ProbeJob::Done(yes) => {
            td.checked = true;
            td.dir = yes.then_some(p);
            idle
        }
        ProbeJob::Async(rx) => {
            td.pending = Some(rx);
            ProbeWait { repaint: Some(TYPED_POLL), unresolved: true }
        }
    }
}

pub struct LauncherState {
    pub query: String,
    /// Keyboard-selected index into the current display rows.
    pub sel: usize,
    pub cands: Vec<Candidate>,
    pub hits: Vec<u32>,
    /// Footer folder chip target (preset by "New terminal here…").
    pub folder: Option<Uuid>,
    pub custom_open: bool,
    /// One-frame flag: scroll the freshly-opened expansion into view (the
    /// Custom row is last — the fields would otherwise open below the fold).
    pub custom_reveal: bool,
    pub custom_prog: String,
    pub custom_args: String,
    /// P6c freeform-ssh expansion (mutually exclusive with custom_open).
    pub ssh_open: bool,
    pub ssh_reveal: bool,
    pub ssh_host: String,
    /// The per-terminal remote-hooks opt-in (default ON, spec §3.4.1).
    pub ssh_hooks: bool,
    pub typed: Option<TypedDir>,
    pub folder_menu: bool,
    /// Open-time scan results, cached so drift rebuilds never rescan the
    /// filesystem; `build` re-filters imported ids each rebuild.
    pub sessions: Vec<FoundSession>,
    pub shells: Vec<ShellChoice>,
    /// blocks_stamp at build; drift ⇒ debounced rebuild (history pattern).
    pub built: u64,
    pub built_at: Instant,
    /// §6.1 empty-state embed (inline content, no Area, no close).
    pub embedded: bool,
    /// Deferred keyboard focus for an expansion field.
    ///
    /// The Custom/SSH row toggles are *collected* inside the ScrollArea body
    /// and *applied* after it (so the row list is not mutated mid-iteration),
    /// which means the expansion — and therefore its text field — cannot have
    /// been painted on the frame the row is clicked. Calling
    /// `request_focus(Id::new("launcher_ssh_host"))` there focused a widget
    /// that did not exist, which egui forwards verbatim into the AccessKit
    /// tree and `accesskit_consumer` turns into a process-killing panic
    /// ("Focused ID … is not in the node list"). See `gui::a11y`.
    ///
    /// So the intent is *armed* here and *claimed* by the field itself on the
    /// next frame, when it is really on screen.
    pub focus_req: crate::gui::a11y::FocusRequest,
}

impl LauncherState {
    pub fn new(
        folder: Option<Uuid>,
        embedded: bool,
        shells: Vec<ShellChoice>,
        sessions: Vec<FoundSession>,
    ) -> Self {
        Self {
            query: String::new(),
            sel: 0,
            cands: Vec::new(),
            hits: Vec::new(),
            folder,
            custom_open: false,
            custom_reveal: false,
            custom_prog: String::new(),
            custom_args: String::new(),
            ssh_open: false,
            ssh_reveal: false,
            ssh_host: String::new(),
            ssh_hooks: true,
            typed: None,
            folder_menu: false,
            sessions,
            shells,
            built: u64::MAX,
            built_at: Instant::now(),
            embedded,
            focus_req: Default::default(),
        }
    }
}

// ─────────────────────────── egui view (§4.2/§7) ───────────────────────────

use egui::{
    Align2, Color32, CornerRadius, FontId, Id, Key, Modifiers, Painter, Pos2, Rect, Sense, Stroke,
    UiBuilder, Vec2,
};

use super::{draw_icon, lerp_col, semibold, Icon};
use super::{
    ACCENT, ACCENT_HOVER, BG, HOVER_T, OV_HOVER, SURFACE, SURFACE_2, SURFACE_3, SURFACE_4, TEXT,
    TEXT_FAINT, TEXT_MUTED, TEXT_SECONDARY,
};

pub struct ViewCtx<'a> {
    pub folders: &'a [crate::state::Folder],
    /// False while a modal is open — the modal owns keys and focus (§8).
    pub keys_enabled: bool,
    pub embedded: bool,
    pub width: f32,
    pub max_h: f32,
}

pub enum Activation {
    Cand(u32),
    Typed(PathBuf),
    /// The typed-path claude row: a fresh Claude session in that directory.
    TypedClaude(PathBuf),
    Custom { prog: String, args: String },
    /// Freeform ssh from the "ssh to…" expansion (P6c).
    Ssh { host_line: String, remote_hooks: bool },
}

#[derive(Default)]
pub struct LauncherOut {
    pub activate: Option<Activation>,
    /// Esc past the last layer (overlay only; the embed never closes).
    pub close: bool,
    /// Footer chip "New folder…" — App opens Modal::NewFolder.
    pub new_folder: bool,
    /// The row list's viewport height laid out this frame (S4-snapped; the
    /// hosts ignore it, the tests pin it).
    pub list_h: f32,
    /// The list continues below the viewport (its bottom fade is painted).
    pub more_below: bool,
}

/// A row chosen in the footer folder-target popup. The popup (and the whole
/// footer lane) renders in BOTH hosts — overlay and the §6.1 empty-state
/// embed (field fix: the zero-terminal first run had no folder affordance).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderPick {
    /// "(no folder)" — new terminals land ungrouped.
    None_,
    /// An existing folder becomes the spawn target.
    Folder(Uuid),
    /// "New folder…" — the App opens Modal::NewFolder (works with zero
    /// terminals; the created folder arrives via the next Snapshot and
    /// shows in the sidebar immediately).
    New,
}

/// Apply a folder-popup pick to the launcher state. Pure — shared by the
/// overlay and the embed, unit-tested (§12.1).
pub fn apply_folder_pick(st: &mut LauncherState, pick: FolderPick, out: &mut LauncherOut) {
    match pick {
        FolderPick::None_ => st.folder = None,
        FolderPick::Folder(id) => st.folder = Some(id),
        FolderPick::New => out.new_folder = true,
    }
    st.folder_menu = false;
}

/// Empty the query (first Esc, or the × in the query row): every row comes
/// back, selection returns to the top, the typed-path probe is dropped.
/// Pure — unit-tested.
pub fn clear_query(st: &mut LauncherState) {
    st.query.clear();
    st.hits = filter(&st.cands, "");
    st.sel = 0;
    st.typed = None;
    // The × beside the query also retires an open inline expansion (Neon
    // #20): its row may filter back into a different place, and typing
    // already collapses one; the first Esc reaches here only with none open.
    collapse_expansions(st);
}

/// Close both inline expansions and drop any focus intent aimed at their
/// fields (which are about to stop being painted). Pure — unit-tested.
pub fn collapse_expansions(st: &mut LauncherState) {
    if st.custom_open || st.ssh_open {
        st.custom_open = false;
        st.ssh_open = false;
        st.focus_req.clear();
    }
}

enum RowRef {
    Typed,
    /// "New Claude session in <typed path>" — rides the same §4.5 probe.
    TypedClaude,
    Cand(u32),
}

enum Item {
    Label(&'static str),
    Row(RowRef),
    /// A quiet "no matches" line: the query filtered every real row away
    /// (only the always-present Custom escape hatch would remain, which
    /// otherwise reads as if the palette ignored the typing). Never shown
    /// for a path-shaped query — a nonexistent path gets no chrome (§4.5).
    Empty,
}

const ROW_H: f32 = 34.0;
const LABEL_TOP: f32 = 12.0;
const LABEL_H: f32 = 16.0;
const LABEL_BOTTOM: f32 = 4.0;
/// r3-07: the ONE right inner edge. Every row's secondary text, the query
/// row's clear ×, and the footer hint end here, mirroring the glyph column's
/// 12px left inset. Before, secondary text ended 34px in, beside a 22px lane
/// reserved on every row for a ↩ hint shown only on the selected row: three
/// right edges 14–34px apart, and the palette read as shifted left (25px
/// padding on the left, 47px on the right). The selection is marked by its
/// accent bar and fill, and the footer names Enter, so the ↩ glyph is gone.
const RIGHT_PAD: f32 = 12.0;
/// The label/secondary inset from the row's left edge (after the glyph).
const TEXT_X: f32 = 36.0;
/// Height of the soft edge fade painted where the row list scrolls on.
/// r3-07: 28 of a 34pt row. Now that the viewport ends on a whole row
/// (S4), the fade is the only "more below" cue, and at 18pt it dimmed
/// little more than the glyphs' descenders (the round-3 shot read as a list
/// that simply ended).
const FADE_H: f32 = 28.0;

fn glyph_for(kind: &CandKind) -> Icon {
    match kind {
        CandKind::Shell(_) | CandKind::SshTo => Icon::Shell,
        CandKind::Suggestion { spec } => match spec.kind_tag.as_str() {
            "claude" => Icon::ClaudeSpark,
            "custom" => Icon::Terminal,
            _ => Icon::Shell,
        },
        CandKind::RecentDir { .. } => Icon::Folder,
        CandKind::ClaudeNew | CandKind::ClaudeSession { .. } => Icon::ClaudeSpark,
        CandKind::Custom => Icon::Plus,
    }
}

/// ~/.ssh/config host rows shown with an empty query (see `build_plan`).
const SSH_HOSTS_IDLE: usize = 5;

/// Display plan: typed row first, then filtered rows grouped by section in
/// order, section labels only for non-empty sections; empty-query caps
/// (Recent 5 / Claude 3, §4.3); the Custom row always present.
fn build_plan(st: &LauncherState) -> Vec<Item> {
    let mut items = Vec::new();
    if st.typed.as_ref().is_some_and(|t| t.dir.is_some()) {
        items.push(Item::Row(RowRef::Typed));
        items.push(Item::Row(RowRef::TypedClaude));
    }
    let typed_rows = !items.is_empty();
    let empty_q = st.query.trim().is_empty();
    let mut custom_seen = false;
    let mut other_rows = false;
    for sec in SECTION_ORDER {
        let cap = if empty_q {
            match sec {
                Section::RecentDirs => 5,
                Section::ClaudeSessions => 3,
                _ => usize::MAX,
            }
        } else {
            usize::MAX
        };
        // ~/.ssh/config hosts ride the SHELLS section; with an empty query
        // only the first few show (r2-09, Neon #29: a 40-host config pushed
        // the recent directories, the Claude sessions and Custom pages
        // down). Typing still searches every host.
        let mut config_hosts = 0usize;
        let rows: Vec<u32> = st
            .hits
            .iter()
            .copied()
            .filter(|&i| section_of(&st.cands[i as usize].kind) == sec)
            .filter(|&i| {
                let host_row = matches!(
                    &st.cands[i as usize].kind,
                    CandKind::Shell(ch) if ssh_tag_host(&ch.kind_tag).is_some()
                );
                if !(empty_q && host_row) {
                    return true;
                }
                config_hosts += 1;
                config_hosts <= SSH_HOSTS_IDLE
            })
            .take(cap)
            .collect();
        if rows.is_empty() {
            continue;
        }
        if let Some(lbl) = section_label(sec) {
            items.push(Item::Label(lbl));
        }
        for i in rows {
            if sec == Section::Custom {
                custom_seen = true;
            } else {
                other_rows = true;
            }
            items.push(Item::Row(RowRef::Cand(i)));
        }
    }
    if !empty_q && !typed_rows && !other_rows && !custom_seen && !query_is_pathish(&st.query) {
        items.push(Item::Empty);
    }
    if !custom_seen {
        // The escape hatch never filters away.
        if let Some(ci) = st.cands.iter().position(|c| matches!(c.kind, CandKind::Custom)) {
            items.push(Item::Row(RowRef::Cand(ci as u32)));
        }
    }
    // r3-07: the Custom row under rows of another section gets its own quiet
    // label. With only a 6px gap it read as the last member of whatever
    // section preceded it (a "pow" query showed SHELLS: PowerShell, Custom
    // command…), and its 56px pitch broke the list's rhythm. Alone under the
    // "no matches" line it needs none.
    if typed_rows || other_rows {
        if let Some(pos) = items.iter().position(|i| {
            matches!(i, Item::Row(RowRef::Cand(c)) if matches!(st.cands[*c as usize].kind, CandKind::Custom))
        }) {
            items.insert(pos, Item::Label(CUSTOM_LABEL));
        }
    }
    items
}

/// The Custom row's section label (see `build_plan`).
const CUSTOM_LABEL: &str = "OTHER";

/// Height of one display-plan item in the row list (expansions excluded).
fn item_height(item: &Item) -> f32 {
    match item {
        Item::Label(_) => LABEL_TOP + LABEL_H + LABEL_BOTTOM,
        Item::Row(_) | Item::Empty => ROW_H,
    }
}

/// S4 (r3-07): the row list's viewport height, snapped so it ends exactly on
/// a row's bottom edge. The overflowing list used to end wherever `max_h`
/// fell, slicing a row in half above the footer ("Custom command…" cut
/// mid-glyph in the empty-state launcher). Returns the whole list's height
/// when it fits; otherwise the deepest row end that fits (never a label
/// end: a section label alone at the bottom is an orphan); `max_h` itself
/// only when not even one row fits.
fn snap_list_height(heights: &[(f32, bool)], max_h: f32) -> f32 {
    let total: f32 = heights.iter().map(|h| h.0).sum();
    if total <= max_h {
        return total;
    }
    let mut y = 0.0;
    let mut best = None;
    for &(h, is_row) in heights {
        y += h;
        if y > max_h {
            break;
        }
        if is_row {
            best = Some(y);
        }
    }
    best.unwrap_or(max_h)
}

/// The palette body: query row, sections, custom expansion, footer. Hosted in
/// the overlay Area (gui/mod.rs) or inline in the empty-state central (§6.1).
/// Zero strokes anywhere; structure is spacing + fills (§7).
pub fn view(ui: &mut egui::Ui, st: &mut LauncherState, vc: &ViewCtx) -> LauncherOut {
    let mut out = LauncherOut::default();
    ui.set_width(vc.width);
    ui.spacing_mut().item_spacing = Vec2::ZERO;

    // ── consume nav keys BEFORE any TextEdit shows (§8, P3/P4 pattern) ──
    let (up, down, enter) = if vc.keys_enabled {
        ui.ctx().input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::Enter),
            )
        })
    } else {
        (false, false, false)
    };

    // ── typed-path probe (§4.5): debounce 250ms, then ONE is_dir — at once
    // when this Enter is asking for a row (`typed_probe`). ──
    let activating = enter
        && !st.folder_menu
        && enter_act(st.custom_open, st.ssh_open) == EnterAct::ActivateSel;
    let wait = typed_probe(st, Instant::now(), activating, &probe_job);
    if let Some(d) = wait.repaint {
        ui.ctx().request_repaint_after(d);
    }
    // A share still answering: this Enter waits for its row rather than
    // activating whatever the half-resolved list shows.
    let enter = enter && !(activating && wait.unresolved);
    let esc = vc.keys_enabled
        && (st.folder_menu
            || st.custom_open
            || st.ssh_open
            || !st.query.is_empty()
            || !vc.embedded)
        && ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
    let esc_a = esc.then(|| esc_act(st.folder_menu, st.custom_open, st.ssh_open, !st.query.is_empty()));
    // Clearing applies BEFORE the field paints, so the emptied query (and
    // its hint) shows on this very frame.
    if esc_a == Some(EscAct::ClearQuery) {
        clear_query(st);
    }

    // ── query row (36px): ❯ + borderless TextEdit, no input well ──
    let (qrect, _) = ui.allocate_exact_size(Vec2::new(vc.width, 36.0), Sense::hover());
    ui.painter().text(
        Pos2::new(qrect.min.x + 20.0, qrect.center().y),
        Align2::CENTER_CENTER,
        "\u{276f}",
        FontId::monospace(13.0),
        ACCENT,
    );
    // Clear (×): signal-only — present while there is a query to clear,
    // the mouse twin of the first Esc. Its 24px lane is reserved always so
    // the field never changes width as the query empties/fills.
    // The × glyph (10px) ends on the shared right edge; its 20px hit box
    // stays centred on the glyph.
    let clear_rect = Rect::from_center_size(
        Pos2::new(qrect.max.x - RIGHT_PAD - 5.0, qrect.center().y),
        Vec2::splat(20.0),
    );
    if !st.query.is_empty() {
        let cresp = ui.interact(clear_rect, Id::new("launcher_q_clear"), Sense::click());
        let ct = ui
            .ctx()
            .animate_bool_with_time(cresp.id, cresp.hovered(), HOVER_T);
        if ct > 0.0 {
            ui.painter()
                .rect_filled(clear_rect, CornerRadius::same(4), SURFACE_2.gamma_multiply(ct));
        }
        draw_icon(
            ui.painter(),
            Rect::from_center_size(clear_rect.center(), Vec2::splat(10.0)),
            Icon::Close,
            lerp_col(TEXT_MUTED, TEXT, ct),
        );
        if cresp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Clear")
            .clicked()
        {
            clear_query(st);
        }
    }
    // The query text starts on the rows' label column (TEXT_X) and the ❯ sits
    // on their glyph column: one grid from the query down (the text used to
    // start ~6px left of every label below it).
    let te_rect = Rect::from_min_max(
        Pos2::new(qrect.min.x + TEXT_X, qrect.min.y + 7.0),
        Pos2::new(clear_rect.min.x - 6.0, qrect.max.y - 7.0),
    );
    let mut tui = ui.new_child(
        UiBuilder::new()
            .max_rect(te_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    // final-c: one placeholder voice — sentence case, like "Type a
    // command…", "Search history…", "Filter commands…".
    let hint = if vc.width < 380.0 {
        "Type to filter\u{2026}"
    } else {
        "Type to filter \u{2014} shells, folders, paths, sessions"
    };
    let te = tui.add(
        egui::TextEdit::singleline(&mut st.query)
            .id(Id::new("launcher_q"))
            .font(FontId::proportional(13.0))
            .frame(egui::Frame::NONE)
            .margin(egui::Margin::ZERO)
            .desired_width(te_rect.width()),
    );
    if st.query.is_empty() {
        paint_placeholder(ui.painter(), te.rect, hint, FontId::proportional(13.0));
    }
    // A focus intent armed when the launcher was opened is claimed here, on
    // the painted response — never as a bare `request_focus` for an id that
    // may not exist in this pass (see `LauncherState::focus_req`).
    let claimed = st.focus_req.take_if(Id::new("launcher_q"));
    // Still armed after that means the intent belongs to an expansion field
    // that is about to paint: the query must not snatch focus back from it.
    let pending_elsewhere = st.focus_req.is_armed();
    // r3-07 (Neon #20): re-grab only when NOTHING holds the keyboard. Every
    // frame used to re-request it, which took focus away from any other
    // field (a sidebar folder rename beside the empty-state launcher).
    let free = ui.ctx().memory(|m| m.focused().is_none() || m.has_focus(te.id));
    if (claimed || (vc.keys_enabled && !pending_elsewhere && free))
        && !st.custom_open
        && !st.ssh_open
        && !st.folder_menu
    {
        te.request_focus();
    }
    if te.changed() {
        st.hits = filter(&st.cands, &st.query);
        st.sel = 0;
        // Refining the query retires an open inline expansion: its row may
        // have just filtered away, and a hidden-but-open expansion froze
        // Up/Down and made Enter create from fields no longer on screen.
        collapse_expansions(st);
    }

    // ── display plan + keyboard application ──
    let plan = build_plan(st);
    let sel_count = plan
        .iter()
        .filter(|i| matches!(i, Item::Row(_)))
        .count();
    st.sel = st.sel.min(sel_count.saturating_sub(1));
    let mut kb_moved = false;
    if !st.custom_open && !st.ssh_open && !st.folder_menu {
        if up && st.sel > 0 {
            st.sel -= 1;
            kb_moved = true;
        }
        if down && st.sel + 1 < sel_count {
            st.sel += 1;
            kb_moved = true;
        }
    }
    if let Some(act) = esc_a {
        // Collapsing an expansion must also drop any focus intent aimed at a
        // field inside it: that field is about to stop being painted.
        match act {
            EscAct::CloseFolderMenu => st.folder_menu = false,
            EscAct::ClearQuery => {} // applied before the query row painted
            EscAct::CollapseCustom => {
                st.custom_open = false;
                st.focus_req.clear();
            }
            EscAct::CollapseSsh => {
                st.ssh_open = false;
                st.focus_req.clear();
            }
            EscAct::Close => {
                if !vc.embedded {
                    out.close = true;
                }
            }
        }
    }
    let custom_ready = split_args(&st.custom_prog).first().is_some_and(|p| !p.is_empty());
    // Same validation the daemon's classifier applies: a destination exists
    // and is the last token (anything after it would be a remote command).
    let ssh_ready = crate::state::ssh_destination(&split_args(&st.ssh_host)).is_some();
    let mut toggle_custom = false;
    let mut toggle_ssh = false;
    // An open folder popup owns Enter like it owns Up/Down: Enter used to
    // spawn the row hidden behind the popup.
    if enter && !st.folder_menu {
        match enter_act(st.custom_open, st.ssh_open) {
            EnterAct::CreateCustom => {
                if custom_ready {
                    out.activate = Some(Activation::Custom {
                        prog: st.custom_prog.clone(),
                        args: st.custom_args.clone(),
                    });
                }
            }
            EnterAct::CreateSsh => {
                if ssh_ready {
                    out.activate = Some(Activation::Ssh {
                        host_line: st.ssh_host.clone(),
                        remote_hooks: st.ssh_hooks,
                    });
                }
            }
            EnterAct::ActivateSel => {
                if let Some(item) = plan
                    .iter()
                    .filter_map(|i| match i {
                        Item::Row(r) => Some(r),
                        _ => None,
                    })
                    .nth(st.sel)
                {
                    match item {
                        RowRef::Typed => {
                            if let Some(p) =
                                st.typed.as_ref().and_then(|t| t.dir.clone())
                            {
                                out.activate = Some(Activation::Typed(p));
                            }
                        }
                        RowRef::TypedClaude => {
                            if let Some(p) =
                                st.typed.as_ref().and_then(|t| t.dir.clone())
                            {
                                out.activate = Some(Activation::TypedClaude(p));
                            }
                        }
                        RowRef::Cand(i) => match st.cands[*i as usize].kind {
                            CandKind::Custom => toggle_custom = true,
                            CandKind::SshTo => toggle_ssh = true,
                            _ => out.activate = Some(Activation::Cand(*i)),
                        },
                    }
                }
            }
        }
    }

    // ── rows ──
    let width = vc.width;
    // Floor: a tiny host window must still show a few rows (the embed's
    // budget can go to ~0 or below on a short window).
    let budget = vc.max_h.max(80.0);
    // S4: at rest the viewport ends on a row's bottom edge. An open
    // expansion's height is not in the plan, so it keeps the plain budget
    // (it scrolls itself into view anyway).
    let list_h = if st.custom_open || st.ssh_open {
        budget
    } else {
        let heights: Vec<(f32, bool)> = plan
            .iter()
            .map(|i| (item_height(i), !matches!(i, Item::Label(_))))
            .collect();
        snap_list_height(&heights, budget)
    };
    out.list_h = list_h;
    let scroll = egui::ScrollArea::vertical()
        .max_height(list_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let mut sel_i = 0usize;
            // The row right under a section label (Neon #21): a keyboard
            // move onto it brings the label into view too, in every
            // section, not only the first.
            let mut after_label = false;
            for item in &plan {
                let under_label = std::mem::replace(&mut after_label, matches!(item, Item::Label(_)));
                match item {
                    Item::Empty => {
                        let (erect, _) =
                            ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::hover());
                        ui.painter().text(
                            Pos2::new(erect.min.x + TEXT_X, erect.center().y),
                            Align2::LEFT_CENTER,
                            "No matching shells, directories or sessions",
                            FontId::proportional(12.0),
                            TEXT_MUTED,
                        );
                    }
                    Item::Label(lbl) => {
                        ui.add_space(LABEL_TOP);
                        let (lrect, _) = ui
                            .allocate_exact_size(Vec2::new(width, LABEL_H), Sense::hover());
                        ui.painter().text(
                            Pos2::new(lrect.min.x + 12.0, lrect.center().y),
                            Align2::LEFT_CENTER,
                            *lbl,
                            semibold(11.0),
                            TEXT_MUTED,
                        );
                        ui.add_space(LABEL_BOTTOM);
                    }
                    Item::Row(rref) => {
                        let this_sel = sel_i;
                        sel_i += 1;
                        let selected = this_sel == st.sel;
                        let (glyph, label, secondary, is_custom, is_ssh_to) = match rref {
                            RowRef::Typed => {
                                let p = st
                                    .typed
                                    .as_ref()
                                    .and_then(|t| t.dir.as_ref())
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_default();
                                (Icon::Folder, format!("Open shell in {p}"), String::new(), false, false)
                            }
                            RowRef::TypedClaude => {
                                let p = st
                                    .typed
                                    .as_ref()
                                    .and_then(|t| t.dir.as_ref())
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_default();
                                (
                                    Icon::ClaudeSpark,
                                    format!("New Claude session in {p}"),
                                    String::new(),
                                    false,
                                    false,
                                )
                            }
                            RowRef::Cand(i) => {
                                let c = &st.cands[*i as usize];
                                (
                                    glyph_for(&c.kind),
                                    c.label.clone(),
                                    c.secondary.clone(),
                                    matches!(c.kind, CandKind::Custom),
                                    matches!(c.kind, CandKind::SshTo),
                                )
                            }
                        };
                        let label_is_path = match rref {
                            RowRef::Typed | RowRef::TypedClaude => true,
                            RowRef::Cand(i) => matches!(
                                st.cands[*i as usize].kind,
                                CandKind::RecentDir { .. }
                            ),
                        };
                        let (rect, resp) = ui
                            .allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        let p = ui.painter().clone();
                        // Hover eases in/out (HOVER_T, the app-wide hover
                        // timing) instead of snapping on and off.
                        let ht = ui
                            .ctx()
                            .animate_bool_with_time(resp.id, resp.hovered(), HOVER_T);
                        if selected {
                            // Same selection grammar as the sidebar (§4.2).
                            p.rect_filled(rect, CornerRadius::same(6), super::ACCENT_SUBTLE);
                            let bar = Rect::from_min_max(
                                Pos2::new(rect.min.x + 3.0, rect.min.y + 4.0),
                                Pos2::new(rect.min.x + 5.0, rect.max.y - 4.0),
                            );
                            p.rect_filled(bar, CornerRadius::same(1), ACCENT);
                        }
                        if ht > 0.0 {
                            // SURFACE_2 like the history popup and ghost
                            // buttons (the bare OV_HOVER tint was all but
                            // invisible); over the selection only the faint
                            // overlay, so the accent fill keeps its identity.
                            let fill = if selected { OV_HOVER } else { SURFACE_2 };
                            p.rect_filled(rect, CornerRadius::same(6), fill.gamma_multiply(ht));
                        }
                        let grect = Rect::from_center_size(
                            Pos2::new(rect.min.x + 20.0, rect.center().y),
                            Vec2::splat(16.0),
                        );
                        // The glyph brightens with the row's emphasis (hover
                        // or kb selection), like the sidebar's icon buttons.
                        let emph = if selected { 1.0 } else { ht };
                        draw_icon(&p, grect.shrink(1.0), glyph, lerp_col(TEXT_MUTED, TEXT_SECONDARY, emph));
                        // Secondary, right-aligned on the shared right edge
                        // (RIGHT_PAD); it never moves with the selection.
                        let right_x = rect.max.x - RIGHT_PAD;
                        let mut sec_w = 0.0;
                        if !secondary.is_empty() {
                            // At most half the text lane, middle-ellipsized
                            // to fit (head + tail of a path are the useful
                            // parts): on a narrow palette a long path no
                            // longer runs over the glyph or squeezes the
                            // label down to a lone "…".
                            let max_sec = (right_x - (rect.min.x + TEXT_X)) * 0.5;
                            let font = FontId::proportional(11.0);
                            let sg = p.layout_no_wrap(
                                super::ellipsize_to_px(&p, &secondary, &font, max_sec),
                                font,
                                TEXT_MUTED,
                            );
                            sec_w = sg.size().x;
                            p.galley(
                                Pos2::new(right_x - sec_w, rect.center().y - sg.size().y / 2.0),
                                sg,
                                TEXT_MUTED,
                            );
                        }
                        // Label: one line, ending in an ellipsis at its
                        // lane (a long Claude-session title used to be cut
                        // mid-glyph against the secondary text).
                        let lane_end = right_x - sec_w - 12.0;
                        let lane_w = (lane_end - (rect.min.x + TEXT_X)).max(4.0);
                        // Directory labels lose their MIDDLE instead: the
                        // leaf folder (the part that tells rows apart)
                        // always survives.
                        let label = if label_is_path {
                            super::ellipsize_to_px(&p, &label, &FontId::proportional(13.0), lane_w)
                        } else {
                            label
                        };
                        // The query's matched characters in the accent (the
                        // Ctrl-R / History grammar): a filtered row says why
                        // it is there.
                        let spans = match_spans(&label, &st.query);
                        let mut job = highlight_job(
                            &label,
                            &spans,
                            &FontId::proportional(13.0),
                            TEXT,
                            ACCENT,
                        );
                        job.wrap = egui::text::TextWrapping::truncate_at_width(lane_w);
                        let lg = p.layout_job(job);
                        p.galley(
                            Pos2::new(rect.min.x + TEXT_X, rect.center().y - lg.size().y / 2.0),
                            lg,
                            TEXT,
                        );
                        if kb_moved && selected {
                            // Keep a little context around the kb row (it
                            // used to stop flush against the clip edge), and
                            // a row under a section label brings the label
                            // back into view too.
                            let above = if under_label {
                                LABEL_TOP + LABEL_H + LABEL_BOTTOM
                            } else {
                                8.0
                            };
                            ui.scroll_to_rect(
                                Rect::from_min_max(
                                    Pos2::new(rect.min.x, rect.min.y - above),
                                    Pos2::new(rect.max.x, rect.max.y + 8.0),
                                ),
                                None,
                            );
                        }
                        if resp.clicked() {
                            st.sel = this_sel;
                            match rref {
                                RowRef::Typed => {
                                    if let Some(pth) =
                                        st.typed.as_ref().and_then(|t| t.dir.clone())
                                    {
                                        out.activate = Some(Activation::Typed(pth));
                                    }
                                }
                                RowRef::TypedClaude => {
                                    if let Some(pth) =
                                        st.typed.as_ref().and_then(|t| t.dir.clone())
                                    {
                                        out.activate =
                                            Some(Activation::TypedClaude(pth));
                                    }
                                }
                                RowRef::Cand(i) => {
                                    if is_custom {
                                        toggle_custom = true;
                                    } else if is_ssh_to {
                                        toggle_ssh = true;
                                    } else {
                                        out.activate = Some(Activation::Cand(*i));
                                    }
                                }
                            }
                        }
                        // §4.6: the expansion grows in place below the row.
                        if is_custom && st.custom_open {
                            custom_expansion(ui, st, width, custom_ready, &mut out);
                        }
                        if is_ssh_to && st.ssh_open {
                            ssh_expansion(ui, st, width, ssh_ready, &mut out);
                        }
                    }
                }
            }
        });
    // Soft edge fades where the list continues past the viewport: an
    // overflowing list used to end on a row (or a lone section label) cut
    // mid-height. Spacing-and-shadow structure, never a divider line.
    {
        let vis = scroll.inner_rect;
        let off = scroll.state.offset.y;
        let more_above = off > 0.5;
        let more_below = off + vis.height() < scroll.content_size.y - 0.5;
        out.more_below = more_below;
        let host = if vc.embedded { BG } else { SURFACE };
        let p = ui.painter().with_clip_rect(vis);
        if more_above {
            edge_fade(&p, Rect::from_min_size(vis.min, Vec2::new(vis.width(), FADE_H)), host, true);
        }
        if more_below {
            edge_fade(
                &p,
                Rect::from_min_max(Pos2::new(vis.min.x, vis.max.y - FADE_H), vis.max),
                host,
                false,
            );
        }
    }

    // Toggles are applied AFTER the body above, so the expansion they open
    // paints for the first time on the NEXT frame. Focus is therefore armed,
    // not requested: `expansion_field` claims it when the field is real.
    // Requesting it here focused a non-existent widget and killed the process
    // through the AccessKit tree — see `LauncherState::focus_req`.
    if toggle_custom {
        st.custom_open = !st.custom_open;
        if st.custom_open {
            st.ssh_open = false; // one inline expansion at a time
            st.custom_reveal = true;
            st.focus_req.arm(Id::new("launcher_custom_prog"));
        } else {
            st.focus_req.clear(); // the field is gone; never focus it later
        }
    }
    if toggle_ssh {
        st.ssh_open = !st.ssh_open;
        if st.ssh_open {
            st.custom_open = false;
            st.ssh_reveal = true;
            st.focus_req.arm(Id::new("launcher_ssh_host"));
        } else {
            st.focus_req.clear();
        }
    }
    // Age the pending request after the UI has had its chance to claim it, so
    // a request for an expansion that never opens cannot ambush a later one.
    st.focus_req.tick();

    // ── footer lane (28px, §4.2) — overlay AND the §6.1 empty-state embed.
    // The embed used to skip it entirely, leaving the zero-terminal first
    // run with no way to create or target a folder (field report). Same
    // quiet grammar in both hosts; only the Esc hint differs (the embed
    // never closes on Esc).
    {
        ui.add_space(4.0);
        let (frect, _) = ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::hover());
        let p = ui.painter().clone();
        let fname = folder_chip_label(
            st.folder
                .and_then(|id| vc.folders.iter().find(|f| f.id == id))
                .map(|f| f.name.as_str()),
        );
        let hint_font = FontId::proportional(11.0);
        let hint_w = p
            .layout_no_wrap(footer_hint(vc.embedded).into(), hint_font.clone(), TEXT_FAINT)
            .size()
            .x;
        // A long folder name is middle-ellipsized to the room left of the
        // hint: the chip must never paint over it.
        let chip_font = FontId::proportional(12.0);
        let chip_budget =
            (frect.width() - TEXT_X - 20.0 - 16.0 - hint_w - RIGHT_PAD).max(60.0);
        let chip_txt = super::ellipsize_to_px(&p, &fname, &chip_font, chip_budget);
        // Laid out with the PLACEHOLDER colour so `galley`'s colour argument
        // really tints it (a baked colour made the hover lerp a no-op).
        let cg = p.layout_no_wrap(chip_txt, chip_font, Color32::PLACEHOLDER);
        // r3-07: a folder glyph on the rows' glyph column says what the chip
        // targets (the sidebar group), and the name sits on the rows' text
        // column: one grid from the query row to the footer. Text + a
        // painted chevron (the old "▾" text glyph came from a fallback face).
        let chip_rect = Rect::from_min_max(
            Pos2::new(frect.min.x + 8.0, frect.center().y - 11.0),
            Pos2::new(frect.min.x + TEXT_X + cg.size().x + 4.0 + 10.0 + 6.0, frect.center().y + 11.0),
        );
        let chip = ui.interact(chip_rect, Id::new("launcher_folder_chip"), Sense::click());
        // The pill holds while its menu is open: the chip reads as the
        // menu's anchor, not as a dead label under an open popup.
        let ct = ui
            .ctx()
            .animate_bool_with_time(chip.id, chip.hovered() || st.folder_menu, HOVER_T);
        if ct > 0.0 {
            p.rect_filled(chip_rect, CornerRadius::same(6), SURFACE_2.gamma_multiply(ct));
        }
        let fg = lerp_col(TEXT_SECONDARY, TEXT, ct);
        draw_icon(
            &p,
            Rect::from_center_size(Pos2::new(frect.min.x + 20.0, chip_rect.center().y), Vec2::splat(13.0)),
            Icon::Folder,
            lerp_col(TEXT_MUTED, TEXT_SECONDARY, ct),
        );
        let text_x = frect.min.x + TEXT_X;
        p.galley(
            Pos2::new(text_x, chip_rect.center().y - cg.size().y / 2.0),
            cg.clone(),
            fg,
        );
        // The menu opens ABOVE the chip, so the open state points up.
        let chev = Rect::from_center_size(
            Pos2::new(text_x + cg.size().x + 4.0 + 5.0, chip_rect.center().y),
            Vec2::splat(10.0),
        );
        draw_icon(
            &p,
            chev,
            if st.folder_menu { Icon::ChevronUp } else { Icon::ChevronDown },
            lerp_col(TEXT_MUTED, TEXT_SECONDARY, ct),
        );
        if chip
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Folder new terminals go into")
            .clicked()
        {
            st.folder_menu = !st.folder_menu;
        }
        // Right edge on the shared right edge (rows' secondary text, the
        // query row's ×): one grid, top to bottom.
        p.text(
            Pos2::new(frect.max.x - RIGHT_PAD, frect.center().y),
            Align2::RIGHT_CENTER,
            footer_hint(vc.embedded),
            hint_font,
            TEXT_MUTED,
        );

        // Folder chip popup: strokeless surface, same grammar as the panels.
        if st.folder_menu {
            folder_menu(ui.ctx(), st, vc, chip_rect, &mut out);
        }
    }
    // (No trailing space: the overlay frame's 6px margin already closes the
    // palette — the extra 6 left the bottom edge twice as deep as the top.)
    out
}

/// The footer's quiet key hint. The embed never closes on Esc, so it only
/// names Enter.
fn footer_hint(embedded: bool) -> &'static str {
    if embedded {
        "Enter creates"
    } else {
        "Enter creates  \u{00b7}  Esc closes"
    }
}

/// Gap between an empty field's caret and its placeholder's first glyph.
pub(crate) const PLACEHOLDER_GAP: f32 = 4.0;

/// An empty text field's placeholder, painted a caret's width clear of the
/// caret. r3-07: egui's `hint_text` starts on the caret's own x, so the 2px
/// caret overprinted the first letter ("|type to filter", "|Search…",
/// "|Filter commands"). `field` is the TextEdit's rect; the text is muted
/// and vertically centred on it.
pub(crate) fn paint_placeholder(p: &Painter, field: Rect, text: &str, font: FontId) {
    p.text(
        Pos2::new(field.min.x + PLACEHOLDER_GAP, field.center().y),
        Align2::LEFT_CENTER,
        text,
        font,
        TEXT_MUTED,
    );
}

/// Byte ranges of `text` that a launcher/history query's tokens match
/// (case-insensitive substring per whitespace token, the `filter` rule),
/// sorted and merged. r3-07: the filtered palette never showed WHY a row
/// matched ("pow" left "PowerShell" unmarked). Empty when the text's
/// lowercase form changes byte length (non-ASCII case folding), where byte
/// offsets would not line up; a missing highlight beats a wrong one.
pub(crate) fn match_spans(text: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    let lc = text.to_lowercase();
    if lc.len() != text.len() {
        return Vec::new();
    }
    let mut spans: Vec<std::ops::Range<usize>> = Vec::new();
    for tok in query.split_whitespace() {
        let t = tok.to_lowercase();
        if t.is_empty() {
            continue;
        }
        let mut from = 0;
        while let Some(i) = lc[from..].find(&t) {
            let s = from + i;
            let e = s + t.len();
            if text.is_char_boundary(s) && text.is_char_boundary(e) {
                spans.push(s..e);
            }
            from = e;
        }
    }
    spans.sort_by_key(|r| r.start);
    let mut merged: Vec<std::ops::Range<usize>> = Vec::new();
    for r in spans {
        match merged.last_mut() {
            Some(m) if r.start <= m.end => m.end = m.end.max(r.end),
            _ => merged.push(r),
        }
    }
    merged
}

/// A one-line layout job for `text` with the `spans` lifted to `hit`.
pub(crate) fn highlight_job(
    text: &str,
    spans: &[std::ops::Range<usize>],
    font: &FontId,
    base: Color32,
    hit: Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let mut at = 0;
    for r in spans {
        if r.start > at {
            job.append(&text[at..r.start], 0.0, egui::TextFormat::simple(font.clone(), base));
        }
        job.append(&text[r.clone()], 0.0, egui::TextFormat::simple(font.clone(), hit));
        at = r.end;
    }
    if at < text.len() {
        job.append(&text[at..], 0.0, egui::TextFormat::simple(font.clone(), base));
    }
    job
}

/// The footer chip's target name, in the sidebar's own words: a terminal
/// with no folder sits under "Ungrouped" there. r3-07: the chip said
/// "in: (no folder)", which judges read as debug text.
fn folder_chip_label(folder: Option<&str>) -> String {
    folder.map(str::to_owned).unwrap_or_else(|| "Ungrouped".into())
}

/// A vertical fade from the host background to transparent (`solid_top`:
/// opaque edge at the top) — the scroll-edge shadow of the row list.
fn edge_fade(p: &Painter, rect: Rect, host: Color32, solid_top: bool) {
    let (top, bottom) = if solid_top {
        (host, Color32::TRANSPARENT)
    } else {
        (Color32::TRANSPARENT, host)
    };
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    p.add(mesh);
}

/// One borderless expansion field on a SURFACE_2 well (shared by the custom
/// and ssh expansions).
///
/// `focus` carries the deferred focus intent armed when the row was clicked a
/// frame earlier (see [`LauncherState::focus_req`]): the field claims it here,
/// where the widget provably exists, so focus can never name an unpainted id.
fn expansion_field(
    ui: &mut egui::Ui,
    width: f32,
    id: &str,
    text: &mut String,
    hint: &str,
    focus: &mut crate::gui::a11y::FocusRequest,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::hover());
    let well = Rect::from_min_max(
        Pos2::new(rect.min.x + TEXT_X, rect.min.y + 2.0),
        Pos2::new(rect.max.x - 12.0, rect.max.y - 2.0),
    );
    let wid = Id::new(id);
    // Focus lifts the well one surface step (eased) — which of the two
    // fields has the caret is visible at a glance, with no focus ring.
    let focused = ui.memory(|m| m.has_focus(wid));
    let ft = ui
        .ctx()
        .animate_bool_with_time(wid.with("focus"), focused, HOVER_T);
    ui.painter()
        .rect_filled(well, CornerRadius::same(6), lerp_col(SURFACE_2, SURFACE_3, ft));
    // The whole well is the field: its padding (outside the TextEdit's own
    // rect) used to swallow clicks. Registered BEFORE the TextEdit so the
    // TextEdit stays on top wherever the two overlap.
    let well_resp = ui
        .interact(well, wid.with("well"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::Text);
    let mut fui = ui.new_child(
        UiBuilder::new()
            .max_rect(well.shrink2(Vec2::new(8.0, 3.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    let resp = fui.add(
        egui::TextEdit::singleline(text)
            .id(wid)
            .hint_text(hint)
            .font(FontId::proportional(13.0))
            .frame(egui::Frame::NONE)
            .desired_width(well.width() - 16.0),
    );
    // Both requests name the TextEdit that was just painted above — never a
    // not-yet-existing id (see `LauncherState::focus_req`).
    if focus.take_if(wid) || well_resp.clicked() {
        resp.request_focus();
    }
    ui.add_space(2.0);
}

/// The accent "Create" text-button row (Run ▸ grammar). Returns true when a
/// ready click landed. `why_not`: shown on hover while not ready, so a
/// rejected line says what is wrong instead of just looking dead.
fn expansion_create(
    ui: &mut egui::Ui,
    width: f32,
    id: &str,
    ready: bool,
    why_not: Option<&str>,
) -> bool {
    let (crect, _) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::hover());
    let p = ui.painter().clone();
    // PLACEHOLDER so `galley`'s colour argument applies: a baked ACCENT made
    // a not-ready Create look exactly as clickable as a ready one.
    let cg = p.layout_no_wrap("Create".into(), FontId::proportional(12.0), Color32::PLACEHOLDER);
    let brect = Rect::from_min_size(
        Pos2::new(crect.max.x - 12.0 - cg.size().x - 8.0, crect.min.y),
        Vec2::new(cg.size().x + 8.0, 22.0),
    );
    let bresp = ui.interact(brect, Id::new(id), Sense::click());
    let t = ui
        .ctx()
        .animate_bool_with_time(bresp.id, ready && bresp.hovered(), HOVER_T);
    if t > 0.0 {
        p.rect_filled(brect, CornerRadius::same(6), SURFACE_2.gamma_multiply(t));
    }
    let col = if ready {
        lerp_col(ACCENT, ACCENT_HOVER, t)
    } else {
        TEXT_FAINT
    };
    p.galley(
        Pos2::new(brect.min.x + 4.0, brect.center().y - cg.size().y / 2.0),
        cg,
        col,
    );
    // A not-ready Create is inert: no hand cursor promising a click that
    // does nothing.
    let bresp = match (ready, why_not) {
        (true, _) => bresp.on_hover_cursor(egui::CursorIcon::PointingHand),
        (false, Some(why)) => bresp.on_hover_text(why),
        (false, None) => bresp,
    };
    bresp.clicked() && ready
}

/// The §4.6 inline custom-command editor: two borderless fields on SURFACE_2
/// wells + an accent "Create" text-button (Run ▸ grammar).
fn custom_expansion(
    ui: &mut egui::Ui,
    st: &mut LauncherState,
    width: f32,
    ready: bool,
    out: &mut LauncherOut,
) {
    ui.add_space(4.0);
    expansion_field(
        ui,
        width,
        "launcher_custom_prog",
        &mut st.custom_prog,
        "program",
        &mut st.focus_req,
    );
    expansion_field(
        ui,
        width,
        "launcher_custom_args",
        &mut st.custom_args,
        "arguments",
        &mut st.focus_req,
    );
    if expansion_create(ui, width, "launcher_custom_create", ready, None) {
        out.activate = Some(Activation::Custom {
            prog: st.custom_prog.clone(),
            args: st.custom_args.clone(),
        });
    }
    ui.add_space(4.0);
    if std::mem::take(&mut st.custom_reveal) {
        // The Custom row is last: without this the fields open below the
        // scroll fold.
        ui.scroll_to_cursor(None);
    }
}

/// The P6c inline ssh editor (§9): one host field (flags allowed — the same
/// destination rule the daemon classifies by), the remote-hooks toggle
/// (default ON) with its one-line explanation, and Create. Same strokeless
/// grammar as the custom expansion.
fn ssh_expansion(
    ui: &mut egui::Ui,
    st: &mut LauncherState,
    width: f32,
    ready: bool,
    out: &mut LauncherOut,
) {
    ui.add_space(4.0);
    expansion_field(
        ui,
        width,
        "launcher_ssh_host",
        &mut st.ssh_host,
        "user@host  (ssh flags ok, host last)",
        &mut st.focus_req,
    );
    // Remote-hooks toggle: accent text affordance, no box (doctrine §7).
    let (trect, _) = ui.allocate_exact_size(Vec2::new(width, 18.0), Sense::hover());
    let p = ui.painter().clone();
    let label = if st.ssh_hooks {
        "\u{2713} remote hooks"
    } else {
        "\u{00b7} remote hooks off"
    };
    let tg = p.layout_no_wrap(label.into(), FontId::proportional(12.0), Color32::PLACEHOLDER);
    let brect = Rect::from_min_size(
        Pos2::new(trect.min.x + TEXT_X, trect.min.y),
        Vec2::new(tg.size().x + 8.0, 18.0),
    );
    let bresp = ui.interact(brect, Id::new("launcher_ssh_hooks"), Sense::click());
    let col = match (st.ssh_hooks, bresp.hovered()) {
        (true, true) => ACCENT_HOVER,
        (true, false) => ACCENT,
        (false, true) => TEXT_SECONDARY,
        (false, false) => TEXT_MUTED,
    };
    p.galley(
        Pos2::new(brect.min.x, brect.center().y - tg.size().y / 2.0),
        tg,
        col,
    );
    if bresp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
    {
        st.ssh_hooks = !st.ssh_hooks;
    }
    // The one-line explanation (§9 RemoteHooks field contract).
    // Ellipsized at the palette edge: on a narrow window the long sentence
    // used to run straight off the right side.
    let (erect, _) = ui.allocate_exact_size(Vec2::new(width, 16.0), Sense::hover());
    let mut job = egui::text::LayoutJob::single_section(
        if st.ssh_hooks {
            "blocks + composer via a one-shot bash bootstrap on the remote; nothing persists there"
        } else {
            "plain ssh \u{2014} no blocks, no composer, no remote cwd tracking"
        }
        .to_string(),
        egui::TextFormat::simple(FontId::proportional(11.0), TEXT_FAINT),
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width((width - TEXT_X - 12.0).max(4.0));
    let eg = p.layout_job(job);
    p.galley(
        Pos2::new(erect.min.x + TEXT_X, erect.center().y - eg.size().y / 2.0),
        eg,
        TEXT_FAINT,
    );
    let why_not = (!st.ssh_host.trim().is_empty())
        .then_some("Put the host last \u{2014} ssh flags before it, no remote command after it");
    if expansion_create(ui, width, "launcher_ssh_create", ready, why_not) {
        out.activate = Some(Activation::Ssh {
            host_line: st.ssh_host.clone(),
            remote_hooks: st.ssh_hooks,
        });
    }
    ui.add_space(4.0);
    if std::mem::take(&mut st.ssh_reveal) {
        ui.scroll_to_cursor(None);
    }
}

/// Width of the footer folder-target popup's rows.
const MENU_W: f32 = 200.0;

/// A small painted check mark (the folder menu's current-target marker).
fn paint_check(p: &Painter, c: Pos2, col: Color32) {
    let s = Stroke::new(1.5, col);
    let a = Pos2::new(c.x - 4.0, c.y);
    let b = Pos2::new(c.x - 1.0, c.y + 3.0);
    let d = Pos2::new(c.x + 4.5, c.y - 3.5);
    p.line_segment([a, b], s);
    p.line_segment([b, d], s);
}

/// The folder popup's on-screen rect while it is open. It can hang above
/// the palette (a list filtered to a row or two), so the overlay's
/// press-outside-closes check must exempt it, or picking a folder there
/// closed the whole launcher.
pub(super) fn folder_menu_rect(ctx: &egui::Context, st: &LauncherState) -> Option<Rect> {
    if !st.folder_menu {
        return None;
    }
    ctx.memory(|m| m.area_rect(Id::new("launcher_folder_menu")))
}

/// Footer folder-target popup: "(no folder)", every folder, "New folder…".
/// Manual Area so the styling is exactly the strokeless panel grammar (§14.8).
fn folder_menu(
    ctx: &egui::Context,
    st: &mut LauncherState,
    vc: &ViewCtx,
    chip_rect: Rect,
    out: &mut LauncherOut,
) {
    let mut folders: Vec<&crate::state::Folder> = vc.folders.iter().collect();
    folders.sort_by_key(|f| f.order);
    let area = egui::Area::new(Id::new("launcher_folder_menu"))
        .order(egui::Order::Tooltip)
        .pivot(Align2::LEFT_BOTTOM)
        .fixed_pos(Pos2::new(chip_rect.left(), chip_rect.top() - 4.0));
    let aresp = area.show(ctx, |ui| {
        egui::Frame::new()
            .fill(SURFACE_3)
            .corner_radius(CornerRadius::same(8))
            .shadow(egui::epaint::Shadow {
                offset: [0, 4],
                blur: 18,
                spread: 0,
                color: egui::Color32::from_black_alpha(130),
            })
            .inner_margin(egui::Margin::same(4))
            .show(ui, |ui| {
                ui.set_width(MENU_W);
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                let mut pick: Option<FolderPick> = None;
                // `current`: the row naming today's target carries an accent
                // check, so the menu answers "where do new terminals go?"
                // before anything is clicked.
                let row = |ui: &mut egui::Ui, label: &str, dim: bool, current: bool| -> bool {
                    let (rect, resp) = ui
                        .allocate_exact_size(Vec2::new(MENU_W, 24.0), Sense::click());
                    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                    if resp.hovered() {
                        // SURFACE_4, not OV_HOVER: on the SURFACE_3 popup the
                        // faint overlay read as "no hover feedback" (task-2
                        // fix — same token as the egui-native menu items).
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(4), SURFACE_4);
                    }
                    let col = if dim { TEXT_SECONDARY } else { TEXT };
                    // One line, ellipsized before the check lane: a long
                    // folder name used to paint past the popup's edge.
                    let mut job = egui::text::LayoutJob::single_section(
                        label.to_string(),
                        egui::TextFormat::simple(FontId::proportional(12.0), col),
                    );
                    job.wrap = egui::text::TextWrapping::truncate_at_width(MENU_W - 8.0 - 26.0);
                    let g = ui.painter().layout_job(job);
                    ui.painter().galley(
                        Pos2::new(rect.min.x + 8.0, rect.center().y - g.size().y / 2.0),
                        g,
                        col,
                    );
                    if current {
                        paint_check(
                            ui.painter(),
                            Pos2::new(rect.max.x - 13.0, rect.center().y),
                            ACCENT,
                        );
                    }
                    resp.clicked()
                };
                if row(ui, &folder_chip_label(None), st.folder.is_some(), st.folder.is_none()) {
                    pick = Some(FolderPick::None_);
                }
                // Many folders scroll inside the popup instead of growing it
                // off the top of the window.
                egui::ScrollArea::vertical()
                    .id_salt("launcher_folder_menu_scroll")
                    .max_height(240.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for f in &folders {
                            if row(ui, &f.name, false, st.folder == Some(f.id)) {
                                pick = Some(FolderPick::Folder(f.id));
                            }
                        }
                    });
                if row(ui, "New folder\u{2026}", true, false) {
                    pick = Some(FolderPick::New);
                }
                if let Some(pick) = pick {
                    apply_folder_pick(st, pick, out);
                }
            });
    });
    // Press outside the menu and off the chip closes it (press origin —
    // the blocks-panel pattern).
    let mrect = aresp.response.rect;
    if ctx.input(|i| {
        i.pointer.primary_pressed()
            && i.pointer
                .press_origin()
                .is_some_and(|p| !mrect.contains(p) && !chip_rect.contains(p))
    }) {
        st.folder_menu = false;
    }
}

// ─────────────────────────── tests (§12.1) ───────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TerminalMeta;

    fn spawn(tag: &str, cwd: &str) -> SpawnSpec {
        SpawnSpec {
            kind_tag: tag.into(),
            program: match tag {
                "powershell" => "powershell.exe".into(),
                "cmd" => "cmd.exe".into(),
                "claude" => "claude".into(),
                _ => "x.exe".into(),
            },
            args: Vec::new(),
            cwd: PathBuf::from(cwd),
        }
    }

    fn term(name: &str, cwd: &str, kind: TermKind) -> TerminalMeta {
        TerminalMeta {
            id: Uuid::new_v4(),
            name: name.into(),
            folder: None,
            kind,
            program: "powershell.exe".into(),
            args: Vec::new(),
            cwd: PathBuf::from(cwd),
            order: 0,
            auto_restore: true,
            launched_once: false,
            status: crate::state::TermStatus::Running,
            last_cols: 0,
            last_rows: 0,
            live_cwd: None,
            inner_cli: None,
            hooked: false,
            shell_cfg: None,
            color_tag: None,
            asleep: false,
            reconnecting: false,
            nested_chain: None,
            retry_attempt: 0,
            retry_next_s: 0,
            persist: None,
            stays_exited_ms: None,
        }
    }

    fn rec(cwd: &str, started_ms: u64) -> BlockRec {
        BlockRec {
            epoch: 1,
            n: 0,
            cmd: "echo x".into(),
            cwd: Some(PathBuf::from(cwd)),
            exit: Some(0),
            started_ms,
            ended_ms: Some(started_ms + 1),
            start_off: started_ms,
            end_off: Some(started_ms + 10),
            truncated: false,
            shell: 0,
        }
    }

    fn session(id: Uuid, cwd: &str, preview: &str) -> FoundSession {
        FoundSession {
            session_id: id,
            cwd: PathBuf::from(cwd),
            modified: SystemTime::now(),
            preview: preview.into(),
        }
    }

    /// P6a: the "wsl:<distro>" tag grammar — known, display/auto-name forms,
    /// and the spawn mapping (TermKind::Shell + wsl.exe + ONLY `-d <distro>`
    /// persisted; the daemon synthesizes the --cd/--exec tail per spawn).
    #[test]
    fn wsl_tag_mapping() {
        assert!(known_tag("wsl:Ubuntu-24.04"));
        assert!(!known_tag("wsl:"), "empty distro is refused");
        assert!(!known_tag("wsl"), "bare wsl is not a launcher tag");
        assert!(known_tag("ssh:devbox"), "ssh tags are known since P6c");
        assert!(!known_tag("ssh:"), "empty host is refused");
        assert!(!known_tag("ssh"), "bare ssh is not a launcher tag");
        assert_eq!(display_kind("wsl:Ubuntu", "wsl.exe"), "Ubuntu (WSL)");
        assert_eq!(
            auto_name("wsl:Ubuntu", Path::new("C:\\proj")),
            "Ubuntu · proj"
        );

        let nt = spec_from_spawn(&spawn("wsl:Ubuntu-24.04", "C:\\proj"), None, &[]).unwrap();
        assert_eq!(nt.kind, TermKind::Shell);
        assert_eq!(nt.program, "wsl.exe");
        assert_eq!(nt.args, vec!["-d".to_string(), "Ubuntu-24.04".to_string()]);
        assert_eq!(nt.cwd, PathBuf::from("C:\\proj"));
        assert_eq!(nt.name, "Ubuntu-24.04 · proj");
        assert!(nt.shell_cfg.is_none());
        // The daemon-side classifier agrees with the launcher mapping.
        assert_eq!(
            crate::state::shell_family(&nt.kind, &nt.program, &nt.args),
            crate::state::ShellFamily::WslShell { distro: Some("Ubuntu-24.04".into()) }
        );
        // Refused tags produce no spawn.
        assert!(spec_from_spawn(&spawn("wsl:", "C:\\x"), None, &[]).is_none());
        assert!(spec_from_spawn(&spawn("ssh:", "C:\\x"), None, &[]).is_none());
        assert!(spec_from_spawn(&spawn("zsh:foo", "C:\\x"), None, &[]).is_none());
    }

    /// P6c: the "ssh:<host>" tag grammar — known, display/auto-name forms,
    /// the spawn mapping (TermKind::Shell + ssh.exe + `[user flags…, host]`
    /// persisted, EMPTY cwd; the daemon synthesizes keepalives + the one-shot
    /// remote bootstrap per spawn), and the freeform `ssh_spec` path with the
    /// remote-hooks opt-out landing in ShellCfg.
    #[test]
    fn ssh_tag_mapping() {
        assert_eq!(display_kind("ssh:alice@devbox", "ssh.exe"), "alice@devbox (ssh)");
        assert_eq!(auto_name("ssh:alice@devbox", Path::new("")), "alice@devbox");

        let nt = spec_from_spawn(&spawn("ssh:devbox", "C:\\proj"), None, &[]).unwrap();
        assert_eq!(nt.kind, TermKind::Shell);
        assert_eq!(nt.program, "ssh.exe");
        assert_eq!(nt.args, vec!["devbox".to_string()]);
        assert_eq!(nt.cwd, PathBuf::new(), "ssh terminals carry no Windows cwd");
        assert_eq!(nt.name, "devbox");
        assert!(nt.shell_cfg.is_none(), "hooks default ON = no cfg needed");
        // The daemon-side classifier agrees with the launcher mapping.
        assert_eq!(
            crate::state::shell_family(&nt.kind, &nt.program, &nt.args),
            crate::state::ShellFamily::Ssh { host: "devbox".into() }
        );

        // Freeform with flags: destination must be last; SpawnSpec carries
        // the full args so recents re-create the same connection.
        let (nt, sp) = ssh_spec("-p 2222 alice@devbox", true, None, &[]).unwrap();
        assert_eq!(nt.args, vec!["-p".to_string(), "2222".into(), "alice@devbox".into()]);
        assert_eq!(sp.kind_tag, "ssh:alice@devbox");
        assert!(nt.shell_cfg.is_none());
        assert_eq!(
            crate::state::shell_family(&nt.kind, &nt.program, &nt.args),
            crate::state::ShellFamily::Ssh { host: "alice@devbox".into() }
        );
        // Hooks opt-out persists on the terminal (per-host, spec §3.4.1).
        let (nt, _) = ssh_spec("devbox", false, None, &[]).unwrap();
        assert_eq!(
            nt.shell_cfg,
            Some(crate::state::ShellCfg { remote_hooks: false, ..Default::default() })
        );
        // Invalid host lines are refused (trailing remote command, empty).
        assert!(ssh_spec("devbox uptime", true, None, &[]).is_none());
        assert!(ssh_spec("", true, None, &[]).is_none());
        assert!(ssh_spec("-p 2222", true, None, &[]).is_none());
    }

    /// P6b: the cmd row spawns a first-class hooked Shell (it used to map to
    /// TermKind::Custom, which classifies ShellFamily::Other and spawned
    /// hookless — no PROMPT hooks, no blocks, no composer strip).
    #[test]
    fn cmd_tag_maps_to_first_class_shell() {
        let nt = spec_from_spawn(&spawn("cmd", "C:\\proj"), None, &[]).unwrap();
        assert_eq!(nt.kind, TermKind::Shell);
        assert_eq!(nt.program, "cmd.exe");
        assert!(nt.args.is_empty());
        assert_eq!(nt.name, "cmd · proj");
        // The daemon-side classifier agrees with the launcher mapping.
        assert_eq!(
            crate::state::shell_family(&nt.kind, &nt.program, &nt.args),
            crate::state::ShellFamily::Cmd
        );
    }

    // §12.1-1
    #[test]
    fn uniquify_name_suffixes() {
        assert_eq!(uniquify_name("Shell · dir", &[]), "Shell · dir");
        assert_eq!(uniquify_name("Shell · dir", &["Shell · dir"]), "Shell · dir 2");
        assert_eq!(
            uniquify_name("Shell · dir", &["Shell · dir", "Shell · dir 2"]),
            "Shell · dir 3"
        );
        // Case-exact: a different case is a different name.
        assert_eq!(uniquify_name("shell", &["Shell"]), "shell");
    }

    // §12.1-2
    #[test]
    fn build_sections() {
        let mut state = SharedState::default();
        let imported_id = Uuid::new_v4();
        let mut t1 = term("A", "C:\\One", TermKind::Shell);
        t1.live_cwd = Some(PathBuf::from("C:\\Live"));
        let t2 = term("B", "C:\\One", TermKind::Shell);
        let t3 = term(
            "C",
            "C:\\Claude",
            TermKind::Claude { session_id: imported_id, extra_args: Vec::new() },
        );
        let (id1, id2) = (t1.id, t2.id);
        state.terminals = vec![t1, t2, t3];

        let recs1 = vec![rec("C:\\Blocks", 500), rec("C:\\One", 900)];
        let recs2 = vec![rec("C:\\Blocks", 700)];
        let blocks: Vec<(Uuid, &[BlockRec])> =
            vec![(id1, recs1.as_slice()), (id2, recs2.as_slice())];

        // Recents: MRU-first ring, one dup (same tag+cwd), one unknown tag.
        let recents = vec![
            spawn("powershell", "C:\\One"),
            spawn("zsh:foo", "C:\\One"), // unknown tag ⇒ refused, no row
            spawn("claude", "C:\\Two"),
            spawn("powershell", "C:\\One"), // dup of head ⇒ deduped
            spawn("cmd", "C:\\Three"),
            spawn("powershell", "C:\\Four"), // 4th distinct ⇒ beyond cap 3
        ];

        let sessions = vec![
            session(imported_id, "C:\\Claude", "already imported"),
            session(Uuid::new_v4(), "C:\\Fresh", "fix the overlay bug"),
        ];

        let cands = build(
            &state,
            &blocks,
            &degraded_shells(),
            &sessions,
            &recents,
            Path::new("C:\\Sticky"),
        );

        // Suggested: 3 distinct known combos, MRU-first == recents head.
        let sugg: Vec<&Candidate> = cands
            .iter()
            .filter(|c| matches!(c.kind, CandKind::Suggestion { .. }))
            .collect();
        assert_eq!(sugg.len(), 3);
        assert_eq!(sugg[0].label, "PowerShell");
        assert_eq!(sugg[0].secondary, "C:\\One");
        assert_eq!(sugg[1].label, "Claude");
        assert_eq!(sugg[2].label, "cmd");

        // Shells: degraded set + New Claude session.
        let shell_labels: Vec<&str> = cands
            .iter()
            .filter(|c| section_of(&c.kind) == Section::Shells)
            .map(|c| c.label.as_str())
            .collect();
        assert_eq!(
            shell_labels,
            vec!["PowerShell", "cmd", "ssh to\u{2026}", "New Claude session"]
        );

        // Recent dirs: union of cwd/live_cwd/block cwds, MRU by started_ms.
        let dirs: Vec<&Candidate> = cands
            .iter()
            .filter(|c| matches!(c.kind, CandKind::RecentDir { .. }))
            .collect();
        let labels: Vec<&str> = dirs.iter().map(|c| c.label.as_str()).collect();
        assert!(labels.contains(&"C:\\Live"), "live_cwd in the union");
        assert_eq!(labels[0], "C:\\One", "max block started_ms (900) first");
        assert_eq!(labels[1], "C:\\Blocks", "next recency (700)");
        // Two terminals live in C:\One (t1's live_cwd moved away, t2's cwd
        // counts; t1's plain cwd union entry remains).
        let one = dirs.iter().find(|c| c.label == "C:\\One").unwrap();
        assert_eq!(one.secondary, "", "only t2 LIVES there (t1 cd'd away)");

        // Claude sessions: imported id filtered out.
        let claude: Vec<&Candidate> = cands
            .iter()
            .filter(|c| matches!(c.kind, CandKind::ClaudeSession { .. }))
            .collect();
        assert_eq!(claude.len(), 1);
        assert_eq!(claude[0].label, "fix the overlay bug");

        // Custom last; section order stable/monotonic.
        assert!(matches!(cands.last().unwrap().kind, CandKind::Custom));
        let mut last = 0usize;
        for c in &cands {
            let pos = SECTION_ORDER
                .iter()
                .position(|s| *s == section_of(&c.kind))
                .unwrap();
            assert!(pos >= last, "sections in order");
            last = pos;
        }
    }

    #[test]
    fn build_counts_multi_terminal_dirs() {
        let state = SharedState {
            terminals: vec![
                term("A", "C:\\Same", TermKind::Shell),
                term("B", "C:\\Same", TermKind::Shell),
            ],
            ..Default::default()
        };
        let cands = build(&state, &[], &degraded_shells(), &[], &[], Path::new("C:\\"));
        let dir = cands
            .iter()
            .find(|c| matches!(c.kind, CandKind::RecentDir { .. }))
            .unwrap();
        assert_eq!(dir.secondary, "2 terminals");
    }

    #[test]
    fn build_caps_recent_dirs_at_12() {
        let mut state = SharedState::default();
        for i in 0..20 {
            state.terminals.push(term("t", &format!("C:\\D{i:02}"), TermKind::Shell));
        }
        let cands = build(&state, &[], &degraded_shells(), &[], &[], Path::new("C:\\"));
        let n = cands
            .iter()
            .filter(|c| matches!(c.kind, CandKind::RecentDir { .. }))
            .count();
        assert_eq!(n, 12);
    }

    // §12.1-3 (mirror of history::filter tests)
    #[test]
    fn filter_tokens_and_case() {
        let cands = vec![
            Candidate::new(CandKind::ClaudeNew, "New Claude session".into(), String::new()),
            Candidate::new(
                CandKind::RecentDir { cwd: PathBuf::from("C:\\Proj"), wsl: None },
                "C:\\Proj".into(),
                "3 terminals".into(),
            ),
            Candidate::new(CandKind::Custom, "Custom command\u{2026}".into(), String::new()),
        ];
        // Multi-token AND, case-insensitive.
        let hits = filter(&cands, "new CLAUDE");
        assert_eq!(hits, vec![0]);
        // Secondary matches too.
        assert_eq!(filter(&cands, "terminals"), vec![1]);
        // Empty query = identity, order preserved.
        assert_eq!(filter(&cands, ""), vec![0, 1, 2]);
        // No hits.
        assert!(filter(&cands, "zzz qqq").is_empty());
    }

    // §12.1-4
    #[test]
    fn spec_for_mapping() {
        let last = spawn("powershell", "C:\\Sticky");
        let taken: Vec<&str> = vec![];

        // Shell row uses last_spawn's cwd.
        let shell = Candidate::new(
            CandKind::Shell(degraded_shells()[0].clone()),
            "PowerShell".into(),
            String::new(),
        );
        let (nt, sp) = spec_for(&shell, &last, None, &taken).unwrap();
        assert_eq!(nt.cwd, PathBuf::from("C:\\Sticky"));
        assert_eq!(nt.program, "powershell.exe");
        assert!(matches!(nt.kind, TermKind::Shell));
        assert!(!nt.already_launched);
        assert_eq!(nt.name, "Shell · Sticky");
        assert_eq!(sp.kind_tag, "powershell");

        // Dir row uses the row's dir + last_spawn's shell.
        let dir = Candidate::new(
            CandKind::RecentDir { cwd: PathBuf::from("C:\\Elsewhere"), wsl: None },
            "C:\\Elsewhere".into(),
            String::new(),
        );
        let (nt, sp) = spec_for(&dir, &last, None, &taken).unwrap();
        assert_eq!(nt.cwd, PathBuf::from("C:\\Elsewhere"));
        assert!(matches!(nt.kind, TermKind::Shell), "last_spawn's shell kind");
        assert_eq!(sp.cwd, PathBuf::from("C:\\Elsewhere"));

        // Claude session ⇒ already_launched + the session's id.
        let sid = Uuid::new_v4();
        let cs = Candidate::new(
            CandKind::ClaudeSession {
                session_id: sid,
                cwd: PathBuf::from("C:\\Proj"),
                preview: "fix the bug in the overlay code before the deadline".into(),
            },
            "fix the bug".into(),
            String::new(),
        );
        let (nt, _) = spec_for(&cs, &last, Some(Uuid::nil()), &taken).unwrap();
        assert!(nt.already_launched);
        assert_eq!(nt.folder, Some(Uuid::nil()));
        match nt.kind {
            TermKind::Claude { session_id, .. } => assert_eq!(session_id, sid),
            _ => panic!("claude kind"),
        }
        assert_eq!(nt.name.chars().count(), 28, "import name = preview take(28)");

        // Unknown kind_tag ⇒ None (refuse-over-guess). "wsl:<distro>" became
        // known in P6a, "ssh:<host>" in P6c.
        let unk = Candidate::new(
            CandKind::Suggestion { spec: spawn("zsh:foo", "C:\\X") },
            "foo".into(),
            String::new(),
        );
        assert!(spec_for(&unk, &last, None, &taken).is_none());

        // An ssh SHELL row (config host) spawns with an EMPTY cwd regardless
        // of last_spawn's directory.
        let sshrow = Candidate::new(
            CandKind::Shell(ShellChoice {
                kind_tag: "ssh:devbox".into(),
                label: "devbox (ssh)".into(),
                detail: "~/.ssh/config".into(),
            }),
            "devbox (ssh)".into(),
            String::new(),
        );
        let (nt, sp) = spec_for(&sshrow, &last, None, &taken).unwrap();
        assert_eq!(nt.cwd, PathBuf::new());
        assert_eq!(sp.cwd, PathBuf::new());
        assert_eq!(nt.args, vec!["devbox".to_string()]);

        // Custom/SshTo rows never spec directly (their expansions own it).
        let custom = Candidate::new(CandKind::Custom, "Custom command\u{2026}".into(), String::new());
        assert!(spec_for(&custom, &last, None, &taken).is_none());
        let sshto = Candidate::new(CandKind::SshTo, "ssh to\u{2026}".into(), String::new());
        assert!(spec_for(&sshto, &last, None, &taken).is_none());
    }

    /// THE 2026-07-04 regression: create an ssh terminal (its SpawnSpec
    /// carries an EMPTY cwd by design), then click a WSL/shell row — the row
    /// inherited last_spawn's empty cwd verbatim, the daemon passed it to
    /// `wsl --cd ""`, and wsl.exe died with Wsl/E_INVALIDARG. Every consumer
    /// of an inherited/persisted cwd now heals empty → home.
    #[test]
    fn empty_ssh_cwd_never_inherited() {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("C:\\"));
        // last_spawn as recorded after an ssh create: empty cwd.
        let last = spawn("ssh:192.0.2.14", "");
        assert_eq!(last.cwd, PathBuf::new(), "precondition: ssh spec cwd empty");

        // WSL shell row right after: the LINUX home (v0.1.1 — `~`, resolved
        // in-distro by wsl.exe), never the Windows home posing as a Linux
        // dir, and never the empty ssh cwd.
        let wslrow = Candidate::new(
            CandKind::Shell(ShellChoice {
                kind_tag: "wsl:Ubuntu-24.04".into(),
                label: "Ubuntu-24.04".into(),
                detail: "WSL".into(),
            }),
            "Ubuntu-24.04".into(),
            String::new(),
        );
        let (nt, sp) = spec_for(&wslrow, &last, None, &[]).unwrap();
        assert_eq!(nt.cwd, PathBuf::from("~"), "WSL rows default to the Linux home");
        assert_eq!(sp.cwd, PathBuf::from("~"), "recorded spec matches (recents dedupe on ~)");
        assert_eq!(nt.name, "Ubuntu-24.04 · ~", "honest auto-name");

        // PowerShell row: same heal (empty cwd would otherwise spawn the
        // shell in the daemon's own directory).
        let psrow = Candidate::new(
            CandKind::Shell(ShellChoice {
                kind_tag: "powershell".into(),
                label: "PowerShell".into(),
                detail: String::new(),
            }),
            "PowerShell".into(),
            String::new(),
        );
        let (nt, sp) = spec_for(&psrow, &last, None, &[]).unwrap();
        assert_eq!(nt.cwd, home);
        assert_eq!(sp.cwd, home);

        // New-Claude row: same heal.
        let claude = Candidate::new(CandKind::ClaudeNew, "New Claude session".into(), String::new());
        let (nt, sp) = spec_for(&claude, &last, None, &[]).unwrap();
        assert_eq!(nt.cwd, home);
        assert_eq!(sp.cwd, home);

        // Instant-create / suggestion replay of a POISONED persisted wsl spec
        // (recorded while the bug was live): spawns in the LINUX home
        // (v0.1.1), and activating it re-records the healed cwd so the ring
        // converges. An explicit dir still passes through verbatim.
        let poisoned = spawn("wsl:Ubuntu-24.04", "");
        let nt = spec_from_spawn(&poisoned, None, &[]).unwrap();
        assert_eq!(nt.cwd, PathBuf::from("~"));
        let sugg = Candidate::new(
            CandKind::Suggestion { spec: poisoned },
            "Ubuntu-24.04 (WSL)".into(),
            String::new(),
        );
        let (_, sp) = spec_for(&sugg, &last, None, &[]).unwrap();
        assert_eq!(sp.cwd, PathBuf::from("~"), "suggestion re-record heals the ring");
        let explicit = spawn("wsl:Ubuntu-24.04", "C:\\proj");
        let nt = spec_from_spawn(&explicit, None, &[]).unwrap();
        assert_eq!(
            nt.cwd,
            PathBuf::from("C:\\proj"),
            "explicit Windows dirs keep riding /mnt (a feature, not a heal target)"
        );

        // ssh rows themselves keep their by-design empty cwd (the daemon
        // never --cd's an ssh spawn; recents dedupe by (kind_tag, "")).
        let sshrow = Candidate::new(
            CandKind::Shell(ShellChoice {
                kind_tag: "ssh:devbox".into(),
                label: "devbox (ssh)".into(),
                detail: String::new(),
            }),
            "devbox (ssh)".into(),
            String::new(),
        );
        let (nt, sp) = spec_for(&sshrow, &last, None, &[]).unwrap();
        assert_eq!(nt.cwd, PathBuf::new());
        assert_eq!(sp.cwd, PathBuf::new());

        // Header honesty for any straggler empty-dir spec.
        assert_eq!(auto_name("wsl:Ubuntu-24.04", Path::new("")), "Ubuntu-24.04");
        assert_eq!(auto_name("powershell", Path::new("")), "Shell");
        assert_eq!(auto_name("claude", Path::new("")), "Claude");
    }

    #[test]
    fn spec_for_uniquifies_against_taken() {
        let last = spawn("powershell", "C:\\Sticky");
        let shell = Candidate::new(
            CandKind::Shell(degraded_shells()[0].clone()),
            "PowerShell".into(),
            String::new(),
        );
        let (nt, _) = spec_for(&shell, &last, None, &["Shell · Sticky"]).unwrap();
        assert_eq!(nt.name, "Shell · Sticky 2");
    }

    #[test]
    fn custom_spec_tokenizes() {
        let (nt, sp) = custom_spec(
            "ping",
            "-t 127.0.0.1",
            Path::new("C:\\Here"),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(nt.program, "ping");
        assert_eq!(nt.args, vec!["-t", "127.0.0.1"]);
        assert!(matches!(nt.kind, TermKind::Custom));
        assert_eq!(nt.name, "Here");
        assert_eq!(sp.kind_tag, "custom");
        assert!(custom_spec("", "", Path::new("C:\\"), None, &[]).is_none());
        // Quoted program with spaces stays one token.
        let (nt, _) = custom_spec(
            "\"C:\\Program Files\\x\\tool.exe\" run",
            "",
            Path::new("C:\\Here"),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(nt.program, "C:\\Program Files\\x\\tool.exe");
        assert_eq!(nt.args, vec!["run"]);
    }

    /// r2-09 (Neon #22): tabs separate, single quotes group, empty quoted
    /// arguments survive — and a mid-word apostrophe is just an apostrophe.
    #[test]
    fn split_args_quotes_tabs_and_empties() {
        assert_eq!(split_args("-o\tStrictHostKeyChecking=no  host"), vec!["-o", "StrictHostKeyChecking=no", "host"]);
        assert_eq!(
            split_args("-o 'ProxyCommand=ssh -W %h:%p jump' prod"),
            vec!["-o", "ProxyCommand=ssh -W %h:%p jump", "prod"]
        );
        assert_eq!(split_args("bash -c 'echo \"hi\"'"), vec!["bash", "-c", "echo \"hi\""]);
        assert_eq!(split_args("tool --prefix \"\" x ''"), vec!["tool", "--prefix", "", "x", ""]);
        assert_eq!(split_args(r"C:\Users\O'Brien\tool.exe run"), vec![r"C:\Users\O'Brien\tool.exe", "run"]);
        assert_eq!(split_args("  "), Vec::<String>::new());
        // The ssh expansion: a quoted option no longer leaks a fake
        // destination, and the host is still the last word.
        let (nt, _) = ssh_spec("-o 'ProxyJump=a b' prod", true, None, &[]).unwrap();
        assert_eq!(nt.args, vec!["-o", "ProxyJump=a b", "prod"]);
        // An empty program is no program.
        assert!(custom_spec("\"\"", "x", Path::new("C:\\"), None, &[]).is_none());
    }

    // §12.1-6
    #[test]
    fn pending_resolution() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        // Exact-name match; newest order wins on a name collision.
        let newly = vec![(a, "Shell · dir", 5i64), (b, "Shell · dir", 9i64)];
        assert_eq!(resolve_pending("Shell · dir", &newly), Some(b));
        assert_eq!(resolve_pending("Other", &newly), None);
        assert!(resolve_pending("x", &[]).is_none());
        // Expiry window (the App checks elapsed() against this constant).
        assert_eq!(PENDING_EXPIRY, Duration::from_secs(5));
    }

    // §12.1-7: key consumption order truth table.
    #[test]
    fn key_plan_truth_table() {
        // Esc peels: folder menu > custom expansion > ssh expansion >
        // a non-empty query > close.
        assert_eq!(esc_act(true, true, false, true), EscAct::CloseFolderMenu);
        assert_eq!(esc_act(true, false, true, false), EscAct::CloseFolderMenu);
        assert_eq!(esc_act(false, true, false, true), EscAct::CollapseCustom);
        assert_eq!(esc_act(false, false, true, true), EscAct::CollapseSsh);
        assert_eq!(esc_act(false, false, false, true), EscAct::ClearQuery);
        assert_eq!(esc_act(false, false, false, false), EscAct::Close);
        // Enter creates from the open expansion's fields, else activates.
        assert_eq!(enter_act(true, false), EnterAct::CreateCustom);
        assert_eq!(enter_act(false, true), EnterAct::CreateSsh);
        assert_eq!(enter_act(false, false), EnterAct::ActivateSel);
    }

    #[test]
    fn pathish_queries() {
        assert!(query_is_pathish("C:\\Terminal Control"));
        assert!(query_is_pathish("d:\\x"));
        assert!(query_is_pathish("\\\\server\\share"));
        assert!(!query_is_pathish("terminal"));
        assert!(!query_is_pathish("C:"));
        assert!(!query_is_pathish("C:relative"));
    }

    #[test]
    fn default_spawn_seeds() {
        // Legacy last_cwd seeds the first spawn's cwd when customized.
        assert_eq!(default_spawn("C:\\Work").cwd, PathBuf::from("C:\\Work"));
        // The untouched default falls back to home.
        let d = default_spawn("C:\\");
        assert_eq!(d.kind_tag, "powershell");
        assert_ne!(d.cwd, PathBuf::from("C:\\"));
    }

    /// Field fix: the §6.1 empty-state EMBED carries the full folder flow.
    /// "New folder…" raises `new_folder` (App opens Modal::NewFolder — works
    /// with zero terminals), an existing folder becomes the spawn target,
    /// "(no folder)" clears it; every pick closes the popup. Same pure path
    /// the overlay uses — one grammar, both hosts.
    #[test]
    fn embed_folder_flow_picks() {
        let mut st = LauncherState::new(None, true, Vec::new(), Vec::new());
        assert!(st.embedded, "fixture is the empty-state embed");

        // New folder… from the embed with zero terminals.
        st.folder_menu = true;
        let mut out = LauncherOut::default();
        apply_folder_pick(&mut st, FolderPick::New, &mut out);
        assert!(out.new_folder, "embed pick must open Modal::NewFolder");
        assert!(!st.folder_menu, "pick closes the popup");
        assert_eq!(st.folder, None, "target unchanged until the user picks one");

        // Target an existing folder, then clear it.
        let fid = Uuid::new_v4();
        st.folder_menu = true;
        let mut out = LauncherOut::default();
        apply_folder_pick(&mut st, FolderPick::Folder(fid), &mut out);
        assert_eq!(st.folder, Some(fid));
        assert!(!out.new_folder && !st.folder_menu);
        st.folder_menu = true;
        apply_folder_pick(&mut st, FolderPick::None_, &mut LauncherOut::default());
        assert_eq!(st.folder, None);
        assert!(!st.folder_menu);

        // Esc layering in the embed: an open folder popup consumes the Esc
        // (CloseFolderMenu) — the embed itself still never closes.
        assert_eq!(esc_act(true, false, false, false), EscAct::CloseFolderMenu);
    }

    /// Shiro report #2 ("the dropdown does nothing on the main screen until
    /// we run a session"): open_launcher's routing truth table. The embed
    /// only renders in the Terminal central view with zero terminals — on
    /// the dashboard the SAME zero-terminal state must open the overlay,
    /// not mutate an invisible embed.
    #[test]
    fn open_target_truth_table() {
        // Zero terminals, Terminal view: the §6.1 embed is showing — target it.
        assert_eq!(open_target(true, false), OpenTarget::Embed);
        // Zero terminals, DASHBOARD: no embed renders — THE reported bug;
        // every entry point must open the overlay here.
        assert_eq!(open_target(true, true), OpenTarget::Overlay);
        // Terminals exist: always the overlay (embed never renders).
        assert_eq!(open_target(false, false), OpenTarget::Overlay);
        assert_eq!(open_target(false, true), OpenTarget::Overlay);
    }

    /// Shiro report #1: the typed-path CLAUDE row composes a fresh Claude
    /// session in EXACTLY the chosen directory — fresh session id, cwd
    /// verbatim, recorded SpawnSpec re-creates the same thing from recents.
    #[test]
    fn claude_dir_spec_maps() {
        let dir = Path::new("C:\\ChosenProj");
        let (nt, sp) = claude_dir_spec(dir, None, &[]).unwrap();
        assert_eq!(nt.cwd, PathBuf::from("C:\\ChosenProj"), "the chosen dir, verbatim");
        assert_eq!(nt.program, "claude");
        assert!(!nt.already_launched, "a NEW session, not a resume");
        match &nt.kind {
            TermKind::Claude { extra_args, .. } => assert!(extra_args.is_empty()),
            _ => panic!("claude kind"),
        }
        assert_eq!(nt.name, "Claude · ChosenProj");
        assert_eq!(sp.kind_tag, "claude");
        assert_eq!(sp.cwd, PathBuf::from("C:\\ChosenProj"), "recents record the dir");

        // Two activations mint two DIFFERENT session ids.
        let (nt2, _) = claude_dir_spec(dir, None, &[]).unwrap();
        let sid = |nt: &NewTerminal| match &nt.kind {
            TermKind::Claude { session_id, .. } => *session_id,
            _ => unreachable!(),
        };
        assert_ne!(sid(&nt), sid(&nt2));

        // Folder target and name uniquification ride through.
        let fid = Uuid::new_v4();
        let (nt, _) = claude_dir_spec(dir, Some(fid), &["Claude · ChosenProj"]).unwrap();
        assert_eq!(nt.folder, Some(fid));
        assert_eq!(nt.name, "Claude · ChosenProj 2");
    }

    /// The typed SHELL row spawns what it names: a claude-kind sticky spawn
    /// heals to the PowerShell default (the claude choice is its own row),
    /// while every shell-kind sticky passes through untouched.
    #[test]
    fn typed_shell_row_never_spawns_claude() {
        let last = spawn("claude", "C:\\Sticky");
        let healed = shell_last(&last);
        assert_eq!(healed.kind_tag, "powershell");
        assert_eq!(healed.cwd, PathBuf::from("C:\\Sticky"), "dir survives the heal");
        let (nt, sp) = dir_spec(Path::new("C:\\Typed"), &healed, None, &[]).unwrap();
        assert_eq!(nt.kind, TermKind::Shell, "'Open shell in …' must open a SHELL");
        assert_eq!(nt.cwd, PathBuf::from("C:\\Typed"));
        assert_eq!(sp.kind_tag, "powershell");

        // Non-claude stickies are untouched.
        let last = spawn("wsl:Ubuntu-24.04", "C:\\proj");
        assert_eq!(shell_last(&last), last);
    }

    /// Both typed rows enter the display plan when the §4.5 probe resolves:
    /// shell first (muscle memory), claude second.
    #[test]
    fn typed_rows_in_plan() {
        let mut st = LauncherState::new(None, false, Vec::new(), Vec::new());
        st.query = "C:\\SomeDir".into();
        st.typed = Some(TypedDir {
            q: st.query.clone(),
            at: Instant::now(),
            checked: true,
            dir: Some(PathBuf::from("C:\\SomeDir")),
            pending: None,
        });
        let plan = build_plan(&st);
        assert!(
            matches!(plan[0], Item::Row(RowRef::Typed)),
            "shell row leads"
        );
        assert!(
            matches!(plan[1], Item::Row(RowRef::TypedClaude)),
            "claude row rides the same typed path"
        );

        // No resolved dir ⇒ neither row.
        st.typed = None;
        let plan = build_plan(&st);
        assert!(!plan
            .iter()
            .any(|i| matches!(i, Item::Row(RowRef::Typed | RowRef::TypedClaude))));
    }

    fn plan_has_empty(st: &LauncherState) -> bool {
        build_plan(st).iter().any(|i| matches!(i, Item::Empty))
    }

    /// Polish: a query that filters every real row away shows ONE quiet
    /// "no matches" line (above the always-present Custom row) — but never
    /// for an empty query, a query that still matches something, a query
    /// matching Custom itself, or a path-shaped query (no chrome for a
    /// nonexistent typed path, §4.5).
    #[test]
    fn no_match_line_only_when_everything_filtered() {
        let state = SharedState::default();
        let mut st = LauncherState::new(None, false, Vec::new(), Vec::new());
        st.cands = build(&state, &[], &degraded_shells(), &[], &[], Path::new("C:\\Work"));

        st.query = String::new();
        st.hits = filter(&st.cands, &st.query);
        assert!(!plan_has_empty(&st), "empty query: every row shows");

        st.query = "power".into();
        st.hits = filter(&st.cands, &st.query);
        assert!(!plan_has_empty(&st), "a match exists");

        st.query = "zzqx".into();
        st.hits = filter(&st.cands, &st.query);
        let plan = build_plan(&st);
        assert!(matches!(plan[0], Item::Empty), "the line leads");
        assert!(
            matches!(plan.last(), Some(Item::Row(RowRef::Cand(i))) if matches!(st.cands[*i as usize].kind, CandKind::Custom)),
            "the Custom escape hatch still follows it"
        );
        assert_eq!(plan.len(), 2);

        st.query = "custom".into();
        st.hits = filter(&st.cands, &st.query);
        assert!(!plan_has_empty(&st), "Custom itself matched");

        st.query = "C:\\nope\\nowhere".into();
        st.hits = filter(&st.cands, &st.query);
        assert!(!plan_has_empty(&st), "path-shaped: no chrome");
    }

    /// Polish: the first Esc (or the × in the query row) empties the query
    /// and restores the full list with the selection back on top.
    #[test]
    fn clear_query_restores_the_full_list() {
        let state = SharedState::default();
        let mut st = LauncherState::new(None, false, Vec::new(), Vec::new());
        st.cands = build(&state, &[], &degraded_shells(), &[], &[], Path::new("C:\\Work"));
        st.query = "C:\\Some".into();
        st.hits = filter(&st.cands, &st.query);
        st.sel = 3;
        st.typed = Some(TypedDir {
            q: st.query.clone(),
            at: Instant::now(),
            checked: true,
            dir: Some(PathBuf::from("C:\\Some")),
            pending: None,
        });
        st.ssh_open = true;
        clear_query(&mut st);
        assert!(!st.ssh_open, "r3-07: the × retires an open expansion too");
        assert!(st.query.is_empty());
        assert_eq!(st.hits.len(), st.cands.len(), "every row is back");
        assert_eq!(st.sel, 0);
        assert!(st.typed.is_none(), "typed-path rows go with the query");
        // With the query gone the next Esc closes (overlay).
        assert_eq!(esc_act(false, false, false, !st.query.is_empty()), EscAct::Close);
    }

    /// Polish (Neon #3): an ssh terminal contributes no RECENT DIRECTORIES
    /// row — neither its empty spawn cwd (a blank row) nor its remote cwds /
    /// block cwds (remote paths no local shell can open) — and `C:\dev` vs
    /// `C:\dev\` is ONE row whose terminal count is not split.
    #[test]
    fn recent_dirs_skip_ssh_and_dedupe_trailing_separators() {
        let mut state = SharedState::default();
        let mut ssh = term("box", "", TermKind::Shell);
        ssh.program = "ssh.exe".into();
        ssh.args = vec!["devbox".into()];
        ssh.live_cwd = Some(PathBuf::from("/var/www"));
        let ssh_id = ssh.id;
        state.terminals.push(ssh);
        state.terminals.push(term("a", "C:\\dev", TermKind::Shell));
        state.terminals.push(term("b", "C:\\dev\\", TermKind::Shell));
        let ssh_recs = vec![rec("/srv/app", 50)];
        let blocks: Vec<(Uuid, &[BlockRec])> = vec![(ssh_id, &ssh_recs)];
        let cands = build(&state, &blocks, &degraded_shells(), &[], &[], Path::new("C:\\Work"));
        let dirs: Vec<&Candidate> = cands
            .iter()
            .filter(|c| matches!(c.kind, CandKind::RecentDir { .. }))
            .collect();
        assert_eq!(dirs.len(), 1, "one local dir row: {:?}", dirs.iter().map(|c| &c.label).collect::<Vec<_>>());
        assert_eq!(dirs[0].secondary, "2 terminals", "the count is not split by the trailing '\\'");

        assert_eq!(dir_key(Path::new("C:\\Dev\\")), dir_key(Path::new("c:\\dev")));
        assert_eq!(dir_key(Path::new("C:\\")), "c:\\", "a drive root keeps its separator");
        assert_eq!(dir_key(Path::new("/")), "/");
    }

    /// Polish (Neon #3): after an ssh spawn, a directory row (recent dir or
    /// typed path) opens a LOCAL shell in that directory — it used to connect
    /// to the ssh host and ignore the clicked folder.
    #[test]
    fn directory_rows_never_inherit_an_ssh_last_spawn() {
        let last = SpawnSpec {
            kind_tag: "ssh:devbox".into(),
            program: "ssh.exe".into(),
            args: vec!["devbox".into()],
            cwd: PathBuf::new(),
        };
        let cand = Candidate::new(
            CandKind::RecentDir { cwd: PathBuf::from("C:\\proj"), wsl: None },
            "C:\\proj".into(),
            String::new(),
        );
        let (nt, sp) = spec_for(&cand, &last, None, &[]).unwrap();
        assert_eq!(nt.program, "powershell.exe");
        assert_eq!(nt.cwd, PathBuf::from("C:\\proj"));
        assert_eq!(sp.kind_tag, "powershell");
        // The typed-path shell row heals the same way.
        let (nt, _) = dir_spec(Path::new("C:\\typed"), &shell_last(&last), None, &[]).unwrap();
        assert_eq!(nt.program, "powershell.exe");
        assert_eq!(nt.cwd, PathBuf::from("C:\\typed"));
        // Non-ssh stickies are untouched (directory rows use last's shell).
        let wsl = spawn("wsl:Ubuntu", "C:\\x");
        assert_eq!(dir_base(&wsl), wsl);
    }

    #[test]
    fn spawn_preview_has_no_dangling_separator() {
        let ssh = SpawnSpec {
            kind_tag: "ssh:devbox".into(),
            program: "ssh.exe".into(),
            args: Vec::new(),
            cwd: PathBuf::new(),
        };
        assert_eq!(spawn_preview(&ssh), "devbox (ssh)");
        assert_eq!(spawn_preview(&spawn("cmd", "C:\\w")), "cmd · C:\\w");
    }

    /// Polish (Neon #14/#15): Explorer's quoted "Copy as path" and forward
    /// slashes count as typed paths; a bare `\\host` does not (yet).
    #[test]
    fn typed_path_cleaning() {
        assert!(query_is_pathish("\"C:\\Program Files\""));
        assert!(query_is_pathish("C:/dev/work"));
        assert_eq!(clean_typed_path("  \"C:\\Program Files\" "), "C:\\Program Files");
        assert_eq!(clean_typed_path("C:/dev/work"), "C:\\dev\\work");
        assert_eq!(clean_typed_path("\\\\srv\\share"), "\\\\srv\\share");
        assert!(!query_is_pathish("\\\\srv"));
        assert!(!query_is_pathish("\\\\srv\\"));
        assert!(query_is_pathish("\\\\srv\\share"));
    }

    /// Polish (Neon #4): refining the query retires an open expansion and
    /// its pending focus intent, so Up/Down and Enter act on the visible
    /// list again.
    #[test]
    fn collapse_expansions_drops_their_focus_intent() {
        let mut st = LauncherState::new(None, false, Vec::new(), Vec::new());
        st.ssh_open = true;
        st.focus_req.arm(Id::new("launcher_ssh_host"));
        collapse_expansions(&mut st);
        assert!(!st.ssh_open && !st.custom_open);
        assert!(!st.focus_req.is_armed());
        assert_eq!(enter_act(st.custom_open, st.ssh_open), EnterAct::ActivateSel);
        // Nothing open: an armed QUERY-focus intent is left alone.
        st.focus_req.arm(Id::new("launcher_q"));
        collapse_expansions(&mut st);
        assert!(st.focus_req.is_armed());
    }

    #[test]
    fn footer_hint_names_esc_only_where_esc_closes() {
        assert_eq!(footer_hint(true), "Enter creates");
        assert!(footer_hint(false).ends_with("Esc closes"));
    }

    /// The New-Claude row displays the directory it would actually open in
    /// (the same heal spec_for applies): an explicit sticky dir verbatim,
    /// an empty one healed to home — never a blank secondary.
    #[test]
    fn new_claude_row_shows_target_dir() {
        let state = SharedState::default();
        let cands = build(&state, &[], &degraded_shells(), &[], &[], Path::new("C:\\Work"));
        let row = cands
            .iter()
            .find(|c| matches!(c.kind, CandKind::ClaudeNew))
            .unwrap();
        assert_eq!(row.secondary, "C:\\Work");

        let cands = build(&state, &[], &degraded_shells(), &[], &[], Path::new(""));
        let row = cands
            .iter()
            .find(|c| matches!(c.kind, CandKind::ClaudeNew))
            .unwrap();
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("C:\\"));
        assert_eq!(row.secondary, home.to_string_lossy());
    }

    fn shell_row(tag: &str) -> Candidate {
        Candidate::new(
            CandKind::Shell(ShellChoice {
                kind_tag: tag.into(),
                label: tag.into(),
                detail: String::new(),
            }),
            tag.into(),
            String::new(),
        )
    }

    /// r2-09: after a WSL row (last_spawn cwd `~`, or a Linux path from a
    /// WSL recent) a WINDOWS-namespace spawn — PowerShell, cmd, New Claude,
    /// Custom, a replayed recent — inherited that directory verbatim. The
    /// daemon skipped a cwd Windows cannot enter, so the session opened in
    /// the home dir while its metadata said `~`; a Claude terminal then
    /// looked its transcript up under `~` and never resumed.
    #[test]
    fn windows_spawns_never_inherit_a_wsl_directory() {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("C:\\"));
        for wsl_cwd in ["~", "/home/dev/proj", "relative"] {
            let last = spawn("wsl:Ubuntu", wsl_cwd);
            for tag in ["powershell", "pwsh", "cmd"] {
                let (nt, sp) = spec_for(&shell_row(tag), &last, None, &[]).unwrap();
                assert_eq!(nt.cwd, home, "{tag} after a WSL spawn in {wsl_cwd}");
                assert_eq!(sp.cwd, home, "the recorded spec is healed too");
            }
            let claude = Candidate::new(CandKind::ClaudeNew, "New Claude session".into(), String::new());
            let (nt, sp) = spec_for(&claude, &last, None, &[]).unwrap();
            assert_eq!(nt.cwd, home, "Claude after a WSL spawn in {wsl_cwd}");
            assert_eq!(sp.cwd, home);
            assert_ne!(nt.name, "Claude \u{B7} ~");
            let (nt, _) = custom_spec("python", "", &last.cwd, None, &[]).unwrap();
            assert_eq!(nt.cwd, home, "custom after a WSL spawn in {wsl_cwd}");
            // The New-Claude row says where it will really open.
            let cands =
                build(&SharedState::default(), &[], &degraded_shells(), &[], &[], &last.cwd);
            let row = cands.iter().find(|c| matches!(c.kind, CandKind::ClaudeNew)).unwrap();
            assert_eq!(row.secondary, home.to_string_lossy());
            // A recent recorded in that state replays healed.
            let poisoned = spawn("claude", wsl_cwd);
            assert_eq!(spec_from_spawn(&poisoned, None, &[]).unwrap().cwd, home);
        }
        // An automount directory IS a Windows directory: it maps across.
        let last = spawn("wsl:Ubuntu", "/mnt/c/dev/app");
        let (nt, _) = spec_for(&shell_row("powershell"), &last, None, &[]).unwrap();
        assert_eq!(nt.cwd, PathBuf::from("C:\\dev\\app"));
        // Windows directories (drive and UNC) pass through untouched, and the
        // WSL row itself still keeps its Linux home.
        let last = spawn("powershell", "\\\\nas\\share\\x");
        let (nt, _) = spec_for(&shell_row("cmd"), &last, None, &[]).unwrap();
        assert_eq!(nt.cwd, PathBuf::from("\\\\nas\\share\\x"));
        let (nt, _) = spec_for(&shell_row("wsl:Ubuntu"), &spawn("powershell", "C:\\w"), None, &[]).unwrap();
        assert_eq!(nt.cwd, PathBuf::from("~"));
        assert_eq!(
            spec_from_spawn(&spawn("wsl:Ubuntu", "/home/dev"), None, &[]).unwrap().cwd,
            PathBuf::from("/home/dev"),
            "a WSL spawn keeps its Linux directory"
        );
    }

    fn wsl_term(name: &str, distro: Option<&str>, live: &str) -> TerminalMeta {
        let mut t = term(name, "~", TermKind::Shell);
        t.program = "wsl.exe".into();
        t.args = distro.map(|d| vec!["-d".into(), d.into()]).unwrap_or_default();
        t.live_cwd = Some(PathBuf::from(live));
        t
    }

    fn dir_rows(cands: &[Candidate]) -> Vec<(String, Option<String>, String)> {
        cands
            .iter()
            .filter_map(|c| match &c.kind {
                CandKind::RecentDir { cwd, wsl } => Some((
                    cwd.to_string_lossy().into_owned(),
                    wsl.clone(),
                    c.secondary.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    /// r2-09: RECENT DIRECTORIES offers only directories it can open. A
    /// POSIX cwd under a Windows shell (a typed `ssh box` / `sudo su` — the
    /// remote world reports its own `$PWD`) was offered as a local folder,
    /// and a WSL terminal's Linux directories opened last_spawn's PowerShell
    /// "in" `/home/...` (which Windows does not have: the home dir instead).
    #[test]
    fn recent_dirs_are_directories_the_launcher_can_open() {
        let mut state = SharedState::default();
        let mut pwsh = term("ps", "C:\\work", TermKind::Shell);
        pwsh.live_cwd = Some(PathBuf::from("/root/bots")); // typed ssh + sudo su
        let pwsh_id = pwsh.id;
        let ubuntu = wsl_term("u", Some("Ubuntu"), "/home/dev/proj");
        let ubuntu_id = ubuntu.id;
        let dflt = wsl_term("d", None, "/mnt/c/work");
        let poisoned = term("old", "~", TermKind::Shell); // an old `~` launch
        let here = term("ps2", "C:\\Work\\", TermKind::Shell);
        state.terminals = vec![pwsh, ubuntu, dflt, poisoned, here];
        let pwsh_recs = vec![rec("/srv/trading", 900), rec("C:\\work", 100)];
        let ubuntu_recs = vec![rec("/home/dev/proj/", 800), rec("/home/dev/Proj", 700)];
        let blocks: Vec<(Uuid, &[BlockRec])> =
            vec![(pwsh_id, pwsh_recs.as_slice()), (ubuntu_id, ubuntu_recs.as_slice())];
        let cands = build(&state, &blocks, &degraded_shells(), &[], &[], Path::new("C:\\"));
        let rows = dir_rows(&cands);
        assert_eq!(
            rows,
            vec![
                ("/home/dev/proj".into(), Some("Ubuntu".into()), "Ubuntu (WSL)".into()),
                ("/home/dev/Proj".into(), Some("Ubuntu".into()), "Ubuntu (WSL)".into()),
                // The default-distro automount dir is C:\work: one row, and
                // both terminals LIVING there are counted (the typed-ssh
                // pwsh tab lives on the remote box, so it is not).
                ("C:\\work".into(), None, "2 terminals".into()),
            ],
            "no remote /root or /srv row, no `~` row, Linux paths case-sensitive"
        );

        // The Linux row opens its own distro there, whatever last_spawn says.
        let row = cands
            .iter()
            .find(|c| matches!(&c.kind, CandKind::RecentDir { wsl: Some(_), .. }))
            .unwrap();
        let (nt, sp) = spec_for(row, &spawn("powershell", "C:\\x"), None, &[]).unwrap();
        assert_eq!(nt.program, "wsl.exe");
        assert_eq!(nt.args, vec!["-d".to_string(), "Ubuntu".into()]);
        assert_eq!(nt.cwd, PathBuf::from("/home/dev/proj"));
        assert_eq!(sp.kind_tag, "wsl:Ubuntu");
        // A Windows row still follows last_spawn's shell.
        let win = cands
            .iter()
            .find(|c| matches!(&c.kind, CandKind::RecentDir { wsl: None, .. }))
            .unwrap();
        let (nt, _) = spec_for(win, &spawn("cmd", "C:\\x"), None, &[]).unwrap();
        assert_eq!((nt.program.as_str(), nt.cwd.clone()), ("cmd.exe", PathBuf::from("C:\\work")));
    }

    /// r2-09 (Neon #21): two custom commands from one folder are two
    /// suggestions; Windows directories dedupe the way Windows compares them.
    #[test]
    fn suggestions_keep_distinct_custom_commands() {
        let custom = |prog: &str, args: &[&str]| SpawnSpec {
            kind_tag: "custom".into(),
            program: prog.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: PathBuf::from("C:\\work"),
        };
        let recents = vec![
            custom("python", &["bot.py"]),
            custom("node", &["dash.js"]),
            custom("python", &["bot.py"]), // a true repeat
            spawn("powershell", "C:\\Dev"),
            spawn("powershell", "c:\\dev\\"), // the same directory
        ];
        let cands = build(&SharedState::default(), &[], &degraded_shells(), &[], &recents, Path::new("C:\\"));
        let labels: Vec<&str> = cands
            .iter()
            .filter(|c| matches!(c.kind, CandKind::Suggestion { .. }))
            .map(|c| c.label.as_str())
            .collect();
        assert_eq!(labels, vec!["python", "node", "PowerShell"]);
        assert!(same_spawn(&spawn("wsl:U", "/home/a"), &spawn("wsl:U", "/home/a")));
        assert!(!same_spawn(&spawn("wsl:U", "/home/A"), &spawn("wsl:U", "/home/a")), "Linux paths are case-sensitive");
    }

    /// r2-09 (Neon #29): with an empty query only the first few
    /// ~/.ssh/config hosts show; a query searches them all.
    #[test]
    fn idle_launcher_caps_config_host_rows() {
        let mut shells = degraded_shells();
        for i in 0..12 {
            shells.push(ShellChoice {
                kind_tag: format!("ssh:host{i:02}"),
                label: format!("host{i:02} (ssh)"),
                detail: "~/.ssh/config".into(),
            });
        }
        let mut st = LauncherState::new(None, false, shells.clone(), Vec::new());
        st.cands = build(&SharedState::default(), &[], &shells, &[], &[], Path::new("C:\\"));
        st.hits = filter(&st.cands, "");
        let shown = |st: &LauncherState| -> Vec<String> {
            build_plan(st)
                .iter()
                .filter_map(|i| match i {
                    Item::Row(RowRef::Cand(c)) => Some(st.cands[*c as usize].label.clone()),
                    _ => None,
                })
                .collect()
        };
        let idle = shown(&st);
        assert_eq!(idle.iter().filter(|l| l.ends_with("(ssh)")).count(), SSH_HOSTS_IDLE);
        for keep in ["PowerShell", "cmd", "ssh to\u{2026}", "New Claude session", "Custom command\u{2026}"] {
            assert!(idle.iter().any(|l| l == keep), "{keep} always shows");
        }
        st.query = "host1".into();
        st.hits = filter(&st.cands, &st.query);
        assert_eq!(shown(&st).iter().filter(|l| l.ends_with("(ssh)")).count(), 2, "host10, host11");
        st.query = "host".into();
        st.hits = filter(&st.cands, &st.query);
        assert_eq!(shown(&st).iter().filter(|l| l.ends_with("(ssh)")).count(), 12);
    }

    /// A headless context with the app's named semibold family bound (the
    /// section labels use it; a bare default context has no such family).
    fn view_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        let mut defs = egui::FontDefinitions::default();
        let prop = defs.families[&egui::FontFamily::Proportional].clone();
        defs.families
            .insert(egui::FontFamily::Name(super::super::UI_SEMIBOLD.into()), prop);
        ctx.set_fonts(defs);
        ctx
    }

    /// r2-09: the whole view path — a path typed and Enter pressed in the
    /// SAME breath activates the typed row, never the list under it.
    #[test]
    fn view_enter_right_after_a_path_opens_it() {
        let dir = std::env::temp_dir();
        let ctx = view_ctx();
        let mut st = LauncherState::new(None, false, degraded_shells(), Vec::new());
        st.cands = build(&SharedState::default(), &[], &degraded_shells(), &[], &[], Path::new("C:\\"));
        st.query = dir.to_string_lossy().into_owned();
        st.hits = filter(&st.cands, &st.query);
        let folders = Vec::new();
        let vc = ViewCtx { folders: &folders, keys_enabled: true, embedded: false, width: 600.0, max_h: 400.0 };
        let mut out = LauncherOut::default();
        let raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run_ui(raw, |ui| {
            out = view(ui, &mut st, &vc);
        });
        match out.activate {
            Some(Activation::Typed(p)) => assert_eq!(p, PathBuf::from(clean_typed_path(&dir.to_string_lossy()))),
            Some(_) => panic!("Enter activated another row"),
            None => panic!("Enter did nothing"),
        }
    }

    /// Inline `is_dir` answers for the typed-path probe tests.
    fn answer(yes: bool) -> impl Fn(PathBuf) -> ProbeJob {
        move |_| ProbeJob::Done(yes)
    }

    /// r2-09: Enter within the 250ms debounce of typing a path activated the
    /// row the half-filtered list left on top (or opened the Custom form):
    /// the typed row did not exist yet. An activating Enter settles the
    /// probe at once.
    #[test]
    fn enter_settles_the_typed_path_probe() {
        let t0 = Instant::now();
        let mut st = LauncherState::new(None, false, Vec::new(), Vec::new());
        st.query = "C:\\dev".into();
        let w = typed_probe(&mut st, t0, false, &answer(true));
        assert!(w.unresolved && w.repaint.is_some(), "debouncing: {w:?}");
        assert!(st.typed.as_ref().is_some_and(|t| t.dir.is_none()));
        assert!(!build_plan(&st).iter().any(|i| matches!(i, Item::Row(RowRef::Typed))));
        // The Enter on the next frame (still inside the debounce) settles it.
        let w = typed_probe(&mut st, t0 + Duration::from_millis(40), true, &answer(true));
        assert_eq!(w, ProbeWait { repaint: None, unresolved: false });
        assert!(matches!(build_plan(&st)[0], Item::Row(RowRef::Typed)), "the typed row leads");
        // A path that is not a directory settles to no row, and Enter then
        // falls through to the list as before.
        st.query = "C:\\nope".into();
        let w = typed_probe(&mut st, t0, true, &answer(false));
        assert!(!w.unresolved);
        assert!(st.typed.as_ref().is_some_and(|t| t.checked && t.dir.is_none()));
        // Without an Enter the debounce still runs its course.
        st.query = "C:\\later".into();
        assert!(typed_probe(&mut st, t0, false, &answer(true)).unresolved);
        let w = typed_probe(&mut st, t0 + TYPED_DEBOUNCE, false, &answer(true));
        assert!(!w.unresolved);
        assert!(st.typed.as_ref().is_some_and(|t| t.dir.is_some()));
        // Not a path: no probe at all.
        st.query = "pwsh".into();
        assert_eq!(typed_probe(&mut st, t0, true, &answer(true)), ProbeWait { repaint: None, unresolved: false });
        assert!(st.typed.is_none());
    }

    /// r2-09: a UNC path is probed off the paint thread (an unreachable host
    /// froze the window for seconds per settled keystroke); while it is out,
    /// the probe stays unresolved — Enter waits — and the answer lands later.
    #[test]
    fn unc_probe_runs_off_the_paint_thread() {
        let t0 = Instant::now();
        let mut st = LauncherState::new(None, false, Vec::new(), Vec::new());
        st.query = "\\\\nas\\share".into();
        let (tx, rx) = std::sync::mpsc::channel();
        let rx = std::cell::RefCell::new(Some(rx));
        let job = |_: PathBuf| ProbeJob::Async(rx.borrow_mut().take().expect("one probe"));
        let w = typed_probe(&mut st, t0, true, &job);
        assert_eq!(w, ProbeWait { repaint: Some(TYPED_POLL), unresolved: true });
        // Polled while out: still unresolved, no second probe started.
        let w = typed_probe(&mut st, t0 + Duration::from_millis(60), true, &job);
        assert!(w.unresolved);
        tx.send(true).unwrap();
        let w = typed_probe(&mut st, t0 + Duration::from_millis(120), false, &job);
        assert!(!w.unresolved);
        assert_eq!(
            st.typed.as_ref().and_then(|t| t.dir.clone()),
            Some(PathBuf::from("\\\\nas\\share"))
        );
        // The production job really is asynchronous for UNC paths.
        assert!(matches!(probe_job(PathBuf::from("\\\\nohost.invalid\\x")), ProbeJob::Async(_)));
        assert!(matches!(probe_job(std::env::temp_dir()), ProbeJob::Done(true)));
    }

    /// r3-07: a session whose head held no prompt was titled by Claude's
    /// munged project key ("C--Terminal-Control"). It is titled by the folder
    /// it ran in; a prompt is one line; a quote the head cut left open does
    /// not end the title.
    #[test]
    fn claude_session_titles_are_names_not_slugs() {
        // (Claude keys this session's folder as "C--Terminal-Control".)
        let s = session(Uuid::new_v4(), "C:\\Terminal Control", "");
        let cands = build(&SharedState::default(), &[], &[], &[s], &[], Path::new("C:\\"));
        let row = cands
            .iter()
            .find(|c| matches!(c.kind, CandKind::ClaudeSession { .. }))
            .unwrap();
        assert_eq!(row.label, "Terminal Control");
        assert!(row.secondary.starts_with("C:\\Terminal Control \u{b7} "));
        // The terminal it creates is named the same way.
        let (nt, _) = spec_for(row, &spawn("powershell", "C:\\"), None, &[]).unwrap();
        assert_eq!(nt.name, "Terminal Control");

        assert_eq!(session_title("", Path::new("C:\\")), "C:\\");
        assert_eq!(session_title("", Path::new("")), "Claude session");
        assert_eq!(session_title("  fix   the\n\toverlay ", Path::new("C:\\x")), "fix the overlay");
        assert_eq!(
            session_title("It seems like one-shotting / \"what have you built with", Path::new("C:\\x")),
            "It seems like one-shotting / what have you built with"
        );
        assert_eq!(session_title("say \"hi\" please", Path::new("C:\\x")), "say \"hi\" please");
        assert_eq!(session_title("condition: \"", Path::new("C:\\x")), "condition");
    }

    /// r3-07: one relative-age vocabulary across the app.
    #[test]
    fn ages_use_the_app_wording() {
        assert_eq!(age_words(0), "just now");
        assert_eq!(age_words(59), "just now");
        assert_eq!(age_words(60), "1m ago");
        assert_eq!(age_words(7200), "2h ago");
        assert_eq!(age_words(3 * 86400), "3d ago");
    }

    /// r3-07: under other rows the Custom row carries its own label (it read
    /// as a member of the section above it); alone under "no matches" it
    /// does not.
    #[test]
    fn custom_row_is_labelled_under_other_sections() {
        let state = SharedState::default();
        let mut st = LauncherState::new(None, false, Vec::new(), Vec::new());
        st.cands = build(&state, &[], &degraded_shells(), &[], &[], Path::new("C:\\Work"));
        for q in ["", "pow"] {
            st.query = q.into();
            st.hits = filter(&st.cands, &st.query);
            let plan = build_plan(&st);
            let n = plan.len();
            assert!(matches!(plan[n - 2], Item::Label(CUSTOM_LABEL)), "query {q:?}");
            assert!(matches!(plan[n - 1], Item::Row(RowRef::Cand(i)) if matches!(st.cands[i as usize].kind, CandKind::Custom)));
        }
        st.query = "zzqx".into();
        st.hits = filter(&st.cands, &st.query);
        assert!(!build_plan(&st).iter().any(|i| matches!(i, Item::Label(_))));
    }

    /// S4 (r3-07): the row list never ends mid-row. `heights` = (height,
    /// is a row); the viewport ends on a row's bottom edge.
    #[test]
    fn list_height_snaps_to_a_row_end() {
        let h = [(32.0, false), (34.0, true), (34.0, true), (32.0, false), (34.0, true)];
        assert_eq!(snap_list_height(&h, 500.0), 166.0, "fits: the whole list");
        assert_eq!(snap_list_height(&h, 120.0), 100.0, "two rows, not a half third");
        assert_eq!(snap_list_height(&h, 140.0), 100.0, "never ends on a lone label");
        assert_eq!(snap_list_height(&h, 20.0), 20.0, "nothing fits: the budget");
    }

    /// S4 through the real view: the empty-state launcher's list (the
    /// round-2 shot cut "Custom command…" in half above the footer) lays its
    /// viewport out on a row boundary.
    #[test]
    fn view_never_lays_out_a_half_row() {
        let ctx = view_ctx();
        let shells: Vec<ShellChoice> = (0..10).map(|i| ShellChoice {
            kind_tag: "powershell".into(),
            label: format!("Shell {i}"),
            detail: String::new(),
        }).collect();
        let sessions: Vec<FoundSession> =
            (0..3).map(|i| session(Uuid::new_v4(), "C:\\p", &format!("prompt {i}"))).collect();
        let mut st = LauncherState::new(None, true, shells.clone(), sessions);
        st.cands = build(&SharedState::default(), &[], &shells, &st.sessions, &[], Path::new("C:\\"));
        st.hits = filter(&st.cands, "");
        let plan = build_plan(&st);
        let mut ends = Vec::new();
        let mut y = 0.0;
        for i in &plan {
            y += item_height(i);
            if !matches!(i, Item::Label(_)) {
                ends.push(y);
            }
        }
        let total = y;
        let folders = Vec::new();
        for max_h in [200.0, 333.0, 517.0, total - 17.0] {
            let vc = ViewCtx { folders: &folders, keys_enabled: false, embedded: true, width: 560.0, max_h };
            let mut out = LauncherOut::default();
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                out = view(ui, &mut st, &vc);
            });
            assert!(out.list_h <= max_h, "{max_h}: {}", out.list_h);
            assert!(out.more_below, "{max_h}: the cut list must say it goes on");
            assert!(ends.iter().any(|e| (e - out.list_h).abs() < 0.01), "{max_h}: {} is mid-row", out.list_h);
        }
    }

    #[test]
    fn match_spans_mark_every_token() {
        assert_eq!(match_spans("PowerShell", "pow"), vec![0..3]);
        assert_eq!(match_spans("PowerShell", "shell pow"), vec![0..3, 5..10]);
        assert_eq!(match_spans("abab", "ab"), vec![0..4], "adjacent hits merge");
        assert_eq!(match_spans("abc", "abc bc"), vec![0..3], "overlaps merge");
        assert!(match_spans("PowerShell", "").is_empty());
        assert!(match_spans("PowerShell", "zz").is_empty());
        // Case folding that changes byte length: no highlight at all.
        assert!(match_spans("İstanbul", "stan").is_empty());
        let spans = match_spans("PowerShell", "pow");
        let job = highlight_job("PowerShell", &spans, &FontId::proportional(13.0), TEXT, ACCENT);
        assert_eq!(job.sections.len(), 2);
        assert_eq!(job.sections[0].format.color, ACCENT);
        assert_eq!(job.text, "PowerShell");
    }

    #[test]
    fn folder_chip_speaks_the_sidebar_vocabulary() {
        assert_eq!(folder_chip_label(None), "Ungrouped");
        assert_eq!(folder_chip_label(Some("Build")), "Build");
    }
}
