//! R10-E: an older Pulse service's answer, decoded EXACTLY.
//!
//! An older service (a `daemon.json` of an older protocol) answers the legacy
//! `Hello` with its `D2C::Snapshot { state: SharedState }`, variant 0 in every
//! generation. R9 accepted any complete frame whose body began with tag 0 and
//! a plausible folder count (`folders > 0 || len > 28`), so a full-length
//! malformed body passed. Here the body must decode as one of the RELEASED
//! layouts of the record's protocol, field by field, with every byte
//! consumed.
//!
//! The released layouts (bincode 1.3 defaults: little-endian, fixed-width
//! integers, `u64` lengths, `u32` variant indexes, `u8` bool/Option tags; a
//! `Uuid` is `u64 16` + 16 bytes; a `PathBuf` is a string):
//! - [`Layout::V18`]: v0.1.18–v0.1.19 (protocol 13) and v0.1.20–v0.1.22
//!   (protocol 14). `state.rs` is byte-identical in v0.1.19..v0.1.22.
//! - [`Layout::V12`]: v0.1.12–v0.1.17 (protocol 13): the same without
//!   `InnerCli.token_self_reported` and `NestedChain.launch_cmd` (both
//!   added in v0.1.18).
//!
//! Every other older generation (protocol 12 and below, the unreleased 15)
//! has no supported non-empty layout: only the empty state, whose 28 bytes
//! (`tag 0, 0 folders, 0 terminals, next_order`) every generation shares,
//! decodes for it.
//!
//! Bounds: the caller has already read the whole body (≤ `MAX_FRAME`) under
//! one deadline. Every length is checked against the bytes left before it is
//! used, and every element consumes at least one byte, so the walk is linear
//! in the body and never allocates.

/// A released `SharedState` wire layout (see the module doc).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    /// v0.1.18–v0.1.22 (protocols 13 and 14).
    V18,
    /// v0.1.12–v0.1.17 (protocol 13).
    V12,
}

/// The released layouts a service recording `proto` can speak.
pub(crate) fn layouts_for(proto: u32) -> &'static [Layout] {
    match proto {
        14 => &[Layout::V18],
        13 => &[Layout::V18, Layout::V12],
        _ => &[],
    }
}

/// What a decoded Snapshot held (for the log and the tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Decoded {
    pub folders: u64,
    pub terminals: u64,
}

/// `body` (one frame's whole payload) is a `D2C::Snapshot` that a service of
/// protocol `proto` sends: it decodes completely as one of that protocol's
/// released layouts, or it is the empty state every generation shares.
pub(crate) fn older_snapshot(body: &[u8], proto: u32) -> Option<Decoded> {
    if let Some(d) = empty_state(body) {
        return Some(d);
    }
    layouts_for(proto).iter().find_map(|&l| decode(body, l))
}

/// The empty state's Snapshot: byte-identical in every generation.
fn empty_state(body: &[u8]) -> Option<Decoded> {
    let mut c = Cur { b: body, at: 0 };
    (c.u32()? == 0 && c.u64()? == 0 && c.u64()? == 0).then_some(())?;
    c.i64()?;
    c.done()?;
    Some(Decoded { folders: 0, terminals: 0 })
}

/// Decode `body` as a Snapshot of `layout`, consuming every byte.
pub(crate) fn decode(body: &[u8], layout: Layout) -> Option<Decoded> {
    let mut c = Cur { b: body, at: 0 };
    // D2C::Snapshot is variant 0.
    (c.u32()? == 0).then_some(())?;
    let folders = c.seq(|c| folder(c))?;
    let terminals = c.seq(|c| terminal(c, layout))?;
    c.i64()?; // next_order
    c.done()?;
    Some(Decoded { folders, terminals })
}

/// `Folder { id, name, collapsed, order, color_tag }`.
fn folder(c: &mut Cur) -> Option<()> {
    c.uuid()?;
    c.string()?;
    c.bool()?;
    c.i64()?;
    c.opt(|c| c.u8().map(drop))
}

