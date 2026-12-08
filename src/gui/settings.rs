//! Settings page (task #33): a centered overlay dialog (egui::Modal,
//! id "tc-settings") — pure presentation over existing `Prefs` state plus
//! the append-only Updates prefs (#34 velopack backend plugs in behind
//! `UpdateProvider`). Write-through on commit (every change saves
//! immediately); no Apply/OK/Cancel. Open-state is runtime-only.
//!
//! Sections: Appearance · Terminal · Permissions & consent · Updates · About.
//!
//! Non-goals (v1, deliberate): keybinding editor (bindings.rs is a static VT
//! table, not user config), theme picker (one designed theme is the product),
//! default-shell picker (the launcher's `last_spawn` owns it), any daemon-side
//! knob (journal caps, restore lanes — no protocol traffic from this page,
//! ever), keepalive intervals, sleep behavior, toast preferences.

use super::*;
use std::path::Path;

// ─────────────────────────── state ───────────────────────────

/// Runtime-only settings-dialog state — never persisted (inv. 7: reopening
/// the app never boots into settings).
pub(super) struct SettingsState {
    /// G8: when the reset-consents button was first clicked; armed for 3s.
    reset_armed: Option<Instant>,
    /// Backups list: which entry's Restore is armed (index + click time).
    restore_armed: Option<(usize, Instant)>,
    /// Autostart fact, read ONCE at settings-open (registry IO is not
    /// per-frame work).
    autostart: AutostartUi,
    /// backups\ dir listing, read once at settings-open. Newest first.
    backups: Vec<BackupEntry>,
}

/// How the "Starts with Windows" row presents.
pub(super) enum AutostartUi {
    /// `TC_DATA_DIR` sandbox: autostart is deliberately untouched here.
    SandboxNa,
    Status(AutostartStatus),
}

impl SettingsState {
    /// Gather the open-time facts (one registry read + one dir listing —
    /// click-time cost, never per frame).
    pub(super) fn gather() -> Self {
        let autostart = if crate::state::data_dir_overridden() {
            AutostartUi::SandboxNa
        } else {
            let value = read_autostart_run_value();
            let status = match crate::installed_exe_path() {
                Some(exe) => autostart_status(value.as_deref(), &exe),
                None => AutostartStatus::NotRegistered,
            };
            AutostartUi::Status(status)
        };
        Self {
            reset_armed: None,
            restore_armed: None,
            autostart,
            backups: list_backups(&backups_dir()),
        }
    }
}

/// The settings card's content width.
const SETTINGS_W: f32 = 560.0;
/// What the card spends outside its scroll view (title row, margins).
const SETTINGS_CHROME_H: f32 = 56.0;

/// The settings scroll view's height: ~78% of the content pane, never
/// taller than the window leaves room for (card chrome + edge gaps), never
/// a sliver.
pub(super) fn settings_scroll_h(window_h: f32, pane_h: f32) -> f32 {
    let fit = window_h - SETTINGS_CHROME_H - 32.0;
    (pane_h * 0.78 - SETTINGS_CHROME_H).min(fit).clamp(160.0_f32.min(fit.max(80.0)), 640.0)
}

/// The settings scroll view: EXACTLY `h` tall once the content overflows.
/// `max_height` alone is only a cap — inside a centre-anchored egui Modal
/// the view collapsed to ~350px on a 900px window (neon-08 #1), so the page
/// read as a sparse 4-control card ("Settings is too thin", three judges)
/// with 20+ controls hidden under a fade.
pub(super) fn settings_scroll(h: f32) -> egui::ScrollArea {
    egui::ScrollArea::vertical().min_scrolled_height(h).max_height(h)
}

/// How long a two-click confirm stays armed before quietly disarming.
const ARM_WINDOW: Duration = Duration::from_secs(3);

// ─────────────────────── update provider (#34 seam) ───────────────────────

/// Presentation state for the Updates section AND the sidebar update
/// row/popover (#34). Cheap to produce; read per painted frame.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum UpdateUiState {
    /// No update machinery in this build (dev/portable/stub) — the section
    /// says so quietly; never an error.
    Unsupported,
    /// Supported, nothing checked yet.
    Idle,
    Checking,
    UpToDate,
    /// A MANUAL "Check now" couldn't reach the feed (background failures
    /// stay a log line only — Axis 3).
    CheckFailed,
    Available { version: String },
    Downloading { percent: u8 },
    Ready { version: String },
    /// Apply in flight (#34 Axis 7): backup → quiesce → Update.exe handoff.
    /// While this is up, reconnect_if_needed must NOT respawn the daemon.
    Applying { stage: String },
}

/// The update backend seam (task #34, Velopack — `update.rs`). The settings
/// UI and the sidebar row/popover render purely from `state()`; the stub
/// keeps every default. Verbs never block the paint thread except
/// `restore_backup` (bounded, explicit, armed settings action).
pub(super) trait UpdateProvider {
    /// Current presentation state.
    fn state(&self) -> UpdateUiState;
    /// Manual "Check now" (settings). Must never block the paint thread.
    fn check_now(&mut self);
    /// Daemon-coordinated restore of one backup dir, STARTED off the paint
    /// thread (R11-E): Ok once it runs; its outcome comes from
    /// `take_restore_result`. Err(msg) when this build can't (stub) or one
    /// is already running — caller toasts it quietly.
    fn restore_backup(&mut self, backup_dir: &Path) -> Result<(), String>;
    /// R11-E: the outcome of the restore `restore_backup` started, once.
    fn take_restore_result(&mut self) -> Option<Result<(), String>> {
        None
    }
    /// #34: true while an apply is in flight — gates `reconnect_if_needed`
    /// so the 2s loop can't resurrect the daemon between quiesce and exit.
    fn applying(&self) -> bool {
        matches!(self.state(), UpdateUiState::Applying { .. })
    }
    /// #34: the "What's new" link target for the offered version.
    fn release_notes_url(&self) -> Option<String> {
        None
    }
    /// #34: popover primary — download (if unstaged), optionally back up,
    /// quiesce, hand off to the updater. Runs on the engine thread.
    fn begin_apply(&mut self, _backup: bool) {}
    /// #34: mirror the live update prefs into the background checker.
    fn sync_prefs(&mut self, _auto_check: bool, _auto_download: bool, _skip: Option<&str>) {}
    /// #34: one-shot messages for the toast surface: (is_error, title, detail).
    fn take_messages(&mut self) -> Vec<(bool, String, String)> {
        Vec::new()
    }
    /// #34: the checker saw a version NEWER than a recorded skip — the
    /// caller clears `update_skip_version`.
    fn take_clear_skip(&mut self) -> bool {
        false
    }
}

/// The pre-#34 stub, kept as the trait's reference implementation and the
/// default-verb test double (production always constructs the Velopack
/// provider, which itself degrades to `Unsupported` on non-installed
/// builds — so the stub is test-only code now).
#[cfg(test)]
#[derive(Default)]
pub(super) struct StubUpdateProvider;

#[cfg(test)]
impl UpdateProvider for StubUpdateProvider {
    fn state(&self) -> UpdateUiState {
        UpdateUiState::Unsupported
    }
    fn check_now(&mut self) {}
    fn restore_backup(&mut self, _backup_dir: &Path) -> Result<(), String> {
        Err("restoring a backup needs the installed build (arrives with the updater)".into())
    }
}

/// Status line under the Updates section's version row. `(text, muted)` —
/// muted rows use TEXT_MUTED, the rest TEXT_SECONDARY. None ⇒ no line.
pub(super) fn update_status_text(state: &UpdateUiState) -> Option<(String, bool)> {
    match state {
        UpdateUiState::Unsupported => {
            Some(("Updates aren't available in this build.".into(), true))
        }
        UpdateUiState::Idle => None,
        UpdateUiState::Checking => Some(("Checking\u{2026}".into(), true)),
        UpdateUiState::UpToDate => Some(("Up to date.".into(), true)),
        UpdateUiState::CheckFailed => {
            Some(("Couldn't reach the update feed.".into(), true))
        }
        UpdateUiState::Available { version } => Some((format!("v{version} is available."), false)),
        UpdateUiState::Downloading { percent } => {
            Some((format!("Downloading\u{2026} {percent}%"), true))
        }
        UpdateUiState::Ready { version } => {
            Some((format!("v{version} is ready \u{2014} restart to update."), false))
        }
        UpdateUiState::Applying { stage } => Some((stage.clone(), true)),
    }
}

/// Whether the Updates "Check now" button is live. Off while it could only
/// be a dead click: no update machinery in this build, a check already
/// running, or a download/apply in flight (each says so on the status line
/// beside it).
pub(super) fn check_now_enabled(state: &UpdateUiState) -> bool {
    !matches!(
        state,
        UpdateUiState::Unsupported
            | UpdateUiState::Checking
            | UpdateUiState::Downloading { .. }
            | UpdateUiState::Applying { .. }
    )
}

// ─────────────────────────── pure helpers ───────────────────────────

/// Tri-state consent mapping: None→0 (Ask), Some(true)→1, Some(false)→2.
pub(super) fn tri_index(v: Option<bool>) -> usize {
    match v {
        None => 0,
        Some(true) => 1,
        Some(false) => 2,
    }
}

