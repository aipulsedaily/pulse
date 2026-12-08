//! DEV-ONLY screenshot staging for `scripts/polish-shots.ps1`.
//!
//! The polish rig photographs a sandboxed Pulse window parked off every
//! monitor and never touches the user's mouse or keyboard, so states that
//! only a click or a chord reaches (Settings, a dialog, Ctrl-R, the history popup, a
//! composer draft...) are staged here instead: `PULSE_SHOT_STAGE=<spec>` is
//! read ONCE at startup and applied once after the first snapshot. (The
//! launcher, the dashboard and the rail peek already have their TC_DIAG_*
//! knobs; the rig uses those, so older builds can be shot too.)
//!
//! INERT unless BOTH `PULSE_SHOT_STAGE` and `TC_DATA_DIR` are set (non-empty):
//! a user's real install (no `TC_DATA_DIR`) can never be staged, whatever its
//! environment says (`gate`, unit-tested below).
//!
//! Spec grammar: `<stage>[,select=<name>][,ppp=<f>][,size=<w>x<h>][,native=<f>][,park=<x>:<y>][,rezoom=<f>[:<f>...]]`
//! - `select` selects the terminal with that exact name first;
//! - `ppp` forces egui's pixels-per-point (the rig's `-Scale`: 1.0 is a
//!   true 100% render, 1.5 is 150%, whatever the monitor's own scale) by
//!   setting the zoom factor to `ppp / native ppp`;
//! - `size` is the window's size in egui points AT that ppp, applied when
//!   the window is created (`native` = the scale the OS creates it at, which
//!   the rig reads from the system; a resize of a window parked off every
//!   monitor never reaches the renderer, so the size must be right at birth);
//! - `park` opens the window at that outer position (desktop pixels),
//!   inactive and without a taskbar button, off the user's monitors;
//! - `rezoom` re-scales a LIVE, warmed-up window to each listed ppp in turn
//!   (one step per `REZOOM_HOLD`) before the stage applies: the grid of the
//!   shown terminal changes under existing output, as on a DPI change or a
//!   window resize (the PTY-resize repaint is then on screen).
//!
//! Staged, the window also counts as focused (`raw_input`): the caret,
//! the composer's arm and the PTY-resize gate behave as in a focused window
//! the rig never has to activate. Once the stage has applied and settled,
//! `<data dir>\shot-ready.txt` tells the rig to shoot.
//!
//! Capture: PrintWindow returns black for a window parked off every monitor
//! (DWM never composes it), so the window photographs ITSELF. The rig writes
//! `<data dir>\shot-request.txt` holding a file stem; the hook asks egui for
//! a screenshot of the frame it renders (`ViewportCommand::Screenshot`, the
//! exact framebuffer, physical pixels) and writes `<data dir>\<stem>.bmp`.

use super::*;

/// The window-level knobs that must land before the window exists.
pub(super) fn viewport(vb: egui::ViewportBuilder) -> egui::ViewportBuilder {
    let Some(spec) = from_env() else { return vb };
    // Never activated, no taskbar button: nothing of it reaches the desktop.
    let mut vb = vb.with_active(false).with_taskbar(false);
    if let Some((x, y)) = spec.park {
        vb = vb.with_position([x, y]);
    }
    if let Some((w, h)) = spec.size {
        // Created at the OS scale `native`: these logical points come out
        // as exactly `size x ppp` physical pixels. The narrow shots go below
        // the app's own minimum, which only guards a hand-dragged edge.
        let k = spec.ppp.unwrap_or(spec.native) / spec.native;
        vb = vb.with_inner_size([w * k, h * k]).with_min_inner_size([200.0, 200.0]);
    }
    vb
}

/// Staged only (eframe's `raw_input_hook`): the window always counts as
/// focused, and a requested screenshot that arrived is written out.
pub(super) fn raw_input(sh: &mut ShotStage, raw: &mut egui::RawInput) {
    raw.focused = true;
    raw.events.retain(|e| match e {
        egui::Event::WindowFocused(false) => false,
        egui::Event::Screenshot { image, .. } => {
            if let Some(stem) = sh.capture.take() {
                write_bmp(&crate::state::data_dir().join(format!("{stem}.bmp")), image);
            }
            false
        }
        _ => true,
    });
}