/// `TerminalMeta`, every field in declaration order.
fn terminal(c: &mut Cur, layout: Layout) -> Option<()> {
    c.uuid()?; // id
    c.string()?; // name
    c.opt(|c| c.uuid())?; // folder
    // kind: TermKind { Claude { session_id, extra_args }, Shell, Custom }
    match c.u32()? {
        0 => {
            c.uuid()?;
            c.seq(|c| c.string())?;
        }
        1 | 2 => {}
        _ => return None,
    }
    c.string()?; // program
    c.seq(|c| c.string())?; // args
    c.string()?; // cwd
    c.i64()?; // order
    c.bool()?; // auto_restore
    c.bool()?; // launched_once
    (c.u32()? < 2).then_some(())?; // status: TermStatus { Running, Dead }
    c.u16()?; // last_cols
    c.u16()?; // last_rows
    c.opt(|c| c.string())?; // live_cwd
    c.opt(|c| inner_cli(c, layout))?; // inner_cli
    c.bool()?; // hooked
    c.opt(shell_cfg)?; // shell_cfg
    c.opt(|c| c.u8().map(drop))?; // color_tag
    c.bool()?; // asleep
    c.bool()?; // reconnecting
    c.opt(|c| nested_chain(c, layout))?; // nested_chain
    c.u32()?; // retry_attempt
    c.u32()?; // retry_next_s
    Some(())
}

/// `InnerCli { adapter, resume_token, confidence, cwd, nested,
/// token_self_reported (v0.1.18+) }`.
fn inner_cli(c: &mut Cur, layout: Layout) -> Option<()> {
    c.string()?;
    c.opt(|c| c.string())?;
    (c.u32()? < 3).then_some(())?; // CliConfidence { Explicit, Correlated, Ambiguous }
    c.string()?;
    c.bool()?;
    if layout == Layout::V18 {
        c.bool()?;
    }
    Some(())
}

/// `ShellCfg { shell, remote_hooks, auto_reconnect, wsl_motd,
/// auto_reestablish }`.
fn shell_cfg(c: &mut Cur) -> Option<()> {
    c.opt(|c| c.string())?;
    for _ in 0..4 {
        c.bool()?;
    }
    Some(())
}

/// `NestedChain { cmds, entered_cwd, cli_cwd, opened_ms, launch_cmd
/// (v0.1.18+) }`.
fn nested_chain(c: &mut Cur, layout: Layout) -> Option<()> {
    c.seq(|c| c.string())?;
    c.string()?;
    c.opt(|c| c.string())?;
    c.u64()?;
    if layout == Layout::V18 {
        c.opt(|c| c.string())?;
    }
    Some(())
}

/// A bounded cursor: every read checks the bytes left; nothing allocates.
struct Cur<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.b.len())?;
        let s = &self.b[self.at..end];
        self.at = end;
        Some(s)
    }

    fn left(&self) -> usize {
        self.b.len() - self.at
    }

    fn arr<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.arr::<1>()?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.arr()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.arr()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.arr()?))
    }

    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.arr()?))
    }

    /// bincode refuses any bool byte other than 0 or 1.
    fn bool(&mut self) -> Option<()> {
        (self.u8()? <= 1).then_some(())
    }

    /// A `u64` length that the remaining bytes can hold.
    fn len(&mut self) -> Option<usize> {
        let n = usize::try_from(self.u64()?).ok()?;
        (n <= self.left()).then_some(n)
    }

    /// A string: a length, then that many bytes of valid UTF-8.
    fn string(&mut self) -> Option<()> {
        let n = self.len()?;
        std::str::from_utf8(self.take(n)?).ok().map(drop)
    }

    /// A `Uuid`: bytes of length exactly 16.
    fn uuid(&mut self) -> Option<()> {
        (self.u64()? == 16).then_some(())?;
        self.take(16).map(drop)
    }

    /// `Option<T>`: tag 0 (None) or 1 (Some, then T).
    fn opt(&mut self, f: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        match self.u8()? {
            0 => Some(()),
            1 => f(self),
            _ => None,
        }
    }

    /// A sequence: a count (each element takes at least one byte, so a
    /// count past the bytes left is refused before the walk), then each
    /// element. Returns the count.
    fn seq(&mut self, mut f: impl FnMut(&mut Self) -> Option<()>) -> Option<u64> {
        let n = self.len()?;
        for _ in 0..n {
            f(self)?;
        }
        Some(n as u64)
    }

    /// Complete consumption.
    fn done(&self) -> Option<()> {
        (self.at == self.b.len()).then_some(())
    }
}