/// Inverse of `tri_index`.
pub(super) fn tri_value(i: usize) -> Option<bool> {
    match i {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// G6: the scrollback preset chips, bracketing `with_scrollback`'s
/// 200..=100_000 clamp (term_backend.rs).
pub(super) const SCROLLBACK_PRESETS: [(usize, &str); 6] = [
    (1_000, "1k"),
    (5_000, "5k"),
    (10_000, "10k"),
    (25_000, "25k"),
    (50_000, "50k"),
    (100_000, "100k"),
];

/// The Scrollback row's one help paragraph (was two lines split by a gap,
/// which read as two items).
const SCROLLBACK_HELP: &str = "About 0.4 MB per 1,000 lines per busy terminal. Applies as \
     terminals reconnect or restore \u{2014} open ones keep their depth.";

/// Index of `lines` among the presets, or None (⇒ render a literal 7th chip
/// for the hand-edited value — never silently re-mapped).
pub(super) fn preset_index(lines: usize) -> Option<usize> {
    SCROLLBACK_PRESETS.iter().position(|(v, _)| *v == lines)
}

/// The "Starts with Windows" fact (About §4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AutostartStatus {
    Registered,
    NotRegistered,
    /// The Run key exists but points at a different exe (or lost its
    /// `--daemon` argument) — e.g. an old install location.
    PointsElsewhere,
}

/// Classify the HKCU Run value against the installed exe. The writer is
/// `main.rs::install()`: `"\"{exe}\" --daemon"` (quoted path + ` --daemon`);
/// paths compare case-insensitively (Windows). Any unparseable/missing value
/// presents as NotRegistered (§9: never a scary red — the daemon may
/// legitimately be a dev build).
pub(super) fn autostart_status(run_value: Option<&str>, installed_exe: &Path) -> AutostartStatus {
    let Some(value) = run_value else {
        return AutostartStatus::NotRegistered;
    };
    let value = value.trim();
    if value.is_empty() {
        return AutostartStatus::NotRegistered;
    }
    // Extract the command path: quoted → up to the closing quote; bare → up
    // to the first space (or the whole string).
    let (path, rest) = if let Some(inner) = value.strip_prefix('"') {
        match inner.split_once('"') {
            Some((p, r)) => (p, r),
            None => (inner, ""),
        }
    } else {
        match value.split_once(' ') {
            Some((p, r)) => (p, r),
            None => (value, ""),
        }
    };
    let expected = installed_exe.to_string_lossy();
    let same_exe = path.eq_ignore_ascii_case(expected.as_ref());
    if same_exe
        && rest
            .split_whitespace()
            .any(|a| a.eq_ignore_ascii_case("--daemon"))
    {
        AutostartStatus::Registered
    } else {
        AutostartStatus::PointsElsewhere
    }
}

/// Read the autostart Run value (read-only; the value name matches what
/// `main.rs::install()` writes). Any failure ⇒ None.
fn read_autostart_run_value() -> Option<String> {
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    hkcu.open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run")
        .ok()?
        .get_value::<String, _>(crate::RUN_KEY_VALUE)
        .ok()
}

/// Where pre-update/manual backups live (update-plan Axis 6): inside the data
/// dir, so they survive an app uninstall.
pub(super) fn backups_dir() -> PathBuf {
    crate::state::data_dir().join("backups")
}

/// One row of the Backups list.
pub(super) struct BackupEntry {
    pub(super) dir: PathBuf,
    /// "v0.1.0 → v0.1.1", "manual", or the raw dir name when unrecognized.
    pub(super) label: String,
    /// "2026-07-06 14:25", or empty when unrecognized.
    pub(super) ts: String,
}

/// Parse a backup dir name into (label, display timestamp). Recognized
/// shapes (update-plan Axis 6): `pre-update-v<from>-to-v<to>-<yyyyMMdd-HHmmss>`
/// and `manual-<yyyyMMdd-HHmmss>`. Anything else ⇒ None (listed raw).
pub(super) fn parse_backup_name(name: &str) -> Option<(String, String)> {
    if let Some(rest) = name.strip_prefix("pre-update-v") {
        let (from, rest) = rest.split_once("-to-v")?;
        let split = rest.len().checked_sub(15)?;
        // `.get` (not `split_at`): a user-created dir name with multi-byte
        // UTF-8 at the boundary must list raw, not panic the paint thread.
        let to_dash = rest.get(..split)?;
        let ts = rest.get(split..)?;
        let to = to_dash.strip_suffix('-')?;
        if from.is_empty() || to.is_empty() {
            return None;
        }
        return Some((format!("v{from} \u{2192} v{to}"), format_backup_ts(ts)?));
    }
    if let Some(ts) = name.strip_prefix("manual-") {
        return Some(("manual".into(), format_backup_ts(ts)?));
    }
    None
}

/// "20260706-142530" → "2026-07-06 14:25" (seconds dropped for display).
fn format_backup_ts(ts: &str) -> Option<String> {
    // Validate on raw bytes only — no &str slicing until the name is proven
    // all-ASCII, so arbitrary multi-byte dir names can never hit a
    // char-boundary panic.
    let b = ts.as_bytes();
    let ok = b.len() == 15
        && b[8] == b'-'
        && b[..8].iter().all(|c| c.is_ascii_digit())
        && b[9..].iter().all(|c| c.is_ascii_digit());
    if !ok {
        return None;
    }
    Some(format!(
        "{}-{}-{} {}:{}",
        &ts[..4],
        &ts[4..6],
        &ts[6..8],
        &ts[9..11],
        &ts[11..13]
    ))
}

/// List backup dirs, newest first (recognized timestamps sort descending;
/// unrecognized dirs trail, alphabetical). Missing dir ⇒ empty (quiet state).
pub(super) fn list_backups(dir: &Path) -> Vec<BackupEntry> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        let (label, ts) = parse_backup_name(&name).unwrap_or_else(|| (name.clone(), String::new()));
        out.push(BackupEntry { dir: e.path(), label, ts });
    }
    out.sort_by(|a, b| match (a.ts.is_empty(), b.ts.is_empty()) {
        (false, false) => b.ts.cmp(&a.ts).then_with(|| a.label.cmp(&b.label)),
        (true, true) => a.label.cmp(&b.label),
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
    });
    out
}

/// Forget one recorded verdict so the consent question is asked again on the
/// next use — THIS run (inv. 5): removes the map entry AND the lane's
/// runtime dismissed/done marks. `map_key` is the map's key (host / distro);
/// `lane_key` is the runtime sets' identity (claude: the host verbatim;
/// codex: `CodexLane::key()` form). Absent entries are a no-op.
pub(super) fn forget_verdict(
    map: &mut std::collections::BTreeMap<String, bool>,
    dismissed: &mut HashSet<String>,
    done: &mut HashSet<String>,
    map_key: &str,
    lane_key: &str,
) {
    map.remove(map_key);
    dismissed.remove(lane_key);
    done.remove(lane_key);
}

/// A global ssh-host tracker policy (`claude_hook_all` / `codex_hook_all`)
/// just changed to `new`. A move away from "Never" must re-open the hosts
/// the OLD "Never" silenced this run — the scan dismissed them at runtime
/// (`dismissed`), so without this flipping Never → Ask/Always did nothing
/// until a restart. Hosts with their OWN recorded "never" stay silenced
/// (per-host verdicts outrank the global answer). A dismissed-set key is
/// `key_prefix` + host (claude: "" — its keys are hosts; codex: "ssh:");
/// any other key (codex's local lanes) is kept. Returns whether anything
/// re-opened.
pub(super) fn reopen_after_policy_change(
    new: Option<bool>,
    per_host: &std::collections::BTreeMap<String, bool>,
    dismissed: &mut HashSet<String>,
    key_prefix: &str,
) -> bool {
    if new == Some(false) {
        return false;
    }
    let before = dismissed.len();
    dismissed.retain(|k| match k.strip_prefix(key_prefix) {
        Some(h) => per_host.get(h) == Some(&false),
        None => true,
    });
    dismissed.len() != before
}

/// G8: restore every consent-class pref to its default and clear all four
/// runtime dismissed/done sets, so every question asks again — this run.
/// Unrelated prefs (font, density, scrollback, spawn history, update
/// settings) are untouched.
pub(super) fn reset_all_consents(
    prefs: &mut Prefs,
    claude_dismissed: &mut HashSet<String>,
    claude_done: &mut HashSet<String>,
    codex_dismissed: &mut HashSet<String>,
    codex_done: &mut HashSet<String>,
) {
    prefs.paste_warn = true;
    prefs.ssh_drop_skip_consent = false;
    prefs.claude_hook_hosts.clear();
    prefs.claude_hook_all = None;
    prefs.codex_hook_local = None;
    prefs.codex_hook_wsl = None;
    prefs.codex_hook_wsl_distros.clear();
    prefs.codex_hook_hosts.clear();
    prefs.codex_hook_all = None;
    claude_dismissed.clear();
    claude_done.clear();
    codex_dismissed.clear();
    codex_done.clear();
}

// ─────────────────────────── widget grammar ───────────────────────────
// Doctrine-derived: zero widget strokes; hover is a fill shift; every action
// is a visible clickable control.

/// Space above every section header but the first.
const SECTION_GAP: f32 = 20.0;
/// Space above the first section header (it follows the title row: the
/// full gap there left a ~50px dead band under "Settings").
const FIRST_SECTION_GAP: f32 = 6.0;

/// Section header: the app's micro-label (the launcher's SHELLS, the
/// sidebar's UNGROUPED) — UPPERCASE 11px TEXT_MUTED, lightly tracked, on
/// the page's 10px text column; spacing as structure, never a rule. It was
/// sentence-case 12px, indistinguishable from the row labels under it.
fn section_header(ui: &mut egui::Ui, label: &str, gap_above: f32) {
    ui.add_space(gap_above);
    let mut job = egui::text::LayoutJob::default();
    job.append(
        &label.to_uppercase(),
        0.0,
        egui::TextFormat {
            font_id: FontId::proportional(11.0),
            color: TEXT_MUTED,
            extra_letter_spacing: 0.6,
            ..Default::default()
        },
    );
    let galley = ui.painter().layout_job(job);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::hover());
    ui.painter().galley(
        Pos2::new(rect.min.x + 10.0, rect.center().y - galley.size().y / 2.0),
        galley,
        TEXT_MUTED,
    );
    ui.add_space(2.0);
}

/// Full-width setting row: label (13px TEXT) + optional wrapped sub-copy
/// (11px TEXT_MUTED) left, right-aligned control (rendered by `control`,
/// which reports whether it changed). Row hover paints a soft SURFACE_4
/// fill. `control_w` reserves the control's width so the sub-copy wraps
/// around it instead of underneath it.
///
/// The hover fill follows the POINTER-IN-RECT, not `resp.hovered()`: egui
/// un-hovers a hover-only widget the moment the pointer reaches a clickable
/// one drawn over it, so moving onto the row's own control used to fade the
/// row's fill out right as you used it.
pub(super) fn setting_row(
    ui: &mut egui::Ui,
    label: &str,
    sub: Option<&str>,
    control_w: f32,
    control: impl FnOnce(&mut egui::Ui) -> bool,
) -> bool {
    setting_row_tinted(ui, label, sub, TEXT_MUTED, control_w, control)
}

/// `setting_row` with the sub-copy in `sub_col` — the Updates status line
/// lifts news ("v0.2.0 is available.") to TEXT_SECONDARY over the muted
/// routine states, as `update_status_text`'s flag always said it should.
fn setting_row_tinted(
    ui: &mut egui::Ui,
    label: &str,
    sub: Option<&str>,
    sub_col: Color32,
    control_w: f32,
    control: impl FnOnce(&mut egui::Ui) -> bool,
) -> bool {
    setting_row_impl(ui, label, sub, sub_col, control_w, false, control).0
}