/// A 32-bit top-down BMP (no image crate needed; the rig converts it).
/// Written to a temp name and renamed, so the rig never reads half a file.
fn write_bmp(path: &std::path::Path, img: &egui::ColorImage) {
    let [w, h] = img.size;
    let data_len = w * h * 4;
    let mut buf = Vec::with_capacity(54 + data_len);
    buf.extend_from_slice(b"BM");
    buf.extend_from_slice(&((54 + data_len) as u32).to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&54u32.to_le_bytes());
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&(w as i32).to_le_bytes());
    buf.extend_from_slice(&(-(h as i32)).to_le_bytes()); // top-down
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&32u16.to_le_bytes());
    buf.extend_from_slice(&[0u8; 24]); // BI_RGB, sizes, resolution, palette
    for p in &img.pixels {
        let [r, g, b, _] = p.to_array();
        buf.extend_from_slice(&[b, g, r, 255]);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, &buf).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// A request stem the rig may name: plain file-name characters only, so a
/// request can never write outside the data dir.
fn valid_stem(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '@' | '.'))
        && !s.contains("..")
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Stage {
    Rest,
    Draft,
    Long,
    Multiline,
    Search,
    Ghost,
    Complete,
    Settings,
    Confirm,
    ConfirmFolder,
    Toasts,
    History,
    Find,
    Blocks,
    Welcome,
}