#[cfg(test)]
mod tests {
    //! The fixtures are the RELEASED types, serialized by bincode exactly as
    //! the old services did, plus bytes captured from a real v0.1.22 daemon
    //! (`testdata/v0122-snapshot.bin`, see that test).
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::path::PathBuf;
    use uuid::Uuid;

    /// `src/state.rs` of v0.1.22 (identical in v0.1.19..v0.1.22), the
    /// wire-relevant part verbatim: field order, types, serde attributes.
    mod v0122 {
        use super::*;
        fn default_true() -> bool {
            true
        }
        fn default_dead() -> TermStatus {
            TermStatus::Dead
        }
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub enum TermStatus {
            Running,
            Dead,
        }
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        pub enum TermKind {
            Claude { session_id: Uuid, extra_args: Vec<String> },
            Shell,
            Custom,
        }
        #[derive(Debug, Clone, Serialize, Deserialize)]
        pub struct Folder {
            pub id: Uuid,
            pub name: String,
            #[serde(default)]
            pub collapsed: bool,
            #[serde(default)]
            pub order: i64,
            #[serde(default)]
            pub color_tag: Option<u8>,
        }
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        pub struct ShellCfg {
            #[serde(default)]
            pub shell: Option<String>,
            #[serde(default = "default_true")]
            pub remote_hooks: bool,
            #[serde(default = "default_true")]
            pub auto_reconnect: bool,
            #[serde(default)]
            pub wsl_motd: bool,
            #[serde(default = "default_true")]
            pub auto_reestablish: bool,
        }
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub enum CliConfidence {
            Explicit,
            Correlated,
            Ambiguous,
        }
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        pub struct InnerCli {
            pub adapter: String,
            pub resume_token: Option<String>,
            pub confidence: CliConfidence,
            pub cwd: PathBuf,
            #[serde(default)]
            pub nested: bool,
            #[serde(default)]
            pub token_self_reported: bool,
        }
        #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
        pub struct NestedChain {
            #[serde(default)]
            pub cmds: Vec<String>,
            #[serde(default)]
            pub entered_cwd: PathBuf,
            #[serde(default)]
            pub cli_cwd: Option<PathBuf>,
            #[serde(default)]
            pub opened_ms: u64,
            #[serde(default)]
            pub launch_cmd: Option<String>,
        }
        #[derive(Debug, Clone, Serialize, Deserialize)]
        pub struct TerminalMeta {
            pub id: Uuid,
            pub name: String,
            pub folder: Option<Uuid>,
            pub kind: TermKind,
            pub program: String,
            pub args: Vec<String>,
            pub cwd: PathBuf,
            #[serde(default)]
            pub order: i64,
            #[serde(default = "default_true")]
            pub auto_restore: bool,
            #[serde(default)]
            pub launched_once: bool,
            #[serde(default = "default_dead")]
            pub status: TermStatus,
            #[serde(default)]
            pub last_cols: u16,
            #[serde(default)]
            pub last_rows: u16,
            #[serde(default)]
            pub live_cwd: Option<PathBuf>,
            #[serde(default)]
            pub inner_cli: Option<InnerCli>,
            #[serde(default)]
            pub hooked: bool,
            #[serde(default)]
            pub shell_cfg: Option<ShellCfg>,
            #[serde(default)]
            pub color_tag: Option<u8>,
            #[serde(default)]
            pub asleep: bool,
            #[serde(default)]
            pub reconnecting: bool,
            #[serde(default)]
            pub nested_chain: Option<NestedChain>,
            #[serde(default)]
            pub retry_attempt: u32,
            #[serde(default)]
            pub retry_next_s: u32,
        }
        #[derive(Debug, Clone, Default, Serialize, Deserialize)]
        pub struct SharedState {
            pub folders: Vec<Folder>,
            pub terminals: Vec<TerminalMeta>,
            #[serde(default)]
            pub next_order: i64,
        }
        /// `D2C` of v0.1.22: `Snapshot` is its first variant.
        #[derive(Debug, Serialize, Deserialize)]
        pub enum D2C {
            Snapshot { state: SharedState },
        }
    }