/// The row body. `clickable` makes the whole row one click target (toggle
/// rows: the row lights up as a unit, so a click anywhere on it — label,
/// sub-copy, empty middle — means the toggle). Returns (control changed,
/// row clicked); a click ON the control is the control's alone (it sits on
/// top), so the two never both fire.
fn setting_row_impl(
    ui: &mut egui::Ui,
    label: &str,
    sub: Option<&str>,
    sub_col: Color32,
    control_w: f32,
    clickable: bool,
    control: impl FnOnce(&mut egui::Ui) -> bool,
) -> (bool, bool) {
    let avail = ui.available_width();
    let text_w = (avail - control_w - 30.0).max(80.0);
    let sub_galley = sub.map(|s| {
        ui.painter()
            .layout(s.to_string(), FontId::proportional(11.0), sub_col, text_w)
    });
    let sub_h = sub_galley.as_ref().map_or(0.0, |g| g.size().y + 3.0);
    let h = (16.0 + 18.0 + sub_h).max(36.0);
    let sense = if clickable { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(avail, h), sense);
    let t = ui
        .ctx()
        .animate_bool_with_time(resp.id, ui.rect_contains_pointer(rect), HOVER_T);
    let painter = ui.painter();
    if t > 0.0 {
        painter.rect_filled(rect, CornerRadius::same(6), SURFACE_4.gamma_multiply(t));
    }
    let text_x = rect.min.x + 10.0;
    if let Some(g) = sub_galley {
        painter.text(
            Pos2::new(text_x, rect.min.y + 8.0),
            Align2::LEFT_TOP,
            label,
            FontId::proportional(13.0),
            TEXT,
        );
        painter.galley(Pos2::new(text_x, rect.min.y + 27.0), g, sub_col);
    } else {
        painter.text(
            Pos2::new(text_x, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(13.0),
            TEXT,
        );
    }
    let crect = Rect::from_min_max(
        Pos2::new(rect.max.x - control_w - 10.0, rect.min.y),
        Pos2::new(rect.max.x - 10.0, rect.max.y),
    );
    let mut cui = ui.new_child(
        UiBuilder::new()
            .max_rect(crect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    let changed = control(&mut cui);
    let row_clicked = clickable && resp.clicked();
    if clickable {
        resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    (changed, row_clicked)
}

/// The OFF toggle track: 3:1 against the SURFACE_3 card (WCAG 1.4.11 —
/// the old SURFACE_2 track sat at ~1.2:1, so an off toggle read as a lone
/// dot), and still clear of the hovered row's SURFACE_4 fill.
pub(super) const TOGGLE_OFF: Color32 = Color32::from_rgb(0x6B, 0x71, 0x85);
/// The off track under the pointer: one step lighter.
const TOGGLE_OFF_HOVER: Color32 = Color32::from_rgb(0x7A, 0x80, 0x94);
/// The OFF knob: TEXT, 3:1+ on the off track.
pub(super) const TOGGLE_OFF_KNOB: Color32 = TEXT;

/// The selected segment of a segmented control: an ACCENT-tinted pill
/// (SURFACE_2 → ACCENT at ~32%). It was SURFACE_4 on SURFACE_2 — a grey
/// step judges could barely tell from the unselected segments.
pub(super) const SEG_SELECTED: Color32 = Color32::from_rgb(0x3A, 0x3F, 0x6E);

/// 34×18 toggle pill (§5.2): track lerps TOGGLE_OFF → ACCENT, 14px thumb
/// slides, no strokes. Click toggles; the response reports `changed()`.
pub(super) fn toggle_switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(34.0, 18.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_with_time(resp.id, *on, HOVER_T);
    let hov = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("hov"), resp.hovered(), HOVER_T);
    let off_track = lerp_col(TOGGLE_OFF, TOGGLE_OFF_HOVER, hov);
    let on_track = lerp_col(ACCENT, ACCENT_HOVER, hov);
    let track = lerp_col(off_track, on_track, t);
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(9), track);
    let x = rect.min.x + 9.0 + (rect.width() - 18.0) * t;
    painter.circle_filled(
        Pos2::new(x, rect.center().y),
        7.0,
        lerp_col(TOGGLE_OFF_KNOB, ON_ACCENT, t),
    );
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Toggle row over `setting_row`: returns Some(new value) when the switch
/// or anywhere else on the row is clicked (mouse-first: the whole row
/// highlights, so the whole row answers).
fn toggle_row(ui: &mut egui::Ui, label: &str, sub: Option<&str>, value: bool) -> Option<bool> {
    let mut on = value;
    let (changed, row_clicked) = setting_row_impl(ui, label, sub, TEXT_MUTED, 44.0, true, |ui| {
        toggle_switch(ui, &mut on).changed()
    });
    toggle_row_result(value, on, changed, row_clicked)
}

/// What a toggle row reports: the switch's own flip, else a row click
/// flips `value`, else nothing. Pure so the no-double-flip rule is pinned.
fn toggle_row_result(
    value: bool,
    switch_value: bool,
    switch_changed: bool,
    row_clicked: bool,
) -> Option<bool> {
    if switch_changed {
        Some(switch_value)
    } else if row_clicked {
        Some(!value)
    } else {
        None
    }
}

/// Segmented control (§5.3): container pill SURFACE_2, selected segment
/// SEG_SELECTED (accent tint) + TEXT, unselected TEXT_MUTED (hover TEXT_SECONDARY over a
/// faint OV_HOVER fill). Also serves the scrollback chips. Returns
/// Some(new index) on click.
pub(super) fn segmented(
    ui: &mut egui::Ui,
    id_salt: &str,
    options: &[&str],
    selected: usize,
) -> Option<usize> {
    let font = FontId::proportional(12.0);
    let widths = segment_widths(ui, options);
    let total = segmented_width(ui, options);
    let h = 24.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total, h), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(rect, CornerRadius::same(6), SURFACE_2);
    let segs = segment_rects(rect, &widths);
    // The selected pill: inset inside the container so a SURFACE_2 ring
    // always frames it (flush, it merged into a hovered SURFACE_4 row at the
    // container's ends), and it SLIDES to a new pick instead of jumping.
    // Animated relative to the container, so scrolling never drags it.
    if let Some(sel) = segs.get(selected) {
        let ctx = ui.ctx();
        let id = ui.id().with((id_salt, "pill"));
        let x = ctx.animate_value_with_time(id.with("x"), sel.min.x - rect.min.x, HOVER_T);
        let w = ctx.animate_value_with_time(id.with("w"), sel.width(), HOVER_T);
        let pill = Rect::from_min_size(Pos2::new(rect.min.x + x, sel.min.y), Vec2::new(w, sel.height()));
        painter.rect_filled(pill, CornerRadius::same(4), SEG_SELECTED);
    }
    let mut picked = None;
    for (i, (opt, seg)) in options.iter().zip(&segs).enumerate() {
        let mut resp = ui.interact(*seg, ui.id().with((id_salt, i)), Sense::click());
        // The current pick is a no-op click: no hand over it.
        if i != selected {
            resp = resp.on_hover_cursor(CursorIcon::PointingHand);
        }
        let hov = ui
            .ctx()
            .animate_bool_with_time(resp.id.with("hov"), resp.hovered() && i != selected, HOVER_T);
        let col = if i == selected {
            TEXT
        } else {
            if hov > 0.0 {
                painter.rect_filled(*seg, CornerRadius::same(4), OV_HOVER.gamma_multiply(hov));
            }
            lerp_col(TEXT_MUTED, TEXT_SECONDARY, hov)
        };
        painter.text(seg.center(), Align2::CENTER_CENTER, opt, font.clone(), col);
        if resp.clicked() && i != selected {
            picked = Some(i);
        }
    }
    picked
}

/// Gap between the segmented container's edge and its segments.
const SEG_INSET: f32 = 2.0;

/// Each segment's width: its 12px label plus 8px a side.
fn segment_widths(ui: &egui::Ui, options: &[&str]) -> Vec<f32> {
    options
        .iter()
        .map(|o| {
            ui.painter()
                .layout_no_wrap(o.to_string(), FontId::proportional(12.0), TEXT)
                .size()
                .x
                + 16.0
        })
        .collect()
}

/// The whole segmented control's width — what a `setting_row` reserves for
/// it, so the sub-copy wraps against the control's real edge (a guessed
/// reserve left "exactly." orphaned on its own line under a 138px control
/// that had 160px set aside).
fn segmented_width(ui: &egui::Ui, options: &[&str]) -> f32 {
    segment_widths(ui, options).iter().sum::<f32>() + 2.0 * SEG_INSET
}

/// Segment rects inside a segmented control's container: inset by
/// `SEG_INSET` on every side, laid edge to edge at the given widths.
fn segment_rects(container: Rect, widths: &[f32]) -> Vec<Rect> {
    let inner = container.shrink(SEG_INSET);
    let mut x = inner.min.x;
    widths
        .iter()
        .map(|w| {
            let r = Rect::from_min_max(Pos2::new(x, inner.min.y), Pos2::new(x + w, inner.max.y));
            x += w;
            r
        })
        .collect()
}

/// Per-host/lane verdict row (§5.4): indented, monospace identity, verdict
/// chip text, hover-reveal ✕ ("forget — ask again next use"). Returns true
/// when ✕ was clicked.
pub(super) fn host_row(ui: &mut egui::Ui, host: &str, installs: bool) -> bool {
    let avail = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(avail, 26.0), Sense::hover());
    // Pointer-in-rect, not `resp.hovered()`: the ✕ below is clickable and
    // drawn over this hover-only row, and egui un-hovers the row the moment
    // the pointer reaches it — which hid the ✕, re-hovered the row, showed
    // the ✕ again: a frame-rate strobe that could swallow the click.
    let row_hovered = ui.rect_contains_pointer(rect);
    let t = ui.ctx().animate_bool_with_time(resp.id, row_hovered, HOVER_T);
    let painter = ui.painter();
    if t > 0.0 {
        painter.rect_filled(rect, CornerRadius::same(6), OV_HOVER.gamma_multiply(t));
    }
    let row_id = resp.id;
    let name = middle_ellipsize(host, 36);
    if name != host {
        resp.on_hover_text(host);
    }
    let ng = painter.layout_no_wrap(name, FontId::monospace(12.0), TEXT_SECONDARY);
    let nx = rect.min.x + 22.0;
    painter.galley(
        Pos2::new(nx, rect.center().y - ng.size().y / 2.0),
        ng.clone(),
        TEXT_SECONDARY,
    );
    let (chip, chip_col) = if installs {
        ("installs", ACCENT)
    } else {
        ("never", TEXT_MUTED)
    };
    painter.text(
        Pos2::new(nx + ng.size().x + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        chip,
        FontId::proportional(11.0),
        chip_col,
    );
    // Hover-reveal ✕ (sidebar-row grammar): forget = ask again next use.
    let mut forget = false;
    if row_hovered {
        let xr = Rect::from_center_size(
            Pos2::new(rect.max.x - 18.0, rect.center().y),
            Vec2::splat(18.0),
        );
        let xresp = ui
            .interact(xr, row_id.with("forget"), Sense::click())
            .on_hover_text("Forget \u{2014} ask again on next use")
            .on_hover_cursor(CursorIcon::PointingHand);
        // Fades in with the row fill (it used to pop in at full strength on
        // the first hovered frame), then warms to DANGER over a danger wash.
        let xt = ui
            .ctx()
            .animate_bool_with_time(xresp.id, xresp.hovered(), HOVER_T);
        if xt > 0.0 {
            painter.rect_filled(xr, CornerRadius::same(4), danger_wash(xt));
        }
        let col = lerp_col(TEXT_MUTED, DANGER, xt).gamma_multiply(t);
        draw_icon(
            painter,
            Rect::from_center_size(xr.center(), Vec2::splat(12.0)),
            Icon::Close,
            col,
        );
        forget = xresp.clicked();
    }
    forget
}

/// Ghost text button that arms into a danger confirm (G8: two-click with the
/// armed state VISIBLE — the relabeled button IS the state).
///
/// `rest_label` is the unarmed label: the button keeps ITS width while
/// armed, so the shorter armed label never shrinks the target out from
/// under the pointer between the two clicks.
fn danger_ghost_button(ui: &mut egui::Ui, label: &str, rest_label: &str, armed: bool) -> egui::Response {
    let font = FontId::proportional(13.0);
    let label_w = |s: &str| {
        ui.painter()
            .layout_no_wrap(s.to_string(), font.clone(), TEXT_MUTED)
            .size()
            .x
    };
    // 10px a side, placed flush at the row edge: the label lands on the
    // page's 10px text column (it sat 6px right of every row label above),
    // and the hover wash spans like a row's hover fill does.
    let w = label_w(label).max(label_w(rest_label)) + 20.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, BtnSize::Compact.height()), Sense::click());
    let t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), HOVER_T);
    let painter = ui.painter();
    let wash = armed_wash(armed, t);
    if wash > 0.0 {
        painter.rect_filled(rect, CornerRadius::same(6), danger_wash(wash));
    }
    let col = if armed {
        lerp_col(DANGER, DANGER_HOVER, t)
    } else {
        lerp_col(TEXT_MUTED, DANGER_HOVER, t)
    };
    painter.text(
        Pos2::new(rect.min.x + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        col,
    );
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Danger-wash strength for a two-click confirm: an ARMED button keeps a
/// visible wash at rest (the armed state must not depend on the pointer
/// staying put), hover takes it to full.
fn armed_wash(armed: bool, hover_t: f32) -> f32 {
    if armed {
        hover_t.max(0.45)
    } else {
        hover_t
    }
}

/// Small right-sized ghost button (row controls): label-sized, quiet hover
/// fill, 24px tall — the dialog-footer ghost shrunk to row scale.
///
/// A DANGER-colored button (an armed two-click confirm: "Click again to
/// restore", lifecycle's "Click again to delete everything") keeps the
/// danger grammar — a red wash even at rest (the armed state reads without
/// the pointer on it), DANGER_HOVER text on hover — instead of washing out
/// toward TEXT like a neutral row button.
pub(super) fn row_ghost_button(ui: &mut egui::Ui, label: &str, color: Color32) -> egui::Response {
    // S3: the Compact Secondary with a toned label (a DANGER tone is the
    // armed two-click form: a red wash even at rest).
    btn_tone(ui, BtnSize::Compact, label, color)
}

/// `row_ghost_button`'s disabled twin: same footprint, no hover fill, no
/// click — a visible control whose verb can't run right now (never a
/// live-looking button that does nothing).
fn row_ghost_button_disabled(ui: &mut egui::Ui, label: &str) -> egui::Response {
    btn_enabled(ui, BtnKind::Secondary, BtnSize::Compact, label, false)
}

/// Size of a stepper's ± buttons, inside its SURFACE_2 container pill.
const STEP_BTN: f32 = 20.0;
/// The font-size stepper's value slot (fixed: "9px" → "10px" must not shift
/// the minus button under the pointer mid-click-run).
const STEP_VALUE_W: f32 = 40.0;
/// The whole stepper: two buttons + value, inset like the segmented control.
const STEPPER_W: f32 = 2.0 * STEP_BTN + STEP_VALUE_W + 2.0 * SEG_INSET;

/// Row-scale stepper button (font size ±): a CONTROL_HOVER fill on hover
/// (it sits in a SURFACE_2 pill inside a hovered SURFACE_4 row, so the step
/// must clear both). Disabled: TEXT_FAINT glyph, no fill, no click.
fn stepper_button(ui: &mut egui::Ui, icon: Icon, enabled: bool) -> egui::Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(STEP_BTN), sense);
    let t = ui
        .ctx()
        .animate_bool_with_time(resp.id, enabled && resp.hovered(), HOVER_T);
    let painter = ui.painter();
    if t > 0.0 {
        painter.rect_filled(rect, CornerRadius::same(4), CONTROL_HOVER.gamma_multiply(t));
    }
    let col = if enabled {
        lerp_col(TEXT_SECONDARY, TEXT, t)
    } else {
        TEXT_FAINT
    };
    draw_icon(painter, rect.shrink(5.0), icon, col);
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Whether a scroll view hides content (above, below) — half a point of
/// slack so float drift at either end never shows a phantom cue.
pub(super) fn scroll_overflow(offset_y: f32, view_h: f32, content_h: f32) -> (bool, bool) {
    (offset_y > 0.5, offset_y + view_h < content_h - 0.5)
}