impl Stage {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "rest" => Self::Rest,
            "draft" => Self::Draft,
            "long" => Self::Long,
            "multiline" => Self::Multiline,
            "search" => Self::Search,
            "ghost" => Self::Ghost,
            "complete" => Self::Complete,
            "settings" => Self::Settings,
            "confirm" => Self::Confirm,
            "confirm-folder" => Self::ConfirmFolder,
            "toasts" => Self::Toasts,
            "history" => Self::History,
            "find" => Self::Find,
            "blocks" => Self::Blocks,
            "welcome" => Self::Welcome,
            _ => return None,
        })
    }

    /// The stage drives the selected terminal's composer.
    fn needs_composer(self) -> bool {
        matches!(
            self,
            Self::Draft | Self::Long | Self::Multiline | Self::Search | Self::Ghost | Self::Complete
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Spec {
    pub stage: Stage,
    pub select: Option<String>,
    pub ppp: Option<f32>,
    pub size: Option<(f32, f32)>,
    pub native: f32,
    pub park: Option<(f32, f32)>,
    pub rezoom: Vec<f32>,
}

/// The whole gate: a spec only when BOTH variables are set and non-empty
/// and the spec parses. Anything else (one variable missing, an unknown
/// stage, a malformed option) leaves the app untouched.
pub(super) fn gate(stage: Option<&std::ffi::OsStr>, data_dir: Option<&std::ffi::OsStr>) -> Option<Spec> {
    if data_dir.is_none_or(|d| d.is_empty()) {
        return None;
    }
    parse(stage?.to_str()?)
}

pub(super) fn from_env() -> Option<Spec> {
    gate(
        std::env::var_os("PULSE_SHOT_STAGE").as_deref(),
        std::env::var_os("TC_DATA_DIR").as_deref(),
    )
}

fn parse(spec: &str) -> Option<Spec> {
    let mut parts = spec.split(',');
    let stage = Stage::parse(parts.next()?.trim())?;
    let mut out = Spec { stage, select: None, ppp: None, size: None, native: 1.0, park: None, rezoom: Vec::new() };
    let scale = |v: &str| v.parse::<f32>().ok().filter(|z| (0.5..=4.0).contains(z));
    for p in parts {
        let (k, v) = p.split_once('=')?;
        match k.trim() {
            "select" => out.select = Some(v.to_string()),
            "ppp" => out.ppp = Some(scale(v)?),
            "native" => out.native = scale(v)?,
            "size" => {
                let (w, h) = v.split_once('x')?;
                let (w, h) = (w.parse::<f32>().ok()?, h.parse::<f32>().ok()?);
                if !(200.0..=8000.0).contains(&w) || !(200.0..=8000.0).contains(&h) {
                    return None;
                }
                out.size = Some((w, h));
            }
            "rezoom" => {
                for z in v.split(':') {
                    out.rezoom.push(scale(z)?);
                }
            }
            "park" => {
                let (x, y) = v.split_once(':')?;
                out.park = Some((x.parse().ok()?, y.parse().ok()?));
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Frames the applied stage is left to settle (fades, the dialog's
/// fade-in, the toast glide) before the ready marker is written.
const SETTLE_FRAMES: u32 = 45;
/// Give up (and say so in the marker) if the stage can't apply by then.
const APPLY_DEADLINE: Duration = Duration::from_secs(20);
/// The longest the selected terminal is waited for (see the warm-up).
const WARM_MAX: Duration = Duration::from_secs(8);
/// How long each `rezoom` step is held (the grid commit's 500ms stability
/// wait, the PTY resize and ConPTY's repaint all land well inside it).
const REZOOM_HOLD: Duration = Duration::from_millis(2500);

pub(super) struct ShotStage {
    spec: Spec,
    styled: bool,
    selected: bool,
    applied: bool,
    settle: u32,
    done: bool,
    t0: Instant,
    /// The stem of the screenshot in flight (requested, not yet written).
    capture: Option<String>,
    t_sel: Option<Instant>,
    warm: bool,
    /// The last `rezoom` step taken (None = none yet).
    t_zoom: Option<Instant>,
}

impl ShotStage {
    pub(super) fn from_env() -> Option<Self> {
        from_env().map(|spec| Self {
            spec,
            styled: false,
            selected: false,
            applied: false,
            settle: 0,
            done: false,
            t0: Instant::now(),
            capture: None,
            t_sel: None,
            warm: false,
            t_zoom: None,
        })
    }
}

const DRAFT: &str = "docker compose -f deploy/prod.yml up -d --build $env:SERVICE  # prod-bot-1";
const LONG: &str = "kubectl --context prod-bot-1 --namespace build-box rollout restart deployment/api-gateway deployment/worker-queue deployment/scheduler --timeout=300s && kubectl rollout status deployment/api-gateway --watch";
const MULTILINE: &str = "$hosts = 'prod-bot-1', 'prod-bot-2'\nforeach ($h in $hosts) {\n    Invoke-Command -ComputerName $h { Restart-Service worker -Force }\n}";
const SEARCH_QUERY: &str = "scripts";

impl App {
    /// One frame of staging (top of `ui()`); a no-op once the shot is ready.
    /// True = skip this frame's UI: the forced scale has not landed yet. A
    /// frame laid out at the monitor's own scale would commit (and attach
    /// every PTY at) a transient grid, and ConPTY's repaint on the way back
    /// duplicates rows in the scrollback and strands the block anchors.
    pub(super) fn shot_stage_frame(&mut self, ctx: &egui::Context) -> bool {
        let Some(mut sh) = self.shot.take() else { return false };
        if let Some(ppp) = sh.spec.ppp {
            if (ctx.pixels_per_point() - ppp).abs() > 0.001 {
                if !sh.styled {
                    sh.styled = true;
                    let native = ctx.native_pixels_per_point().unwrap_or(sh.spec.native);
                    ctx.set_zoom_factor(ppp / native);
                    ctx.all_styles_mut(|s| s.visuals.text_cursor.blink = false);
                }
                ctx.request_repaint();
                let give_up = sh.t0.elapsed() > Duration::from_secs(5);
                self.shot = Some(sh);
                return !give_up;
            }
        }
        if !sh.done {
            self.shot_stage_step(ctx, &mut sh);
            ctx.request_repaint_after(Duration::from_millis(16));
        } else {
            // Ready: serve the rig's screenshot requests.
            if sh.capture.is_none() {
                let req = crate::state::data_dir().join("shot-request.txt");
                if let Ok(stem) = std::fs::read_to_string(&req) {
                    let _ = std::fs::remove_file(&req);
                    let stem = stem.trim().to_string();
                    if valid_stem(&stem) {
                        sh.capture = Some(stem);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
                    }
                }
            }
            ctx.request_repaint_after(Duration::from_millis(if sh.capture.is_some() { 16 } else { 100 }));
        }
        self.shot = Some(sh);
        false
    }

    fn shot_stage_step(&mut self, ctx: &egui::Context, sh: &mut ShotStage) {
        if !sh.styled {
            sh.styled = true;
            // A blinking caret would make the shot a coin toss.
            ctx.all_styles_mut(|s| s.visuals.text_cursor.blink = false);
        }
        if sh.applied {
            sh.settle += 1;
            if sh.settle >= SETTLE_FRAMES {
                sh.done = true;
                shot_ready(sh.spec.stage, "ok");
            }
            return;
        }
        if sh.t0.elapsed() > APPLY_DEADLINE {
            sh.done = true;
            shot_ready(sh.spec.stage, "timeout");
            return;
        }
        if !self.first_snapshot_applied {
            return;
        }
        if !sh.selected {
            if let Some(name) = sh.spec.select.as_deref() {
                let Some(id) = self.state.terminals.iter().find(|t| t.name == name).map(|t| t.id) else {
                    return;
                };
                if self.selected != Some(id) {
                    self.select_terminal(id);
                }
            }
            sh.selected = true;
            sh.t_sel = Some(Instant::now());
            return;
        }
        // Warm-up: the selected terminal has replayed, its blocks (covers,
        // exit chips) have landed and its composer armed at the prompt — or
        // WARM_MAX passed (a busy, dead or blockless terminal never will).
        if !sh.warm {
            let warm = self.selected.is_none_or(|id| {
                self.terms.contains_key(&id)
                    && self.blocks.get(&id).is_some_and(|b| !b.recs.is_empty())
                    && self
                        .composers
                        .get(&id)
                        .is_some_and(|c| c.mode == composer::ComposerMode::Compose)
            });
            if !warm && sh.t_sel.is_some_and(|t| t.elapsed() < WARM_MAX) {
                return;
            }
            sh.warm = true;
        }
        if !sh.spec.rezoom.is_empty() {
            if sh.t_zoom.is_some_and(|t| t.elapsed() < REZOOM_HOLD) {
                return;
            }
            self.shot_dump("before rezoom step");
            let ppp = sh.spec.rezoom.remove(0);
            let native = ctx.native_pixels_per_point().unwrap_or(sh.spec.native);
            ctx.set_zoom_factor(ppp / native);
            // The forced-scale gate in `shot_stage_frame` now holds the new
            // ppp (it skips frames until a scale lands, never fights it).
            sh.spec.ppp = Some(ppp);
            sh.t_zoom = Some(Instant::now());
            sh.t0 = Instant::now();
            return;
        }
        if sh.t_zoom.is_some_and(|t| t.elapsed() < REZOOM_HOLD) {
            return;
        }
        if sh.t_zoom.take().is_some() {
            self.shot_dump("after the last rezoom step");
        }
        sh.applied = self.shot_stage_apply(ctx, sh.spec.stage);
    }

    /// `rezoom` diagnostics: the selected terminal's grid, block anchors,
    /// covers and composer mode, into the sandbox gui.log.
    fn shot_dump(&self, tag: &str) {
        use alacritty_terminal::grid::Dimensions;
        use alacritty_terminal::index::{Column, Line};
        let Some(id) = self.selected else { return };
        let Some(b) = self.terms.get(&id) else { return };
        let grid = b.term.grid();
        let row = |l: i32| -> String {
            if l < -(grid.history_size() as i32) || l >= grid.screen_lines() as i32 {
                return "<out of grid>".into();
            }
            let r = &grid[Line(l)];
            (0..grid.columns()).map(|c| r[Column(c)].c).collect::<String>().trim_end().to_string()
        };
        let mode = self.composers.get(&id).map(|c| format!("{:?}", c.mode));
        log::info!(
            "[shot-dump] {tag}: grid {}x{} hist {} cur {:?} composer {mode:?}",
            b.size.cols,
            b.size.rows,
            grid.history_size(),
            grid.cursor.point
        );
        if let Some(bf) = &b.block_feed {
            log::info!(
                "[shot-dump]   feed stale={} prompt_end={:?} anchors={} covers={}",
                bf.stale,
                bf.prompt_end,
                bf.anchors.len(),
                bf.covers.len()
            );
            for a in &bf.anchors {
                log::info!("[shot-dump]   anchor {} line {} end {:?}: {:?}", a.start_off, a.line, a.end_line, row(a.line));
            }
            for c in &bf.covers {
                log::info!("[shot-dump]   cover line {} col {} cmd {:?}: {:?}", c.line, c.col, c.cmd, row(c.line));
            }
        }
    }

    /// Apply the stage; false = not possible yet (retried next frame).
    fn shot_stage_apply(&mut self, ctx: &egui::Context, stage: Stage) -> bool {
        let sel = self.selected;
        if stage.needs_composer() {
            let Some(id) = sel else { return false };
            // The composer exists once the card has shown, and its editor
            // once it armed at the prompt.
            let armed = self
                .composers
                .get(&id)
                .is_some_and(|c| c.mode == composer::ComposerMode::Compose);
            if !armed || !self.terms.contains_key(&id) {
                return false;
            }
            let cwd = self
                .terms
                .get(&id)
                .and_then(|b| b.feed_cwd().map(str::to_owned))
                .or_else(|| self.state.terminal(id).map(|t| t.display_cwd()));
            let recs: Vec<String> = self
                .blocks
                .get(&id)
                .map(|b| b.recs.iter().map(|r| r.cmd.clone()).collect())
                .unwrap_or_default();
            let Some(st) = self.composers.get_mut(&id) else { return false };
            st.draft.clear();
            match stage {
                Stage::Draft => st.insert_at_caret(ctx, id, DRAFT),
                Stage::Long => st.insert_at_caret(ctx, id, LONG),
                Stage::Multiline => st.insert_at_caret(ctx, id, MULTILINE),
                Stage::Search => {
                    st.search_begin();
                    st.draft = SEARCH_QUERY.to_string();
                }
                Stage::Ghost => {
                    let Some(typed) = ghost_prefix(&recs) else { return false };
                    st.insert_at_caret(ctx, id, &typed);
                }
                Stage::Complete => {
                    // `cd` + the first two letters of a folder in the cwd,
                    // then one real Tab.
                    let Some(dir) = cwd.as_deref().and_then(first_subdir) else {
                        return false;
                    };
                    let typed = format!("cd {}", dir.chars().take(2).collect::<String>());
                    st.insert_at_caret(ctx, id, &typed);
                    if st.tab_press(cwd.as_deref(), typed.len(), 1, None).is_some() {
                        let done = std::mem::take(&mut st.draft);
                        st.insert_at_caret(ctx, id, &done);
                    }
                }
                _ => {}
            }
            st.want_focus = true;
            return true;
        }
        match stage {
            Stage::Rest => {}
            Stage::Settings => self.open_settings(),
            Stage::Confirm => {
                let Some(id) = sel else { return false };
                self.modal = Some(Modal::ConfirmDeleteTerminal(id));
            }
            Stage::ConfirmFolder => {
                // The folder with the most members: the longest list.
                let Some(fid) = self
                    .state
                    .folders
                    .iter()
                    .max_by_key(|f| self.state.terminals.iter().filter(|t| t.folder == Some(f.id)).count())
                    .map(|f| f.id)
                else {
                    return false;
                };
                self.modal = Some(Modal::ConfirmSleepFolder(fid));
            }
            Stage::Toasts => {
                let host = "prod-bot-1";
                self.toasts.push(toast::Toast {
                    kind: toast::ToastKind::Progress,
                    title: format!("Uploading release.zip to {host}\u{2026}"),
                    detail: vec!["release.zip \u{2014} 48 MB".into()],
                    ttl: None,
                    action: None,
                });
                self.toasts.push(toast::Toast {
                    kind: toast::ToastKind::Error,
                    title: "2 of 5 won't upload".into(),
                    detail: vec![
                        "deploy\\secrets.env \u{2014} permission denied".into(),
                        "logs\\ \u{2014} folders can't be uploaded yet".into(),
                    ],
                    ttl: None,
                    action: None,
                });
                self.toasts.push(toast::Toast {
                    kind: toast::ToastKind::Success,
                    title: "Uploaded 3 files to build-box".into(),
                    detail: Vec::new(),
                    ttl: None,
                    action: None,
                });
            }
            Stage::History => {
                let Some(id) = sel else { return false };
                self.search = None;
                self.blocks_panel = None;
                self.launcher = None;
                self.history = Some(HistoryPopup::new());
                ctx.memory_mut(|m| m.request_focus(Id::new(("history_query", id))));
            }
            Stage::Find => {
                let Some(id) = sel else { return false };
                self.open_search();
                if let Some(s) = self.search.as_mut() {
                    s.query = "error".into();
                }
                self.recompute_search(id);
            }
            Stage::Blocks => {
                self.history = None;
                self.launcher = None;
                self.blocks_panel = Some(BlocksPanel::new());
            }
            Stage::Welcome => self.welcome_card = true,
            _ => {}
        }
        true
    }
}

/// What to type so the history ghost suggests the rest of the longest
/// one-line command this terminal ran: at least a third of it, and long
/// enough that no LATER command shares the prefix (the ghost follows the
/// most recent match).
fn ghost_prefix(recs: &[String]) -> Option<String> {
    let (i, cmd) = recs
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.contains('\n') && c.chars().count() >= 12)
        .max_by_key(|(i, c)| (c.len(), *i))?;
    let chars: Vec<char> = cmd.chars().collect();
    (chars.len() / 3..chars.len()).find_map(|n| {
        let typed: String = chars[..n.max(1)].iter().collect();
        (!recs[i + 1..].iter().any(|r| r.starts_with(&typed))).then_some(typed)
    })
}

/// The first sub-folder of `cwd` (sorted, hidden ones skipped).
fn first_subdir(cwd: &str) -> Option<String> {
    let mut dirs: Vec<String> = std::fs::read_dir(cwd)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.') && n.chars().count() >= 3)
        .collect();
    dirs.sort();
    dirs.into_iter().next()
}

/// Tell the rig the stage is on screen (or gave up).
fn shot_ready(stage: Stage, verdict: &str) {
    let _ = std::fs::write(
        crate::state::data_dir().join("shot-ready.txt"),
        format!("{stage:?} {verdict}\n"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn the_hook_is_inert_without_both_env_vars() {
        let stage = Some(OsStr::new("settings"));
        let dir = Some(OsStr::new(r"C:\sandbox"));
        let empty = Some(OsStr::new(""));
        assert_eq!(gate(None, None), None);
        assert_eq!(gate(stage, None), None, "no TC_DATA_DIR: a real install is never staged");
        assert_eq!(gate(stage, empty), None, "an empty TC_DATA_DIR is no sandbox");
        assert_eq!(gate(None, dir), None, "no PULSE_SHOT_STAGE: a sandbox runs untouched");
        assert_eq!(gate(empty, dir), None);
        assert_eq!(gate(stage, dir).map(|s| s.stage), Some(Stage::Settings));
    }

    #[test]
    fn a_malformed_spec_is_inert() {
        let dir = Some(OsStr::new(r"C:\sandbox"));
        for bad in ["nonsense", "settings,ppp=abc", "settings,ppp=40", "rest,park=1", "rest,size=10x10", "rest,size=900", "rest,color=red", "draft,select"] {
            assert_eq!(gate(Some(OsStr::new(bad)), dir), None, "{bad}");
        }
    }

    #[test]
    fn the_ghost_prefix_outlives_later_commands() {
        let recs: Vec<String> = [r"Get-ChildItem", r".\scripts\build.ps1 -Release", r".\scripts\test.ps1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // The later test.ps1 shares `.\scripts\`: typing must go past it.
        assert_eq!(ghost_prefix(&recs).as_deref(), Some(r".\scripts\b"));
        assert_eq!(ghost_prefix(&["ls".to_string()]), None);
    }

    #[test]
    fn a_capture_request_names_a_plain_file_only() {
        assert!(valid_stem("composer-draft@1.5x"));
        for bad in ["", "..\\x", "a/b", "c:\\x", "a..b", "x y"] {
            assert!(!valid_stem(bad), "{bad}");
        }
    }

    #[test]
    fn the_bmp_is_top_down_bgra() {
        let dir = crate::state::test_isolated_data_dir();
        let path = dir.join("shot-stage-test.bmp");
        let img = egui::ColorImage::new([2, 1], vec![egui::Color32::from_rgb(1, 2, 3), egui::Color32::from_rgb(4, 5, 6)]);
        write_bmp(&path, &img);
        let b = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(&b[..2], b"BM");
        assert_eq!(b.len(), 54 + 8);
        assert_eq!(i32::from_le_bytes(b[22..26].try_into().unwrap()), -1);
        assert_eq!(&b[54..62], &[3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn the_spec_carries_select_scale_size_and_park() {
        let s = parse("draft,select=build-box,ppp=1.5,size=1280x820,native=1.25,park=-3000:-2000").unwrap();
        assert_eq!(s.stage, Stage::Draft);
        assert_eq!(s.select.as_deref(), Some("build-box"));
        assert_eq!(s.ppp, Some(1.5));
        assert_eq!(s.size, Some((1280.0, 820.0)));
        assert_eq!(s.native, 1.25);
        assert_eq!(s.park, Some((-3000.0, -2000.0)));
        assert!(s.rezoom.is_empty());
        let z = parse("rest,rezoom=1.25:1.0").unwrap();
        assert_eq!(z.rezoom, vec![1.25, 1.0]);
        assert_eq!(parse("rest,rezoom=9"), None, "an out-of-range step is inert");
        assert_eq!(parse("rest").map(|s| s.native), Some(1.0));
        assert_eq!(parse("confirm-folder").map(|s| s.stage), Some(Stage::ConfirmFolder));
    }
}