    /// v0.1.12–v0.1.17: the same, without the two fields v0.1.18 appended
    /// (`InnerCli.token_self_reported`, `NestedChain.launch_cmd`). Only the
    /// structs that differ are restated; the rest are v0.1.22's.
    mod v0112 {
        use super::v0122::{CliConfidence, Folder, ShellCfg, TermKind, TermStatus};
        use super::*;
        #[derive(Debug, Clone, Serialize)]
        pub struct InnerCli {
            pub adapter: String,
            pub resume_token: Option<String>,
            pub confidence: CliConfidence,
            pub cwd: PathBuf,
            pub nested: bool,
        }
        #[derive(Debug, Clone, Serialize)]
        pub struct NestedChain {
            pub cmds: Vec<String>,
            pub entered_cwd: PathBuf,
            pub cli_cwd: Option<PathBuf>,
            pub opened_ms: u64,
        }
        #[derive(Debug, Clone, Serialize)]
        pub struct TerminalMeta {
            pub id: Uuid,
            pub name: String,
            pub folder: Option<Uuid>,
            pub kind: TermKind,
            pub program: String,
            pub args: Vec<String>,
            pub cwd: PathBuf,
            pub order: i64,
            pub auto_restore: bool,
            pub launched_once: bool,
            pub status: TermStatus,
            pub last_cols: u16,
            pub last_rows: u16,
            pub live_cwd: Option<PathBuf>,
            pub inner_cli: Option<InnerCli>,
            pub hooked: bool,
            pub shell_cfg: Option<ShellCfg>,
            pub color_tag: Option<u8>,
            pub asleep: bool,
            pub reconnecting: bool,
            pub nested_chain: Option<NestedChain>,
            pub retry_attempt: u32,
            pub retry_next_s: u32,
        }
        #[derive(Debug, Clone, Serialize)]
        pub struct SharedState {
            pub folders: Vec<Folder>,
            pub terminals: Vec<TerminalMeta>,
            pub next_order: i64,
        }
        #[derive(Debug, Serialize)]
        pub enum D2C {
            Snapshot { state: SharedState },
        }
    }

    fn folder(name: &str, order: i64, color: Option<u8>) -> v0122::Folder {
        v0122::Folder { id: Uuid::new_v4(), name: name.into(), collapsed: order % 2 == 1, order, color_tag: color }
    }