/// Height of the overflow cue at a scroll view's clipped edge.
const SCROLL_FADE_H: f32 = 18.0;

/// Overflow cue for the settings scroll view: the card's own fill
/// (SURFACE_3, the modal window_fill) fading in over the edge that hides
/// more rows. A background shift, never a rule (seamless doctrine) — the
/// dialog shows well under half its sections at once, and a cut-off row
/// with nothing below it read as the end of the page. Fades with HOVER_T as
/// an edge starts or stops hiding content.
fn paint_scroll_fades(ui: &egui::Ui, view: Rect, above: bool, below: bool) {
    paint_scroll_fades_on(ui, "tc-set-scroll-fade", view, SURFACE_3, above, below);
}

/// `paint_scroll_fades` over any background (`bg`: the surface the list
/// sits on — a dialog well, a card): S4, a scroll list never ends on a
/// half-cut row without a soft edge.
pub(super) fn paint_scroll_fades_on(ui: &egui::Ui, salt: &str, view: Rect, bg: Color32, above: bool, below: bool) {
    let ctx = ui.ctx();
    let id = ui.id().with(salt);
    let ta = ctx.animate_bool_with_time(id.with("above"), above, HOVER_T);
    let tb = ctx.animate_bool_with_time(id.with("below"), below, HOVER_T);
    let painter = ui.painter();
    let fade = |top: f32, opaque_top: bool, t: f32| {
        if t <= 0.0 {
            return;
        }
        let r = Rect::from_min_size(Pos2::new(view.min.x, top), Vec2::new(view.width(), SCROLL_FADE_H));
        let solid = bg.gamma_multiply(t);
        let (ct, cb) = if opaque_top {
            (solid, Color32::TRANSPARENT)
        } else {
            (Color32::TRANSPARENT, solid)
        };
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(r.left_top(), ct);
        mesh.colored_vertex(r.right_top(), ct);
        mesh.colored_vertex(r.left_bottom(), cb);
        mesh.colored_vertex(r.right_bottom(), cb);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(1, 3, 2);
        painter.add(mesh);
    };
    fade(view.min.y, true, ta);
    fade(view.max.y - SCROLL_FADE_H, false, tb);
}

/// Read-only About row: label column left (TEXT_SECONDARY 12px), value
/// right-aligned via the closure (first-added = rightmost).
fn about_row(ui: &mut egui::Ui, label: &str, value: impl FnOnce(&mut egui::Ui)) {
    let avail = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(avail, 26.0), Sense::hover());
    ui.painter().text(
        Pos2::new(rect.min.x + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        TEXT_SECONDARY,
    );
    let vrect = Rect::from_min_max(
        Pos2::new(rect.min.x + 130.0, rect.min.y),
        Pos2::new(rect.max.x - 10.0, rect.max.y),
    );
    let mut vui = ui.new_child(
        UiBuilder::new()
            .max_rect(vrect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    value(&mut vui);
}

// ─────────────────────────── the page ───────────────────────────

impl App {
    /// Open the settings dialog: mutual exclusion with every other floating
    /// surface (G9); no-op while a confirm modal is up.
    pub(super) fn open_settings(&mut self) {
        if self.modal.is_some() {
            return;
        }
        self.launcher = None;
        self.history = None;
        self.blocks_panel = None;
        self.settings = Some(SettingsState::gather());
    }

    /// The settings overlay dialog (G1): centered egui::Modal over the
    /// terminal, 560px, internal scroll. Runs immediately before
    /// `show_modal` in `ui()`; `show_modal` early-returns while this is open.
    pub(super) fn show_settings(&mut self, ctx: &egui::Context) {
        let Some(mut st) = self.settings.take() else {
            // Closed: keep the fade reset so the next open animates.
            ctx.animate_bool_with_time(Id::new("tc-settings-fade"), false, 0.0);
            return;
        };
        // Disarm expired two-click confirms before painting.
        if st.reset_armed.is_some_and(|t| t.elapsed() >= ARM_WINDOW) {
            st.reset_armed = None;
        }
        if st.restore_armed.is_some_and(|(_, t)| t.elapsed() >= ARM_WINDOW) {
            st.restore_armed = None;
        }
        let mut keep = true;
        let pane_h = self
            .central_rect
            .map(|r| r.height())
            .unwrap_or_else(|| ctx.content_rect().height());
        let scroll_h = settings_scroll_h(ctx.content_rect().height(), pane_h);
        // The dialogs' card radius (window_corner_radius, 12): egui's
        // default Modal frame is Frame::popup's 6, so Settings was the one
        // squarer card. The 6px margin stays — the rows carry their own
        // 10px text inset.
        let style = ctx.global_style();
        let frame = egui::Frame::popup(&style).corner_radius(style.visuals.window_corner_radius);
        // The one modal scrim, fading with the card; the one centring axis
        // (the content pane, like every overlay — it centred on the window,
        // ~110px off the launcher/welcome axis).
        let t = ctx.animate_bool_with_time(Id::new("tc-settings-fade"), true, 0.12);
        let outer_w = SETTINGS_W + frame.inner_margin.sum().x;
        let modal = overlay_modal(ctx, Id::new("tc-settings"), self.central_rect, outer_w, t);
        let mr = modal.frame(frame).show(ctx, |ui| {
            ui.multiply_opacity(t);
            if t < 1.0 {
                ui.ctx().request_repaint();
            }
            ui.set_width(SETTINGS_W);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                ui.label(RichText::new("Settings").font(semibold(15.0)).color(TEXT));
                // Mouse-first: a visible close control (Esc/click-outside
                // also close).
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // The ✕ glyph (8px inside its 28px target) lands on the
                    // rows' 10px right edge, not 8px.
                    ui.add_space(2.0);
                    if icon_button(ui, Icon::Close, false)
                        .on_hover_text("Close")
                        .clicked()
                    {
                        keep = false;
                    }
                });
            });
            ui.add_space(2.0);
            let out = settings_scroll(scroll_h).show(ui, |ui| {
                self.settings_appearance(ui);
                self.settings_terminal(ui);
                self.settings_consent(ui, &mut st);
                self.settings_updates(ui, &mut st);
                self.settings_about(ui, &mut st);
                ui.add_space(12.0);
            });
            let (above, below) =
                scroll_overflow(out.state.offset.y, out.inner_rect.height(), out.content_size.y);
            paint_scroll_fades(ui, out.inner_rect, above, below);
        });
        if mr.should_close() {
            keep = false;
        }
        if keep {
            // Two-click confirms disarm on their own clock — keep frames
            // coming while one is armed.
            if st.reset_armed.is_some() || st.restore_armed.is_some() {
                ctx.request_repaint_after(Duration::from_millis(200));
            }
            self.settings = Some(st);
        } else {
            ctx.animate_bool_with_time(Id::new("tc-settings-fade"), false, 0.0);
            self.refocus_composer();
        }
    }

    fn settings_appearance(&mut self, ui: &mut egui::Ui) {
        section_header(ui, "Appearance", FIRST_SECTION_GAP);

        // Font size: the footer stepper's twin — same single entry point
        // (App::font_step: clamp 8–28, debounced save, perf tracking).
        let size = self.prefs.font_size;
        let mut delta = 0.0f32;
        setting_row(
            ui,
            "Font size",
            Some("Ctrl + scroll wheel zooms too."),
            STEPPER_W,
            |ui| {
                // One SURFACE_2 container pill, like the segmented
                // controls: every row's control now ends on ONE right
                // edge (bare ± glyphs left this row's edge ~6px ragged).
                let (pill, _) = ui.allocate_exact_size(Vec2::new(STEPPER_W, 24.0), Sense::hover());
                ui.painter().rect_filled(pill, CornerRadius::same(6), SURFACE_2);
                let mut pui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(pill.shrink(SEG_INSET))
                        .layout(Layout::left_to_right(Align::Center)),
                );
                pui.spacing_mut().item_spacing.x = 0.0;
                if stepper_button(&mut pui, Icon::Minus, size > FONT_MIN)
                    .on_hover_text("Smaller")
                    .clicked()
                {
                    delta = -1.0;
                }
                let (vr, _) = pui.allocate_exact_size(Vec2::new(STEP_VALUE_W, STEP_BTN), Sense::hover());
                pui.painter().text(
                    vr.center(),
                    Align2::CENTER_CENTER,
                    format!("{}px", size as i32),
                    FontId::proportional(12.0),
                    TEXT,
                );
                if stepper_button(&mut pui, Icon::Plus, size < FONT_MAX)
                    .on_hover_text("Larger")
                    .clicked()
                {
                    delta = 1.0;
                }
                delta != 0.0
            },
        );
        if delta != 0.0 {
            self.font_step(delta);
        }

        // Sidebar row density (the footer toggle's canonical twin).
        let sel = usize::from(self.prefs.compact);
        let mut pick = None;
        const DENSITY: [&str; 2] = ["Comfortable", "Compact"];
        let w = segmented_width(ui, &DENSITY);
        setting_row(ui, "Sidebar rows", None, w, |ui| {
            pick = segmented(ui, "tc-set-density", &DENSITY, sel);
            pick.is_some()
        });
        if let Some(i) = pick {
            self.prefs.compact = i == 1;
            self.save_prefs();
        }
    }

    fn settings_terminal(&mut self, ui: &mut egui::Ui) {
        section_header(ui, "Terminal", SECTION_GAP);

        // Scrollback: preset chips (G6). A hand-edited non-preset value
        // renders as its own selected chip — the UI never lies. It rides
        // the one row template now (control on the row's right edge, ONE
        // help paragraph under the label) — it was the one row whose
        // control sat left under its label, with two split help lines.
        let current = self.prefs.scrollback_lines;
        let mut labels: Vec<String> = SCROLLBACK_PRESETS
            .iter()
            .map(|(_, l)| (*l).to_string())
            .collect();
        let sel = match preset_index(current) {
            Some(i) => i,
            None => {
                labels.push(current.to_string());
                labels.len() - 1
            }
        };
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let mut pick = None;
        // Honesty (inv. 4): scrollback applies at backend construction only —
        // never reconstruct live terminals from here.
        setting_row(
            ui,
            "Scrollback",
            Some(SCROLLBACK_HELP),
            segmented_width(ui, &refs),
            |ui| {
                pick = segmented(ui, "tc-set-scrollback", &refs, sel);
                pick.is_some()
            },
        );
        if let Some(i) = pick {
            if let Some((lines, _)) = SCROLLBACK_PRESETS.get(i) {
                self.prefs.scrollback_lines = *lines;
                self.save_prefs();
            }
        }

        // Copy on select (canonical entry; the grid context-menu row stays).
        if let Some(v) = toggle_row(
            ui,
            "Copy on select",
            Some("Selecting text copies it immediately."),
            self.prefs.copy_on_select,
        ) {
            self.prefs.copy_on_select = v;
            self.save_prefs();
        }

        // The way back from ConfirmPaste's "Don't warn again".
        if let Some(v) = toggle_row(
            ui,
            "Confirm risky pastes",
            Some("Warn before multi-line pastes into shells that run each line on arrival."),
            self.prefs.paste_warn,
        ) {
            self.prefs.paste_warn = v;
            self.save_prefs();
        }

        // v0.1.2: the WSL welcome banner. Fresh WSL terminals print the
        // distro's motd every time (never consuming its once-a-day stamp);
        // restored terminals never show it. Applies at create time.
        if let Some(v) = toggle_row(
            ui,
            "Show welcome message on new terminals",
            Some("New WSL terminals print the distro's welcome message. Restored terminals never do."),
            self.prefs.wsl_welcome_banner,
        ) {
            self.prefs.wsl_welcome_banner = v;
            self.save_prefs();
        }
    }

    fn settings_consent(&mut self, ui: &mut egui::Ui, st: &mut SettingsState) {
        section_header(ui, "Permissions & consent", SECTION_GAP);

        // Inverted row (states the protective behavior): the way back from
        // the ssh-drop dialog's "Never show this again".
        if let Some(v) = toggle_row(
            ui,
            "Confirm SSH file uploads",
            Some("Ask before copying dropped files to a remote host."),
            !self.prefs.ssh_drop_skip_consent,
        ) {
            self.prefs.ssh_drop_skip_consent = !v;
            self.save_prefs();
        }

        // Claude session tracker on SSH hosts (tri-state + per-host list).
        let sel = tri_index(self.prefs.claude_hook_all);
        let mut pick = None;
        setting_row(
            ui,
            "Claude session tracker on SSH hosts",
            Some("Installs a small hook on the remote host so Claude Code sessions restore exactly."),
            segmented_width(ui, &["Ask", "Always", "Never"]),
            |ui| {
                pick = segmented(ui, "tc-set-claude-all", &["Ask", "Always", "Never"], sel);
                pick.is_some()
            },
        );
        if let Some(i) = pick {
            let v = tri_value(i);
            self.prefs.claude_hook_all = v;
            // Claude's dismissed keys ARE hosts.
            reopen_after_policy_change(v, &self.prefs.claude_hook_hosts, &mut self.claude_hook_dismissed, "");
            self.claude_consent_settled.clear();
            self.save_prefs();
        }
        // Per-host verdicts (kept visible under any segment: recorded
        // verdicts keep priority over the *_all answer — documented
        // semantics, not a bug).
        let mut forget: Option<String> = None;
        for (host, yes) in &self.prefs.claude_hook_hosts {
            if host_row(ui, host, *yes) {
                forget = Some(host.clone());
            }
        }
        if let Some(host) = forget {
            forget_verdict(
                &mut self.prefs.claude_hook_hosts,
                &mut self.claude_hook_dismissed,
                &mut self.claude_hook_done,
                &host,
                &host,
            );
            // inv. 5: re-asking must work THIS run — the per-terminal
            // settled cache would otherwise skip the scan until the next
            // snapshot.
            self.claude_consent_settled.clear();
            self.save_prefs();
        }

        // Codex session tracking, local lanes (this PC & WSL). The row
        // governs both fields its label names.
        let sel = tri_index(self.prefs.codex_hook_local);
        let mut pick = None;
        setting_row(
            ui,
            "Codex session tracking (this PC & WSL)",
            Some("Records Codex session ids so sessions restore exactly across close and reboot."),
            segmented_width(ui, &["Ask", "On", "Off"]),
            |ui| {
                pick = segmented(ui, "tc-set-codex-local", &["Ask", "On", "Off"], sel);
                pick.is_some()
            },
        );
        if let Some(i) = pick {
            let v = tri_value(i);
            self.prefs.codex_hook_local = v;
            self.prefs.codex_hook_wsl = v;
            if v.is_none() {
                // Flipping to Ask: clear the local runtime lanes so the
                // question re-asks this run.
                self.codex_hook_dismissed.retain(|k| !k.starts_with("local:"));
                self.codex_hook_done.retain(|k| !k.starts_with("local:"));
                self.codex_consent_settled.clear();
            }
            self.save_prefs();
        }
        // Per-WSL-distro verdicts (inv. 5: the page is the way back from
        // every recorded answer, the per-distro ones included).
        let mut forget: Option<String> = None;
        for (distro, yes) in &self.prefs.codex_hook_wsl_distros {
            if host_row(ui, &format!("WSL {distro}"), *yes) {
                forget = Some(distro.clone());
            }
        }
        if let Some(distro) = forget {
            let lane_key = format!("local:wsl:{distro}");
            forget_verdict(
                &mut self.prefs.codex_hook_wsl_distros,
                &mut self.codex_hook_dismissed,
                &mut self.codex_hook_done,
                &distro,
                &lane_key,
            );
            self.codex_consent_settled.clear();
            self.save_prefs();
        }

        // Codex tracker on SSH hosts — identical grammar to claude's.
        let sel = tri_index(self.prefs.codex_hook_all);
        let mut pick = None;
        setting_row(
            ui,
            "Codex session tracker on SSH hosts",
            Some("Installs a small hook on the remote host so Codex sessions restore exactly."),
            segmented_width(ui, &["Ask", "Always", "Never"]),
            |ui| {
                pick = segmented(ui, "tc-set-codex-all", &["Ask", "Always", "Never"], sel);
                pick.is_some()
            },
        );
        if let Some(i) = pick {
            let v = tri_value(i);
            self.prefs.codex_hook_all = v;
            // Codex keys its ssh lanes "ssh:<host>"; local lanes are kept.
            reopen_after_policy_change(v, &self.prefs.codex_hook_hosts, &mut self.codex_hook_dismissed, "ssh:");
            self.codex_consent_settled.clear();
            self.save_prefs();
        }
        let mut forget: Option<String> = None;
        for (host, yes) in &self.prefs.codex_hook_hosts {
            if host_row(ui, host, *yes) {
                forget = Some(host.clone());
            }
        }
        if let Some(host) = forget {
            let lane_key = format!("ssh:{host}");
            forget_verdict(
                &mut self.prefs.codex_hook_hosts,
                &mut self.codex_hook_dismissed,
                &mut self.codex_hook_done,
                &host,
                &lane_key,
            );
            self.codex_consent_settled.clear();
            self.save_prefs();
        }

        // Reset all consent choices — G8 two-click inline confirm (armed
        // state is the relabeled button itself; disarms after 3s untouched).
        ui.add_space(6.0);
        let armed = st.reset_armed.is_some();
        const RESET_REST: &str = "Reset all consent choices";
        let label = if armed { "Click again to reset" } else { RESET_REST };
        ui.horizontal(|ui| {
            if danger_ghost_button(ui, label, RESET_REST, armed).clicked() {
                if armed {
                    st.reset_armed = None;
                    reset_all_consents(
                        &mut self.prefs,
                        &mut self.claude_hook_dismissed,
                        &mut self.claude_hook_done,
                        &mut self.codex_hook_dismissed,
                        &mut self.codex_hook_done,
                    );
                    self.claude_consent_settled.clear();
                    self.codex_consent_settled.clear();
                    self.save_prefs();
                } else {
                    st.reset_armed = Some(Instant::now());
                }
            }
        });
    }

    fn settings_updates(&mut self, ui: &mut egui::Ui, st: &mut SettingsState) {
        section_header(ui, "Updates", SECTION_GAP);

        // Version + status + Check now. The stub provider reports
        // Unsupported — the status line says so quietly, never an error.
        let state = self.updates.state();
        let status = update_status_text(&state);
        let sub_col = match &status {
            Some((_, false)) => TEXT_SECONDARY,
            _ => TEXT_MUTED,
        };
        let mut check = false;
        setting_row_tinted(
            ui,
            &format!("Pulse v{}", env!("CARGO_PKG_VERSION")),
            status.as_ref().map(|(s, _)| s.as_str()),
            sub_col,
            96.0,
            |ui| {
                if check_now_enabled(&state) {
                    check = row_ghost_button(ui, "Check now", TEXT_SECONDARY).clicked();
                } else {
                    row_ghost_button_disabled(ui, "Check now");
                }
                false
            },
        );
        if check {
            self.updates.check_now();
        }

        if let Some(v) = toggle_row(
            ui,
            "Check for updates automatically",
            Some("Quietly, on start and every few hours while running."),
            self.prefs.update_auto_check,
        ) {
            self.prefs.update_auto_check = v;
            self.save_prefs();
        }
        if let Some(v) = toggle_row(
            ui,
            "Download updates in the background",
            Some("Updates apply only when you choose to restart."),
            self.prefs.update_auto_download,
        ) {
            self.prefs.update_auto_download = v;
            self.save_prefs();
        }
        if let Some(v) = toggle_row(
            ui,
            "Back up layout before updating",
            Some("Saves terminals, layout and preferences to the backups folder first."),
            self.prefs.update_backup_default,
        ) {
            self.prefs.update_backup_default = v;
            self.save_prefs();
        }

        // Skip-this-version: shown while a skip is recorded (with the way
        // back), or while an update is available to skip. Otherwise the row
        // is absent — quiet.
        if let Some(skipped) = self.prefs.update_skip_version.clone() {
            let mut clear = false;
            setting_row(
                ui,
                &format!("Skipping v{skipped}"),
                Some("This version won't be offered; a newer one will."),
                72.0,
                |ui| {
                    clear = row_ghost_button(ui, "Clear", TEXT_SECONDARY).clicked();
                    clear
                },
            );
            if clear {
                self.prefs.update_skip_version = None;
                self.save_prefs();
            }
        } else if let UpdateUiState::Available { version } | UpdateUiState::Ready { version } =
            &state
        {
            let version = version.clone();
            let mut skip = false;
            setting_row(ui, "Skip this version", None, 110.0, |ui| {
                skip = row_ghost_button(ui, &format!("Skip v{version}"), TEXT_SECONDARY)
                    .clicked();
                skip
            });
            if skip {
                self.prefs.update_skip_version = Some(version);
                self.save_prefs();
            }
        }

        // Backups list (Axis 6): read from the real backups\ dir at open.
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            ui.label(RichText::new("Backups").size(12.0).color(TEXT_SECONDARY));
        });
        ui.add_space(4.0);
        if st.backups.is_empty() {
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                ui.label(
                    RichText::new(
                        "No backups yet \u{2014} one is saved before each update.",
                    )
                    .size(11.0)
                    .color(TEXT_MUTED),
                );
            });
        }
        let mut restore: Option<usize> = None;
        let mut arm: Option<usize> = None;
        for (i, b) in st.backups.iter().enumerate() {
            let avail = ui.available_width();
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(avail, 28.0), Sense::hover());
            // Pointer-in-rect (as setting_row): the row keeps its fill while
            // the pointer is on its Restore button.
            let t = ui
                .ctx()
                .animate_bool_with_time(resp.id, ui.rect_contains_pointer(rect), HOVER_T);
            let painter = ui.painter();
            if t > 0.0 {
                painter.rect_filled(rect, CornerRadius::same(6), SURFACE_4.gamma_multiply(t));
            }
            let x = rect.min.x + 10.0;
            // The text lane stops short of the button lane: an unrecognized
            // (user-made) dir name is middle-ellipsized, full name on hover,
            // and clipped as a backstop — it never paints under "Restore".
            let lane = Rect::from_min_max(rect.min, Pos2::new(rect.max.x - 180.0, rect.max.y));
            let painter = painter.with_clip_rect(lane);
            let shown = if b.ts.is_empty() {
                middle_ellipsize(&b.label, 44)
            } else {
                b.ts.clone()
            };
            if b.ts.is_empty() && shown != b.label {
                resp.on_hover_text(&b.label);
            }
            let g = painter.layout_no_wrap(shown, FontId::monospace(12.0), TEXT);
            painter.galley(Pos2::new(x, rect.center().y - g.size().y / 2.0), g.clone(), TEXT);
            if !b.ts.is_empty() {
                painter.text(
                    Pos2::new(x + g.size().x + 10.0, rect.center().y),
                    Align2::LEFT_CENTER,
                    &b.label,
                    FontId::proportional(11.0),
                    TEXT_MUTED,
                );
            }
            let armed = st.restore_armed.is_some_and(|(ai, _)| ai == i);
            let brect = Rect::from_min_max(
                Pos2::new(rect.max.x - 170.0, rect.min.y),
                Pos2::new(rect.max.x - 10.0, rect.max.y),
            );
            let mut bui = ui.new_child(
                UiBuilder::new()
                    .max_rect(brect)
                    .layout(Layout::right_to_left(Align::Center)),
            );
            let blabel = if armed {
                "Click again to restore"
            } else {
                "Restore layout\u{2026}"
            };
            let bcol = if armed { DANGER } else { TEXT_SECONDARY };
            if row_ghost_button(&mut bui, blabel, bcol).clicked() {
                if armed {
                    restore = Some(i);
                } else {
                    arm = Some(i);
                }
            }
        }
        if let Some(i) = arm {
            st.restore_armed = Some((i, Instant::now()));
        }
        if let Some(i) = restore {
            st.restore_armed = None;
            let dir = st.backups[i].dir.clone();
            // R11-E: started off the paint thread; `pump_updates` says
            // the outcome (`restore_outcome`).
            if let Err(e) = self.updates.restore_backup(&dir) {
                self.restore_outcome(Err(e));
            }
        }
    }

    /// R11-E: a finished restore, said (and on success the restored gui.json
    /// reloaded).
    pub(super) fn restore_outcome(&mut self, res: Result<(), String>) {
        let toast = match res {
            Ok(()) => {
                // #34: the restored gui.json is the truth now — reload it
                // so the in-memory prefs (and this open dialog) match;
                // the daemon respawns from the restored state.json via
                // the reconnect loop.
                self.prefs = load_prefs(&prefs_path());
                toast::Toast {
                    kind: toast::ToastKind::Success,
                    title: "Layout restored".into(),
                    detail: vec!["terminals reload from the backup".into()],
                    ttl: Some(Duration::from_secs(6)),
                    action: None,
                }
            }
            Err(e) => toast::Toast {
                kind: toast::ToastKind::Error,
                title: "Couldn't restore this backup".into(),
                detail: vec![e],
                ttl: Some(Duration::from_secs(6)),
                action: None,
            },
        };
        self.toasts.push(toast);
    }

    fn settings_about(&mut self, ui: &mut egui::Ui, st: &mut SettingsState) {
        section_header(ui, "About", SECTION_GAP);

        about_row(ui, "Version", |ui| {
            ui.label(
                RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                    .size(12.0)
                    .color(TEXT),
            );
        });

        // Daemon status — read per frame (flips live across a restart).
        let connected = self.ipc.as_ref().is_some_and(|c| c.is_connected());
        about_row(ui, "Background service", |ui| {
            ui.label(
                RichText::new(if connected { "Connected" } else { "Unreachable" })
                    .size(12.0)
                    .color(TEXT),
            );
            let (r, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
            ui.painter()
                .circle_filled(r.center(), 4.0, if connected { SUCCESS } else { DANGER });
        });

        about_row(ui, "Starts with Windows", |ui| {
            let (text, col) = match st.autostart {
                AutostartUi::SandboxNa => ("Dev sandbox \u{2014} n/a", TEXT_MUTED),
                AutostartUi::Status(AutostartStatus::Registered) => ("Registered", TEXT_MUTED),
                AutostartUi::Status(AutostartStatus::NotRegistered) => {
                    ("Not registered", ATTENTION)
                }
                AutostartUi::Status(AutostartStatus::PointsElsewhere) => {
                    ("Points at another copy", ATTENTION)
                }
            };
            ui.label(RichText::new(text).size(12.0).color(col));
        });

        let data_dir = crate::state::data_dir();
        let mut open_dir = false;
        about_row(ui, "Data folder", |ui| {
            open_dir = row_ghost_button(ui, "Open", TEXT_SECONDARY).clicked();
            ui.add_space(4.0);
            // The path is supporting detail (the Open button is the verb):
            // TEXT_SECONDARY, full path on hover when ellipsized.
            let full = data_dir.display().to_string();
            let shown = middle_ellipsize(&full, 42);
            let truncated = shown != full;
            let resp = ui.label(
                RichText::new(shown)
                    .font(FontId::monospace(11.0))
                    .color(TEXT_SECONDARY),
            );
            if truncated {
                resp.on_hover_text(full);
            }
        });
        if open_dir {
            self.open_support_path(&data_dir, "data folder");
        }

        let mut open_gui_log = false;
        let mut open_daemon_log = false;
        about_row(ui, "Logs", |ui| {
            open_daemon_log = row_ghost_button(ui, "Service log", TEXT_SECONDARY).clicked();
            ui.add_space(2.0);
            open_gui_log = row_ghost_button(ui, "GUI log", TEXT_SECONDARY).clicked();
        });
        if open_gui_log {
            self.open_support_path(&crate::state::gui_log_path(), "GUI log");
        }
        if open_daemon_log {
            self.open_support_path(&crate::state::daemon_log_path(), "daemon log");
        }
    }

    /// Open a support path in the OS handler; a missing path gets the
    /// central.rs stale-dir treatment (error toast) instead of a dead click.
    fn open_support_path(&mut self, path: &Path, what: &str) {
        let fail = if !path.exists() {
            Some(format!("No {what} yet: {}", path.display()))
        } else {
            open::that_detached(path)
                .err()
                .map(|e| format!("Could not open {}: {e}", path.display()))
        };
        if let Some(title) = fail {
            self.toasts.push(toast::Toast {
                kind: toast::ToastKind::Error,
                title,
                detail: Vec::new(),
                ttl: Some(Duration::from_secs(6)),
                action: None,
            });
        }
    }
}