    /// A v0.1.22 state exercising every field and every Option / enum arm.
    fn v0122_state() -> v0122::SharedState {
        use v0122::*;
        let f1 = folder("work \u{1f680}", 0, Some(3));
        let f2 = folder("misc", 1, None);
        let full = TerminalMeta {
            id: Uuid::new_v4(),
            name: "claude in api".into(),
            folder: Some(f1.id),
            kind: TermKind::Claude { session_id: Uuid::new_v4(), extra_args: vec!["--resume".into(), "x".into()] },
            program: r"C:\Program Files\PowerShell\7\pwsh.exe".into(),
            args: vec!["-NoLogo".into()],
            cwd: PathBuf::from(r"C:\src\api"),
            order: 7,
            auto_restore: false,
            launched_once: true,
            status: TermStatus::Running,
            last_cols: 211,
            last_rows: 58,
            live_cwd: Some(PathBuf::from(r"C:\src\api\crates")),
            inner_cli: Some(InnerCli {
                adapter: "claude".into(),
                resume_token: Some(Uuid::new_v4().to_string()),
                confidence: CliConfidence::Correlated,
                cwd: PathBuf::from(r"C:\src\api"),
                nested: true,
                token_self_reported: true,
            }),
            hooked: true,
            shell_cfg: Some(ShellCfg {
                shell: Some("bash".into()),
                remote_hooks: false,
                auto_reconnect: true,
                wsl_motd: true,
                auto_reestablish: false,
            }),
            color_tag: Some(5),
            asleep: false,
            reconnecting: true,
            nested_chain: Some(NestedChain {
                cmds: vec!["ssh box".into(), "cd /srv".into()],
                entered_cwd: PathBuf::from("/srv"),
                cli_cwd: Some(PathBuf::from("/srv/app")),
                opened_ms: 1_733_000_000_123,
                launch_cmd: Some("IS_SANDBOX=1 claude".into()),
            }),
            retry_attempt: 3,
            retry_next_s: 30,
        };
        let bare = TerminalMeta {
            id: Uuid::new_v4(),
            name: String::new(),
            folder: None,
            kind: TermKind::Shell,
            program: "cmd.exe".into(),
            args: Vec::new(),
            cwd: PathBuf::from(r"C:\"),
            order: -1,
            auto_restore: true,
            launched_once: false,
            status: TermStatus::Dead,
            last_cols: 0,
            last_rows: 0,
            live_cwd: None,
            inner_cli: None,
            hooked: false,
            shell_cfg: None,
            color_tag: None,
            asleep: true,
            reconnecting: false,
            nested_chain: None,
            retry_attempt: 0,
            retry_next_s: 0,
        };
        let custom = TerminalMeta { id: Uuid::new_v4(), kind: TermKind::Custom, folder: Some(f2.id), ..bare.clone() };
        SharedState { folders: vec![f1, f2], terminals: vec![full, bare, custom], next_order: 12 }
    }

    fn v0112_state(s: &v0122::SharedState) -> v0112::SharedState {
        v0112::SharedState {
            folders: s.folders.clone(),
            next_order: s.next_order,
            terminals: s
                .terminals
                .iter()
                .map(|t| v0112::TerminalMeta {
                    id: t.id,
                    name: t.name.clone(),
                    folder: t.folder,
                    kind: t.kind.clone(),
                    program: t.program.clone(),
                    args: t.args.clone(),
                    cwd: t.cwd.clone(),
                    order: t.order,
                    auto_restore: t.auto_restore,
                    launched_once: t.launched_once,
                    status: t.status,
                    last_cols: t.last_cols,
                    last_rows: t.last_rows,
                    live_cwd: t.live_cwd.clone(),
                    inner_cli: t.inner_cli.as_ref().map(|c| v0112::InnerCli {
                        adapter: c.adapter.clone(),
                        resume_token: c.resume_token.clone(),
                        confidence: c.confidence,
                        cwd: c.cwd.clone(),
                        nested: c.nested,
                    }),
                    hooked: t.hooked,
                    shell_cfg: t.shell_cfg.clone(),
                    color_tag: t.color_tag,
                    asleep: t.asleep,
                    reconnecting: t.reconnecting,
                    nested_chain: t.nested_chain.as_ref().map(|n| v0112::NestedChain {
                        cmds: n.cmds.clone(),
                        entered_cwd: n.entered_cwd.clone(),
                        cli_cwd: n.cli_cwd.clone(),
                        opened_ms: n.opened_ms,
                    }),
                    retry_attempt: t.retry_attempt,
                    retry_next_s: t.retry_next_s,
                })
                .collect(),
        }
    }

    /// The genuine non-empty Snapshot body a v0.1.22 service sends.
    pub(crate) fn v0122_body() -> Vec<u8> {
        bincode::serialize(&v0122::D2C::Snapshot { state: v0122_state() }).expect("encode")
    }

    /// A genuine non-empty v0.1.22 Snapshot decodes completely, as protocol
    /// 14 and as protocol 13 (v0.1.18–19 share the layout); the released
    /// derive round-trips the same bytes (the fixture is what the old
    /// service's own types read back).
    #[test]
    fn a_genuine_nonempty_v0122_snapshot_decodes() {
        let body = v0122_body();
        let back: v0122::D2C = bincode::deserialize(&body).expect("the released types read it back");
        let v0122::D2C::Snapshot { state } = back;
        assert_eq!((state.folders.len(), state.terminals.len()), (2, 3));
        let want = Some(Decoded { folders: 2, terminals: 3 });
        assert_eq!(decode(&body, Layout::V18), want);
        assert_eq!(older_snapshot(&body, 14), want);
        assert_eq!(older_snapshot(&body, 13), want);
        // Not a layout of another generation.
        assert_eq!(decode(&body, Layout::V12), None, "v0.1.22's bytes are not v0.1.12's layout");
        assert_eq!(older_snapshot(&body, 12), None);
        assert_eq!(older_snapshot(&body, 15), None);
    }

    /// Bytes CAPTURED from a real v0.1.22 service: the `v0.1.22` tag built
    /// from source, started as `pulse.exe --daemon` in a TC_DATA_DIR sandbox
    /// over a state.json with two folders and three terminals (every
    /// Option filled once, every TermKind arm), asked with the legacy
    /// `Hello` and its token; the one frame it answered, body only (R10-E,
    /// `%TEMP%\pulse-r10e-rig\old-daemon.ps1`).
    #[test]
    fn a_snapshot_captured_from_a_real_v0122_service_decodes() {
        const REAL: &[u8] = include_bytes!("testdata/v0122-snapshot.bin");
        assert_eq!(REAL.len(), 826, "premise: the captured frame body");
        let want = Some(Decoded { folders: 2, terminals: 3 });
        assert_eq!(older_snapshot(REAL, 14), want);
        // The released types read the capture back, completely.
        let v0122::D2C::Snapshot { state } = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .reject_trailing_bytes()
            .deserialize::<v0122::D2C>(REAL)
            .expect("the released types read the capture");
        assert_eq!(state.terminals[0].name, "claude in api");
        assert!(state.terminals[0].nested_chain.as_ref().is_some_and(|n| n.launch_cmd.is_some()));
        // Every strict prefix and every one-byte extension is refused.
        for cut in 0..REAL.len() {
            assert_eq!(older_snapshot(&REAL[..cut], 14), None, "cut at {cut}");
        }
        let mut longer = REAL.to_vec();
        longer.push(0);
        assert_eq!(older_snapshot(&longer, 14), None);
    }

    /// v0.1.12–v0.1.17 (protocol 13, without the two v0.1.18 fields).
    #[test]
    fn a_genuine_nonempty_v0112_snapshot_decodes_as_protocol_13_only() {
        let body = bincode::serialize(&v0112::D2C::Snapshot { state: v0112_state(&v0122_state()) }).expect("encode");
        assert_eq!(decode(&body, Layout::V12), Some(Decoded { folders: 2, terminals: 3 }));
        assert_eq!(older_snapshot(&body, 13), Some(Decoded { folders: 2, terminals: 3 }));
        assert_eq!(older_snapshot(&body, 14), None, "protocol 14 never sent this layout");
    }

    /// The empty state is the same 28 bytes in every generation.
    #[test]
    fn the_empty_state_decodes_for_every_generation() {
        let body = bincode::serialize(&v0122::D2C::Snapshot { state: v0122::SharedState::default() }).unwrap();
        assert_eq!(body.len(), 28);
        for proto in [0, 12, 13, 14, 15] {
            assert_eq!(older_snapshot(&body, proto), Some(Decoded { folders: 0, terminals: 0 }), "proto {proto}");
        }
        // And the current generation's empty Snapshot is the same bytes.
        let cur = bincode::serialize(&crate::protocol::D2C::Snapshot { state: crate::state::SharedState::default() }).unwrap();
        assert_eq!(cur, body);
    }

    /// Full-length malformed tag-0 bodies: each is a complete frame that R9's
    /// shape check accepted (`tag 0`, a plausible folder count, `len > 28`).
    #[test]
    fn full_length_malformed_tag_zero_bodies_are_refused() {
        let genuine = v0122_body();
        // R9's accepted shape: tag 0, no folders, 40 bytes of anything.
        let mut garbage = 0u32.to_le_bytes().to_vec();
        garbage.extend_from_slice(&0u64.to_le_bytes());
        garbage.extend_from_slice(&[0xAB; 40]);
        // tag 0, a folder count of 1, then filler of the full length.
        let mut one_folder = 0u32.to_le_bytes().to_vec();
        one_folder.extend_from_slice(&1u64.to_le_bytes());
        one_folder.extend_from_slice(&[0u8; 64]);
        // The genuine body with one trailing byte (complete consumption).
        let mut trailing = genuine.clone();
        trailing.push(0);
        // The genuine body with its last byte cut (the frame says so).
        let short = genuine[..genuine.len() - 1].to_vec();
        // A bool byte of 2: the first folder's `collapsed`
        // (tag 4 + count 8 + uuid 24 + name 8+len).
        let name_len = u64::from_le_bytes(genuine[36..44].try_into().unwrap()) as usize;
        let mut bad_bool = genuine.clone();
        bad_bool[44 + name_len] = 2;
        // An Option tag of 2: the first folder's color_tag.
        let mut bad_opt = genuine.clone();
        bad_opt[44 + name_len + 1 + 8] = 2;
        // A uuid length of 15.
        let mut bad_uuid = genuine.clone();
        bad_uuid[12] = 15;
        // A string length past the frame.
        let mut long_name = genuine.clone();
        long_name[36..44].copy_from_slice(&(genuine.len() as u64).to_le_bytes());
        // Invalid UTF-8 in a name.
        let mut bad_utf8 = genuine.clone();
        bad_utf8[44] = 0xFF;
        // A terminal count past the bytes left.
        let mut huge_count = 0u32.to_le_bytes().to_vec();
        huge_count.extend_from_slice(&0u64.to_le_bytes());
        huge_count.extend_from_slice(&u64::MAX.to_le_bytes());
        huge_count.extend_from_slice(&[0u8; 8]);
        for (what, body) in [
            ("R9's accepted shape", garbage),
            ("a folder count with filler", one_folder),
            ("a trailing byte", trailing),
            ("one byte short", short),
            ("a bool of 2", bad_bool),
            ("an Option tag of 2", bad_opt),
            ("a uuid of 15 bytes", bad_uuid),
            ("a string past the frame", long_name),
            ("invalid UTF-8", bad_utf8),
            ("a count past the frame", huge_count),
        ] {
            assert_eq!(body[..4], [0, 0, 0, 0], "{what}: premise, tag 0");
            for proto in [13, 14] {
                assert_eq!(older_snapshot(&body, proto), None, "{what} (proto {proto})");
            }
            // The released derive refuses it too: the decoder is no looser
            // than what the old types themselves accept.
            assert!(bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .reject_trailing_bytes()
                .deserialize::<v0122::D2C>(&body)
                .is_err(), "{what}: the released types refuse it as well");
        }
    }

    use bincode::Options as _;
}