// ─────────────────────────── tests ───────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::theme::contrast_ratio;

    /// An OFF toggle reads as a control (WCAG 1.4.11, 3:1 for component
    /// boundaries) on the dialog card, its knob reads on its track, and the
    /// hovered row's SURFACE_4 never swallows the track. The old SURFACE_2
    /// track was ~1.2:1 — an off toggle read as a lone dot.
    #[test]
    fn off_toggle_reads_on_the_card() {
        let r = contrast_ratio(TOGGLE_OFF, SURFACE_3);
        assert!(r >= 3.0, "off track on the card: {r:.2}:1");
        let r = contrast_ratio(TOGGLE_OFF_KNOB, TOGGLE_OFF);
        assert!(r >= 3.0, "off knob on its track: {r:.2}:1");
        let r = contrast_ratio(TOGGLE_OFF, SURFACE_4);
        assert!(r >= 2.0, "off track on a hovered row: {r:.2}:1");
    }

    /// The selected segment stands apart: an accent-tinted pill (not the
    /// grey SURFACE_4 step judges could barely see) with an AA label, while
    /// the unselected labels still read AA on the container.
    #[test]
    fn selected_segment_is_distinct_and_legible() {
        assert_ne!(SEG_SELECTED, SURFACE_4);
        assert!(SEG_SELECTED.b() > SEG_SELECTED.r() + 30, "accent-tinted, not grey");
        assert!(contrast_ratio(SEG_SELECTED, SURFACE_2) >= 1.5, "pill vs container");
        assert!(contrast_ratio(TEXT, SEG_SELECTED) >= 4.5, "selected label");
        assert!(contrast_ratio(TEXT_MUTED, SURFACE_2) >= 4.5, "unselected label");
    }

    /// Settings opens to its real height inside the centred modal: on a
    /// 1440x900 window the scroll view is the full budget (~620px), not the
    /// ~350px the modal's anchor squeezed it to — the page read as four
    /// controls with everything else hidden.
    #[test]
    fn settings_scroll_view_fills_its_budget() {
        let win = Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0));
        let pane = Rect::from_min_max(Pos2::new(240.0, 36.0), Pos2::new(1440.0, 900.0));
        let h = settings_scroll_h(win.height(), pane.height());
        assert!(h > 560.0 && h + SETTINGS_CHROME_H < pane.height(), "{h}");
        let ctx = egui::Context::default();
        let mut view = Rect::NOTHING;
        for i in 0..4 {
            let raw = egui::RawInput { screen_rect: Some(win), time: Some(f64::from(i) * 0.25), ..Default::default() };
            let _ = ctx.run_ui(raw, |ui| {
                overlay_modal(ui.ctx(), Id::new("t-settings"), Some(pane), SETTINGS_W, 1.0).show(ui.ctx(), |ui| {
                    ui.set_width(SETTINGS_W);
                    ui.add_space(40.0); // the title row
                    let out = settings_scroll(h).show(ui, |ui| {
                        ui.allocate_space(Vec2::new(SETTINGS_W, 2000.0)); // 20+ rows
                    });
                    view = out.inner_rect;
                });
            });
        }
        assert!((view.height() - h).abs() < 1.0, "scroll view {} vs budget {h}", view.height());
        // A short window still fits the card whole.
        let small = settings_scroll_h(500.0, 464.0);
        assert!(small + SETTINGS_CHROME_H + 32.0 <= 500.0 && small >= 160.0, "{small}");
    }

    /// Flipping a global tracker policy away from Never re-opens the hosts
    /// that old Never silenced this run — but never a host with its own
    /// recorded "never", nor codex's local lanes; flipping TO Never
    /// re-opens nothing.
    #[test]
    fn policy_flip_reopens_only_inherited_dismissals() {
        let mut per_host = std::collections::BTreeMap::new();
        per_host.insert("vault".to_string(), false);
        let fresh = || -> HashSet<String> { ["devbox".into(), "vault".into()].into() };
        for new in [None, Some(true)] {
            let mut d = fresh();
            assert!(reopen_after_policy_change(new, &per_host, &mut d, ""));
            assert_eq!(d, ["vault".to_string()].into(), "{new:?}");
        }
        let mut d = fresh();
        assert!(!reopen_after_policy_change(Some(false), &per_host, &mut d, ""));
        assert_eq!(d, fresh());
        // Codex: "ssh:" keys are hosts, local lanes untouched.
        let mut d: HashSet<String> =
            ["ssh:devbox".into(), "ssh:vault".into(), "local:windows".into()].into();
        reopen_after_policy_change(None, &per_host, &mut d, "ssh:");
        assert_eq!(d, ["ssh:vault".to_string(), "local:windows".to_string()].into());
    }

    /// Section headers are the app's micro-label: uppercased, never the
    /// sentence-case 12px label that read like one more setting.
    #[test]
    fn section_header_is_an_uppercase_micro_label() {
        let ctx = egui::Context::default();
        let out = ctx.run_ui(egui::RawInput::default(), |ui| section_header(ui, "Appearance", SECTION_GAP));
        let texts: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["APPEARANCE".to_string()]);
    }

    /// §8.1: tri-state mapping round-trips over all three states.
    #[test]
    fn tri_state_round_trip() {
        for v in [None, Some(true), Some(false)] {
            assert_eq!(tri_value(tri_index(v)), v);
        }
        assert_eq!(tri_index(None), 0);
        assert_eq!(tri_index(Some(true)), 1);
        assert_eq!(tri_index(Some(false)), 2);
        // Out-of-range indices degrade to Ask (defensive).
        assert_eq!(tri_value(7), None);
    }

    /// §8.2: preset table — each preset maps to its index; the serde default
    /// (10k) is a preset; non-presets (incl. the sub-clamp 200 hand-edit)
    /// render as their own chip.
    #[test]
    fn scrollback_preset_index_table() {
        for (i, (v, _)) in SCROLLBACK_PRESETS.iter().enumerate() {
            assert_eq!(preset_index(*v), Some(i));
        }
        assert_eq!(preset_index(10_000), Some(2), "serde default is a preset");
        assert_eq!(preset_index(100_000), Some(5), "clamp ceiling is a preset");
        assert_eq!(preset_index(12_345), None);
        assert_eq!(preset_index(200), None, "clamp floor renders literal");
        assert_eq!(preset_index(0), None);
    }

    /// §8.3: autostart classification against main.rs::install()'s exact
    /// write format (`"\"{exe}\" --daemon"`, quoted path + ` --daemon`).
    #[test]
    fn autostart_status_table() {
        let exe = Path::new(r"C:\Users\z\AppData\Local\Pulse\bin\pulse.exe");
        let written = format!("\"{}\" --daemon", exe.display());
        assert_eq!(autostart_status(Some(&written), exe), AutostartStatus::Registered);
        // Case variance (Windows paths are case-insensitive).
        assert_eq!(
            autostart_status(Some(&written.to_uppercase()), exe),
            AutostartStatus::Registered
        );
        // Unquoted-but-correct also registers (defensive tolerance).
        let bare = format!("{} --daemon", exe.display());
        assert_eq!(autostart_status(Some(&bare), exe), AutostartStatus::Registered);
        // Missing value ⇒ NotRegistered.
        assert_eq!(autostart_status(None, exe), AutostartStatus::NotRegistered);
        assert_eq!(autostart_status(Some(""), exe), AutostartStatus::NotRegistered);
        // Different path ⇒ PointsElsewhere.
        assert_eq!(
            autostart_status(Some("\"D:\\old\\pulse.exe\" --daemon"), exe),
            AutostartStatus::PointsElsewhere
        );
        // Right exe, missing --daemon ⇒ not a working registration.
        assert_eq!(
            autostart_status(Some(&format!("\"{}\"", exe.display())), exe),
            AutostartStatus::PointsElsewhere
        );
    }

    /// §8.4: reset restores consent defaults + clears all four runtime sets;
    /// unrelated prefs untouched.
    #[test]
    fn reset_all_consents_post_state() {
        let mut p = Prefs {
            font_size: 17.0,
            compact: true,
            scrollback_lines: 50_000,
            copy_on_select: true,
            paste_warn: false,
            ssh_drop_skip_consent: true,
            claude_hook_all: Some(true),
            codex_hook_local: Some(false),
            codex_hook_wsl: Some(true),
            codex_hook_all: Some(false),
            update_auto_check: false,
            update_skip_version: Some("9.9.9".into()),
            ..Prefs::default()
        };
        p.claude_hook_hosts.insert("devbox".into(), true);
        p.codex_hook_wsl_distros.insert("Ubuntu".into(), false);
        p.codex_hook_hosts.insert("devbox".into(), false);
        let mut cd: HashSet<String> = ["devbox".into()].into();
        let mut cdo: HashSet<String> = ["devbox".into()].into();
        let mut xd: HashSet<String> = ["ssh:devbox".into(), "local:windows".into()].into();
        let mut xdo: HashSet<String> = ["local:wsl:Ubuntu".into()].into();
        reset_all_consents(&mut p, &mut cd, &mut cdo, &mut xd, &mut xdo);
        // Consent defaults restored.
        assert!(p.paste_warn && !p.ssh_drop_skip_consent);
        assert!(p.claude_hook_hosts.is_empty() && p.claude_hook_all.is_none());
        assert!(p.codex_hook_local.is_none() && p.codex_hook_wsl.is_none());
        assert!(p.codex_hook_wsl_distros.is_empty());
        assert!(p.codex_hook_hosts.is_empty() && p.codex_hook_all.is_none());
        // Runtime sets emptied (re-asks work this run).
        assert!(cd.is_empty() && cdo.is_empty() && xd.is_empty() && xdo.is_empty());
        // Unrelated prefs untouched.
        assert_eq!(p.font_size, 17.0);
        assert!(p.compact && p.copy_on_select);
        assert_eq!(p.scrollback_lines, 50_000);
        assert!(!p.update_auto_check, "update prefs are not consent state");
        assert_eq!(p.update_skip_version.as_deref(), Some("9.9.9"));
    }

    /// §8.5: forget-host removes the verdict + both runtime marks; an absent
    /// host is a no-op; other entries survive.
    #[test]
    fn forget_verdict_table() {
        let mut map: std::collections::BTreeMap<String, bool> =
            [("devbox".to_string(), true), ("other".to_string(), false)]
                .into_iter()
                .collect();
        let mut dismissed: HashSet<String> = ["ssh:devbox".into(), "ssh:other".into()].into();
        let mut done: HashSet<String> = ["ssh:devbox".into()].into();
        forget_verdict(&mut map, &mut dismissed, &mut done, "devbox", "ssh:devbox");
        assert!(!map.contains_key("devbox"));
        assert!(map.contains_key("other"), "other verdicts survive");
        assert!(!dismissed.contains("ssh:devbox"));
        assert!(dismissed.contains("ssh:other"));
        assert!(done.is_empty());
        // Absent host: no-op, no panic.
        forget_verdict(&mut map, &mut dismissed, &mut done, "ghost", "ssh:ghost");
        assert_eq!(map.len(), 1);
    }

    /// Backup dir-name parsing (update-plan Axis 6 layout) + list ordering.
    #[test]
    fn backup_name_parse_table() {
        assert_eq!(
            parse_backup_name("pre-update-v0.1.0-to-v0.2.0-20260706-142530"),
            Some(("v0.1.0 \u{2192} v0.2.0".into(), "2026-07-06 14:25".into()))
        );
        assert_eq!(
            parse_backup_name("manual-20261231-235959"),
            Some(("manual".into(), "2026-12-31 23:59".into()))
        );
        // Malformed shapes refuse instead of guessing.
        assert_eq!(parse_backup_name("pre-update-v0.1.0-20260706-142530"), None);
        assert_eq!(parse_backup_name("pre-update-v-to-v2-20260706-142530"), None);
        assert_eq!(parse_backup_name("manual-2026-07-06"), None);
        assert_eq!(parse_backup_name("manual-2026070a-142530"), None);
        assert_eq!(parse_backup_name("random-junk"), None);
        assert_eq!(parse_backup_name(""), None);
        // Multi-byte UTF-8 straddling the timestamp boundary must list raw
        // (None), not panic the paint thread (é spans the len-15 split).
        assert_eq!(parse_backup_name("pre-update-v1-to-vx\u{e9}0260706-142530"), None);
        assert_eq!(parse_backup_name("manual-2026070\u{e9}-142530"), None);
    }

    /// list_backups: newest first, unknown names trail, missing dir = empty.
    #[test]
    fn list_backups_orders_newest_first() {
        let dir = std::env::temp_dir().join(format!("tc-backups-test-{}", uuid::Uuid::new_v4()));
        assert!(list_backups(&dir).is_empty(), "missing dir is a quiet empty");
        std::fs::create_dir_all(dir.join("pre-update-v0.1.0-to-v0.1.1-20260101-090000")).unwrap();
        std::fs::create_dir_all(dir.join("manual-20260615-120000")).unwrap();
        std::fs::create_dir_all(dir.join("strange-dir")).unwrap();
        std::fs::write(dir.join("stray-file.txt"), b"x").unwrap(); // files ignored
        let got = list_backups(&dir);
        let labels: Vec<&str> = got.iter().map(|b| b.label.as_str()).collect();
        assert_eq!(labels, ["manual", "v0.1.0 \u{2192} v0.1.1", "strange-dir"]);
        assert_eq!(got[0].ts, "2026-06-15 12:00");
        assert!(got[2].ts.is_empty(), "unknown dirs list raw, no invented time");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Updates status line covers every provider state (and the stub is
    /// quiet, never an error).
    #[test]
    fn update_status_text_table() {
        let (s, muted) = update_status_text(&UpdateUiState::Unsupported).unwrap();
        assert!(s.contains("aren't available"), "stub copy is quiet: {s}");
        assert!(muted);
        assert_eq!(update_status_text(&UpdateUiState::Idle), None);
        assert!(update_status_text(&UpdateUiState::Checking).is_some());
        assert!(update_status_text(&UpdateUiState::UpToDate).is_some());
        let (s, _) = update_status_text(&UpdateUiState::Available { version: "0.2.0".into() })
            .unwrap();
        assert!(s.contains("v0.2.0"));
        let (s, _) =
            update_status_text(&UpdateUiState::Downloading { percent: 43 }).unwrap();
        assert!(s.contains("43%"));
        let (s, _) =
            update_status_text(&UpdateUiState::Ready { version: "0.2.0".into() }).unwrap();
        assert!(s.contains("restart"));
        // #34 additions: manual-check failure is muted honesty, never scary;
        // Applying echoes its stage text.
        let (s, muted) = update_status_text(&UpdateUiState::CheckFailed).unwrap();
        assert!(s.contains("Couldn't reach"), "manual-failure copy: {s}");
        assert!(muted);
        let (s, _) =
            update_status_text(&UpdateUiState::Applying { stage: "Backing up\u{2026}".into() })
                .unwrap();
        assert_eq!(s, "Backing up\u{2026}");
    }

    /// "Check now" is live only when a check could actually start: never a
    /// live-looking dead click.
    #[test]
    fn check_now_enabled_table() {
        assert!(!check_now_enabled(&UpdateUiState::Unsupported));
        assert!(!check_now_enabled(&UpdateUiState::Checking));
        assert!(!check_now_enabled(&UpdateUiState::Downloading { percent: 10 }));
        assert!(!check_now_enabled(&UpdateUiState::Applying { stage: "x".into() }));
        assert!(check_now_enabled(&UpdateUiState::Idle));
        assert!(check_now_enabled(&UpdateUiState::UpToDate));
        assert!(check_now_enabled(&UpdateUiState::CheckFailed), "a failed check can be retried");
        assert!(check_now_enabled(&UpdateUiState::Available { version: "0.2.0".into() }));
        assert!(check_now_enabled(&UpdateUiState::Ready { version: "0.2.0".into() }));
    }

    /// Toggle rows: the switch's own flip wins, a row click flips the
    /// stored value, and one click never flips twice.
    #[test]
    fn toggle_row_result_table() {
        // Switch clicked (it already flipped `on`): report its value.
        assert_eq!(toggle_row_result(false, true, true, false), Some(true));
        assert_eq!(toggle_row_result(true, false, true, false), Some(false));
        // Row clicked elsewhere: flip the stored value.
        assert_eq!(toggle_row_result(false, false, false, true), Some(true));
        assert_eq!(toggle_row_result(true, true, false, true), Some(false));
        // Both reported in one frame (never expected, egui gives the click
        // to the top widget): the switch's single flip stands, no double.
        assert_eq!(toggle_row_result(false, true, true, true), Some(true));
        // Nothing clicked.
        assert_eq!(toggle_row_result(true, true, false, false), None);
    }

    /// An armed two-click confirm keeps a visible wash with the pointer
    /// gone; hover still takes it to full; unarmed rests clean.
    #[test]
    fn armed_wash_table() {
        assert!(armed_wash(true, 0.0) > 0.3, "armed reads at rest");
        assert_eq!(armed_wash(true, 1.0), 1.0);
        assert_eq!(armed_wash(false, 0.0), 0.0);
        assert_eq!(armed_wash(false, 0.5), 0.5);
    }

    /// The overflow cue shows only on an edge that actually hides rows.
    #[test]
    fn scroll_overflow_table() {
        assert_eq!(scroll_overflow(0.0, 400.0, 1100.0), (false, true), "top of a long page");
        assert_eq!(scroll_overflow(300.0, 400.0, 1100.0), (true, true), "middle");
        assert_eq!(scroll_overflow(700.0, 400.0, 1100.0), (true, false), "bottom");
        assert_eq!(scroll_overflow(0.0, 400.0, 400.0), (false, false), "fits");
        // Float drift at the very ends never shows a phantom cue.
        assert!(!scroll_overflow(0.2, 400.0, 1100.0).0);
        assert!(!scroll_overflow(699.8, 400.0, 1100.0).1);
    }

    /// Segments sit INSIDE the container with a ring on every side (the
    /// selected pill can never touch the container's edge and merge into a
    /// hovered row), laid edge to edge at their widths.
    #[test]
    fn segment_rects_inset_and_contiguous() {
        let container = Rect::from_min_size(Pos2::new(100.0, 50.0), Vec2::new(4.0 + 30.0 + 50.0, 24.0));
        let segs = segment_rects(container, &[30.0, 50.0]);
        assert_eq!(segs.len(), 2);
        let inner = container.shrink(SEG_INSET);
        assert_eq!(segs[0].min, inner.min);
        assert_eq!(segs[1].max, inner.max, "segments fill the inner track exactly");
        assert_eq!(segs[0].max.x, segs[1].min.x, "no gap, no overlap");
        for s in &segs {
            assert!(s.min.y > container.min.y && s.max.y < container.max.y);
        }
        assert!(segs[0].min.x > container.min.x && segs[1].max.x < container.max.x);
    }

    /// The stub provider: Unsupported, check is a no-op, restore refuses
    /// with a message (the UI shows it as an info toast, not an error), and
    /// every #34 default verb stays inert.
    #[test]
    fn stub_provider_behavior() {
        let mut p = StubUpdateProvider;
        assert_eq!(p.state(), UpdateUiState::Unsupported);
        p.check_now();
        assert_eq!(p.state(), UpdateUiState::Unsupported);
        assert!(p.restore_backup(Path::new(r"C:\nope")).is_err());
        assert!(!p.applying());
        assert!(p.release_notes_url().is_none());
        p.begin_apply(true);
        p.sync_prefs(true, true, Some("0.2.0"));
        assert!(p.take_messages().is_empty());
        assert!(!p.take_clear_skip());
    }
}
