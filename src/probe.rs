//! Hidden `--probe [case]` subcommand: exercises the daemon end-to-end from the
//! CLI. Default runs every case; a nonzero exit signals any failure.
//!
//! Cases:
//!   basic         create / echo / journal replay across a reconnect
//!   restore       kill + RestartTerminal appends exactly one restore marker
//!   remnant       the restore seam is contiguous in the serialized replay:
//!                 old output / marker / new prompt, ≤2 blank lines between
//!   folders       folder create/rename/move; deleting a folder reparents terminals
//!   backpressure  a wedged client cannot starve a live one
//!   resize_owner  only the client that sent Resize sets the daemon's grid
//!   peb           the PEB CurrentDirectory (0x38) offset self-check passes
//!   tracker       a shell's cd is captured into live_cwd by the tracker
//!   resize_stress adversarial Resize storms leave Term/PTY/state in agreement
//!   resize_race   restart×resize and kill×resize races always converge
//!   journal_reap  a delete mid-output-storm cannot resurrect the journal
//!   replay_cap    a journal past the 2MB replay cap reopens coherently
//!   keys          keyboard fidelity through a real PSReadLine: win32-input
//!                 Ctrl+Backspace word-deletes, win32 Ctrl+C interrupts
//!   latency       keystroke-echo round trip through a real PSReadLine:
//!                 paced p95 bound + no backlog after sustained typing
//!   flood         ~50MB output flood: pipeline survives, stays ordered, and
//!                 prints wall/CPU/throughput numbers for perf comparison
//!   blocks_roundtrip  shell hooks → daemon block records through a real
//!                 PSReadLine: cmd text, exit codes (0 and 3), cwd, offsets
//!   blocks_restore    blocks survive kill+restore: epoch bumps, old records
//!                 intact, dangling block closed exit=None, offsets monotonic
//!   blocks_antispoof  a forged hook OSC (wrong token) is rejected + logged,
//!                 and the scanner doesn't desync
//!   blocks_compact_evict  journal compaction evicts pre-base records, flags
//!                 straddlers truncated, persists the new base in the sidecar
//!   blocks_stream_pos  D2C::StreamPos ordering (Replay → StreamPos → Blocks
//!                 → Output, on attach AND restore-resync) and the P2 money
//!                 assertion: GUI-side offset math reproduces daemon record
//!                 keys bit-for-bit
//!   blocks_text   C2D::BlockText round trip: clean stripped output text,
//!                 excludes echo + prompt, partial text for open blocks
//!   blocks_rerun_gate  the Re-run gate's record leg through a real shell:
//!                 true at idle, injected re-run re-captured, false while a
//!                 block is open, true again after win32 Ctrl+C
//!   blocks_hookless_silent  a hookless terminal (cmd.exe) produces no block
//!                 frames, no records, and no sidecar — the zero-cost gate
//!   composer_submit  P3 §10.1: the clear chord (win32 Ctrl+C) cancels stray
//!                 prompt text and the submission that shares its Input frame
//!                 is recorded byte-exact; an empty submit (bare \r) renders
//!                 a fresh prompt and stays block-silent
//!   composer_multiline  P3 §10.2: PS 5.1 paste semantics — one Input frame
//!                 with two \r-separated lines yields two sequential blocks
//!   composer_gate_replay  P3 §10.3: the composer state machine + gate
//!                 replayed over REAL session bytes (chunked at 7); exec
//!                 disarms before the app draws; every pre is followed by a
//!                 PromptEnd that lands AFTER the prompt text in the stream
//!   ctl_scope     P5: scoped-token minting/enforcement, legacy-frame drop
//!                 for scoped controllers, and the recursion guard
//!   ctl_run_wait  P5: the run→RunDone composite, Prompt/OutputMatch waits
//!                 (live + from_off history), timeout sweep, multiline refusal
//!   ctl_busy_gate P5: busy refusal against a real open block, chord
//!                 interrupt, hookless not_hooked + ungated SendRaw
//!   restore_fidelity  daemon shutdown while a real `ls` is mid-render →
//!                 restart → restore replays the last command's output
//!                 COMPLETELY (on-disk journal AND serialized replay; locks
//!                 the shutdown output drain)
//!   width_mismatch_replay  the 2026-07-09 restored-claude garble: alt
//!                 content recorded at 175×49 → daemon restart → proto-12
//!                 attach at 147×49 is readable (no fused rows), the PTY is
//!                 resized to the attacher BEFORE serialization, the
//!                 restore-resync push is suppressed for proto-12 clients
//!                 (Reset only; they re-attach) and kept for legacy ones
//!   attach_alt_flood  pw1 attach lock-split coherence: attach a proto-12
//!                 client to a live alt-screen TUI MID-FLOOD (the serialize
//!                 runs outside the journal lock; hold 2 appends the raw
//!                 ingest delta + StreamPos atomically) and pin the client
//!                 reconstruction == daemon-mirror ReadScreen, every row +
//!                 cursor + alt flag — a split gap/dup diverges them
//!   compact_crash journal compaction is crash-atomic: flood past MAX_LEN,
//!                 TerminateProcess the daemon right after the compaction,
//!                 assert journal present (no remove+rename window), no .tmp
//!                 orphan, marker on disk + in the restart replay, sidecar
//!                 base intact
//!   boot_cover    the REAL boot sequence with the actual TermBackend:
//!                 restore → attach → PromptState seed → corrective resize →
//!                 conhost repaint; the composer cover gate survives and no
//!                 scrollback rows are destroyed (locks conhost-style grow)
//!   ctl_read      P5: ReadTail/ReadScreen/ReadBlocks, BlockText shared-helper
//!                 equivalence, and the Subscribe event stream
//!   reclaim_extract  P4: typeahead-reclaim extraction against real
//!                 PSReadLine echo through the real TermBackend path —
//!                 simple / chunk-invariant / wrapped / multi-line-refused /
//!                 clean-empty
//!   history_cross_session  P4: the cross-session history corpus arrives at
//!                 a fresh connection from attach Blocks syncs alone (two
//!                 terminals + a restore epoch bump), then drives the real
//!                 gui::history index: dedupe, ×N, recency, AND-filter
//!   wsl_hooks     P6a: a WslShell terminal comes up hooked end-to-end —
//!                 token-checked init (shell/home fields), block round-trip
//!                 with a real bash exit code, POSIX cwd in the record,
//!                 PromptState at_prompt+clean (SKIPs without a WSL distro)
//!   wsl_composer_semantics  P6a: bracketed-paste advertised, Ctrl+C
//!                 re-latches a clean prompt (D15), multi-line paste yields
//!                 ONE block carrying both lines (SKIPs without WSL)
//!   wsl_nested_hooks  nested-shell-hooks: a witnessed nested `bash` is
//!                 INJECTED with Pulse's own hook body — its own token-checked
//!                 init (a NEW shell pid), real blocks with real exit codes and
//!                 POSIX cwd typed INSIDE it, a certifying prompt, the
//!                 breadcrumb kept while it lives and retired by the outer
//!                 prompt on `exit`; plus the quiet contract (exactly one
//!                 echoed reader line, the base64 payload never echoed) and
//!                 the credential/alt-screen/opt-out refusals
//!   pwsh_typed_nested_hooks  typed-ssh-nested: a TYPED crossing opener
//!                 (`wsl -d <distro>`, the same class as `ssh <host>`) in a
//!                 LOCAL PWSH terminal opens an episode, arms the injection,
//!                 hooks the POSIX shell one hop away, closes the opener rec
//!                 (prompt back, not a forever-Busy span), holds the INNER
//!                 cwd against the Win32 tracker, extends to depth 2, and
//!                 retires cleanly on `exit` (SKIPs without WSL)
//!   wsl_restore   P6a: cd /tmp is hook-tracked into live_cwd verbatim,
//!                 survives a graceful daemon restart, respawns via
//!                 `wsl --cd /tmp`, and the seam rules hold (SKIPs without WSL)
//!   cmd_hooks     P6b: PROMPT-env hooks live (pre/9;9/133;B, NO exec ever),
//!                 SubmitCommand ledger write:true round-trip (exit None,
//!                 duration+cwd real) + write:false (journal head unmoved),
//!                 multi-line refusal, D14 run-gate refusal under `ping -t`
//!   cmd_restore   P6b: kill+restore a cd'd cmd — respawn cwd from the
//!                 9;9-tracked live_cwd, PROMPT re-injected (hooks live in
//!                 the new epoch), blocks sidecar continuity across the bump
//!   ssh_bootstrap_local  P6c: the one-shot remote bootstrap end-to-end —
//!                 WSL-transport stand-in (TC_SSH_VIA_WSL=<host> on
//!                 daemon+probe) runs the exact sh -c body through a real
//!                 ConPTY: hooked prompt, block round-trip (exit 0, posix
//!                 cwd), rc self-delete; a localhost sshd adds the full
//!                 `ssh 127.0.0.1` variant (SKIPs without either)
//!   ssh_cli_resume  remote CLI resume (task #27, spec §9.2): bare `claude`
//!                 over the ssh stand-in → M0 sidecar → link death →
//!                 auto-reconnect correlates over a FRESH sftp connection ⇒
//!                 `claude --resume <uuid>` block + Explicit inner_cli;
//!                 /clear rotation ⇒ R-NEWEST; the NAMED ACCEPTANCE
//!                 SCENARIO: two terminals, same remote cwd, staggered
//!                 starts, both blocks open at daemon shutdown ⇒ second
//!                 Correlated+resumed, first honestly Ambiguous with both
//!                 candidates prefaced newest-first; simultaneous variant ⇒
//!                 BOTH Ambiguous (needs TC_SSH_VIA_WSL +
//!                 TC_SSH_PROBE_TRANSPORT + the §9.3 staging; SKIPs without)
//!   ssh_cli_resume_fallback  §5.2 no-sidecar fallback: exactly-one store
//!                 entry correlates; a second entry ⇒ definitive Ambiguous
//!                 (cleared inner_cli, candidates prefaced, NO re-probe on
//!                 the next restore)
//!   ssh_cli_authdead  §4.6: auth-refusing probe transport ⇒ M0 fails fast,
//!                 probes skip (cache), inner_cli kept; the respawn's hooks
//!                 clear the cache; stub off ⇒ next restore correlates
//!   history_parity  proto 7 restored-history anchors: styled commands +
//!                 an empty-Enter spacer → fresh attach delivers
//!                 ReplayAnchors LAST in the sequence, EVERY closed record
//!                 has a hint whose replay row renders the command at the
//!                 hinted column (§8.1 bit-exact bar), the spacer maps to a
//!                 bare-prompt row; repeated across a daemon restart
//!                 (sidecar path, where the dangling-prompt dedupe is also
//!                 pinned) and for a cmd-family terminal (exit:None,
//!                 synthetic SubmitCommand records)
//!   history_parity_wsl  the same bar for a WSL bash terminal: posix cwd on
//!                 the record, hint row renders the bash prompt + command
//!                 (SKIPs without a WSL distro)
//!   sleep_roundtrip  SLEEP P-S1 (acceptance): idle sleep is gate-free; the
//!                 process tree is GONE (Toolhelp — the RAM-reclaim proxy);
//!                 journal+sidecar byte-identical; state.json flags asleep;
//!                 daemon restart boot-skips it while a sibling restores;
//!                 Wake → hooked prompt with block history + ReplayAnchors
//!                 hints for the pre-sleep command
//!   sleep_busy_gate  SLEEP P-S2: open block ⇒ busy refusal naming the cmd;
//!                 --force sleeps; dangling block closes exit=None; Wake on
//!                 a running terminal ⇒ not_asleep; Run/SendRaw on the
//!                 asleep one ⇒ "asleep" (input never wakes)
//!   sleep_waiters_folder  SLEEP P-S3: folder sleep fails BlockClose waiters
//!                 "asleep" while Exit waiters resolve Exited; both members
//!                 sleep off ONE drain window (wall-clock bound); WakeFolder
//!                 staggers both prompts back; a dead non-asleep member is
//!                 untouched both ways
//!   sleep_freeze_frame  SLEEP P-S4 (§17): a quiet alt-screen TUI with an
//!                 OPEN block sleeps no-force (the tc-run-claude gate fix);
//!                 the pre-kill frame lands in journals/<id>.frame (crc,
//!                 alt-flagged, row text intact); a fresh attach replays
//!                 underlay THEN ?1049h + frame with hints skipped; wake
//!                 removes the sidecar and restores a hooked prompt
//!   frame_corrupt_degrade  SLEEP P-S5 (§17): a primary sleep writes NO
//!                 frame; a planted corrupt/truncated sidecar degrades an
//!                 attach to the plain reconstruction (no ?1049h), is
//!                 removed on first read, and never blocks the wake
//!   banner        (#31 + respawn-banner fix) the version-faithful PS startup
//!                 banner reproduces on the FIRST-EVER spawn only; respawns
//!                 replay the journaled copy bannerless, so a restored
//!                 terminal shows exactly one banner, at the top
//!   cold_attach   the daemon-certified at-prompt PromptState seed lands so
//!                 the composer arms with the cover on at app open
//!   ssh_reconnect (proto 10) an unexpected hooked-ssh death schedules the
//!                 backoff ladder and a fresh hooked prompt clears it
//!   claude_beacon Attribution Layer 3 end-to-end over the staged transport:
//!                 startup + /clear-switch beacons ⇒ Explicit, probe-free
//!                 wake-resume, anti-spoof drop, remote installer idempotence
//!                 (needs the full ssh_cli_env staging; SKIPs without)
//!   ssh_nested_claude  F1 nested-shell breadcrumb (nested-resume spec §7):
//!                 `sudo su` opens the chain; a beacon-less nested claude
//!                 stays unattributed and sleep/wake restores shell-only
//!                 with the variant-C re-establish preface (never a resume);
//!                 a v2-beacon root claude mints the nested:true identity +
//!                 witnessed cli_cwd, a daemon restart boot-restores with
//!                 the variant-A preface (`cd '/'; claude --resume <sid>`),
//!                 no resume block, identity retired only by the restored
//!                 prompt's own pre (needs ssh_cli_env staging +
//!                 passwordless sudo; SKIPs without)
//!   ssh_nested_reestablish  nested-cli-resume regression: a link death
//!                 mid-nested-claude, then auto-reconnect + auto-`sudo su`
//!                 must PRESERVE the breadcrumb (sid + cli_cwd survive the
//!                 seam — the post-v0.1.12 tracking gap), auto-type the
//!                 final `cd '<cli_cwd>' && claude --resume <sid>` inside
//!                 the re-established nested shell, and re-accept the
//!                 relaunched claude's beacon (needs ssh_cli_env staging +
//!                 passwordless sudo + a free /usr/local/bin/claude slot;
//!                 SKIPs without)
//!   codex_beacon  the codex mirror of claude_beacon's WSL beacon lane +
//!                 anti-spoof (SKIPs without a WSL distro)
//!   cwd_broadcast a `cd` folds into live_cwd and broadcasts one Snapshot so
//!                 the GUI lane label updates the frame the prompt renders
//!   paste_stuck_child  r3 lock-discipline pin: a 1MB paste into a terminal
//!                 whose frozen app stopped reading stdin wedges only ITS
//!                 connection — a second connection's echo stays fast (no
//!                 fleet-wide seizure); thaws the conhost before judging
//!   launcher_claude_cwd  Shiro report #1: the launcher's claude-row
//!                 composition (`gui::launcher::claude_dir_spec`) spawns a
//!                 Claude-kind terminal IN the chosen directory — proven at
//!                 the PTY level by a staged fake claude printing its
//!                 process cwd + argv (needs TC_PROBE_FAKE_CLAUDE=1 on a rig
//!                 with a fake claude.exe FIRST on the daemon's PATH; SKIPs
//!                 without — a real claude would burn tokens and write into
//!                 the live ~/.claude store)
//!
//! Convention: a new case gets a header line here IN THE SAME PATCH (the
//! r2 header rewrite decayed within one round without it).
//!
//! Hidden verbs (matched BEFORE the sweep, never part of `--probe all`):
//!   `blocks_demo_create` / `blocks_demo_run` / `composer_demo_arm` are
//!   screenshot rigs whose demo terminal must survive between invocations;
//!   `shutdown` gracefully stops the data dir's daemon through the real
//!   drain path; `perf_attach` / `perf_idle` print report-only,
//!   machine-dependent perf numbers; `sweep` deletes leftover `__probe_*`
//!   terminals. The daemon-killing cases (`compact_crash`, `restore_fidelity`,
//!   `history_parity`, `wsl_restore`, `sleep_roundtrip`) refuse to run against
//!   a non-overridden data dir unless `TC_PROBE_LIVE=1` (never hard-kill the
//!   user's live daemon — r2 policy guard).

use std::net::TcpStream;
use std::time::{Duration, Instant};

use crate::protocol::{
    read_frame, write_frame, AnchorHint, C2D, CtlBody, CtlChord, CtlEvent, CtlRequest, D2C,
    DaemonInfo, DebugTermInfo, RunWait, WaitCond, WaitHit, ANCHOR_BLOCK, ANCHOR_SPACER,
    EV_BLOCKS, EV_EXIT, SCOPE_READ,
};
use crate::state::{
    daemon_info_path, state_path, BlockRec, CliConfidence, NewTerminal, SharedState, TermKind,
    TermStatus,
};
use uuid::Uuid;

/// A client connection with a read timeout, already past the Hello handshake.
struct Conn {
    stream: TcpStream,
    write: TcpStream,
}

impl Conn {
    fn open() -> anyhow::Result<Self> {
        let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
        let stream = TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], info.port)),
            Duration::from_secs(1),
        )?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut write = stream.try_clone()?;
        write_frame(&mut write, &C2D::Hello { token: info.token })?;
        Ok(Self { stream, write })
    }

    /// Proto-12 handshake (`Hello2`): the client contract where the daemon
    /// suppresses its restore-resync Replay push and the client re-attaches
    /// itself on `D2C::Reset` (the width-mismatch garble fix). Cases probing
    /// that contract connect this way; plain `open()` stays legacy so every
    /// existing case keeps exercising the pre-12 compat push.
    fn open_v2() -> anyhow::Result<Self> {
        let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
        anyhow::ensure!(
            info.proto >= 12,
            "daemon predates Hello2 (proto {})",
            info.proto
        );
        let stream = TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], info.port)),
            Duration::from_secs(1),
        )?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut write = stream.try_clone()?;
        write_frame(
            &mut write,
            &C2D::Hello2 { token: info.token, proto: crate::protocol::PROTO },
        )?;
        Ok(Self { stream, write })
    }

    /// P5 controller handshake: HelloCtl with an arbitrary token (master or
    /// scoped) and an optional self_session (the recursion-guard identity).
    fn open_ctl(token: &str, self_session: Option<Uuid>) -> anyhow::Result<Self> {
        let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
        let stream = TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], info.port)),
            Duration::from_secs(1),
        )?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut write = stream.try_clone()?;
        write_frame(
            &mut write,
            &C2D::HelloCtl {
                token: token.to_string(),
                self_session,
            },
        )?;
        Ok(Self { stream, write })
    }

    /// One controller request → its reply body (frames for other req ids and
    /// broadcast Snapshots are skipped), bounded by `secs`.
    fn ctl(&mut self, req_id: u64, req: CtlRequest, secs: u64) -> anyhow::Result<CtlBody> {
        self.send(&C2D::Ctl { req_id, req })?;
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if let Ok(D2C::Ctl { req_id: rid, body }) = self.recv() {
                if rid == req_id {
                    return Ok(body);
                }
            }
        }
        anyhow::bail!("no Ctl reply for req {req_id} within {secs}s")
    }

    fn send(&mut self, msg: &C2D) -> anyhow::Result<()> {
        write_frame(&mut self.write, msg)
    }

    fn recv(&mut self) -> anyhow::Result<D2C> {
        read_frame::<_, D2C>(&mut self.stream)
    }

    /// Read frames until the first Snapshot (the daemon sends one after Hello).
    fn first_snapshot(&mut self) -> anyhow::Result<SharedState> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let D2C::Snapshot { state } = self.recv()? {
                return Ok(state);
            }
        }
        anyhow::bail!("no snapshot received");
    }

    /// Wait for a snapshot where `pred` holds, returning that state.
    fn snapshot_until(
        &mut self,
        secs: u64,
        pred: impl Fn(&SharedState) -> bool,
    ) -> anyhow::Result<SharedState> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            match self.recv() {
                Ok(D2C::Snapshot { state }) if pred(&state) => return Ok(state),
                Ok(_) => {}
                Err(_) => {}
            }
        }
        anyhow::bail!("condition not met within {secs}s");
    }

    /// Collect Replay/Output bytes for `id` until a decoded line satisfies
    /// `pred`. Decoding is a STREAMING strip (escape state carried across
    /// frames): re-stripping a fixed-size tail window used to start
    /// mid-sequence — harmless historically, but a window opening inside a
    /// block-hook OSC body leaves hex junk + a stray BEL glued onto the
    /// front of the prompt line, defeating starts_with predicates. Complete
    /// lines are tested once and dropped, so a multi-MB stream stays O(n).
    fn await_output(
        &mut self,
        id: Uuid,
        secs: u64,
        pred: impl Fn(&str) -> bool,
    ) -> anyhow::Result<Vec<u8>> {
        let mut collected: Vec<u8> = Vec::new();
        let mut stripper = AnsiStripper::default();
        let mut pending = String::new(); // stripped tail not yet line-complete
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            match self.recv() {
                Ok(D2C::Replay { id: rid, bytes }) | Ok(D2C::Output { id: rid, bytes })
                    if rid == id =>
                {
                    collected.extend_from_slice(&bytes);
                    stripper.feed(&bytes, &mut pending);
                    if pending.lines().any(&pred) {
                        return Ok(collected);
                    }
                    // Complete lines can't change; keep only the partial tail.
                    if let Some(p) = pending.rfind('\n') {
                        pending.drain(..=p);
                    }
                }
                _ => {}
            }
        }
        let tail = String::from_utf8_lossy(&collected);
        let tail = &tail[tail.len().saturating_sub(400)..];
        anyhow::bail!(
            "expected output never arrived ({} bytes seen, tail: {:?})",
            collected.len(),
            tail
        )
    }

    /// Collect D2C::Blocks frames for `id` — maintaining the same upserted
    /// local list a GUI would (full replaces, incrementals key on
    /// (epoch, start_off)) — until `pred` over the list holds.
    fn await_blocks(
        &mut self,
        id: Uuid,
        secs: u64,
        pred: impl Fn(&[BlockRec]) -> bool,
    ) -> anyhow::Result<Vec<BlockRec>> {
        let mut list: Vec<BlockRec> = Vec::new();
        let mut saw_any = false;
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            match self.recv() {
                Ok(D2C::Blocks { id: rid, full, recs, .. }) if rid == id => {
                    saw_any = true;
                    if full {
                        list = recs;
                    } else {
                        for r in recs {
                            match list
                                .iter_mut()
                                .find(|x| (x.epoch, x.start_off) == (r.epoch, r.start_off))
                            {
                                Some(x) => *x = r,
                                None => list.push(r),
                            }
                        }
                    }
                    if pred(&list) {
                        return Ok(list);
                    }
                }
                _ => {}
            }
        }
        anyhow::bail!(
            "block condition not met within {secs}s (saw_any_frame={saw_any}, {} recs: {:?})",
            list.len(),
            list.iter().map(|r| (&r.cmd, r.exit)).collect::<Vec<_>>()
        )
    }

    /// Await the D2C::BlockText reply for one request (requester-only frame).
    fn await_block_text(
        &mut self,
        id: Uuid,
        start_off: u64,
        secs: u64,
    ) -> anyhow::Result<(String, bool)> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if let Ok(D2C::BlockText {
                id: rid,
                start_off: so,
                text,
                truncated,
            }) = self.recv()
            {
                if rid == id && so == start_off {
                    return Ok((text, truncated));
                }
            }
        }
        anyhow::bail!("no BlockText reply for offset {start_off} within {secs}s")
    }

    /// remote-completion: ask for one directory listing and await the
    /// requester-only `D2C::Completion` reply (same shape as `BlockText`).
    ///
    /// Returns (dir the shell resolved, found, truncated, entries) — a
    /// `found: false` reply is the honest "nothing", which is a real answer
    /// the caller asserts on, not a failure to wait longer for.
    #[allow(clippy::type_complexity)]
    fn await_completion(
        &mut self,
        id: Uuid,
        dir: &str,
        secs: u64,
    ) -> anyhow::Result<(String, bool, bool, Vec<crate::protocol::CompEntry>)> {
        self.send(&C2D::RequestCompletion {
            id,
            dir: dir.to_string(),
        })?;
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if let Ok(D2C::Completion {
                id: rid,
                asked,
                dir: resolved,
                found,
                trunc,
                entries,
            }) = self.recv()
            {
                if rid == id && asked == dir {
                    return Ok((resolved, found, trunc, entries));
                }
            }
        }
        anyhow::bail!("no Completion reply for {dir} within {secs}s")
    }

    /// The daemon answers a Ping — its client loop is still healthy.
    fn assert_alive(&mut self) -> anyhow::Result<()> {
        self.send(&C2D::Ping)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(D2C::Pong) = self.recv() {
                return Ok(());
            }
        }
        anyhow::bail!("daemon did not answer Ping")
    }

    /// Attach and collect the replay tail for a terminal.
    fn replay(&mut self, id: Uuid) -> anyhow::Result<Vec<u8>> {
        self.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(D2C::Replay { id: rid, bytes }) = self.recv() {
                if rid == id {
                    return Ok(bytes);
                }
            }
        }
        anyhow::bail!("no replay for {id}");
    }
}

/// Create a fresh PowerShell probe terminal and wait until it is Running.
fn create_probe_terminal(c: &mut Conn, name: &str) -> anyhow::Result<Uuid> {
    c.send(&C2D::CreateTerminal {
        spec: NewTerminal {
            name: name.into(),
            folder: None,
            kind: TermKind::Shell,
            program: "powershell.exe".into(),
            args: vec!["-NoLogo".into()],
            cwd: "C:\\".into(),
            already_launched: false,
            shell_cfg: None,
        },
    })?;
    let state = c.snapshot_until(10, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == name && t.status == TermStatus::Running)
    })?;
    Ok(state.terminals.iter().find(|t| t.name == name).unwrap().id)
}

fn delete_terminal(c: &mut Conn, id: Uuid) {
    let _ = c.send(&C2D::DeleteTerminal { id });
    std::thread::sleep(Duration::from_millis(200));
}

// ─────────────────────────────── cases ───────────────────────────────

fn case_basic() -> anyhow::Result<()> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_basic__")?;

    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    c.send(&C2D::Input {
        id,
        bytes: b"echo PROBE_MARKER_12345\r".to_vec(),
    })?;

    let mut collected = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        match c.recv() {
            Ok(D2C::Replay { id: rid, bytes }) | Ok(D2C::Output { id: rid, bytes })
                if rid == id =>
            {
                collected.extend_from_slice(&bytes);
                let text = String::from_utf8_lossy(&collected);
                if text
                    .lines()
                    .any(|l| l.trim_start().starts_with("PROBE_MARKER_12345") && !l.contains("echo"))
                {
                    break;
                }
            }
            _ => {}
        }
    }
    anyhow::ensure!(
        String::from_utf8_lossy(&collected).contains("PROBE_MARKER_12345"),
        "never saw command output"
    );

    // Reconnect: journal replay must still contain the marker.
    drop(c);
    std::thread::sleep(Duration::from_millis(300));
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let replay = c2.replay(id)?;
    anyhow::ensure!(
        String::from_utf8_lossy(&replay).contains("PROBE_MARKER_12345"),
        "replay missing marker ({} bytes)",
        replay.len()
    );
    delete_terminal(&mut c2, id);
    Ok(())
}

fn case_restore() -> anyhow::Result<()> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_restore__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    c.send(&C2D::Input {
        id,
        bytes: b"echo RESTORE_OLD_1\r".to_vec(),
    })?;
    c.await_output(id, 20, |l| {
        l.trim_start().starts_with("RESTORE_OLD_1") && !l.contains("echo")
    })?;

    // Kill, wait Dead, restart, wait Running.
    c.send(&C2D::KillTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
    })?;
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    std::thread::sleep(Duration::from_millis(1500));

    // The seam must be INVISIBLE: old output survives, but no marker text and
    // no sentinel leaks into what a client sees.
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let text = strip_ansi(&String::from_utf8_lossy(&c2.replay(id)?));
    anyhow::ensure!(
        text.contains("RESTORE_OLD_1"),
        "old output missing after restore"
    );
    anyhow::ensure!(
        !text.contains("restored") && !text.contains("tc:seam"),
        "restore seam leaked visible text"
    );
    delete_terminal(&mut c2, id);
    Ok(())
}

/// Dead-relaunch (fix a wiring, daemon side): a Custom terminal that DIES on
/// its own (`exit 1` — the reviewer's timed-out-ssh stand-in, no WSL needed)
/// refuses input while Dead with the typed `dead` code, never raises
/// reconnect supervision (not ssh), and RestartTerminal — the one verb
/// behind Enter / body-click / `↻ Restore` — re-runs the SAME command in
/// the SAME terminal id with the journal preserved (the second lifetime's
/// output lands below the first's).
fn case_dead_relaunch() -> anyhow::Result<()> {
    let name = "__probe_dead_relaunch__";
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    c.send(&C2D::CreateTerminal {
        spec: NewTerminal {
            name: name.into(),
            folder: None,
            kind: TermKind::Custom,
            program: "powershell.exe".into(),
            args: vec![
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-Command".into(),
                "Write-Output DEAD_RELAUNCH_XYZZY; exit 1".into(),
            ],
            cwd: "C:\\".into(),
            already_launched: false,
            shell_cfg: None,
        },
    })?;
    // The command exits 1 on its own — wait straight for Dead (the Running
    // window is sub-second, but every broadcast still queues on this conn).
    let state = c.snapshot_until(20, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == name && t.status == TermStatus::Dead)
    })?;
    let t = state.terminals.iter().find(|t| t.name == name).unwrap();
    let id = t.id;
    anyhow::ensure!(
        !t.reconnecting,
        "a dead non-ssh Custom must never raise reconnect supervision"
    );

    // TEST 1 — input is REFUSED while Dead (the controller path carries the
    // typed refusal; the GUI's C2D::Input to a dead session is a silent
    // drop by design — no session writer exists).
    let master = master_token()?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    match ctl.ctl(
        9700,
        CtlRequest::SendRaw {
            id,
            bytes: b"echo hi\r".to_vec(),
            force_self: false,
        },
        15,
    )? {
        CtlBody::Err { code, .. } => {
            anyhow::ensure!(code == "dead", "want the `dead` refusal, got `{code}`")
        }
        other => anyhow::bail!("dead input must refuse, got {other:?}"),
    }

    // TEST 2 — RestartTerminal: the same id flips Dead → Running (the
    // Running broadcast queues on this conn even though the command dies
    // again in under a second)…
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(15, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Running)
    })?;
    // …re-dies (it always exits 1 — same as a still-down ssh host)…
    c.snapshot_until(20, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Dead)
    })?;
    // Let the exit drain land in the journal (case_restore's settle wait).
    std::thread::sleep(Duration::from_millis(1500));
    // …and the journal is PRESERVED across the relaunch: both lifetimes'
    // markers in one scrollback, same terminal identity. Read via the
    // journal-truth ReadTail (a dead-terminal Replay is a screen-sized
    // reconstruction — the first lifetime's marker can scroll out of that
    // window while sitting safely in the journal).
    let tail = match ctl.ctl(9701, CtlRequest::ReadTail { id, lines: 300 }, 15)? {
        CtlBody::Tail { lines, .. } => lines.join("\n"),
        other => anyhow::bail!("ReadTail failed: {other:?}"),
    };
    let hits = tail.matches("DEAD_RELAUNCH_XYZZY").count();
    anyhow::ensure!(
        hits >= 2,
        "relaunch must append below the preserved journal (want 2+ markers, got {hits}); tail:\n{tail}"
    );
    delete_terminal(&mut c, id);
    Ok(())
}

/// Dead-relaunch fix b WITHOUT WSL: a never-hooked ssh tab (TEST-NET
/// 192.0.2.1, unroutable — the reviewer's timed-out-host stand-in) dies
/// without ever qualifying for AUTO reconnect (`hooks_were_live` never
/// rose), exactly the field gap. The manual C2D::RetryReconnect raises
/// supervision anyway (the click is the consent), and CancelReconnect
/// inside the 2s pre-attempt window stops the ladder cleanly: flag down,
/// still dead, zero attempts fired. With the TC_RETRY_BACKOFF_MS staging
/// env (sandbox daemons only) a second leg proves the F1 UNLIMITED manual
/// ladder: attempts sail past the auto path's 3-attempt cap with the
/// Snapshot-stamped progress rising, no give-up line ever, and Cancel
/// stops it mid-ladder clearing the stamps. The full reconnect round-trip
/// lives in `ssh_reconnect` (WSL-gated); this case pins the manual entry +
/// cancel on any box with an OpenSSH client.
fn case_dead_retry_manual() -> anyhow::Result<()> {
    if crate::hidden_command("ssh.exe").arg("-V").output().is_err() {
        return Err(skip("no ssh.exe on PATH (Windows OpenSSH client)".into()));
    }
    let name = "__probe_dead_retry__";
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    c.send(&C2D::CreateTerminal {
        spec: NewTerminal {
            name: name.into(),
            folder: None,
            kind: TermKind::Shell,
            program: "ssh.exe".into(),
            args: vec![
                "-oConnectTimeout=3".into(),
                "-oStrictHostKeyChecking=no".into(),
                "192.0.2.1".into(),
            ],
            cwd: std::path::PathBuf::new(),
            already_launched: false,
            shell_cfg: None,
        },
    })?;
    // Connect times out (~3s) and the terminal dies never having hooked.
    let state = c.snapshot_until(45, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == name && t.status == TermStatus::Dead)
    })?;
    let t = state.terminals.iter().find(|t| t.name == name).unwrap();
    let id = t.id;
    anyhow::ensure!(
        !t.reconnecting,
        "a never-hooked ssh death must NOT auto-reconnect (hooks_were_live gate)"
    );
    // Manual retry: supervision rises by explicit consent…
    c.send(&C2D::RetryReconnect { id })?;
    c.snapshot_until(10, |s| {
        s.terminals.iter().any(|t| t.id == id && t.reconnecting)
    })?;
    // …and Cancel inside the 2s pre-attempt window stops it cleanly.
    c.send(&C2D::CancelReconnect { id })?;
    c.snapshot_until(10, |s| {
        s.terminals.iter().any(|t| t.id == id && !t.reconnecting)
    })?;
    // Past the would-be first rung: still dead, no attempt ever fired.
    std::thread::sleep(Duration::from_millis(3500));
    let master = master_token()?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    if let CtlBody::Listing { terminals, .. } = ctl.ctl(9800, CtlRequest::List, 20)? {
        let t = terminals.iter().find(|t| t.id == id);
        anyhow::ensure!(
            t.is_some_and(|t| t.status == "dead"),
            "cancelled manual retry must leave the terminal dead: {:?}",
            t.map(|t| &t.status)
        );
    }
    let log = log_since(log0);
    anyhow::ensure!(
        log.contains("manual ssh reconnect requested"),
        "no manual-retry scheduling line in daemon.log"
    );
    anyhow::ensure!(
        !log.contains("ssh reconnect attempt"),
        "cancel preceded the first rung — no attempt may fire"
    );

    // ── F1 (ssh-reestablish): the UNLIMITED manual ladder. Needs the
    // flattened-backoff staging env (TC_RETRY_BACKOFF_MS on the SANDBOX
    // daemon — TC_DATA_DIR-gated, the TC_SSH_VIA_WSL guard class); without
    // it the 2s/10s/30s ramp makes attempt 4 a ~90s wait, so this leg skips
    // honestly rather than lying with a shorter assertion.
    if std::env::var("TC_RETRY_BACKOFF_MS").is_ok() {
        c.send(&C2D::RetryReconnect { id })?;
        // Past the AUTO cap: the old ladder gave up after 3 attempts; the
        // manual one must sail past 4 and NEVER log the give-up line. The
        // Snapshot-stamped progress (retry_attempt) is the witness the GUI
        // lane renders from.
        c.snapshot_until(90, |s| {
            s.terminals
                .iter()
                .any(|t| t.id == id && t.retry_attempt >= 4)
        })?;
        let log = log_since(log0);
        anyhow::ensure!(
            !log.contains("ssh reconnect gave up"),
            "manual ladder must never give up (unlimited attempts)"
        );
        anyhow::ensure!(
            log.contains("(manual, unlimited)"),
            "manual attempts must log their unlimited class"
        );
        // Cancel stops it mid-ladder and clears the progress stamps.
        c.send(&C2D::CancelReconnect { id })?;
        c.snapshot_until(10, |s| {
            s.terminals
                .iter()
                .any(|t| t.id == id && !t.reconnecting && t.retry_attempt == 0 && t.retry_next_s == 0)
        })?;
    } else {
        eprintln!(
            "  [dead_retry_manual] unlimited-ladder leg skipped (TC_RETRY_BACKOFF_MS not staged)"
        );
    }
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

fn case_remnant() -> anyhow::Result<()> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_remnant__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    // Put recognizable old content on screen before the restore.
    c.send(&C2D::Input {
        id,
        bytes: b"echo SEAM_OLD_777\r".to_vec(),
    })?;
    c.await_output(id, 20, |l| {
        l.trim_start().starts_with("SEAM_OLD_777") && !l.contains("echo")
    })?;

    c.send(&C2D::KillTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
    })?;
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    // Give the restored shell time to print its first prompt.
    std::thread::sleep(Duration::from_millis(1500));

    // A fresh attach gets the SERIALIZED world: the seam must be contiguous —
    // old output, marker, then the new prompt within a couple of lines. No
    // blank voids (the old pad-length assertion), no stale remnants.
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let replay = c2.replay(id)?;
    let text = strip_ansi(&String::from_utf8_lossy(&replay));
    let lines: Vec<&str> = text.lines().collect();
    // The seam must be invisible: old output present, no marker/sentinel text,
    // no blank void, and the dead session's dangling prompt deduped against
    // the fresh one — exactly ONE bare prompt line survives (the live one).
    let old_idx = lines
        .iter()
        .position(|l| l.contains("SEAM_OLD_777") && !l.contains("echo"))
        .ok_or_else(|| anyhow::anyhow!("old output missing after restore"))?;
    anyhow::ensure!(
        !text.contains("restored") && !text.contains("tc:seam"),
        "restore seam leaked visible text"
    );
    // Blank-void check up to the last content line only: rows below the live
    // prompt are the (legitimately empty) fresh screen.
    let last_content = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .unwrap_or(0);
    let mut blank_run = 0usize;
    for l in &lines[..=last_content] {
        if l.trim().is_empty() {
            blank_run += 1;
            anyhow::ensure!(blank_run <= 2, "blank void survived in the seam region");
        } else {
            blank_run = 0;
        }
    }
    // The dead session's dangling prompt must be deduped against the fresh
    // one: exactly ONE bare prompt line (any "PS …>" with nothing typed)
    // after the old output.
    let bare_prompts = lines[old_idx..]
        .iter()
        .filter(|l| {
            let t = l.trim();
            t.starts_with("PS ") && t.ends_with('>')
        })
        .count();
    anyhow::ensure!(
        bare_prompts == 1,
        "expected exactly one live prompt after dedupe, found {bare_prompts}; tail: {:?}",
        lines[old_idx..]
            .iter()
            .filter(|l| !l.trim().is_empty())
            .collect::<Vec<_>>()
    );
    // Any-height correctness: attaching at a given grid size resizes the
    // session first, so the serialized cursor must land on the prompt line at
    // EVERY client height — never float on a blank row mid-screen (the
    // "floating cursor" reopen bug).
    for rows in [24u16, 42, 60] {
        let mut ch = Conn::open()?;
        let _ = ch.first_snapshot()?;
        ch.send(&C2D::Attach { id, cols: 160, rows })?;
        let sized_replay = loop {
            match ch.recv() {
                Ok(D2C::Replay { id: rid, bytes }) if rid == id => break bytes,
                Ok(_) => {}
                Err(e) => anyhow::bail!("no sized replay at {rows} rows: {e}"),
            }
        };
        let cur_line = parse_cursor_line(&sized_replay, 160, rows);
        anyhow::ensure!(
            cur_line.trim_start().starts_with("PS "),
            "cursor landed on {cur_line:?} instead of the prompt at {rows} rows"
        );
    }
    delete_terminal(&mut c2, id);
    Ok(())
}

/// Banner-visibility fix, both halves (task: "pwsh tabs missing the startup
/// banner; cmd stacks ~15 banners across restarts") + the respawn-banner fix
/// (field bug: every daemon restart stamped a fresh banner at the BOTTOM of
/// every restored pwsh tab, under the replayed scrollback):
///   - a hooked pwsh spawned WITHOUT -NoLogo shows the real Windows
///     PowerShell banner on its FIRST-EVER launch (the `-Command
///     . '<bootstrap>'` launch suppresses the native logo; the bootstrap
///     reproduces it);
///   - across TWO kill/restart cycles the replay shows the banner EXACTLY
///     once, and it is the FIRST launch's copy at the TOP of the history
///     (respawns generate a bannerless bootstrap — the replayed scrollback
///     already carries the banner) while old output survives below it;
///   - the SEAM is prompt-clean (respawn-seam fix, the "bare PS C:\> under
///     the scrollback" second half): an attach landing BEFORE the respawned
///     shell's first prompt — the GUI's boot timing — already carries no
///     dead dangling prompt (build-time preface truncation on 133;B byte
///     proof), and the settled replay holds exactly ONE bare prompt (live);
///   - the seam GEOMETRY is live-tight (the "~3-row gap" follow-up): after
///     every cycle the live prompt sits ≤1 blank row under the old output
///     (the truncation removes the dead prompt's seam-residue blanks), and
///     repeated restores never eat an extra row;
///   - first spawn is honest: banner bytes precede the first prompt;
///   - probe terminals elsewhere pass -NoLogo and stay bannerless (honored).
fn case_banner() -> anyhow::Result<()> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    c.send(&C2D::CreateTerminal {
        spec: NewTerminal {
            name: "__probe_banner__".into(),
            folder: None,
            kind: TermKind::Shell,
            program: "powershell.exe".into(),
            args: vec![], // no -NoLogo ⇒ the banner is wanted
            cwd: "C:\\".into(),
            already_launched: false,
            shell_cfg: None,
        },
    })?;
    let state = c.snapshot_until(10, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == "__probe_banner__" && t.status == TermStatus::Running)
    })?;
    let id = state
        .terminals
        .iter()
        .find(|t| t.name == "__probe_banner__")
        .unwrap()
        .id;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;

    // Fresh spawn: the reproduced banner is visible, version-faithful (this
    // machine runs Windows PowerShell 5.1 ⇒ logo + copyright + install hint).
    // ONE await on the banner's last element (a second await would starve —
    // the first consumes the frames carrying the whole banner), then assert
    // the rest from the returned bytes. contains-based: conhost renders the
    // banner with absolute cursor moves (`ESC[4;1H` instead of CRLF), so
    // stripped lines can carry leading \r or glue adjacent rows.
    let seen = c.await_output(id, 20, |l| l.contains("Install the latest PowerShell"))?;
    let seen = strip_ansi(&String::from_utf8_lossy(&seen));
    anyhow::ensure!(
        seen.contains("Windows PowerShell")
            && seen.contains("Copyright (C) Microsoft Corporation. All rights reserved."),
        "banner incomplete on fresh spawn: {seen:?}"
    );
    // First-spawn honesty (respawn-seam fix): the banner precedes the first
    // prompt in the byte stream — no real console renders a prompt above its
    // own startup logo. (The field "PS C:\Users> above the banner" was the
    // DEAD lifetime's dangling prompt above the restore seam, pinned by the
    // early-attach assertion below — but the first-spawn order is asserted
    // here so a bootstrap reordering can never reintroduce the shape.)
    if let Some(prompt_at) = seen.find("PS C:\\") {
        let banner_at = seen
            .find("Windows PowerShell")
            .expect("banner presence asserted above");
        anyhow::ensure!(
            banner_at < prompt_at,
            "first spawn must print banner BEFORE the first prompt: {seen:?}"
        );
    }

    // Recognizable old content, then two kill/restart cycles (the user
    // acceptance: "restart the app twice → exactly one banner").
    c.send(&C2D::Input {
        id,
        bytes: b"echo BANNER_OLD_1\r".to_vec(),
    })?;
    c.await_output(id, 20, |l| {
        l.trim_start().starts_with("BANNER_OLD_1") && !l.contains("echo")
    })?;
    for cycle in 0..2 {
        c.send(&C2D::KillTerminal { id })?;
        c.snapshot_until(10, |s| {
            s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
        })?;
        c.send(&C2D::RestartTerminal { id })?;
        c.snapshot_until(15, |s| {
            s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
        })?;
        // EARLY-ATTACH pin (respawn-seam fix — the GUI boot shape): attach
        // BEFORE the respawned shell prints its first prompt. The replay
        // must ALREADY be free of the dead lifetime's bare dangling prompt:
        // the preface-build truncation (`tail_ends_at_bare_prompt`) needs no
        // future prompt to compare against, unlike the attach-time matcher —
        // which is exactly why the field GUI (attaching within ms of boot
        // restore, seconds before a cold pwsh prompts) kept showing the dead
        // `PS C:\>` under the scrollback. Timing-tolerant: if the live
        // prompt DID sneak in first, it must be the only bare prompt and sit
        // on the final content line.
        if cycle == 1 {
            let mut ce = Conn::open()?;
            let _ = ce.first_snapshot()?;
            let early = strip_ansi(&String::from_utf8_lossy(&ce.replay(id)?));
            let elines: Vec<&str> = early.lines().collect();
            let bare: Vec<usize> = elines
                .iter()
                .enumerate()
                .filter(|(_, l)| {
                    let t = l.trim();
                    t.starts_with("PS ") && t.ends_with('>')
                })
                .map(|(i, _)| i)
                .collect();
            let last_content = elines.iter().rposition(|l| !l.trim().is_empty());
            anyhow::ensure!(
                bare.is_empty() || (bare.len() == 1 && Some(bare[0]) == last_content),
                "early attach: dead lifetime's dangling prompt survived at the seam \
                 (bare prompt rows {bare:?}, last content {last_content:?}): {:?}",
                elines
                    .iter()
                    .filter(|l| !l.trim().is_empty())
                    .collect::<Vec<_>>()
            );
        }
        // Let the restored shell print its first prompt — NO banner: the
        // respawn bootstrap is generated bannerless (the next cycle's
        // journal must contain a full lifetime). >3s: a shorter-lived
        // lifetime counts as a FAST EXIT (note_fast_exit) and two in a row
        // push the honest "exited immediately N×" info line into the next
        // preface — real restores live minutes, so the probe must not
        // trigger the crash-loop warning the geometry pin would then trip
        // on (it sits, correctly, above the live prompt).
        std::thread::sleep(Duration::from_millis(3200));
        // Seam GEOMETRY pin (the "~3-row gap above Pulse's prompt row"
        // follow-up): once settled, the live prompt is the LAST content row,
        // sitting directly under the old output — at most one blank row, the
        // spacing an unbroken live session shows (pwsh renders its prompt
        // flush under output). Checked after EVERY cycle: the truncation
        // takes the dead prompt's seam-residue blanks with it and must not
        // eat one more row per restore (BANNER_OLD_1 stays the row above).
        let mut cg = Conn::open()?;
        let _ = cg.first_snapshot()?;
        let gtext = strip_ansi(&String::from_utf8_lossy(&cg.replay(id)?));
        let glines: Vec<&str> = gtext.lines().collect();
        let last = glines
            .iter()
            .rposition(|l| !l.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("cycle {cycle}: empty settled replay"))?;
        anyhow::ensure!(
            glines[last].trim() == "PS C:\\>",
            "cycle {cycle}: last content row must be the live prompt, got {:?}",
            glines[last]
        );
        let prev = glines[..last]
            .iter()
            .rposition(|l| !l.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("cycle {cycle}: nothing above the live prompt"))?;
        let gap = last - prev - 1;
        anyhow::ensure!(
            gap <= 1,
            "cycle {cycle}: {gap} blank rows between the last output and the live \
             prompt (live-session spacing allows at most 1): {:?}",
            &glines[prev..=last]
        );
        anyhow::ensure!(
            glines[prev].trim_start().starts_with("BANNER_OLD_1"),
            "cycle {cycle}: the row above the live prompt must be the old output \
             (trimming must not eat content across cycles), got {:?}",
            glines[prev]
        );
    }

    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let text = strip_ansi(&String::from_utf8_lossy(&c2.replay(id)?));
    let lines: Vec<&str> = text.lines().collect();
    let banners = lines
        .iter()
        .filter(|l| l.trim() == "Windows PowerShell")
        .count();
    anyhow::ensure!(
        banners == 1,
        "expected exactly one banner after two restarts, found {banners}; lines: {:?}",
        lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .collect::<Vec<_>>()
    );
    let old = lines
        .iter()
        .position(|l| l.trim_start().starts_with("BANNER_OLD_1") && !l.contains("echo"))
        .ok_or_else(|| anyhow::anyhow!("old output missing after restarts"))?;
    let banner_at = lines
        .iter()
        .position(|l| l.trim() == "Windows PowerShell")
        .unwrap();
    // Respawn-banner fix: the one surviving banner is the FIRST launch's,
    // ABOVE the old output — a restored terminal looks continuous, never a
    // fresh logo stamped under the seam. (Pre-fix this asserted the
    // opposite: the newest spawn reprinted the banner below old content and
    // the seam dedupe collapsed the older copies — the exact duplicate the
    // field bug reported.)
    anyhow::ensure!(
        banner_at < old,
        "the surviving banner must be the FIRST launch's (above old content): banner at line {banner_at}, old output at {old}"
    );
    // Respawn-seam fix: after everything settles, exactly ONE bare prompt
    // line remains — the live one. Every dead lifetime's dangling prompt was
    // dropped (build-time truncation for the final one, the render-time seam
    // pass for older copies already flanked in the journal). This is the
    // "restored terminal = scrollback + Pulse's prompt row, nothing else"
    // acceptance in text form.
    let bare = lines
        .iter()
        .filter(|l| {
            let t = l.trim();
            t.starts_with("PS ") && t.ends_with('>')
        })
        .count();
    anyhow::ensure!(
        bare == 1,
        "expected exactly one bare prompt (the live one) after two restarts, found {bare}: {:?}",
        lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .collect::<Vec<_>>()
    );
    delete_terminal(&mut c2, id);
    Ok(())
}

/// Hidden diagnosis rig (respawn-banner fix, seam-pollution half): dump the
/// EXACT replay bytes a GUI-shaped sized attach receives after a respawn, so
/// the "bare PS C:\> at the restore seam" artifact can be located in the
/// stream (dead lifetime's dangling prompt vs live re-render vs preface bug).
/// Never in the sweep — run with `--probe banner_diag` against a staging
/// daemon.
fn case_banner_diag() -> anyhow::Result<()> {
    let esc = |b: &[u8]| -> String {
        String::from_utf8_lossy(b)
            .replace('\x1b', "<ESC>")
            .replace('\x07', "<BEL>")
            .replace('\r', "<CR>")
            .replace('\n', "<LF>\n")
    };
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    c.send(&C2D::CreateTerminal {
        spec: NewTerminal {
            name: "__probe_bannerdiag__".into(),
            folder: None,
            kind: TermKind::Shell,
            program: "powershell.exe".into(),
            args: vec![], // banner wanted
            cwd: "C:\\".into(),
            already_launched: false,
            shell_cfg: None,
        },
    })?;
    let state = c.snapshot_until(10, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == "__probe_bannerdiag__" && t.status == TermStatus::Running)
    })?;
    let id = state
        .terminals
        .iter()
        .find(|t| t.name == "__probe_bannerdiag__")
        .unwrap()
        .id;
    // GUI-shaped: sized attach.
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let _ = c.await_output(id, 20, |l| l.contains("Install the latest PowerShell"))?;
    c.send(&C2D::Input {
        id,
        bytes: b"echo DIAG_OLD\r".to_vec(),
    })?;
    c.await_output(id, 20, |l| {
        l.trim_start().starts_with("DIAG_OLD") && !l.contains("echo")
    })?;
    c.send(&C2D::KillTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
    })?;
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(15, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    std::thread::sleep(Duration::from_millis(2500));

    // Fresh conn, attach at the SAME size the terminal is running at.
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    c2.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let same = loop {
        match c2.recv() {
            Ok(D2C::Replay { id: rid, bytes }) if rid == id => break bytes,
            Ok(_) => {}
            Err(e) => anyhow::bail!("no same-size replay: {e}"),
        }
    };
    println!("\n===== REPLAY same-size (120x30) =====\n{}", esc(&same));

    // Fresh conn, attach at a DIFFERENT size (the boot-attach shape: the GUI
    // window rarely matches the daemon-restore grid).
    let mut c3 = Conn::open()?;
    let _ = c3.first_snapshot()?;
    c3.send(&C2D::Attach { id, cols: 100, rows: 26 })?;
    let diff = loop {
        match c3.recv() {
            Ok(D2C::Replay { id: rid, bytes }) if rid == id => break bytes,
            Ok(_) => {}
            Err(e) => anyhow::bail!("no diff-size replay: {e}"),
        }
    };
    println!("\n===== REPLAY resized (100x26) =====\n{}", esc(&diff));
    // Give the shell a moment to repaint at the new size, then dump the
    // follow-up Output frames (the resize re-render the mirror sees).
    std::thread::sleep(Duration::from_millis(1500));
    let mut post: Vec<u8> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match c3.recv() {
            Ok(D2C::Output { id: rid, bytes }) if rid == id => post.extend_from_slice(&bytes),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    println!("\n===== post-resize Output frames =====\n{}", esc(&post));
    delete_terminal(&mut c3, id);
    Ok(())
}

use crate::strip::AnsiStripper;

/// Strip CSI (ESC [ … final), OSC (ESC ] … BEL/ST), and bare ESC-x sequences
/// so probe assertions can reason about plain text lines.
fn strip_ansi(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0x1b {
            i += 1;
            match b.get(i) {
                Some(b'[') => {
                    i += 1;
                    while i < b.len() && !(0x40..=0x7e).contains(&b[i]) {
                        i += 1;
                    }
                    i += 1; // final byte
                }
                Some(b']') => {
                    i += 1;
                    while i < b.len() && b[i] != 0x07 {
                        if b[i] == 0x1b && b.get(i + 1) == Some(&b'\\') {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    i += 1; // BEL or the '\' of ST
                }
                Some(_) => i += 1, // ESC x (e.g. ESC =)
                None => {}
            }
        } else {
            out.push(b[i] as char);
            i += 1;
        }
    }
    out
}

/// With two clients attached, only one sends Resize; the daemon's stored grid
/// must reflect exactly that client's size (low-priority sanity check).
fn case_resize_owner() -> anyhow::Result<()> {
    let mut a = Conn::open()?;
    let _ = a.first_snapshot()?;
    let mut b = Conn::open()?;
    let _ = b.first_snapshot()?;
    let id = create_probe_terminal(&mut a, "__probe_resize__")?;
    a.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    b.send(&C2D::Attach { id, cols: 0, rows: 0 })?;

    a.send(&C2D::Resize { id, cols: 101, rows: 37 })?;
    std::thread::sleep(Duration::from_millis(200));
    // Resize does not broadcast; a rename forces a snapshot carrying last_*.
    a.send(&C2D::RenameTerminal {
        id,
        name: "__probe_resize__".into(),
    })?;
    a.snapshot_until(5, |s| {
        s.terminal(id)
            .is_some_and(|t| t.last_cols == 101 && t.last_rows == 37)
    })?;

    drop(b);
    delete_terminal(&mut a, id);
    Ok(())
}

fn case_folders() -> anyhow::Result<()> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;

    c.send(&C2D::CreateFolder {
        name: "__probe_folder__".into(),
    })?;
    let state = c.snapshot_until(5, |s| {
        s.folders.iter().any(|f| f.name == "__probe_folder__")
    })?;
    let fid = state
        .folders
        .iter()
        .find(|f| f.name == "__probe_folder__")
        .unwrap()
        .id;

    let tid = create_probe_terminal(&mut c, "__probe_folder_term__")?;

    // Move terminal into the folder.
    c.send(&C2D::MoveTerminal {
        id: tid,
        folder: Some(fid),
    })?;
    c.snapshot_until(5, |s| {
        s.terminal(tid).is_some_and(|t| t.folder == Some(fid))
    })?;

    // Bug B: reorder coverage. A second member joins the folder (appended
    // after tid), then ReorderTerminal{delta:-1} must swap the pair's
    // sidebar order (D6: presentation sorts by `order` alone).
    let tid2 = create_probe_terminal(&mut c, "__probe_folder_term2__")?;
    c.send(&C2D::MoveTerminal {
        id: tid2,
        folder: Some(fid),
    })?;
    c.snapshot_until(5, |s| {
        s.terminal(tid2).is_some_and(|t| t.folder == Some(fid))
    })?;
    c.send(&C2D::ReorderTerminal { id: tid2, delta: -1 })?;
    c.snapshot_until(5, |s| {
        match (s.terminal(tid), s.terminal(tid2)) {
            (Some(a), Some(b)) => b.order < a.order,
            _ => false,
        }
    })?;

    // Bug B: MoveFolder{delta:1} must swap folder order with a second
    // folder created after (and therefore ordered below) the first.
    c.send(&C2D::CreateFolder {
        name: "__probe_folder_b__".into(),
    })?;
    let state = c.snapshot_until(5, |s| {
        s.folders.iter().any(|f| f.name == "__probe_folder_b__")
    })?;
    let fid2 = state
        .folders
        .iter()
        .find(|f| f.name == "__probe_folder_b__")
        .unwrap()
        .id;
    c.send(&C2D::MoveFolder { id: fid, delta: 1 })?;
    c.snapshot_until(5, |s| {
        let a = s.folders.iter().find(|f| f.id == fid);
        let b = s.folders.iter().find(|f| f.id == fid2);
        match (a, b) {
            (Some(a), Some(b)) => b.order < a.order,
            _ => false,
        }
    })?;
    c.send(&C2D::DeleteFolder { id: fid2 })?;
    c.snapshot_until(5, |s| !s.folders.iter().any(|f| f.id == fid2))?;

    // Rename the folder.
    c.send(&C2D::RenameFolder {
        id: fid,
        name: "__probe_folder_renamed__".into(),
    })?;
    c.snapshot_until(5, |s| {
        s.folders.iter().any(|f| f.id == fid && f.name == "__probe_folder_renamed__")
    })?;

    // Delete the folder: both members must be reparented to none.
    c.send(&C2D::DeleteFolder { id: fid })?;
    c.snapshot_until(5, |s| {
        !s.folders.iter().any(|f| f.id == fid)
            && s.terminal(tid).is_some_and(|t| t.folder.is_none())
            && s.terminal(tid2).is_some_and(|t| t.folder.is_none())
    })?;

    delete_terminal(&mut c, tid);
    delete_terminal(&mut c, tid2);
    Ok(())
}

fn case_backpressure() -> anyhow::Result<()> {
    // Client A attaches to a flooding terminal and then stops reading.
    let mut a = Conn::open()?;
    let _ = a.first_snapshot()?;
    let flood = create_probe_terminal(&mut a, "__probe_flood__")?;
    a.send(&C2D::Attach { id: flood, cols: 0, rows: 0 })?;
    // Kick off a large burst of output, then never read A again.
    a.send(&C2D::Input {
        id: flood,
        bytes: b"1..8000 | ForEach-Object { \"backpressure line $_\" }\r".to_vec(),
    })?;
    // A deliberately stops draining its socket here.

    std::thread::sleep(Duration::from_millis(500));

    // Client B must stay fully live while A is wedged.
    let mut b = Conn::open()?;
    let _ = b.first_snapshot()?;
    let started = Instant::now();
    let bid = create_probe_terminal(&mut b, "__probe_bp_live__")?;
    anyhow::ensure!(
        started.elapsed() < Duration::from_secs(5),
        "client B was starved by the wedged client A"
    );

    // B keeps receiving output too.
    b.send(&C2D::Attach { id: bid, cols: 0, rows: 0 })?;
    b.send(&C2D::Input {
        id: bid,
        bytes: b"echo B_ALIVE_MARKER\r".to_vec(),
    })?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen = false;
    while Instant::now() < deadline {
        if let Ok(D2C::Output { id: rid, bytes }) = b.recv() {
            if rid == bid && String::from_utf8_lossy(&bytes).contains("B_ALIVE_MARKER") {
                seen = true;
                break;
            }
        }
    }
    anyhow::ensure!(seen, "client B stopped receiving output while A was wedged");

    delete_terminal(&mut b, flood);
    delete_terminal(&mut b, bid);
    drop(a);
    Ok(())
}

fn case_peb() -> anyhow::Result<()> {
    // Reads this process's own cwd through the PEB path and compares to the real
    // cwd, validating the 0x38 CurrentDirectory offset on this build/runtime.
    anyhow::ensure!(
        crate::daemon::verify_peb_offset(),
        "PEB CurrentDirectory offset self-check failed"
    );
    Ok(())
}

fn case_tracker() -> anyhow::Result<()> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_tracker__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    // The PowerShell prompt wrapper emits OSC 9;9;<location> after this cd; the
    // daemon's raw scanner captures it and the tracker folds it into live_cwd.
    c.send(&C2D::Input {
        id,
        bytes: b"cd C:\\Windows\r".to_vec(),
    })?;
    std::thread::sleep(Duration::from_secs(3)); // several 300ms tracker ticks
    let state: SharedState = serde_json::from_slice(&std::fs::read(state_path())?)?;
    let t = state
        .terminals
        .iter()
        .find(|t| t.name == "__probe_tracker__")
        .ok_or_else(|| anyhow::anyhow!("terminal missing from state"))?;
    let cwd = t
        .live_cwd
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("live_cwd not captured by tracker"))?;
    let s = cwd.to_string_lossy().to_lowercase();
    anyhow::ensure!(
        s.trim_end_matches(['\\', '/']).ends_with("windows"),
        "live_cwd did not follow the shell's cd: {s}"
    );
    delete_terminal(&mut c, id);
    Ok(())
}

// ───────────────────── resize / reopen stress support ─────────────────────

/// Accurate length of a possibly-open file. `fs::metadata` can serve a stale
/// size on Windows while an append handle is open; a fresh handle cannot.
fn file_len(path: &std::path::Path) -> u64 {
    std::fs::File::open(path)
        .and_then(|f| f.metadata())
        .map(|m| m.len())
        .unwrap_or(0)
}

fn daemon_log_len() -> u64 {
    file_len(&crate::state::daemon_log_path())
}

/// daemon.log content appended since `from` (a byte offset).
fn log_since(from: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(crate::state::daemon_log_path()) else {
        return String::new();
    };
    let _ = f.seek(SeekFrom::Start(from));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// No daemon thread panicked since `from` (a daemon.log byte offset).
fn ensure_no_new_panics(from: u64) -> anyhow::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(crate::state::daemon_log_path()) else {
        return Ok(());
    };
    let _ = f.seek(SeekFrom::Start(from));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    anyhow::ensure!(
        !text.contains("panicked"),
        "daemon.log gained a panic during the case:\n{}",
        text.lines()
            .filter(|l| l.contains("panicked"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    Ok(())
}

/// Ask the daemon for its per-session size views (headless Term / PTY /
/// state) via the file-based DebugDump reply.
fn debug_dump(c: &mut Conn) -> anyhow::Result<Vec<DebugTermInfo>> {
    let path = crate::state::data_dir().join("debug_dump.json");
    let _ = std::fs::remove_file(&path);
    c.send(&C2D::DebugDump)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(v) = serde_json::from_slice(&bytes) {
                return Ok(v);
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    anyhow::bail!("daemon never wrote debug_dump.json")
}

struct NullListener;
impl alacritty_terminal::event::EventListener for NullListener {
    fn send_event(&self, _: alacritty_terminal::event::Event) {}
}

/// Reconstruct the screen a reopened GUI would show: feed `bytes` through a
/// fresh VT parser + grid at `cols`×`rows` (exactly the attach/replay path)
/// and return every row, scrollback then screen, right-trimmed.
/// Parse a byte stream into a grid at (cols, rows) and return the text of the
/// line the cursor ends on. Proves the serialized cursor placement is
/// height-independent: at ANY client height, the cursor must land on the
/// prompt line, not float mid-screen.
fn parse_cursor_line(bytes: &[u8], cols: u16, rows: u16) -> String {
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::Column;
    use alacritty_terminal::term::{self, test::TermSize, Term};

    let mut term = Term::new(
        term::Config {
            scrolling_history: 5000,
            ..term::Config::default()
        },
        &TermSize::new(cols as usize, rows as usize),
        NullListener,
    );
    // Immediate (non-deferring) parser: a replay tail could end inside a
    // DECSET 2026 sync block, which the default parser would hold back.
    let mut parser = crate::daemon::ImmediateProcessor::new();
    parser.advance(&mut term, bytes);
    let cur = term.grid().cursor.point;
    let row = &term.grid()[cur.line];
    let mut s = String::with_capacity(cols as usize);
    for c in 0..term.columns() {
        s.push(row[Column(c)].c);
    }
    s.trim_end().to_string()
}

fn parse_screen(bytes: &[u8], cols: u16, rows: u16) -> Vec<String> {
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::{self, test::TermSize, Term};

    let mut term = Term::new(
        term::Config {
            scrolling_history: 5000,
            ..term::Config::default()
        },
        &TermSize::new(cols as usize, rows as usize),
        NullListener,
    );
    let mut parser = crate::daemon::ImmediateProcessor::new();
    parser.advance(&mut term, bytes);
    let hist = term.grid().history_size() as i32;
    let mut out = Vec::new();
    for l in -hist..term.screen_lines() as i32 {
        let row = &term.grid()[Line(l)];
        let mut s = String::with_capacity(cols as usize);
        for c in 0..term.columns() {
            s.push(row[Column(c)].c);
        }
        out.push(s.trim_end().to_string());
    }
    out
}

/// Adversarial C2D::Resize sequences — rapid alternation, same-size repeats,
/// degenerate/hostile sizes (0, 1, 65535: must be clamped, never crash), and
/// resizes during an output storm — then assert the daemon is healthy, all
/// three size views (headless Term, PTY, state.json) agree on the final size,
/// the shell still round-trips input, and a fresh attach replays a coherent
/// screen at that size.
fn case_resize_stress() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_rstress__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;

    // Rapid alternation: every message is a real size change.
    for i in 0..40u16 {
        let (cols, rows) = if i % 2 == 0 { (120, 40) } else { (81, 25) };
        c.send(&C2D::Resize { id, cols, rows })?;
    }
    // Same-size repeats: must not thrash ConPTY or fsync state.json.
    for _ in 0..40 {
        c.send(&C2D::Resize { id, cols: 101, rows: 31 })?;
    }
    // Degenerate and hostile sizes: unclamped, 0/1 underflow alacritty's grid
    // indices and 65535² tries to allocate billions of cells in the broker.
    for (cols, rows) in [
        (0, 0),
        (1, 1),
        (0, 50),
        (50, 0),
        (u16::MAX, u16::MAX),
        (2, 2),
        (1000, 2),
        (2, 1000),
    ] {
        c.send(&C2D::Resize { id, cols, rows })?;
    }
    // Resizes racing a live output storm.
    c.send(&C2D::Input {
        id,
        bytes: b"1..2000 | ForEach-Object { \"storm line $_\" }\r".to_vec(),
    })?;
    for i in 0..30u16 {
        let (cols, rows) = if i % 2 == 0 { (90, 30) } else { (140, 45) };
        c.send(&C2D::Resize { id, cols, rows })?;
        std::thread::sleep(Duration::from_millis(10));
    }
    // Settle on a recognizable final size.
    c.send(&C2D::Resize { id, cols: 137, rows: 33 })?;

    // An input round-trip proves the whole pipeline (client loop → PTY →
    // shell → ConPTY → reader → journal → fanout) survived. Messages on one
    // connection are processed in order, so once the marker echoes, every
    // Resize above has been applied.
    c.send(&C2D::Input {
        id,
        bytes: b"echo RSTRESS_OK_7731\r".to_vec(),
    })?;
    c.await_output(id, 60, |l| {
        l.contains("RSTRESS_OK_7731") && !l.contains("echo")
    })?;

    // All three size views must agree on the final size.
    let dump = debug_dump(&mut c)?;
    let e = dump
        .iter()
        .find(|e| e.id == id)
        .ok_or_else(|| anyhow::anyhow!("terminal missing from debug dump"))?;
    anyhow::ensure!(
        (e.term_cols, e.term_rows) == (137, 33)
            && (e.pty_cols, e.pty_rows) == (137, 33)
            && (e.state_cols, e.state_rows) == (137, 33),
        "size views diverged after storm: term {}x{}, pty {}x{}, state {}x{}",
        e.term_cols,
        e.term_rows,
        e.pty_cols,
        e.pty_rows,
        e.state_cols,
        e.state_rows
    );

    // state.json on disk agrees too (that's what a reboot respawns from).
    let state: SharedState = serde_json::from_slice(&std::fs::read(state_path())?)?;
    let t = state
        .terminal(id)
        .ok_or_else(|| anyhow::anyhow!("terminal missing from state.json"))?;
    anyhow::ensure!(
        (t.last_cols, t.last_rows) == (137, 33),
        "state.json stale after storm: {}x{}",
        t.last_cols,
        t.last_rows
    );

    // Reopen path: a fresh attach must replay a screen in which the marker
    // reconstructs as an intact row at the final grid size.
    drop(c);
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let replay = c2.replay(id)?;
    let rows_txt = parse_screen(&replay, 137, 33);
    anyhow::ensure!(
        rows_txt
            .iter()
            .any(|l| l.trim_start().starts_with("RSTRESS_OK_7731") && !l.contains("echo")),
        "replayed screen lost the marker row ({} bytes replayed)",
        replay.len()
    );

    c2.assert_alive()?;
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c2, id);
    Ok(())
}

/// Restart×Resize and kill×Resize races from two clients. A Resize landing
/// while the process is mid-spawn used to be silently lost by the PTY and
/// headless Term (only state was updated); the daemon now applies state's
/// size to the fresh session before publishing it, so the three views must
/// always converge. Also: Resize/Input aimed at a deleted terminal are inert.
fn case_resize_race() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut a = Conn::open()?;
    let _ = a.first_snapshot()?;
    let mut b = Conn::open()?;
    let _ = b.first_snapshot()?;
    let id = create_probe_terminal(&mut a, "__probe_rrace__")?;

    for i in 0..5u16 {
        a.send(&C2D::KillTerminal { id })?;
        a.snapshot_until(10, |s| {
            s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
        })?;
        // Fire restart and resize from different clients so the daemon can
        // interleave them at any point of the (slow) ConPTY spawn.
        let (cols, rows) = (61 + i * 7, 21 + i);
        b.send(&C2D::RestartTerminal { id })?;
        a.send(&C2D::Resize { id, cols, rows })?;
        a.snapshot_until(10, |s| {
            s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
        })?;
        std::thread::sleep(Duration::from_millis(300));
        let dump = debug_dump(&mut a)?;
        let e = dump
            .iter()
            .find(|e| e.id == id)
            .ok_or_else(|| anyhow::anyhow!("terminal missing from debug dump (iter {i})"))?;
        anyhow::ensure!(
            (e.term_cols, e.term_rows) == (e.state_cols, e.state_rows)
                && (e.pty_cols, e.pty_rows) == (e.state_cols, e.state_rows),
            "iter {i}: size views diverged: term {}x{}, pty {}x{}, state {}x{}",
            e.term_cols,
            e.term_rows,
            e.pty_cols,
            e.pty_rows,
            e.state_cols,
            e.state_rows
        );
    }

    // A resize storm racing a kill must not wedge or panic anything.
    for j in 0..20u16 {
        a.send(&C2D::Resize {
            id,
            cols: 70 + j,
            rows: 20 + (j % 5),
        })?;
        if j == 10 {
            b.send(&C2D::KillTerminal { id })?;
        }
    }
    a.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
    })?;

    // Resize/Input aimed at a deleted terminal must be inert and harmless.
    delete_terminal(&mut a, id);
    for _ in 0..10 {
        a.send(&C2D::Resize { id, cols: 80, rows: 24 })?;
        a.send(&C2D::Input {
            id,
            bytes: b"echo ghost\r".to_vec(),
        })?;
    }
    a.assert_alive()?;
    let state: SharedState = serde_json::from_slice(&std::fs::read(state_path())?)?;
    anyhow::ensure!(
        state.terminal(id).is_none(),
        "deleted terminal reappeared in state"
    );
    anyhow::ensure!(
        !crate::state::journals_dir()
            .join(format!("{id}.log"))
            .exists(),
        "journal for deleted terminal exists"
    );
    ensure_no_new_panics(log0)?;
    drop(b);
    Ok(())
}

/// Deleting a terminal mid-output-storm: the dying session's reader thread
/// keeps draining buffered ConPTY output after the kill; the journal file
/// must be deleted and STAY deleted (the lazy-open in the output path used to
/// resurrect it — 133 orphan journals were found on this machine).
fn case_journal_reap() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_reap__")?;
    // A long storm so plenty of output is still in flight at delete time.
    c.send(&C2D::Input {
        id,
        bytes: b"1..20000 | ForEach-Object { \"reap flood line $_\" }\r".to_vec(),
    })?;
    std::thread::sleep(Duration::from_millis(400)); // storm well underway
    c.send(&C2D::DeleteTerminal { id })?;
    c.snapshot_until(10, |s| s.terminal(id).is_none())?;

    let path = crate::state::journals_dir().join(format!("{id}.log"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    anyhow::ensure!(!path.exists(), "journal file was not deleted");
    // The resurrection window is the tail of buffered reader output — give it
    // ample time to prove the file stays gone.
    std::thread::sleep(Duration::from_millis(1200));
    anyhow::ensure!(!path.exists(), "journal file resurrected after delete");
    c.assert_alive()?;
    ensure_no_new_panics(log0)?;
    Ok(())
}

/// Push a journal past the 2MB replay cap, then reopen: the replayed tail
/// must respect the cap and still reconstruct a screen ending with the
/// latest output (the cap cut lands on a line boundary).
fn case_replay_cap() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_cap__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    // ~2.7MB of output (1350 × 2000 chars), then an end marker; the shell
    // runs the queued commands in order.
    c.send(&C2D::Input {
        id,
        bytes: b"1..1350 | ForEach-Object { 'C' * 2000 }\r".to_vec(),
    })?;
    c.send(&C2D::Input {
        id,
        bytes: b"echo CAP_END_4413\r".to_vec(),
    })?;
    c.await_output(id, 120, |l| l.contains("CAP_END_4413") && !l.contains("echo"))?;

    let jlen = file_len(&crate::state::journals_dir().join(format!("{id}.log")));
    anyhow::ensure!(
        jlen > 2 * 1024 * 1024,
        "journal too small to exercise the replay cap ({jlen} bytes)"
    );

    drop(c);
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let replay = c2.replay(id)?;
    anyhow::ensure!(
        replay.len() as u64 <= 2 * 1024 * 1024,
        "replay exceeds the cap: {} bytes",
        replay.len()
    );
    let rows_txt = parse_screen(&replay, 160, 42);
    anyhow::ensure!(
        rows_txt
            .iter()
            .any(|l| l.trim_start().starts_with("CAP_END_4413") && !l.contains("echo")),
        "reopened screen lost the trailing marker ({} bytes replayed)",
        replay.len()
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c2, id);
    Ok(())
}

/// Keyboard fidelity end-to-end through a REAL PSReadLine. Asserts the
/// premise (conhost requests DECSET 9001 win32-input-mode), then that a
/// win32-encoded Ctrl+Backspace deletes a whole word (PSReadLine
/// BackwardKillWord — impossible over lossy VT bytes), and that a win32
/// Ctrl+C interrupts a running command, exactly as from Windows Terminal.
fn case_keys() -> anyhow::Result<()> {
    use egui::{Key, Modifiers};

    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_keys__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;

    // Prompt up, and the stream (replay trailer or live re-assert) must carry
    // the ?9001h request the client-side encoder keys off.
    let seen = c.await_output(id, 20, |l| l.trim_start().starts_with("PS C:\\"))?;
    let mut scan = crate::win32_input::ModeScanner::new();
    anyhow::ensure!(
        scan.feed(&seen) == Some(true),
        "stream never carried the win32-input-mode request (?9001h)"
    );

    // Type a command as plain text (the passthrough path), kill the last word
    // with a win32 Ctrl+Backspace, and run what remains.
    c.send(&C2D::Input {
        id,
        bytes: b"echo KEYS_AAA KEYS_BBB".to_vec(),
    })?;
    std::thread::sleep(Duration::from_millis(400));
    let cbk = crate::win32_input::encode_key(Key::Backspace, Modifiers::CTRL)
        .expect("ctrl+backspace encodes");
    c.send(&C2D::Input { id, bytes: cbk })?;
    std::thread::sleep(Duration::from_millis(200));
    c.send(&C2D::Input {
        id,
        bytes: b"\r".to_vec(),
    })?;
    let all = c.await_output(id, 20, |l| l.trim() == "KEYS_AAA")?;
    let text = strip_ansi(&String::from_utf8_lossy(&all));
    anyhow::ensure!(
        !text.lines().any(|l| l.trim() == "KEYS_AAA KEYS_BBB"),
        "Ctrl+Backspace did not delete the word (echo printed both tokens)"
    );

    // Interrupt: a win32 Ctrl+C must stop a running ping. The follow-up echo
    // only ever executes if the prompt came back.
    c.send(&C2D::Input {
        id,
        bytes: b"ping -t 127.0.0.1\r".to_vec(),
    })?;
    c.await_output(id, 20, |l| l.contains("Reply from 127.0.0.1"))?;
    let cc = crate::win32_input::encode_key(Key::C, Modifiers::CTRL).expect("ctrl+c encodes");
    c.send(&C2D::Input { id, bytes: cc })?;
    std::thread::sleep(Duration::from_millis(500));
    c.send(&C2D::Input {
        id,
        bytes: b"echo KEYS_INT_OK\r".to_vec(),
    })?;
    c.await_output(id, 25, |l| l.trim() == "KEYS_INT_OK")?;

    delete_terminal(&mut c, id);
    Ok(())
}

/// r3 lock-discipline pin: a huge paste into a terminal whose foreground app
/// has stopped reading console input must never stall OTHER clients' typing.
/// Pre-fix, C2D::Input wrote to the ConPTY pipe while holding the GLOBAL
/// sessions mutex (edition-2021 if-let temporary); once the stuck terminal's
/// input path backed up, the pasting conn thread wedged INSIDE the lock and
/// every other connection's Input — plus the tracker tick, spawns, kills —
/// blocked until the stuck app read a byte. Post-fix the writer Arc is cloned
/// out and the write happens outside the lock, so the wedge is confined to
/// the pasting connection. Two real connections; the paste rides GUI-sized
/// 64KiB frames with no newline (nothing ever executes).
fn case_paste_stuck_child() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;

    // The daemon's conhost children before/after the stuck spawn — the delta
    // is the stuck terminal's conhost (spawn() documents conhosts as direct
    // daemon children).
    let conhosts = |daemon_pid: u32| -> Vec<u32> {
        crate::daemon::procinfo::snapshot_processes()
            .into_iter()
            .filter(|(_, ppid, exe)| *ppid == daemon_pid && exe.eq_ignore_ascii_case("conhost.exe"))
            .map(|(pid, _, _)| pid)
            .collect()
    };
    let before: Vec<u32> = conhosts(info.pid);

    // Conn A owns the stuck terminal and fires the paste from a helper
    // thread (its socket may legitimately wedge with the conn thread — the
    // fix bounds the damage to conn A, not to other clients).
    let mut a = Conn::open()?;
    let _ = a.first_snapshot()?;
    let stuck = create_probe_terminal(&mut a, "__probe_paste_stuck__")?;
    a.send(&C2D::Attach { id: stuck, cols: 0, rows: 0 })?;
    a.await_output(stuck, 20, |l| l.trim_start().starts_with("PS "))?;
    let stuck_conhost = conhosts(info.pid)
        .into_iter()
        .find(|p| !before.contains(p))
        .ok_or_else(|| anyhow::anyhow!("could not identify the stuck terminal's conhost"))?;

    let mut b = Conn::open()?;
    let _ = b.first_snapshot()?;
    let live = create_probe_terminal(&mut b, "__probe_paste_live__")?;
    b.send(&C2D::Attach { id: live, cols: 0, rows: 0 })?;
    b.await_output(live, 20, |l| l.trim_start().starts_with("PS "))?;

    // Freeze the stuck terminal's conhost — the ConPTY input pipe's only
    // reader stops, so the paste below fills the pipe and the daemon-side
    // write_all genuinely blocks (a merely-idle shell doesn't wedge:
    // conhost's input buffer keeps absorbing translated records).
    suspend_process(stuck_conhost, true)?;

    // 1MB of 'a' in GUI-sized 64KiB Input frames, no newline (nothing ever
    // executes). Plenty to fill a pipe measured in KBs.
    let paster = std::thread::spawn(move || {
        let chunk = vec![b'a'; 64 * 1024];
        for _ in 0..16 {
            if a
                .send(&C2D::Input {
                    id: stuck,
                    bytes: chunk.clone(),
                })
                .is_err()
            {
                break;
            }
        }
    });

    // Let the write wedge, then prove a DIFFERENT connection still types
    // with echo. Pre-fix this stalls: the wedged conn thread holds the
    // GLOBAL sessions mutex and conn B's Input blocks on it.
    std::thread::sleep(Duration::from_millis(1500));
    let t0 = Instant::now();
    b.send(&C2D::Input {
        id: live,
        bytes: b"echo PASTE_LIVE_OK\r".to_vec(),
    })?;
    let echo = b.await_output(live, 10, |l| l.trim() == "PASTE_LIVE_OK");
    let echo_ms = t0.elapsed().as_millis();
    // ALWAYS thaw before judging, so even a failing run leaves the daemon
    // un-wedged (the resumed conhost drains the pipe, the blocked write
    // completes, cleanup below proceeds).
    let _ = suspend_process(stuck_conhost, false);
    echo?;
    println!("(echo beside wedged 1MB paste: {echo_ms}ms) ");

    // Cleanup through conn B.
    b.send(&C2D::KillTerminal { id: stuck })?;
    std::thread::sleep(Duration::from_millis(500));
    delete_terminal(&mut b, stuck);
    delete_terminal(&mut b, live);
    let _ = paster.join();
    ensure_no_new_panics(log0)?;
    Ok(())
}

/// Suspend (`freeze`=true) or resume every thread of `pid` via Toolhelp —
/// probe-only plumbing for `paste_stuck_child`'s frozen-conhost scenario.
fn suspend_process(pid: u32, freeze: bool) -> anyhow::Result<()> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows::Win32::System::Threading::{
        OpenThread, ResumeThread, SuspendThread, THREAD_SUSPEND_RESUME,
    };
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)?;
        let mut te = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut touched = 0u32;
        if Thread32First(snap, &mut te).is_ok() {
            loop {
                if te.th32OwnerProcessID == pid {
                    if let Ok(h) = OpenThread(THREAD_SUSPEND_RESUME, false, te.th32ThreadID) {
                        if freeze {
                            SuspendThread(h);
                        } else {
                            ResumeThread(h);
                        }
                        touched += 1;
                        let _ = CloseHandle(h);
                    }
                }
                if Thread32Next(snap, &mut te).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        anyhow::ensure!(touched > 0, "no threads of pid {pid} could be opened");
    }
    Ok(())
}

/// Keystroke-echo latency through a real PSReadLine session — the daemon half
/// of the typing pipeline (probe client → daemon → ConPTY → conhost echo →
/// reader → ingest → fanout → client), the same path every GUI keystroke
/// takes. Two regimes:
///   • paced (10 chars/s): per-char round trip; p95 must stay under 150ms.
///   • sustained (30 chars/s for ~3s): after the LAST char is sent, the final
///     echo must land within 400ms. A queue anywhere on the path (Nagle,
///     an unflushed writer, a resettable debounce) can pass the paced phase
///     and still fail this one — it is exactly the reported "I stop typing
///     and it keeps typing" symptom.
fn case_latency() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_latency__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    c.await_output(id, 20, |l| l.trim_start().starts_with("PS "))?;

    // Dedicated reader: timestamp every Output frame for `id` the moment it
    // arrives. Blocking reads (the 3s timeout is cleared — SO_RCVTIMEO is
    // per-socket, shared with the clone); the thread exits when the case
    // drops the connection. The main thread MUST NOT recv() past this point
    // or frames would split between the two readers.
    let mut rstream = c.stream.try_clone()?;
    rstream.set_read_timeout(None)?;
    let (tx, rx) = std::sync::mpsc::channel::<Instant>();
    std::thread::spawn(move || {
        while let Ok(msg) = read_frame::<_, D2C>(&mut rstream) {
            if let D2C::Output { id: rid, .. } = msg {
                if rid == id && tx.send(Instant::now()).is_err() {
                    break;
                }
            }
        }
    });

    // Warmup: PSReadLine JITs its key-handling path on the first keystroke;
    // keep that one-off cost out of the measurement.
    c.send(&C2D::Input { id, bytes: b"z".to_vec() })?;
    let _ = rx.recv_timeout(Duration::from_secs(3));
    c.send(&C2D::Input { id, bytes: vec![0x1b] })?; // ESC clears the line
    while rx.recv_timeout(Duration::from_millis(600)).is_ok() {}

    // Paced phase: 40 single chars at 10/s; RTT = send → first echo frame.
    let mut rtts_ms: Vec<u64> = Vec::new();
    for i in 0..40u32 {
        let sent = Instant::now();
        c.send(&C2D::Input {
            id,
            bytes: vec![b'a' + (i % 26) as u8],
        })?;
        let arrival = rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| anyhow::anyhow!("paced char {i}: echo never arrived"))?;
        rtts_ms.push(arrival.saturating_duration_since(sent).as_millis() as u64);
        // Absorb follow-up render frames inside this char's 100ms slot so
        // they can't be mistaken for the next char's echo.
        while let Some(left) = Duration::from_millis(100).checked_sub(sent.elapsed()) {
            let _ = rx.recv_timeout(left);
        }
    }
    // Full per-char vector in SEND ORDER (pre-sort): the repeatable one-time
    // ~0.44s early-echo stall (r3 latency 4) shows up as one slow index —
    // a constant offset from spawn across runs means shell-side one-time
    // init (PSReadLine/.NET), a moving one means look at daemon.log.
    println!("[latency] paced rtts_ms by index: {rtts_ms:?}");
    rtts_ms.sort_unstable();
    let p50 = rtts_ms[rtts_ms.len() / 2];
    let p95 = rtts_ms[rtts_ms.len() * 95 / 100];
    let max = *rtts_ms.last().unwrap();

    // Clear the line, settle.
    c.send(&C2D::Input { id, bytes: vec![0x1b] })?;
    while rx.recv_timeout(Duration::from_millis(600)).is_ok() {}

    // Sustained phase: 90 chars at ~30/s. The probe only clocks the tail —
    // any backlog built while typing shows up as echo still arriving after
    // the last send.
    let start = Instant::now();
    let mut last_send = start;
    for i in 0..90u32 {
        let due = start + Duration::from_millis(i as u64 * 33);
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
        last_send = Instant::now();
        c.send(&C2D::Input {
            id,
            bytes: vec![b'a' + (i % 26) as u8],
        })?;
    }
    let mut last_arrival: Option<Instant> = None;
    let mut frames = 0u32;
    while let Ok(t) = rx.recv_timeout(Duration::from_millis(600)) {
        last_arrival = Some(t);
        frames += 1;
    }
    let last_arrival =
        last_arrival.ok_or_else(|| anyhow::anyhow!("sustained phase: no echo at all"))?;
    let drain_ms = last_arrival.saturating_duration_since(last_send).as_millis() as u64;

    println!();
    println!(
        "[latency] paced(10cps) p50={p50}ms p95={p95}ms max={max}ms | sustained(30cps) drain_after_last_key={drain_ms}ms frames={frames}"
    );

    anyhow::ensure!(p95 < 150, "paced echo p95 {p95}ms ≥ 150ms — typing lags");
    anyhow::ensure!(
        drain_ms < 400,
        "echo kept arriving {drain_ms}ms after the last key — output is queuing behind sustained typing"
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Output-smoothness measurement + sanity: push ~50MB through one session and
/// assert the whole pipeline (PTY → reader → journal → fanout → client)
/// survives to an in-order end sentinel. Prints wall time, daemon CPU time,
/// received bytes, and throughput so before/after builds can be compared —
/// the numbers are reported, not asserted (they are machine-dependent).
/// Also reports whether ConPTY passes DECSET 2026 (synchronized output)
/// through to us — informational, it depends on the inbox conhost build.
fn case_flood() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_flood50__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    // Wait for the prompt so shell startup stays out of the measurement.
    c.await_output(id, 20, |l| l.trim_start().starts_with("PS "))?;

    let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let cpu0 = crate::daemon::process_cpu_ms(info.pid).unwrap_or(0);
    let t0 = Instant::now();

    // A raw BSU/ESU pair: if the bytes survive to our reader, the platform
    // passes synchronized output through and the GUI can present atomically.
    c.send(&C2D::Input {
        id,
        bytes: b"[Console]::Out.Write(\"$([char]27)[?2026hSYNC_2026_PROBE$([char]27)[?2026l`n\")\r"
            .to_vec(),
    })?;
    // ~50MB in 1MB console writes, then an end sentinel. The shell runs the
    // queued commands in order, so seeing the sentinel proves nothing was
    // dropped or reordered on the way to this client.
    c.send(&C2D::Input {
        id,
        bytes: b"$s=('X'*199+\"`n\")*5000; for($i=0;$i -lt 50;$i++){[Console]::Out.Write($s)}; [Console]::Out.Write(\"FLOOD_DONE_9911`n\")\r"
            .to_vec(),
    })?;
    let collected = c.await_output(id, 240, |l| l.trim() == "FLOOD_DONE_9911")?;
    let wall = t0.elapsed();
    let cpu1 = crate::daemon::process_cpu_ms(info.pid).unwrap_or(cpu0);

    let sync_2026 = collected.windows(8).any(|w| w == b"\x1b[?2026h");
    let mb = collected.len() as f64 / (1024.0 * 1024.0);
    println!();
    println!(
        "[flood] bytes={} ({mb:.1} MB) wall_ms={} daemon_cpu_ms={} throughput={:.1} MB/s sync2026_passthrough={}",
        collected.len(),
        wall.as_millis(),
        cpu1.saturating_sub(cpu0),
        mb / wall.as_secs_f64().max(0.001),
        if sync_2026 { "yes" } else { "no" },
    );

    anyhow::ensure!(
        collected.len() > 40 * 1024 * 1024,
        "flood arrived too small ({} bytes) — output was lost",
        collected.len()
    );
    c.assert_alive()?;
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Hidden measurement case (NOT in the sweep): attach cost for a session with
/// full scrollback. Fills the mirror's 2000-line history, then measures 20
/// Attach→Replay round-trips at a constant size (constant so the daemon-side
/// resize no-ops and the number is pure serialize+frame+deliver). Report-only.
/// Hidden diagnostic (never swept): attach to the terminal named by
/// `TC_DUMP_TERM` at `TC_DUMP_SIZE` (COLSxROWS, default 120x40) and write
/// the daemon's Replay bytes to `TC_DUMP_OUT` — what a GUI attaching right
/// now would be handed.
fn case_dump_attach() -> anyhow::Result<()> {
    let name = std::env::var("TC_DUMP_TERM").map_err(|_| anyhow::anyhow!("set TC_DUMP_TERM"))?;
    let out = std::env::var("TC_DUMP_OUT").map_err(|_| anyhow::anyhow!("set TC_DUMP_OUT"))?;
    let (cols, rows) = std::env::var("TC_DUMP_SIZE")
        .ok()
        .and_then(|s| s.split_once('x').and_then(|(c, r)| Some((c.parse().ok()?, r.parse().ok()?))))
        .unwrap_or((120u16, 40u16));
    let mut c = Conn::open()?;
    let s = c.first_snapshot()?;
    let id = s
        .terminals
        .iter()
        .find(|t| t.name == name)
        .map(|t| t.id)
        .ok_or_else(|| anyhow::anyhow!("no terminal {name}"))?;
    c.send(&C2D::Attach { id, cols, rows })?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        anyhow::ensure!(Instant::now() < deadline, "no Replay within 10s");
        if let Ok(D2C::Replay { id: rid, bytes }) = c.recv() {
            if rid == id {
                std::fs::write(&out, &bytes)?;
                println!("[dump_attach] {} bytes -> {out}", bytes.len());
                return Ok(());
            }
        }
    }
}

fn case_perf_attach() -> anyhow::Result<()> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_perf_attach__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 40 })?;
    c.await_output(id, 20, |l| l.trim_start().starts_with("PS "))?;
    // ~600KB / 3000 realistic rows: saturates scrolling_history (2000).
    c.send(&C2D::Input {
        id,
        bytes: b"$s=('Y'*199+\"`n\")*3000; [Console]::Out.Write($s); [Console]::Out.Write(\"HIST_FULL_77`n\")\r"
            .to_vec(),
    })?;
    c.await_output(id, 120, |l| l.trim() == "HIST_FULL_77")?;
    // Let the prompt render + any residual output drain, then discard it.
    std::thread::sleep(Duration::from_millis(800));
    while c.recv().is_ok() {}
    let mut times_us: Vec<u64> = Vec::new();
    let mut replay_len = 0usize;
    for _ in 0..20 {
        c.send(&C2D::Detach { id })?;
        let t0 = Instant::now();
        c.send(&C2D::Attach { id, cols: 120, rows: 40 })?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            anyhow::ensure!(Instant::now() < deadline, "no Replay within 10s");
            match c.recv() {
                Ok(D2C::Replay { id: rid, bytes }) if rid == id => {
                    times_us.push(t0.elapsed().as_micros() as u64);
                    replay_len = bytes.len();
                    break;
                }
                _ => {}
            }
        }
        // Drain the rest of the attach sequence (StreamPos/Blocks/PromptState).
        std::thread::sleep(Duration::from_millis(50));
    }
    times_us.sort_unstable();
    println!();
    println!(
        "[perf_attach] runs={} replay_bytes={replay_len} p50_us={} p95_us={} max_us={}",
        times_us.len(),
        times_us[times_us.len() / 2],
        times_us[times_us.len() * 95 / 100],
        times_us.last().unwrap(),
    );
    delete_terminal(&mut c, id);
    Ok(())
}

/// Hidden measurement case (NOT in the sweep): daemon CPU at rest with 20
/// idle sessions — the "20-session daemon at rest should be ~0" target.
/// No client is attached to any of them during the measurement. Report-only.
fn case_perf_idle() -> anyhow::Result<()> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let mut ids = Vec::new();
    for i in 0..20 {
        ids.push(create_probe_terminal(&mut c, &format!("__probe_idle_{i:02}__"))?);
    }
    // Shells reach their prompts; the world goes quiet.
    std::thread::sleep(Duration::from_secs(8));
    let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let cpu0 = crate::daemon::process_cpu_ms(info.pid).unwrap_or(0);
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(30));
    let cpu1 = crate::daemon::process_cpu_ms(info.pid).unwrap_or(cpu0);
    let wall_s = t0.elapsed().as_secs_f64();
    println!();
    println!(
        "[perf_idle] sessions=20 cpu_ms={} over {wall_s:.0}s = {:.2} ms/s",
        cpu1.saturating_sub(cpu0),
        cpu1.saturating_sub(cpu0) as f64 / wall_s,
    );
    for id in ids {
        let _ = c.send(&C2D::DeleteTerminal { id });
    }
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}

/// Journal Blocks end-to-end through a REAL PSReadLine: the injected pwsh
/// bootstrap's exec/pre hooks must yield daemon block records carrying the
/// typed command, the true exit code (0, then a native 3), the cwd, and
/// journal offsets that bracket the output.
fn case_blocks_roundtrip() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_blocks_rt__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    // Attach must be answered with a full Blocks sync (empty is fine).
    c.await_blocks(id, 10, |_| true)?;

    c.send(&C2D::Input {
        id,
        bytes: b"echo BLK_A\r".to_vec(),
    })?;
    // Output first (proves the stream), then the close (proves the hooks).
    c.await_output(id, 20, |l| l.trim() == "BLK_A")?;
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("echo BLK_A") && r.end_off.is_some())
    })?;
    let r = recs
        .iter()
        .find(|r| r.cmd.contains("echo BLK_A"))
        .unwrap();
    anyhow::ensure!(r.exit == Some(0), "expected exit 0, got {:?}", r.exit);
    anyhow::ensure!(
        r.end_off.unwrap() > r.start_off,
        "offsets don't bracket output: {}..{:?}",
        r.start_off,
        r.end_off
    );
    anyhow::ensure!(
        r.cwd.as_ref().is_some_and(|p| !p.as_os_str().is_empty()),
        "block cwd missing"
    );
    anyhow::ensure!(r.n > 0, "closing prompt counter not recorded");

    // A native exit code must come through verbatim.
    c.send(&C2D::Input {
        id,
        bytes: b"cmd /c exit 3\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("cmd /c exit 3") && r.end_off.is_some())
    })?;
    let r = recs
        .iter()
        .find(|r| r.cmd.contains("cmd /c exit 3"))
        .unwrap();
    anyhow::ensure!(r.exit == Some(3), "expected exit 3, got {:?}", r.exit);

    // Fix B (cmdlet exit-code inheritance): a PURE CMDLET run after the
    // failing native command above must NOT inherit its $LASTEXITCODE — pwsh
    // only sets $LASTEXITCODE for native commands, so `ls` leaves it at the
    // stale 3. Before the fix the bootstrap trusted that stale code and `ls`
    // was mis-flagged failed, drawing its own red gutter that abutted the
    // native command's into one "bleeding" stripe. It must fold $? to 0/1.
    c.send(&C2D::Input {
        id,
        bytes: b"ls\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.trim() == "ls" && r.end_off.is_some())
    })?;
    let r = recs.iter().find(|r| r.cmd.trim() == "ls").unwrap();
    anyhow::ensure!(
        r.exit != Some(3),
        "cmdlet inherited the prior native exit code: {:?}",
        r.exit
    );
    anyhow::ensure!(
        matches!(r.exit, Some(0) | Some(1)),
        "cmdlet-only exit must fold $? to 0/1, got {:?}",
        r.exit
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Blocks survive kill + restore: the epoch bumps, prior-epoch records stay
/// intact (absolute offsets), a block left open by the dying session closes
/// with exit=None, offsets stay strictly monotonic across the seam, and the
/// remnant-style attach asserts (cursor on the prompt at any height) still
/// pass with the hook OSCs in the stream.
fn case_blocks_restore() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_blocks_rs__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;

    c.send(&C2D::Input {
        id,
        bytes: b"echo BLKRS_ONE\r".to_vec(),
    })?;
    c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("echo BLKRS_ONE") && r.end_off.is_some())
    })?;
    c.send(&C2D::Input {
        id,
        bytes: b"echo BLKRS_TWO\r".to_vec(),
    })?;
    c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("echo BLKRS_TWO") && r.end_off.is_some())
    })?;
    // Leave a block OPEN (ping runs until killed; no closing prompt).
    c.send(&C2D::Input {
        id,
        bytes: b"ping -t 127.0.0.1\r".to_vec(),
    })?;
    c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("ping -t") && r.end_off.is_none())
    })?;

    c.send(&C2D::KillTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
    })?;
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    std::thread::sleep(Duration::from_millis(1500));

    // Fresh attach: the full sync must carry both epochs.
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    c2.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    let full = c2.await_blocks(id, 10, |recs| recs.len() >= 3)?;
    let first_epoch = full.iter().map(|r| r.epoch).min().unwrap();
    c2.send(&C2D::Input {
        id,
        bytes: b"echo BLKRS_THREE\r".to_vec(),
    })?;
    let inc = c2.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("echo BLKRS_THREE") && r.end_off.is_some())
    })?;
    // await_blocks starts a fresh local list per call; merge the incremental
    // records over the attach-time full sync the way a GUI would.
    let mut recs = full;
    for r in inc {
        match recs
            .iter_mut()
            .find(|x| (x.epoch, x.start_off) == (r.epoch, r.start_off))
        {
            Some(x) => *x = r,
            None => recs.push(r),
        }
    }

    let three = recs
        .iter()
        .find(|r| r.cmd.contains("echo BLKRS_THREE"))
        .unwrap();
    anyhow::ensure!(
        three.epoch > first_epoch,
        "epoch did not bump across restore ({} -> {})",
        first_epoch,
        three.epoch
    );
    for marker in ["BLKRS_ONE", "BLKRS_TWO"] {
        let r = recs
            .iter()
            .find(|r| r.cmd.contains(marker))
            .ok_or_else(|| anyhow::anyhow!("old-epoch record {marker} lost across restore"))?;
        anyhow::ensure!(r.epoch == first_epoch && r.exit == Some(0));
    }
    let dangling = recs
        .iter()
        .find(|r| r.cmd.contains("ping -t"))
        .ok_or_else(|| anyhow::anyhow!("dangling record lost across restore"))?;
    anyhow::ensure!(
        dangling.exit.is_none() && dangling.end_off.is_some(),
        "dangling block not closed with exit=None: exit {:?}, end {:?}",
        dangling.exit,
        dangling.end_off
    );
    // Offsets strictly monotonic across the seam, in record order.
    let mut sorted = recs.clone();
    sorted.sort_by_key(|r| (r.epoch, r.start_off));
    for w in sorted.windows(2) {
        anyhow::ensure!(
            w[1].start_off > w[0].start_off,
            "offsets not strictly monotonic across the seam"
        );
        if let Some(e) = w[0].end_off {
            anyhow::ensure!(w[1].start_off >= e, "blocks overlap across the seam");
        }
    }

    // Remnant-style any-height asserts still hold with hook OSCs around.
    // Settle first: await_blocks returned the instant the closing `pre`
    // landed, but the prompt TEXT renders on a later async conhost frame
    // (and PSReadLine's takeover — whose console API traffic used to flush
    // that frame early — now starts after the bootstrap's 15ms 133;B
    // flush-sleep, P3). Attaching inside that ≤~35ms gap serializes a
    // mid-render screen whose cursor sits on a still-blank prompt row —
    // true, transient, and not what this assert is about.
    std::thread::sleep(Duration::from_millis(400));
    for rows in [24u16, 42] {
        let mut ch = Conn::open()?;
        let _ = ch.first_snapshot()?;
        ch.send(&C2D::Attach { id, cols: 160, rows })?;
        let sized_replay = loop {
            match ch.recv() {
                Ok(D2C::Replay { id: rid, bytes }) if rid == id => break bytes,
                Ok(_) => {}
                Err(e) => anyhow::bail!("no sized replay at {rows} rows: {e}"),
            }
        };
        let cur_line = parse_cursor_line(&sized_replay, 160, rows);
        anyhow::ensure!(
            cur_line.trim_start().starts_with("PS "),
            "cursor landed on {cur_line:?} instead of the prompt at {rows} rows"
        );
        let text = strip_ansi(&String::from_utf8_lossy(&sized_replay));
        anyhow::ensure!(
            !text.contains("restored") && !text.contains("tc:seam"),
            "restore seam leaked visible text"
        );
    }
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c2, id);
    Ok(())
}

/// A hook OSC forged with the wrong token — emitted through the shell so it
/// lands in the OUTPUT stream where the scanner reads — must be rejected and
/// logged, without desyncing the scanner or minting a phantom record.
fn case_blocks_antispoof() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_blocks_as__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    c.await_blocks(id, 10, |_| true)?;

    c.send(&C2D::Input {
        id,
        bytes: b"[Console]::Write([char]27+']7717;00000000deadbeef;pre;7b7d'+[char]7)\r"
            .to_vec(),
    })?;
    // The forging command's own block must still close correctly (exit 0) —
    // the forged pre inside its output didn't confuse the scanner.
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("7717") && r.end_off.is_some())
    })?;
    anyhow::ensure!(
        recs.len() == 1,
        "forged hook minted extra records: {:?}",
        recs.iter().map(|r| &r.cmd).collect::<Vec<_>>()
    );
    anyhow::ensure!(
        recs[0].exit == Some(0),
        "forging command's own block misclosed: {:?}",
        recs[0].exit
    );
    anyhow::ensure!(
        log_since(log0).contains("block hook with wrong token rejected"),
        "daemon.log has no rejection line for the forged hook"
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Journal compaction (the 8MiB cap) must evict block records that now point
/// fully before the file's head, flag straddlers truncated, and persist the
/// new base in the sidecar — while every surviving offset stays resolvable
/// against the compacted file.
fn case_blocks_compact_evict() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_blocks_ce__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;

    // A few small blocks destined for eviction.
    for i in 0..3 {
        let cmd = format!("echo BLKCE_SMALL_{i}\r");
        c.send(&C2D::Input {
            id,
            bytes: cmd.into_bytes(),
        })?;
        let marker = format!("BLKCE_SMALL_{i}");
        c.await_blocks(id, 20, move |recs| {
            recs.iter()
                .any(|r| r.cmd.contains(&marker) && r.end_off.is_some())
        })?;
    }
    // One block that floods past MAX_LEN (8 MiB) to force compaction; its own
    // output straddles the cut.
    c.send(&C2D::Input {
        id,
        bytes: b"$s=('C'*199+\"`n\")*5000; for($i=0;$i -lt 9;$i++){[Console]::Out.Write($s)}; echo BLKCE_FLOOD_END\r"
            .to_vec(),
    })?;
    c.await_blocks(id, 240, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("BLKCE_FLOOD_END") && r.end_off.is_some())
    })?;
    // One clean post-compaction block.
    c.send(&C2D::Input {
        id,
        bytes: b"echo BLKCE_AFTER\r".to_vec(),
    })?;
    c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("echo BLKCE_AFTER") && r.end_off.is_some())
    })?;

    // The sidecar is the durable truth: read it back.
    let side_path = crate::state::journals_dir().join(format!("{id}.blocks.json"));
    let side: serde_json::Value = serde_json::from_slice(&std::fs::read(&side_path)?)?;
    let base = side["base"].as_u64().unwrap_or(0);
    let recs: Vec<BlockRec> = serde_json::from_value(side["recs"].clone())?;
    anyhow::ensure!(base > 0, "compaction never moved the base");
    anyhow::ensure!(
        !recs.iter().any(|r| r.cmd.contains("BLKCE_SMALL_")),
        "fully-pre-base records were not evicted"
    );
    let flood = recs
        .iter()
        .find(|r| r.cmd.contains("BLKCE_FLOOD_END"))
        .ok_or_else(|| anyhow::anyhow!("straddling record was evicted"))?;
    anyhow::ensure!(flood.truncated, "straddling record not flagged truncated");
    anyhow::ensure!(flood.start_off < base, "straddler doesn't straddle");
    let jlen = file_len(&crate::state::journals_dir().join(format!("{id}.log")));
    for r in &recs {
        if let Some(end) = r.end_off {
            anyhow::ensure!(end > base, "surviving record ends before the base");
            anyhow::ensure!(
                end - base <= jlen,
                "record offset unresolvable in the compacted file ({} - {} > {})",
                end,
                base,
                jlen
            );
        }
    }
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Upsert incremental block records over a running list the way a GUI would
/// (P1 key: (epoch, start_off); start_off alone is unique, epoch kept for
/// clarity against the P1 helpers above).
fn merge_blocks(all: &mut Vec<BlockRec>, recs: Vec<BlockRec>) {
    for r in recs {
        match all
            .iter_mut()
            .find(|x| (x.epoch, x.start_off) == (r.epoch, r.start_off))
        {
            Some(x) => *x = r,
            None => all.push(r),
        }
    }
}

/// P2 §8.1 — StreamPos contract + the money assertion. A GUI anchors blocks
/// by computing `StreamPos.off + Output-byte offset of each hook`; that
/// arithmetic must reproduce the daemon's record keys BIT-FOR-BIT, because
/// `anchor.start_off == rec.start_off` equality is the entire basis of
/// anchor↔record joins. Also asserts frame ordering on attach (Replay →
/// StreamPos → no Output before it) and on a restore-resync (Reset → Replay
/// → StreamPos, plus the §2.2 full Blocks sync).
fn case_blocks_stream_pos() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_blocks_sp__")?;
    c.send(&C2D::Attach {
        id,
        cols: 120,
        rows: 30,
    })?;

    // Attach ordering: Replay, then StreamPos, before any Output for `id`.
    let mut saw_replay = false;
    let mut off: Option<u64> = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && off.is_none() {
        match c.recv() {
            Ok(D2C::Replay { id: rid, .. }) if rid == id => saw_replay = true,
            Ok(D2C::StreamPos { id: rid, off: o }) if rid == id => {
                anyhow::ensure!(saw_replay, "StreamPos arrived before the Replay");
                off = Some(o);
            }
            Ok(D2C::Output { id: rid, .. }) if rid == id => {
                anyhow::bail!("live Output arrived before StreamPos");
            }
            _ => {}
        }
    }
    let off = off.ok_or_else(|| anyhow::anyhow!("no StreamPos after the Replay"))?;

    // Count every live Output byte from the base, GUI-style, and scan the
    // same bytes with the shared BlockScanner (chunked at 7 bytes to
    // exercise carry across chunk boundaries).
    c.send(&C2D::Input {
        id,
        bytes: b"echo POSMARK_1\r".to_vec(),
    })?;
    let mut buf: Vec<u8> = Vec::new();
    let mut rec: Option<BlockRec> = None;
    let mut list: Vec<BlockRec> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && rec.is_none() {
        match c.recv() {
            Ok(D2C::Output { id: rid, bytes }) if rid == id => {
                buf.extend_from_slice(&bytes);
            }
            Ok(D2C::Blocks {
                id: rid,
                full,
                recs,
                ..
            }) if rid == id => {
                if full {
                    list = recs;
                } else {
                    merge_blocks(&mut list, recs);
                }
                rec = list
                    .iter()
                    .find(|r| r.cmd.contains("echo POSMARK_1"))
                    .cloned();
            }
            _ => {}
        }
    }
    let rec = rec.ok_or_else(|| anyhow::anyhow!("no block record for POSMARK_1"))?;

    let mut scanner = crate::daemon::blocks::BlockScanner::new();
    let mut abs: Option<u64> = None;
    let mut base = 0usize;
    for chunk in buf.chunks(7) {
        for ev in scanner.feed(chunk) {
            if let crate::daemon::blocks::HookVerb::Exec { cmd } = &ev.verb {
                if cmd.contains("echo POSMARK_1") {
                    abs = Some(off + (base + ev.offset_in_chunk) as u64);
                }
            }
        }
        base += chunk.len();
    }
    let abs = abs.ok_or_else(|| {
        anyhow::anyhow!("exec hook for POSMARK_1 never appeared in the Output stream")
    })?;
    // THE money assertion: never loosen — fix the math instead.
    anyhow::ensure!(
        rec.start_off == abs,
        "GUI-computed start_off {} != daemon record key {} (StreamPos base {})",
        abs,
        rec.start_off,
        off
    );

    // Restore-resync ordering: Reset → Replay → StreamPos before new Output,
    // plus the post-resync full Blocks sync (§2.2 — a reconnected GUI must
    // never keep a stale open record).
    c.send(&C2D::KillTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
    })?;
    c.send(&C2D::RestartTerminal { id })?;
    let (mut saw_reset, mut saw_replay2, mut saw_sp2, mut saw_full) =
        (false, false, false, false);
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && !(saw_sp2 && saw_full) {
        match c.recv() {
            Ok(D2C::Reset { id: rid, .. }) if rid == id => saw_reset = true,
            Ok(D2C::Replay { id: rid, .. }) if rid == id && saw_reset => saw_replay2 = true,
            Ok(D2C::StreamPos { id: rid, .. }) if rid == id && saw_reset => {
                anyhow::ensure!(saw_replay2, "resync StreamPos before its Replay");
                saw_sp2 = true;
            }
            Ok(D2C::Output { id: rid, .. }) if rid == id && saw_reset && !saw_sp2 => {
                anyhow::bail!("resync Output arrived before StreamPos");
            }
            Ok(D2C::Blocks {
                id: rid,
                full: true,
                ..
            }) if rid == id && saw_reset => saw_full = true,
            _ => {}
        }
    }
    anyhow::ensure!(saw_reset, "no Reset on restore-resync");
    anyhow::ensure!(saw_sp2, "no StreamPos after the resync Replay");
    anyhow::ensure!(saw_full, "no full Blocks sync after the resync (§2.2)");
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// P2 §8.2 — BlockText round trip: the reply is clean clipboard text (no
/// escapes, no BELs, no hook OSCs), covers exactly the block's output (no
/// command echo, no next prompt), and works partially for an OPEN block.
fn case_blocks_text() -> anyhow::Result<()> {
    use egui::{Key, Modifiers};
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_blocks_tx__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;

    c.send(&C2D::Input {
        id,
        bytes: b"echo BLK_OUT_alpha; echo BLK_OUT_beta\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("BLK_OUT_alpha") && r.end_off.is_some())
    })?;
    let rec = recs
        .iter()
        .find(|r| r.cmd.contains("BLK_OUT_alpha"))
        .unwrap();
    c.send(&C2D::BlockText {
        id,
        start_off: rec.start_off,
    })?;
    let (text, truncated) = c.await_block_text(id, rec.start_off, 10)?;
    anyhow::ensure!(
        text.contains("BLK_OUT_alpha") && text.contains("BLK_OUT_beta"),
        "block text missing output lines: {text:?}"
    );
    anyhow::ensure!(
        !text.contains('\u{1b}') && !text.contains('\u{7}'),
        "escapes/BEL leaked into block text"
    );
    anyhow::ensure!(!text.contains("7717"), "hook OSC leaked into block text");
    let last = text.rfind("BLK_OUT_beta").unwrap();
    anyhow::ensure!(
        !text[last..].contains("PS "),
        "next prompt leaked into block text (end_off too late): {:?}",
        &text[last..]
    );
    anyhow::ensure!(!truncated, "small block wrongly flagged truncated");

    // Open-block variant: partial output up to the journal head.
    c.send(&C2D::Input {
        id,
        bytes: b"ping -t 127.0.0.1\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("ping -t") && r.end_off.is_none())
    })?;
    let open_off = recs
        .iter()
        .find(|r| r.cmd.contains("ping -t"))
        .unwrap()
        .start_off;
    c.await_output(id, 20, |l| l.contains("Reply from 127.0.0.1"))?;
    c.send(&C2D::BlockText {
        id,
        start_off: open_off,
    })?;
    let (text, _) = c.await_block_text(id, open_off, 10)?;
    anyhow::ensure!(
        text.contains("Reply from"),
        "open-block text missing partial output: {text:?}"
    );
    let cc = crate::win32_input::encode_key(Key::C, Modifiers::CTRL).expect("ctrl+c encodes");
    c.send(&C2D::Input { id, bytes: cc })?;
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// P2 §8.3 — the Re-run gate's record leg, evaluated exactly as the GUI
/// does (recs non-empty && all end_off.is_some()), through a real PSReadLine:
/// TRUE at an idle prompt; an injected re-run (`cmd\r` as Input — the same
/// bytes rerun_block sends) is accepted and re-captured by the hooks; FALSE
/// while a block is open; TRUE again after a win32 Ctrl+C closes it. (The
/// alt-screen leg is GUI-side TermMode, covered by unit tests.)
fn case_blocks_rerun_gate() -> anyhow::Result<()> {
    use egui::{Key, Modifiers};
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_blocks_rg__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    let gate = |all: &[BlockRec]| !all.is_empty() && all.iter().all(|r| r.end_off.is_some());
    let mut all: Vec<BlockRec> = Vec::new();

    c.send(&C2D::Input {
        id,
        bytes: b"echo RERUN_TAG\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("echo RERUN_TAG") && r.end_off.is_some())
    })?;
    merge_blocks(&mut all, recs);
    let first_off = all
        .iter()
        .find(|r| r.cmd.contains("echo RERUN_TAG"))
        .unwrap()
        .start_off;
    anyhow::ensure!(gate(&all), "gate must be TRUE at an idle prompt");

    // Inject the re-run exactly as the GUI would.
    c.send(&C2D::Input {
        id,
        bytes: b"echo RERUN_TAG\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 20, move |recs| {
        recs.iter().any(|r| {
            r.cmd.contains("echo RERUN_TAG")
                && r.start_off > first_off
                && r.end_off.is_some()
                && r.exit == Some(0)
        })
    })?;
    merge_blocks(&mut all, recs);
    anyhow::ensure!(
        gate(&all),
        "gate must be TRUE again after the re-run completed"
    );

    // Open block ⇒ gate FALSE (this is also the "TUI at the prompt" case).
    c.send(&C2D::Input {
        id,
        bytes: b"ping -t 127.0.0.1\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("ping -t") && r.end_off.is_none())
    })?;
    merge_blocks(&mut all, recs);
    anyhow::ensure!(!gate(&all), "gate must be FALSE while a block is open");

    // win32 Ctrl+C interrupts; the closing pre hook re-arms the gate.
    let cc = crate::win32_input::encode_key(Key::C, Modifiers::CTRL).expect("ctrl+c encodes");
    c.send(&C2D::Input { id, bytes: cc })?;
    let recs = c.await_blocks(id, 25, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("ping -t") && r.end_off.is_some())
    })?;
    merge_blocks(&mut all, recs);
    anyhow::ensure!(gate(&all), "gate must be TRUE again after Ctrl+C");
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// P2 §8.4 — the zero-cost hookless gate: a Custom cmd.exe terminal (no
/// bootstrap, no hooks) must never produce a hooked Blocks frame (epoch stays
/// 0, recs stay empty), never mint a record for a command, and never write a
/// blocks sidecar. epoch==0 is exactly what keeps the GUI's scanner off.
fn case_blocks_hookless_silent() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    c.send(&C2D::CreateTerminal {
        spec: NewTerminal {
            name: "__probe_blocks_hl__".into(),
            folder: None,
            kind: TermKind::Custom,
            program: "cmd.exe".into(),
            args: vec!["/q".into()],
            cwd: "C:\\".into(),
            already_launched: false,
            shell_cfg: None,
        },
    })?;
    let state = c.snapshot_until(10, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == "__probe_blocks_hl__" && t.status == TermStatus::Running)
    })?;
    let id = state
        .terminals
        .iter()
        .find(|t| t.name == "__probe_blocks_hl__")
        .unwrap()
        .id;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;

    // Bounded drain: any attach-time Blocks frame must be inert (epoch 0,
    // empty), and `echo hi` must not produce an incremental one.
    let check = |c: &mut Conn, secs: u64| -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if let Ok(D2C::Blocks {
                id: rid,
                epoch,
                recs,
                ..
            }) = c.recv()
            {
                if rid == id {
                    anyhow::ensure!(
                        epoch == 0 && recs.is_empty(),
                        "hookless terminal produced a hooked Blocks frame \
                         (epoch {epoch}, {} recs)",
                        recs.len()
                    );
                }
            }
        }
        Ok(())
    };
    check(&mut c, 2)?;
    c.send(&C2D::Input {
        id,
        bytes: b"echo hi\r".to_vec(),
    })?;
    check(&mut c, 2)?;
    let side = crate::state::journals_dir().join(format!("{id}.blocks.json"));
    anyhow::ensure!(
        !side.exists(),
        "hookless terminal wrote a blocks sidecar: {side:?}"
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// P3 §10.1 — the clear chord + submission through a real PSReadLine. Stray
/// text is typed (no Enter); the GUI's manual-activation byte sequence — a
/// win32-encoded Ctrl+C (CancelLine) and the submission text + `\r`, in ONE
/// Input frame — must cancel the stray text and run exactly the submitted
/// command (conhost's input queue is strictly ordered; PSReadLine processes
/// sequentially). The empty-submit leg proves a bare `\r` is block-silent.
fn case_composer_submit() -> anyhow::Result<()> {
    use egui::{Key, Modifiers};
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_comp_sub__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    c.await_output(id, 20, |l| l.trim_start().starts_with("PS "))?;

    // Stray text WITHOUT enter, awaited via its echo.
    c.send(&C2D::Input {
        id,
        bytes: b"JUNKJUNK".to_vec(),
    })?;
    c.await_output(id, 10, |l| l.contains("JUNKJUNK"))?;

    // The manual-activation sequence exactly as the GUI ships it: clear
    // chord + submission bytes (PS 5.1 never sets DECSET 2004 ⇒ plain text)
    // sharing one Input frame.
    let mut bytes =
        crate::win32_input::encode_key(Key::C, Modifiers::CTRL).expect("ctrl+c encodes");
    bytes.extend_from_slice(b"echo COMPOSED_OK\r");
    c.send(&C2D::Input { id, bytes })?;

    // The money assertion: the submission is recorded byte-exact with exit 0
    // and NO record carries the cancelled stray text.
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter().any(|r| {
            r.cmd == "echo COMPOSED_OK" && r.end_off.is_some() && r.exit == Some(0)
        })
    })?;
    anyhow::ensure!(
        !recs.iter().any(|r| r.cmd.contains("JUNK")),
        "cancelled stray text minted a record: {:?}",
        recs.iter().map(|r| &r.cmd).collect::<Vec<_>>()
    );

    // Empty-submit leg: a bare \r refreshes the prompt without a record. The
    // follow-up marker bounds the wait; every incremental record seen while
    // waiting must be the marker's own (nothing for the blank line).
    c.send(&C2D::Input {
        id,
        bytes: b"\r".to_vec(),
    })?;
    c.send(&C2D::Input {
        id,
        bytes: b"echo AFTER_EMPTY\r".to_vec(),
    })?;
    let recs2 = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd == "echo AFTER_EMPTY" && r.end_off.is_some())
    })?;
    anyhow::ensure!(
        recs2.iter().all(|r| r.cmd == "echo AFTER_EMPTY"),
        "the empty submit minted a record: {:?}",
        recs2.iter().map(|r| &r.cmd).collect::<Vec<_>>()
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// P3 §10.2 — PS 5.1 multi-line paste semantics: PSReadLine 2.0 accepts one
/// line per `\r`, so a sanitized two-line submission in ONE Input frame
/// yields TWO sequential blocks, both exit 0, in stream order.
fn case_composer_multiline() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_comp_ml__")?;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    c.await_output(id, 20, |l| l.trim_start().starts_with("PS "))?;

    c.send(&C2D::Input {
        id,
        bytes: b"echo ML_A\recho ML_B\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 30, |recs| {
        ["echo ML_A", "echo ML_B"].iter().all(|m| {
            recs.iter()
                .any(|r| r.cmd == *m && r.end_off.is_some() && r.exit == Some(0))
        })
    })?;
    let a = recs.iter().find(|r| r.cmd == "echo ML_A").unwrap();
    let b = recs.iter().find(|r| r.cmd == "echo ML_B").unwrap();
    anyhow::ensure!(
        a.start_off < b.start_off,
        "accept-per-line ordering violated: ML_A at {} vs ML_B at {}",
        a.start_off,
        b.start_off
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Byte-subslice search (for stream-order assertions on raw capture).
fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Scan a captured stream with a fresh BlockScanner, chunked at `chunk`
/// bytes, returning (verb, buffer_offset) per event.
fn scan_events(buf: &[u8], chunk: usize) -> Vec<(crate::daemon::blocks::HookVerb, usize)> {
    let mut sc = crate::daemon::blocks::BlockScanner::new();
    let mut out = Vec::new();
    let mut base = 0usize;
    for c in buf.chunks(chunk.max(1)) {
        for ev in sc.feed(c) {
            out.push((ev.verb, base + ev.offset_in_chunk));
        }
        base += c.len();
    }
    out
}

/// P3 §10.3 — the composer state machine + gate against REAL session bytes.
/// Captures the whole live Output stream (from the attach StreamPos on) plus
/// the record mirror, replays it offline through the shared BlockScanner
/// (chunked at 7 — chunk-boundary carry exercised) into a `ComposerState`,
/// and asserts the verdict walk: NoPrompt → AutoArm at the prompt →
/// Busy the moment `exec` is scanned (and BEFORE the app's first output
/// byte — the claude-safety property) → AutoArm again after the closing
/// `pre`. The PromptEnd leg asserts every `pre` is followed by a `133;B`
/// that lands AFTER the rendered prompt text (the ordering the bootstrap's
/// ReadLine-side emission + flush-sleep exists to guarantee), and that the
/// daemon logged no token warnings for the inert verb.
/// Cold-attach prompt certification (task #15): a hooked shell at an idle
/// prompt, then a FRESH client attaching at a DIFFERENT size, must receive a
/// `PromptState{at_prompt:true, clean:true}` AFTER Replay/StreamPos/Blocks,
/// and its (line,col) must be exactly where the reconstructed replay leaves
/// the cursor — so the GUI seeds prompt_end on the right cell and arms. A
/// prompt carrying stray typed bytes must report `clean:false`.
fn case_cold_attach() -> anyhow::Result<()> {
    use alacritty_terminal::event::{Event as AlacEvent, EventListener};
    use alacritty_terminal::term::{test::TermSize, Config, Term};
    use alacritty_terminal::vte::ansi::Processor;

    struct Void;
    impl EventListener for Void {
        fn send_event(&self, _: AlacEvent) {}
    }

    // Reconstruct the replay into a fresh Term of the attach size and read the
    // cursor cell — exactly what the GUI's grid shows, so the certified
    // prompt-end cell can be checked against reality (the §8.1
    // offset-consistency ethos, applied to the prompt-end cell).
    fn replay_cursor(bytes: &[u8], cols: u16, rows: u16) -> (i32, u32) {
        let mut term = Term::new(
            Config::default(),
            &TermSize::new(cols as usize, rows as usize),
            Void,
        );
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, bytes);
        let p = term.grid().cursor.point;
        (p.line.0, p.column.0 as u32)
    }

    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_cold__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    c.send(&C2D::Input {
        id,
        bytes: b"echo COLD_READY\r".to_vec(),
    })?;
    c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("echo COLD_READY") && r.end_off.is_some())
    })?;
    // Let the post-command prompt render and its 133;B be scanned.
    std::thread::sleep(Duration::from_millis(600));

    // A fresh client at a DIFFERENT size: collect the attach sequence and the
    // trailing PromptState, asserting the ordering.
    let cold_attach =
        |cols: u16, rows: u16| -> anyhow::Result<(bool, i32, u32, bool, Vec<u8>)> {
            let mut c2 = Conn::open()?;
            let _ = c2.first_snapshot()?;
            c2.send(&C2D::Attach { id, cols, rows })?;
            let (mut replay, mut saw_sp, mut saw_blocks) = (None, false, false);
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                anyhow::ensure!(Instant::now() < deadline, "no PromptState within 15s");
                match c2.recv() {
                    Ok(D2C::Replay { id: rid, bytes }) if rid == id => replay = Some(bytes),
                    Ok(D2C::StreamPos { id: rid, .. }) if rid == id => saw_sp = true,
                    Ok(D2C::Blocks { id: rid, full: true, .. }) if rid == id => saw_blocks = true,
                    Ok(D2C::PromptState {
                        id: rid,
                        at_prompt,
                        line,
                        col,
                        clean,
                    }) if rid == id => {
                        let replay = replay
                            .clone()
                            .ok_or_else(|| anyhow::anyhow!("PromptState before Replay"))?;
                        anyhow::ensure!(saw_sp, "PromptState arrived before StreamPos");
                        anyhow::ensure!(saw_blocks, "PromptState arrived before Blocks");
                        return Ok((at_prompt, line, col, clean, replay));
                    }
                    _ => {}
                }
            }
        };

    // Idle: at_prompt + clean, and the cell matches the reconstruction.
    let (at_prompt, line, col, clean, replay) = cold_attach(100, 28)?;
    anyhow::ensure!(at_prompt, "idle hooked prompt must report at_prompt");
    anyhow::ensure!(clean, "an untouched prompt must report clean");
    let (cl, cc) = replay_cursor(&replay, 100, 28);
    anyhow::ensure!(
        cl == line && cc == col,
        "PromptState cell ({line},{col}) != reconstructed replay cursor ({cl},{cc})"
    );

    // Dirty: stray typed bytes (no Enter) ⇒ clean:false at the next attach.
    c.send(&C2D::Input {
        id,
        bytes: b"xy".to_vec(),
    })?;
    std::thread::sleep(Duration::from_millis(400));
    let (_at2, _l2, _c2, clean2, _r2) = cold_attach(90, 24)?;
    anyhow::ensure!(
        !clean2,
        "a prompt holding stray typed input must report clean:false"
    );
    // Tidy the stray input so the shell isn't left mid-line for the sweep.
    c.send(&C2D::Input { id, bytes: vec![0x03] })?;

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

// ───────────────────── history parity (proto 7) ─────────────────────

/// One full fresh-client attach: the ordered sequence Replay → StreamPos →
/// Blocks(full) → [PromptState] → ReplayAnchors, collected with ordering
/// asserted. `hints` is empty only if the deadline passes with no
/// ReplayAnchors frame — the caller decides whether that is a failure.
struct AttachView {
    replay: Vec<u8>,
    recs: Vec<BlockRec>,
    hints: Vec<AnchorHint>,
}

fn attach_view(id: Uuid, cols: u16, rows: u16, secs: u64) -> anyhow::Result<AttachView> {
    attach_view_inner(id, cols, rows, secs, true)
}

/// attach_view for attaches that may legitimately send NO ReplayAnchors —
/// the frame-overlay path skips hints by design (sleep-spec §17.3). Once
/// Replay/StreamPos/Blocks are in, a ~2s grace window catches a straggler
/// anchors frame (returned so the caller can assert about it); the window
/// closing empty returns hints=[].
fn attach_view_tolerant(id: Uuid, cols: u16, rows: u16, secs: u64) -> anyhow::Result<AttachView> {
    attach_view_inner(id, cols, rows, secs, false)
}

fn attach_view_inner(
    id: Uuid,
    cols: u16,
    rows: u16,
    secs: u64,
    require_hints: bool,
) -> anyhow::Result<AttachView> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    c.send(&C2D::Attach { id, cols, rows })?;
    let (mut replay, mut saw_sp, mut recs) = (None, false, None);
    let deadline = Instant::now() + Duration::from_secs(secs);
    // Anchors-straggler grace (tolerant mode): armed when the rest is in.
    let mut grace: Option<Instant> = None;
    loop {
        if !require_hints {
            if grace.is_none() && replay.is_some() && saw_sp && recs.is_some() {
                grace = Some(Instant::now() + Duration::from_secs(2));
            }
            if grace.is_some_and(|g| Instant::now() >= g) {
                return Ok(AttachView {
                    replay: replay.expect("checked above"),
                    recs: recs.expect("checked above"),
                    hints: Vec::new(),
                });
            }
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "no ReplayAnchors within {secs}s (replay={} streampos={saw_sp} blocks={})",
            replay.is_some(),
            recs.is_some()
        );
        match c.recv() {
            Ok(D2C::Replay { id: rid, bytes }) if rid == id => replay = Some(bytes),
            Ok(D2C::StreamPos { id: rid, .. }) if rid == id => saw_sp = true,
            Ok(D2C::Blocks {
                id: rid,
                full: true,
                recs: r,
                ..
            }) if rid == id => recs = Some(r),
            Ok(D2C::ReplayAnchors { id: rid, items }) if rid == id => {
                let replay = replay
                    .ok_or_else(|| anyhow::anyhow!("ReplayAnchors before Replay"))?;
                anyhow::ensure!(saw_sp, "ReplayAnchors arrived before StreamPos");
                let recs =
                    recs.ok_or_else(|| anyhow::anyhow!("ReplayAnchors before Blocks full"))?;
                return Ok(AttachView {
                    replay,
                    recs,
                    hints: items,
                });
            }
            _ => {}
        }
    }
}

/// The §8.1 bit-exact bar: EVERY closed record has a block hint, and the
/// replay reconstruction's row at that hint renders the record's command
/// starting exactly at the hinted column. Returns the reconstruction rows
/// (trimmed) for extra caller assertions.
fn verify_history_parity(v: &AttachView, cols: u16, rows: u16) -> anyhow::Result<Vec<String>> {
    use alacritty_terminal::event::{Event as AlacEvent, EventListener};
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::cell::Flags;
    use alacritty_terminal::term::{test::TermSize, Config, Term};
    use alacritty_terminal::vte::ansi::Processor;

    struct Void;
    impl EventListener for Void {
        fn send_event(&self, _: AlacEvent) {}
    }
    let mut term = Term::new(
        Config {
            scrolling_history: 10_000,
            ..Config::default()
        },
        &TermSize::new(cols as usize, rows as usize),
        Void,
    );
    let mut parser: Processor = Processor::new();
    parser.advance(&mut term, &v.replay);

    let row_text = |line: i32| -> String {
        let grid = term.grid();
        let hist = grid.history_size() as i32;
        if line < -hist || line >= grid.screen_lines() as i32 {
            return String::new();
        }
        let row = &grid[Line(line)];
        let mut s = String::new();
        for c in 0..grid.columns() {
            let cell = &row[Column(c)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            s.push(if cell.c == '\0' { ' ' } else { cell.c });
        }
        s.trim_end().to_string()
    };

    for rec in v.recs.iter().filter(|r| r.end_off.is_some()) {
        let hint = v
            .hints
            .iter()
            .find(|h| h.kind == ANCHOR_BLOCK && h.start_off == rec.start_off)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "record {:?} (start_off {}) has NO anchor hint; hints: {:?}",
                    rec.cmd,
                    rec.start_off,
                    v.hints
                )
            })?;
        let text = row_text(hint.row);
        let first = rec.cmd.lines().next().unwrap_or("");
        let from_col: String = {
            // The hinted column counts grid cells; the trimmed text above
            // has spacers removed, so re-read the raw row cells from col.
            let grid = term.grid();
            let row = &grid[Line(hint.row)];
            let mut s = String::new();
            for c in (hint.col as usize)..grid.columns() {
                let cell = &row[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                s.push(if cell.c == '\0' { ' ' } else { cell.c });
            }
            s.trim_end().to_string()
        };
        anyhow::ensure!(
            !from_col.is_empty()
                && (from_col.starts_with(first) || first.starts_with(&from_col)),
            "hint row {} does not render {:?} at col {}: row {:?} (from col: {:?})",
            hint.row,
            rec.cmd,
            hint.col,
            text,
            from_col
        );
    }
    // Reconstruction rows for caller-side extra checks (dedupe counts …).
    let grid = term.grid();
    let hist = grid.history_size() as i32;
    let all: Vec<String> = (-hist..grid.screen_lines() as i32).map(row_text).collect();
    Ok(all)
}

/// THE field bar (2026-07-04, "for cmd yes for powershell no"): every
/// bare-prompt row in the reconstruction EXCEPT the final (live) one must
/// carry a hint — un-hinted bare prompt rows are exactly what a reopened GUI
/// renders raw, and PS journals full of Enter-spam runs and conhost repaint
/// doubles used to leave whole runs uncovered. The final prompt row must
/// carry NO hint (blanking the live prompt is worse).
fn verify_bare_prompt_coverage(
    v: &AttachView,
    rows: &[String],
    grid_rows: u16,
) -> anyhow::Result<()> {
    let hist = rows.len() as i32 - grid_rows as i32;
    let hinted: std::collections::HashSet<i32> = v.hints.iter().map(|h| h.row).collect();
    let bare_idx: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, l)| {
            let t = l.trim_end();
            t.starts_with("PS ") && t.ends_with('>')
        })
        .map(|(i, _)| i)
        .collect();
    let Some((&last, above)) = bare_idx.split_last() else {
        return Ok(());
    };
    let last_row = last as i32 - hist;
    anyhow::ensure!(
        !hinted.contains(&last_row),
        "the live prompt row {last_row} must never be hinted: {:?}",
        v.hints
    );
    for &i in above {
        let row = i as i32 - hist;
        anyhow::ensure!(
            hinted.contains(&row),
            "bare prompt row {row} ({:?}) has no hint — a reopened GUI \
             renders it raw; hints: {:?}",
            rows[i],
            v.hints
        );
    }
    Ok(())
}

/// THE user's acceptance bar, machine-checked (must-have): styled commands →
/// close → reopen keeps every block's prompt row addressable. A fresh client
/// attach must deliver ReplayAnchors covering EVERY record, rows verified
/// against the replay reconstruction — live, across a daemon restart
/// (sidecar path + the dangling-prompt dedupe), and for the cmd family
/// (exit:None synthetic records).
fn case_history_parity() -> anyhow::Result<()> {
    ensure_isolated_daemon("history_parity")?;
    let log0 = daemon_log_len();
    let master = master_token()?;

    // ── phase A: live attach parity (pwsh) ─────────────────────────────
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_hparity__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4700u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 30)?;

    c.send(&C2D::Input { id, bytes: b"echo HP_ONE\r".to_vec() })?;
    c.await_blocks(id, 20, |recs| {
        recs.iter().any(|r| r.cmd == "echo HP_ONE" && r.end_off.is_some())
    })?;
    std::thread::sleep(Duration::from_millis(500));
    // Empty Enter at the prompt: the superseded bare prompt is the spacer.
    c.send(&C2D::Input { id, bytes: b"\r".to_vec() })?;
    std::thread::sleep(Duration::from_millis(500));
    c.send(&C2D::Input { id, bytes: b"echo HP_TWO\r".to_vec() })?;
    c.await_blocks(id, 20, |recs| {
        recs.iter().any(|r| r.cmd == "echo HP_TWO" && r.end_off.is_some())
    })?;
    std::thread::sleep(Duration::from_millis(600));
    // FIELD SHAPE (2026-07-04): an Enter-SPAM run — several consecutive
    // empty Enters — then one more command. The old greedy hint matcher
    // wholesale-missed such runs (dozens of IDENTICAL bare rows let early
    // checkpoints steal later rows); reopened GUIs rendered them as raw
    // bare `PS C:\>` rows while cmd sessions looked fine.
    for _ in 0..4 {
        c.send(&C2D::Input { id, bytes: b"\r".to_vec() })?;
        std::thread::sleep(Duration::from_millis(300));
    }
    c.send(&C2D::Input { id, bytes: b"echo HP_THREE\r".to_vec() })?;
    c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd == "echo HP_THREE" && r.end_off.is_some())
    })?;
    std::thread::sleep(Duration::from_millis(600));

    let v = attach_view(id, 100, 28, 20)?;
    anyhow::ensure!(
        v.recs.iter().filter(|r| r.end_off.is_some()).count() >= 3,
        "all three commands recorded"
    );
    let rows_a = verify_history_parity(&v, 100, 28)?;
    verify_bare_prompt_coverage(&v, &rows_a, 28)?;
    anyhow::ensure!(
        v.hints.iter().any(|h| h.kind == ANCHOR_SPACER),
        "the empty-Enter bare prompt must yield a spacer hint: {:?}",
        v.hints
    );
    // Spacer rows are bare prompts (nothing right of the prompt text).
    for h in v.hints.iter().filter(|h| h.kind == ANCHOR_SPACER) {
        let hist = rows_a.len() as i32 - 28;
        let idx = (h.row + hist) as usize;
        let text = rows_a.get(idx).cloned().unwrap_or_default();
        anyhow::ensure!(
            !text.is_empty() && text.chars().count() <= h.col as usize,
            "spacer row must be a bare prompt: {text:?} (col {})",
            h.col
        );
    }

    // ── phase B: daemon restart — the sidecar path + dedupe ───────────
    let old_info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    c.send(&C2D::Shutdown)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if c.recv().is_err() {
            break;
        }
    }
    let lock = crate::state::data_dir().join("daemon.lock");
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    crate::detached_command(std::env::current_exe()?)
        .arg("--daemon")
        .spawn()?;
    let mut c2 = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            anyhow::ensure!(Instant::now() < deadline, "restarted daemon never came up");
            std::thread::sleep(Duration::from_millis(200));
            let fresh = std::fs::read(daemon_info_path())
                .ok()
                .and_then(|b| serde_json::from_slice::<DaemonInfo>(&b).ok())
                .is_some_and(|i| i.pid != old_info.pid);
            if !fresh {
                continue;
            }
            if let Ok(conn) = Conn::open() {
                break conn;
            }
        }
    };
    c2.snapshot_until(20, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    let master2 = master_token()?;
    let mut ctl2 = Conn::open_ctl(&master2, None)?;
    let mut rid2 = 4750u64;
    await_hooked_prompt(&mut ctl2, &mut rid2, id, 60)?;
    std::thread::sleep(Duration::from_millis(600));

    let vb = attach_view(id, 120, 30, 20)?;
    anyhow::ensure!(
        vb.recs.iter().any(|r| r.cmd == "echo HP_ONE")
            && vb.recs.iter().any(|r| r.cmd == "echo HP_TWO")
            && vb.recs.iter().any(|r| r.cmd == "echo HP_THREE"),
        "records survive the restart (sidecar)"
    );
    let rows_b = verify_history_parity(&vb, 120, 30)?;
    // The dangling-prompt dedupe (restored-render-fix bug, fixed in the
    // parity pass): the dead session's final bare prompt must NOT stack —
    // exactly SIX bare-prompt rows remain (the phase-A empty-Enter spacer +
    // the 4 spam rows + the live one).
    let bare = rows_b
        .iter()
        .filter(|l| {
            let t = l.trim_end();
            t.starts_with("PS ") && t.ends_with('>')
        })
        .count();
    anyhow::ensure!(
        bare == 6,
        "dangling-prompt dedupe: expected exactly 6 bare prompts \
         (spacer + 4 spam + live), got {bare}: {:?}",
        rows_b
            .iter()
            .filter(|l| !l.trim().is_empty())
            .collect::<Vec<_>>()
    );
    // And every one of them except the live prompt is hint-covered — the
    // reopened GUI blanks them exactly like the live session did.
    verify_bare_prompt_coverage(&vb, &rows_b, 30)?;

    // ── phase C: cmd family (exit:None synthetic records) ─────────────
    let cmd_id = create_cmd_terminal(&mut c2, "__probe_hparity_cmd__", "C:\\")?;
    c2.send(&C2D::Attach { id: cmd_id, cols: 120, rows: 30 })?;
    await_hooked_prompt(&mut ctl2, &mut rid2, cmd_id, 30)?;
    c2.send(&C2D::SubmitCommand {
        id: cmd_id,
        cmd: "echo HP_CMD& ping -n 1 127.0.0.1>nul".into(),
        write: true,
    })?;
    c2.await_blocks(cmd_id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("HP_CMD") && r.end_off.is_some())
    })?;
    std::thread::sleep(Duration::from_millis(600));
    let vc = attach_view(cmd_id, 110, 26, 20)?;
    let rec = vc
        .recs
        .iter()
        .find(|r| r.cmd.contains("HP_CMD"))
        .ok_or_else(|| anyhow::anyhow!("cmd record missing"))?;
    anyhow::ensure!(rec.exit.is_none(), "cmd exit stays None (D7)");
    verify_history_parity(&vc, 110, 26)?;

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c2, cmd_id);
    delete_terminal(&mut c2, id);
    Ok(())
}

/// The same §8.1 bar for a WSL bash terminal: the record carries a POSIX cwd
/// and the hint row renders the bash prompt + command. SKIPs without a
/// distro (P6 §12 discipline).
fn case_history_parity_wsl() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_wsl_terminal(&mut c, "__probe_hparity_wsl__", &distro)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4800u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;

    let body = ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "echo HP_WSL_1",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )?;
    anyhow::ensure!(
        matches!(&body, CtlBody::RunDone { exit: Some(0), .. }),
        "wsl run must complete: {body:?}"
    );
    std::thread::sleep(Duration::from_millis(600));

    let v = attach_view(id, 110, 28, 20)?;
    let rec = v
        .recs
        .iter()
        .find(|r| r.cmd == "echo HP_WSL_1")
        .ok_or_else(|| anyhow::anyhow!("wsl record missing"))?;
    let cwd = rec.cwd.as_ref().map(|p| p.to_string_lossy().into_owned());
    anyhow::ensure!(
        cwd.as_deref().is_some_and(|p| p.starts_with('/')),
        "wsl record cwd must be POSIX: {cwd:?}"
    );
    verify_history_parity(&v, 110, 28)?;

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// The user's #1 requirement, locked forever: a daemon shutdown → restart →
/// restore must replay the LAST command's output COMPLETELY — including the
/// --install pattern that truncated `ls` output three times in the field:
/// conhost renders text on ASYNCHRONOUS frames, so a Shutdown arriving while
/// a real `ls` is mid-render used to exit with the table's tail rows still in
/// the ConPTY pipe (probe-proven: the last row died). The shutdown drain
/// (Core::drain_output_tail) must save every row. One restart cycle:
///   phase 1 (hot): real Get-ChildItem output; Shutdown fired the INSTANT the
///   FIRST row is visible (worst case — tail rows in flight); assert every
///   row is on disk after the process dies — separates write-side loss
///   (journal incomplete) from restore-side loss.
///   phase 2 (restore): respawn the daemon exactly as --install does, wait
///   for auto-restore, attach and assert the serialized replay carries every
///   row in order, seam-free.
fn case_restore_fidelity() -> anyhow::Result<()> {
    ensure_isolated_daemon("restore_fidelity")?;

    // Fixture dir with known file names (real filesystem enumeration through
    // the real PowerShell formatter — echo loops arrive in one chunk and
    // never reproduced the field loss).
    let fix = std::env::temp_dir().join("tc_fid_fix");
    std::fs::create_dir_all(&fix)?;
    for i in 1..=8 {
        std::fs::write(fix.join(format!("FIDROW_{i}.txt")), b"x")?;
    }

    let old_info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_fidelity__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    // Hooked prompt live (blocks full-sync answered) before driving it.
    c.await_blocks(id, 10, |_| true)?;

    c.send(&C2D::Input {
        id,
        bytes: format!("Get-ChildItem '{}'\r", fix.display()).into_bytes(),
    })?;
    // Shutdown the INSTANT the first row lands — the remaining table rows are
    // still in conhost's next async frame / the ConPTY pipe.
    c.await_output(id, 20, |l| l.contains("FIDROW_1.txt"))?;

    // Linger like request_shutdown: the daemon must read the frame before the
    // socket drops, and its closing our end proves it ran the flush path.
    c.send(&C2D::Shutdown)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if c.recv().is_err() {
            break;
        }
    }
    // Wait for the process to fully exit (the install path's lock-wait).
    let lock = crate::state::data_dir().join("daemon.lock");
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Phase 1: the journal on disk, post-mortem, must hold every row.
    let jpath = crate::state::journals_dir().join(format!("{id}.log"));
    let jbytes = std::fs::read(&jpath)?;
    let jtext = strip_ansi(&String::from_utf8_lossy(&jbytes));
    for i in 1..=8 {
        let row = format!("FIDROW_{i}.txt");
        anyhow::ensure!(
            jtext.contains(&row),
            "WRITE-SIDE LOSS: {row} missing from the on-disk journal after shutdown \
             ({} bytes; tail: {:?})",
            jbytes.len(),
            &jtext[jtext.len().saturating_sub(400)..]
        );
    }

    // Phase 2: respawn the daemon exactly as --install does and wait for the
    // auto-restore to bring the terminal back.
    crate::detached_command(std::env::current_exe()?)
        .arg("--daemon")
        .spawn()?;
    let mut c2 = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            anyhow::ensure!(Instant::now() < deadline, "restarted daemon never came up");
            std::thread::sleep(Duration::from_millis(200));
            let fresh = std::fs::read(daemon_info_path())
                .ok()
                .and_then(|b| serde_json::from_slice::<DaemonInfo>(&b).ok())
                .is_some_and(|i| i.pid != old_info.pid);
            if !fresh {
                continue;
            }
            if let Ok(conn) = Conn::open() {
                break conn;
            }
        }
    };
    c2.snapshot_until(20, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    // Give the restored shell time to print its first prompt.
    std::thread::sleep(Duration::from_millis(1500));

    // The serialized replay must carry every row, in order, seam-free.
    let mut c3 = Conn::open()?;
    let _ = c3.first_snapshot()?;
    c3.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let replay = loop {
        match c3.recv() {
            Ok(D2C::Replay { id: rid, bytes }) if rid == id => break bytes,
            Ok(_) => {}
            Err(e) => anyhow::bail!("no replay after restore: {e}"),
        }
    };
    let text = strip_ansi(&String::from_utf8_lossy(&replay));
    let mut pos = 0usize;
    for i in 1..=8 {
        let row = format!("FIDROW_{i}.txt");
        match text[pos..].find(&row) {
            Some(p) => pos += p + row.len(),
            None => anyhow::bail!(
                "RESTORE-SIDE LOSS: {row} missing (or out of order) in the replay; \
                 journal had it. Replay tail: {:?}",
                text.lines().rev().take(24).collect::<Vec<_>>()
            ),
        }
    }
    anyhow::ensure!(
        !text.contains("tc:seam") && !text.contains("── restored"),
        "restore seam leaked visible text"
    );
    delete_terminal(&mut c3, id);
    Ok(())
}

/// THE 2026-07-09 WIDTH-MISMATCH REPLAY regression (the restored-claude
/// garble): a session live on the ALT screen with content recorded at
/// 175×49, after a full daemon restart, attached by a proto-12 client at
/// 147×49. Pins all three legs of the fix:
///   1. the attach replay is readable at the FOREIGN width — the frame row
///      addressed to row 6 carries only its own text (the raw-tail replay
///      this replaced fused it with the wrapped spill of the 170-col row
///      above it: the field screenshot, char-for-char);
///   2. ConPTY/mirror/state are resized to the ATTACHER's grid before the
///      replay is serialized (the attach contract, via DebugDump);
///   3. a restore-resync sends a proto-12 client Reset ONLY (no blind-size
///      Replay/StreamPos/Blocks push — the client re-attaches itself, GUI
///      style), while a LEGACY client on the same restart still gets the
///      full compat push.
fn case_width_mismatch_replay() -> anyhow::Result<()> {
    ensure_isolated_daemon("width_mismatch_replay")?;
    let log0 = daemon_log_len();

    // `await_output` also scans Replay frames, and after the restore the
    // replayed history contains the phase-1 sentinels (the alt-closure fix
    // flattens the killed frame into scrollback) — a draw-completion wait
    // must therefore watch LIVE Output only, or it returns before the draw
    // ever executed (observed: the phase-4 attach then races the redraw and
    // finds the mirror still on the primary screen).
    fn await_live(
        c: &mut Conn,
        id: Uuid,
        secs: u64,
        pred: impl Fn(&str) -> bool,
    ) -> anyhow::Result<()> {
        let mut stripper = AnsiStripper::default();
        let mut pending = String::new();
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            match c.recv() {
                Ok(D2C::Output { id: rid, bytes }) if rid == id => {
                    stripper.feed(&bytes, &mut pending);
                    if pending.lines().any(&pred) {
                        return Ok(());
                    }
                    if let Some(p) = pending.rfind('\n') {
                        pending.drain(..=p);
                    }
                }
                _ => {}
            }
        }
        anyhow::bail!("live output never matched within {secs}s (tail: {pending:?})")
    }

    // The alt-frame fixture, claude-shaped: a full-width (170-col) row
    // directly above an absolutely-addressed row — the fusion pair — plus a
    // completion sentinel. Markers are assembled by string concatenation so
    // the PSReadLine ECHO of the command never contains the joined text.
    const DRAW: &[u8] = b"$e=[char]27; [Console]::Out.Write(\"$e[?1049h$e[?25l$e[5;1H\" + ('A'*170) + \"$e[6;30HWM\" + \"ROW_SIX_TEXT\" + \"$e[7;1HDRAW\" + \"N_OK\")\r";

    // Phase 1: live session at 175×49, alt content recorded at that width.
    let old_info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_width_mismatch__")?;
    c.send(&C2D::Attach { id, cols: 175, rows: 49 })?;
    c.await_blocks(id, 10, |_| true)?;
    c.send(&C2D::Input { id, bytes: DRAW.to_vec() })?;
    await_live(&mut c, id, 20, |l| l.contains("DRAWN_OK"))?;

    // Phase 2: full daemon restart (the field event), restore_fidelity's
    // exact shutdown/respawn recipe.
    c.send(&C2D::Shutdown)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if c.recv().is_err() {
            break;
        }
    }
    let lock = crate::state::data_dir().join("daemon.lock");
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    crate::detached_command(std::env::current_exe()?)
        .arg("--daemon")
        .spawn()?;
    let mut c2 = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            anyhow::ensure!(Instant::now() < deadline, "restarted daemon never came up");
            std::thread::sleep(Duration::from_millis(200));
            let fresh = std::fs::read(daemon_info_path())
                .ok()
                .and_then(|b| serde_json::from_slice::<DaemonInfo>(&b).ok())
                .is_some_and(|i| i.pid != old_info.pid);
            if !fresh {
                continue;
            }
            if let Ok(conn) = Conn::open() {
                break conn;
            }
        }
    };
    c2.snapshot_until(20, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    std::thread::sleep(Duration::from_millis(1500));

    // Phase 3: the restored session re-enters the alt screen (the field's
    // `claude --resume` did exactly this). The respawned PTY inherited the
    // pre-kill 175×49, so the new frame is again recorded at 175. The
    // sentinel differs from phase 1's: the restore flattened the first
    // frame into primary scrollback, so the attach Replay already carries
    // "DRAWN_OK" and would satisfy the wait before the redraw ever ran.
    const DRAW3: &[u8] = b"$e=[char]27; [Console]::Out.Write(\"$e[?1049h$e[?25l$e[5;1H\" + ('A'*170) + \"$e[6;30HWM\" + \"ROW_SIX_TEXT\" + \"$e[7;1HDRAW\" + \"N2_OK\")\r";
    c2.send(&C2D::Attach { id, cols: 175, rows: 49 })?;
    c2.send(&C2D::Input { id, bytes: DRAW3.to_vec() })?;
    await_live(&mut c2, id, 30, |l| l.contains("DRAWN2_OK"))?;

    // Phase 4: a proto-12 client attaches at the FOREIGN width.
    let mut c3 = Conn::open_v2()?;
    let _ = c3.first_snapshot()?;
    c3.send(&C2D::Attach { id, cols: 147, rows: 49 })?;
    let mut replay: Option<Vec<u8>> = None;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        anyhow::ensure!(Instant::now() < deadline, "no attach Replay/StreamPos");
        match c3.recv() {
            Ok(D2C::Replay { id: rid, bytes }) if rid == id => replay = Some(bytes),
            Ok(D2C::StreamPos { id: rid, .. }) if rid == id => {
                anyhow::ensure!(replay.is_some(), "StreamPos before the Replay");
                break;
            }
            Ok(D2C::Output { id: rid, .. }) if rid == id => {
                anyhow::bail!("live Output before StreamPos on attach");
            }
            _ => {}
        }
    }
    let replay = replay.expect("checked above");

    // Leg 2: the attach contract — Term/PTY/state all at the attacher's
    // grid; the replay was serialized after this resize by lock order.
    let dump = debug_dump(&mut c3)?;
    let d = dump
        .iter()
        .find(|d| d.id == id)
        .ok_or_else(|| anyhow::anyhow!("terminal missing from DebugDump"))?;
    anyhow::ensure!(
        (d.term_cols, d.term_rows) == (147, 49)
            && (d.pty_cols, d.pty_rows) == (147, 49)
            && (d.state_cols, d.state_rows) == (147, 49),
        "attach must bring Term/PTY/state to the attacher's 147×49 first, got \
         term {}x{} pty {}x{} state {}x{}",
        d.term_cols, d.term_rows, d.pty_cols, d.pty_rows, d.state_cols, d.state_rows
    );

    // Leg 1: the replay, parsed at the client's own 147×49 (exactly the
    // GUI's parse), is width-honest. The replay must still land on the alt
    // grid (live-TUI semantics)…
    anyhow::ensure!(
        memchr::memmem::find(&replay, b"\x1b[?1049h").is_some(),
        "live-alt replay must enter the alternate screen"
    );
    // Exact row indices/lengths are conhost's business (it re-renders alt
    // frames with relative moves and reflows them on resize); the invariant
    // the field bug violated is READABILITY — the marker row and the wide
    // row never share cells (the raw-tail replay fused the wrapped spill of
    // the 170-col row into the marker row: `repro-attach-state.txt`,
    // char-for-char the field screenshot).
    let rows = parse_screen(&replay, 147, 49);
    anyhow::ensure!(rows.len() >= 49, "parse yielded {} rows", rows.len());
    let screen = &rows[rows.len() - 49..];
    anyhow::ensure!(
        screen
            .iter()
            .any(|r| r.len() >= 100 && r.chars().all(|ch| ch == 'A')),
        "the wide row must survive as a pure A-run on the alt screen: {screen:?}"
    );
    anyhow::ensure!(
        screen.iter().any(|r| r.trim() == "WMROW_SIX_TEXT"),
        "the marker row must survive UNFUSED on the alt screen: {screen:?}"
    );
    for r in &rows {
        if r.contains("WMROW_SIX_TEXT") {
            anyhow::ensure!(
                !r.contains('A'),
                "row fusion at the foreign width (the restored-claude garble): {r:?}"
            );
        }
    }

    // Leg 4: "after claude repaints" — the PTY now sits at the AGREED
    // 147×49 (leg 2), so a TUI full repaint sized for it must parse clean
    // in the live stream too (the field heal: the manual resize forced
    // exactly this repaint; here the attach itself already resized).
    const DRAW2: &[u8] = b"$e=[char]27; [Console]::Out.Write(\"$e[2J$e[5;1H\" + ('B'*140) + \"$e[6;20HRE\" + \"PAINTED_ROW\" + \"$e[7;1HREPAINT_\" + \"OK\")\r";
    c3.send(&C2D::Input { id, bytes: DRAW2.to_vec() })?;
    let live = c3.await_output(id, 20, |l| l.contains("REPAINT_OK"))?;
    let mut view = replay.clone();
    view.extend_from_slice(&live);
    let rows2 = parse_screen(&view, 147, 49);
    let screen2 = &rows2[rows2.len() - 49..];
    anyhow::ensure!(
        screen2
            .iter()
            .any(|r| r.len() >= 100 && r.chars().all(|ch| ch == 'B')),
        "post-resize repaint wide row intact at the agreed width: {screen2:?}"
    );
    anyhow::ensure!(
        screen2
            .iter()
            .any(|r| r.trim() == "REPAINTED_ROW" && !r.contains('B')),
        "post-resize repaint must stay readable (no fusion): {screen2:?}"
    );

    // Leg 3: restore-resync push suppression. c2 (legacy) and c3 (proto 12)
    // are both attached; kill + restart the terminal (blocks_stream_pos's
    // recipe — launch() is not a live-restart verb) and watch both
    // contracts.
    c2.send(&C2D::KillTerminal { id })?;
    c2.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
    })?;
    c2.send(&C2D::RestartTerminal { id })?;
    // c3 first: Reset arrives…
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        anyhow::ensure!(Instant::now() < deadline, "no Reset at the proto-12 client");
        if let Ok(D2C::Reset { id: rid, .. }) = c3.recv() {
            if rid == id {
                break;
            }
        }
    }
    // …then NOTHING for this terminal until we re-attach (the suppressed
    // push): any Replay/StreamPos/Blocks/Output here is the pre-12 blind-
    // size push racing our re-attach.
    let silent_until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < silent_until {
        match c3.recv() {
            Ok(D2C::Replay { id: rid, .. }) if rid == id => {
                anyhow::bail!("daemon pushed a Replay at a proto-12 client after Reset")
            }
            Ok(D2C::StreamPos { id: rid, .. }) if rid == id => {
                anyhow::bail!("daemon pushed StreamPos at a proto-12 client after Reset")
            }
            Ok(D2C::Blocks { id: rid, .. }) if rid == id => {
                anyhow::bail!("daemon pushed Blocks at a proto-12 client after Reset")
            }
            Ok(D2C::Output { id: rid, .. }) if rid == id => {
                anyhow::bail!("live Output at a detached proto-12 client after Reset")
            }
            _ => {}
        }
    }
    // GUI-style re-attach at our real grid: the ordered attach sequence.
    c3.send(&C2D::Attach { id, cols: 147, rows: 49 })?;
    let mut saw_replay = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        anyhow::ensure!(Instant::now() < deadline, "no re-attach Replay/StreamPos");
        match c3.recv() {
            Ok(D2C::Replay { id: rid, bytes }) if rid == id => {
                saw_replay = true;
                let text = strip_ansi(&String::from_utf8_lossy(&bytes));
                anyhow::ensure!(
                    !text.contains("tc:seam"),
                    "re-attach replay leaked the seam sentinel"
                );
            }
            Ok(D2C::StreamPos { id: rid, .. }) if rid == id => {
                anyhow::ensure!(saw_replay, "re-attach StreamPos before its Replay");
                break;
            }
            Ok(D2C::Output { id: rid, .. }) if rid == id => {
                anyhow::bail!("re-attach Output before StreamPos");
            }
            _ => {}
        }
    }
    // The legacy client got the full compat push, unprompted.
    let (mut saw_reset2, mut saw_replay2, mut saw_sp2) = (false, false, false);
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && !saw_sp2 {
        match c2.recv() {
            Ok(D2C::Reset { id: rid, .. }) if rid == id => saw_reset2 = true,
            Ok(D2C::Replay { id: rid, .. }) if rid == id && saw_reset2 => saw_replay2 = true,
            Ok(D2C::StreamPos { id: rid, .. }) if rid == id && saw_replay2 => saw_sp2 = true,
            _ => {}
        }
    }
    anyhow::ensure!(
        saw_reset2 && saw_replay2 && saw_sp2,
        "legacy client must keep the pre-12 push (reset={saw_reset2} replay={saw_replay2} \
         streampos={saw_sp2})"
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c2, id);
    Ok(())
}

/// pw1 attach lock-split coherence: attaching to a session LIVE on the alt
/// screen WHILE it floods must reconstruct byte-coherent state. The split
/// serializes the journal tail OUTSIDE the journal lock (hold 1 snapshots
/// tail+offset, hold 2 appends the raw delta ingested in between and takes
/// StreamPos atomically), so a split bug shows up here as a gapped or
/// doubled stream: garbled counter rows, a wrong final row, or a cursor
/// that disagrees with the daemon mirror. Pins client-reconstructed screen
/// == daemon-mirror ReadScreen (all rows + cursor + alt flag) after
/// Replay + delta + live Output settle, with the attach demonstrably
/// landing mid-flood (live Output frames follow StreamPos).
fn case_attach_alt_flood() -> anyhow::Result<()> {
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::{self, test::TermSize, Term, TermMode};

    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c1 = Conn::open()?;
    let _ = c1.first_snapshot()?;
    let id = create_probe_terminal(&mut c1, "__probe_attach_alt_flood__")?;
    c1.send(&C2D::Attach { id, cols: 120, rows: 40 })?;
    c1.await_blocks(id, 10, |_| true)?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 7400u64;

    // A synthetic TUI (temp script — no escape bytes survive prompt
    // quoting): enter the alt screen, paint an SGR-dense prefill so the
    // attach-time serialize has real work, then WAIT for a go-file, flood
    // absolutely-addressed counter rows, stamp a done marker, park. The
    // final screen is deterministic once quiet.
    let go = std::env::temp_dir().join(format!("tc_probe_aaf_go_{id}"));
    let _ = std::fs::remove_file(&go);
    let script = std::env::temp_dir().join("tc_probe_attach_alt_flood.ps1");
    std::fs::write(
        &script,
        format!(
            concat!(
                "$e=[char]27\n",
                "[Console]::Write(\"$e[?1049h$e[2J$e[H\")\n",
                "foreach ($i in 1..1200) {{\n",
                "  $r = ($i % 36) + 2\n",
                "  $k = ($i % 7) + 31\n",
                "  [Console]::Write(\"$e[$r;1H$e[0;1;$($k)mPRE $('{{0:D6}}' -f $i) \" + ('p' * 80) + \"$e[0m\")\n",
                "}}\n",
                "[Console]::Write(\"$e[1;1HPREFILL_DONE\")\n",
                "while (-not (Test-Path \"{go}\")) {{ Start-Sleep -Milliseconds 25 }}\n",
                "foreach ($i in 1..6000) {{\n",
                "  $r = ($i % 36) + 2\n",
                "  $k = ($i % 7) + 31\n",
                "  [Console]::Write(\"$e[$r;1H$e[0;1;$($k)mFLD $('{{0:D6}}' -f $i) \" + ('f' * 80) + \"$e[0m\")\n",
                // Pace the flood to a multi-second window so the attach
                // deterministically lands INSIDE it (an unpaced PS loop
                // finishes in well under a second).
                "  if ($i % 100 -eq 0) {{ Start-Sleep -Milliseconds 25 }}\n",
                "}}\n",
                "[Console]::Write(\"$e[40;1H$e[0mFLOOD_DONE_MARK\")\n",
                "Start-Sleep 180\n",
            ),
            go = go.display()
        ),
    )?;
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        &format!(
            "powershell -NoProfile -ExecutionPolicy Bypass -File \"{}\"",
            script.display()
        ),
        None,
        25,
    )? {
        CtlBody::RunStarted { .. } => {}
        other => anyhow::bail!("TUI Run returned {other:?}"),
    }
    // Prefill painted, mirror on the alt screen.
    {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            rid += 1;
            let ready = match ctl.ctl(rid, CtlRequest::ReadScreen { id }, 10)? {
                CtlBody::Screen { lines, alt_screen, .. } => {
                    alt_screen && lines.iter().any(|l| l.contains("PREFILL_DONE"))
                }
                other => anyhow::bail!("ReadScreen returned {other:?}"),
            };
            if ready {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "prefill never settled");
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    // GO: start the flood, then attach mid-stream (the paced flood runs
    // ≥1.5s; 300ms in it is solidly under way, so ingest keeps appending
    // across the split's two lock holds).
    std::fs::write(&go, b"go")?;
    std::thread::sleep(Duration::from_millis(300));
    let mut c2 = Conn::open_v2()?;
    let _ = c2.first_snapshot()?;
    c2.send(&C2D::Attach { id, cols: 120, rows: 40 })?;

    // Ordered attach sequence, then live Output until the flood settles.
    // `view` accumulates Replay + Output verbatim — parsing the
    // concatenation reproduces exactly what the GUI's backend would hold.
    let mut view: Vec<u8> = Vec::new();
    let mut live_frames = 0usize;
    {
        let mut saw_replay = false;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            anyhow::ensure!(Instant::now() < deadline, "no attach Replay/StreamPos");
            match c2.recv() {
                Ok(D2C::Replay { id: rid2, bytes }) if rid2 == id => {
                    anyhow::ensure!(
                        memchr::memmem::find(&bytes, b"\x1b[?1049h").is_some(),
                        "live-alt replay must enter the alternate screen"
                    );
                    view.extend_from_slice(&bytes);
                    saw_replay = true;
                }
                Ok(D2C::StreamPos { id: rid2, .. }) if rid2 == id => {
                    anyhow::ensure!(saw_replay, "StreamPos before the Replay");
                    break;
                }
                Ok(D2C::Output { id: rid2, .. }) if rid2 == id => {
                    anyhow::bail!("live Output before StreamPos on attach");
                }
                _ => {}
            }
        }
    }
    // Drain live output until FLOOD_DONE_MARK has been ingested, then until
    // 700ms of silence (the parked script emits nothing more).
    {
        let mut stripper = AnsiStripper::default();
        let mut pending = String::new();
        let mut done = memchr::memmem::find(&view, b"FLOOD_DONE_MARK").is_some();
        let mut last_data = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(90);
        c2.stream.set_read_timeout(Some(Duration::from_millis(200)))?;
        loop {
            anyhow::ensure!(Instant::now() < deadline, "flood never settled");
            match c2.recv() {
                Ok(D2C::Output { id: rid2, bytes }) if rid2 == id => {
                    live_frames += 1;
                    stripper.feed(&bytes, &mut pending);
                    view.extend_from_slice(&bytes);
                    if pending.contains("FLOOD_DONE_MARK") {
                        done = true;
                    }
                    if let Some(p) = pending.rfind('\n') {
                        pending.drain(..=p);
                    }
                    last_data = Instant::now();
                }
                _ => {
                    if done && last_data.elapsed() >= Duration::from_millis(700) {
                        break;
                    }
                }
            }
        }
    }
    anyhow::ensure!(
        live_frames > 0,
        "attach must land mid-flood (live Output after StreamPos) — the case \
         exercises the delta path; got zero live frames"
    );

    // Client-side reconstruction: exactly the GUI's parse (fresh grid at
    // the attach dims, one deterministic advance over Replay+Output).
    let mut term = Term::new(
        term::Config {
            scrolling_history: 10_000,
            ..term::Config::default()
        },
        &TermSize::new(120, 40),
        NullListener,
    );
    let mut parser = crate::daemon::ImmediateProcessor::new();
    parser.advance(&mut term, &view);
    let client_alt = term.mode().contains(TermMode::ALT_SCREEN);
    let client_rows: Vec<String> = (0..term.screen_lines() as i32)
        .map(|l| {
            let row = &term.grid()[Line(l)];
            let mut s = String::with_capacity(term.columns());
            for c in 0..term.columns() {
                let cell = &row[Column(c)];
                if cell
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER)
                {
                    continue;
                }
                s.push(cell.c);
            }
            s.trim_end().to_string()
        })
        .collect();
    let cur = term.grid().cursor.point;
    let (client_cur_row, client_cur_col) = (cur.line.0.max(0) as u16, cur.column.0 as u16);

    // Daemon mirror, same moment (both sides are quiet): ReadScreen walks
    // the live mirror's visible grid with the identical cell rules.
    rid += 1;
    let (d_lines, d_cur_row, d_cur_col, d_alt) =
        match ctl.ctl(rid, CtlRequest::ReadScreen { id }, 10)? {
            CtlBody::Screen { lines, cursor_row, cursor_col, alt_screen } => {
                (lines, cursor_row, cursor_col, alt_screen)
            }
            other => anyhow::bail!("ReadScreen returned {other:?}"),
        };

    anyhow::ensure!(d_alt, "daemon mirror must still be on the alt screen");
    anyhow::ensure!(client_alt, "client reconstruction must end on the alt screen");
    anyhow::ensure!(
        client_rows.iter().any(|r| r.contains("FLOOD_DONE_MARK")),
        "client screen must carry the settle marker: {client_rows:?}"
    );
    anyhow::ensure!(
        d_lines.len() == client_rows.len(),
        "row-count mismatch: daemon {} vs client {}",
        d_lines.len(),
        client_rows.len()
    );
    for (i, (d, cl)) in d_lines.iter().zip(&client_rows).enumerate() {
        anyhow::ensure!(
            d == cl,
            "row {i} diverged after Replay+delta+Output (stream gap/dup!):\n \
             daemon: {d:?}\n client: {cl:?}"
        );
    }
    anyhow::ensure!(
        (client_cur_row, client_cur_col) == (d_cur_row, d_cur_col),
        "cursor diverged: daemon ({d_cur_row},{d_cur_col}) vs client \
         ({client_cur_row},{client_cur_col})"
    );

    ensure_no_new_panics(log0)?;
    let _ = std::fs::remove_file(&go);
    let _ = std::fs::remove_file(&script);
    delete_terminal(&mut c1, id);
    Ok(())
}

/// HIGH-1 (correctness review): journal compaction must be crash-atomic.
/// Flood a hooked terminal past MAX_LEN so compaction fires (fsync'd tmp +
/// rename-over inside the journal lock — the old remove_file+rename left a
/// window with NO journal on disk, and the un-fsynced tmp a seconds-long
/// truncation window after every compaction), then HARD-KILL the daemon
/// (TerminateProcess — no drain, no flush, the closest a test can get to a
/// power cut) immediately after the post-compaction marker, and assert:
/// the journal file exists (never absent), no .log.tmp orphan is left, the
/// on-disk bytes hold the marker, the sidecar still carries a base > 0, and
/// a restarted daemon's full restore→attach replay reproduces the tail.
fn case_compact_crash() -> anyhow::Result<()> {
    ensure_isolated_daemon("compact_crash")?;

    fn kill_pid_hard(pid: u32) -> anyhow::Result<()> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
            PROCESS_TERMINATE,
        };
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid)?;
            TerminateProcess(h, 137)?;
            WaitForSingleObject(h, 5000);
            let _ = CloseHandle(h);
        }
        Ok(())
    }

    let old_info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_compact_crash__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    c.await_blocks(id, 10, |_| true)?;

    // Flood past MAX_LEN (8 MiB) in one block — compaction is synchronous
    // inside append(), so once the closing marker is visible the swap has
    // already happened.
    c.send(&C2D::Input {
        id,
        bytes: b"$s=('K'*199+\"`n\")*5000; for($i=0;$i -lt 9;$i++){[Console]::Out.Write($s)}; echo CCRASH_MARK\r"
            .to_vec(),
    })?;
    c.await_blocks(id, 240, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("CCRASH_MARK") && r.end_off.is_some())
    })?;

    // Hard kill: no Shutdown frame, no drain, no flush.
    kill_pid_hard(old_info.pid)?;
    let lock = crate::state::data_dir().join("daemon.lock");
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Post-mortem: the swap must be atomic and complete.
    let jpath = crate::state::journals_dir().join(format!("{id}.log"));
    anyhow::ensure!(
        jpath.exists(),
        "JOURNAL ABSENT after a kill right after compaction (the remove+rename window)"
    );
    let tmp = crate::state::journals_dir().join(format!("{id}.log.tmp"));
    anyhow::ensure!(!tmp.exists(), "compaction left a .log.tmp orphan behind");
    let jlen = file_len(&jpath);
    anyhow::ensure!(
        jlen > 0 && jlen < 8 * 1024 * 1024,
        "journal length {jlen} does not look compacted"
    );
    let jtext = strip_ansi(&String::from_utf8_lossy(&std::fs::read(&jpath)?));
    anyhow::ensure!(
        jtext.contains("CCRASH_MARK"),
        "post-compaction tail lost across the kill (journal {jlen} bytes)"
    );
    // The sidecar must still carry the moved base (it is the sole carrier of
    // compaction state across restarts).
    let side_path = crate::state::journals_dir().join(format!("{id}.blocks.json"));
    let side: serde_json::Value = serde_json::from_slice(&std::fs::read(&side_path)?)?;
    anyhow::ensure!(
        side["base"].as_u64().unwrap_or(0) > 0,
        "sidecar lost the compaction base across the kill"
    );

    // Restart, restore, and prove full replay of the compacted tail.
    crate::detached_command(std::env::current_exe()?)
        .arg("--daemon")
        .spawn()?;
    let mut c2 = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            anyhow::ensure!(Instant::now() < deadline, "restarted daemon never came up");
            std::thread::sleep(Duration::from_millis(200));
            let fresh = std::fs::read(daemon_info_path())
                .ok()
                .and_then(|b| serde_json::from_slice::<DaemonInfo>(&b).ok())
                .is_some_and(|i| i.pid != old_info.pid);
            if !fresh {
                continue;
            }
            if let Ok(conn) = Conn::open() {
                break conn;
            }
        }
    };
    c2.snapshot_until(20, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    std::thread::sleep(Duration::from_millis(1500));

    let mut c3 = Conn::open()?;
    let _ = c3.first_snapshot()?;
    c3.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let replay = loop {
        match c3.recv() {
            Ok(D2C::Replay { id: rid, bytes }) if rid == id => break bytes,
            Ok(_) => {}
            Err(e) => anyhow::bail!("no replay after the crash-restart: {e}"),
        }
    };
    let text = strip_ansi(&String::from_utf8_lossy(&replay));
    anyhow::ensure!(
        text.contains("CCRASH_MARK"),
        "replay after the crash-restart lost the post-compaction tail"
    );
    delete_terminal(&mut c3, id);
    Ok(())
}

/// The REAL boot sequence, end to end, with the actual TermBackend (the gap
/// the cold_attach unit test never modeled): restore → attach → Replay →
/// StreamPos → Blocks → PromptState seed → the corrective resize terminal_card
/// sends → the conhost REPAINT that resize triggers. Asserts the composer
/// cover's gate (cursor_at_prompt_end) survives the repaint and that NO
/// history rows are destroyed by the resize. Pre-fix failure mode: alacritty's
/// grow pulled the preface's last screenful onto the screen, the repaint
/// blanked those rows (user-visible "restore truncated my ls") and stranded
/// prompt_end below the repainted cursor (boot cover never painted).
fn case_boot_cover() -> anyhow::Result<()> {
    use crate::gui::term_backend::{GridSize, TermBackend};
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::{Column as GCol, Line as GLine};

    fn row_text(b: &TermBackend, line: i32) -> String {
        let grid = b.term.grid();
        let cols = grid.columns();
        let mut s = String::new();
        for c in 0..cols {
            s.push(grid[GLine(line)][GCol(c)].c);
        }
        s.trim_end().to_string()
    }

    fn run(id: Uuid, from: (u16, u16), to: (u16, u16)) -> anyhow::Result<()> {
        let (cols, rows) = from;
        let mut c2 = Conn::open()?;
        let _ = c2.first_snapshot()?;
        c2.send(&C2D::Attach { id, cols, rows })?;
        let (mut replay, mut off, mut epoch) = (None, None, 0u32);
        let ps = {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                anyhow::ensure!(Instant::now() < deadline, "no PromptState within 15s");
                match c2.recv() {
                    Ok(D2C::Replay { id: rid, bytes }) if rid == id => replay = Some(bytes),
                    Ok(D2C::StreamPos { id: rid, off: o }) if rid == id => off = Some(o),
                    Ok(D2C::Blocks { id: rid, epoch: e, full: true, .. }) if rid == id => {
                        epoch = e
                    }
                    Ok(D2C::PromptState { id: rid, at_prompt, line, col, clean }) if rid == id => {
                        break (at_prompt, line, col, clean)
                    }
                    _ => {}
                }
            }
        };
        let (at_prompt, line, col, clean) = ps;
        anyhow::ensure!(
            at_prompt && clean,
            "expected a clean prompt at {from:?}->{to:?} (at_prompt={at_prompt} clean={clean})"
        );

        // GUI boot replica: fresh backend at the attach size, replay, feed,
        // seed — exactly drain_ipc's order.
        let mut b = TermBackend::new(GridSize {
            cols,
            rows,
            cell_width: 8.0,
            cell_height: 16.0,
        });
        b.advance(&replay.ok_or_else(|| anyhow::anyhow!("no replay"))?);
        if let Some(o) = off {
            b.set_stream_pos(o);
        }
        if epoch > 0 {
            b.enable_block_scan();
        }
        b.seed_prompt_end(line, col as usize);
        anyhow::ensure!(
            b.cursor_at_prompt_end(),
            "seed must arm: replay cursor ({}, {}) != certified cell ({line}, {col})",
            b.cursor_line(),
            b.term.grid().cursor.point.column.0
        );
        let hist_before = b.history_size();

        // The corrective strip resize, exactly as terminal_card does it.
        let (tc, tr) = to;
        let changed = b.resize_to(
            egui::Vec2::new(tc as f32 * 8.0, tr as f32 * 16.0),
            egui::Vec2::new(8.0, 16.0),
        );
        anyhow::ensure!(changed == Some(to), "resize_to didn't commit: {changed:?}");
        c2.send(&C2D::Resize { id, cols: tc, rows: tr })?;
        anyhow::ensure!(
            b.cursor_at_prompt_end(),
            "cover gate must survive the local reflow"
        );

        // Ingest the conhost repaint for 1.5s (live path, like drain_ipc).
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            if let Ok(D2C::Output { id: rid, bytes }) = c2.recv() {
                if rid == id {
                    b.advance_live(&bytes);
                }
            }
        }
        let cur = b.term.grid().cursor.point;
        // The money assertions. (1) The cover gate survives the repaint —
        // pre-fix, alacritty's grow-pull left prompt_end rows below the
        // repainted cursor and the boot cover never painted.
        anyhow::ensure!(
            b.cursor_at_prompt_end(),
            "cover gate died in the conhost repaint: cursor=({}, {}) pe={:?} (pe row {:?})",
            cur.line.0,
            cur.column.0,
            b.block_feed.as_ref().and_then(|f| f.prompt_end),
            b.block_feed
                .as_ref()
                .and_then(|f| f.prompt_end)
                .map(|(l, _)| row_text(&b, l))
        );
        // (2) No history rows destroyed by the resize — pre-fix, the pulled
        // preface tail (the previous command's output) was blanked forever.
        anyhow::ensure!(
            b.history_size() >= hist_before,
            "resize destroyed scrollback: {} rows before, {} after",
            hist_before,
            b.history_size()
        );
        anyhow::ensure!(
            row_text(&b, cur.line.0 - 1) == "BC_FILL_60",
            "the previous output must still sit directly above the prompt, found {:?}",
            row_text(&b, cur.line.0 - 1)
        );
        Ok(())
    }

    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_bootcov__")?;
    c.send(&C2D::Attach { id, cols: 100, rows: 40 })?;
    // LIVE session with real scrollback (mirror AND conhost both saw it).
    c.send(&C2D::Input {
        id,
        bytes: b"1..60 | % { \"BC_FILL_$_\" }\r".to_vec(),
    })?;
    c.await_output(id, 20, |l| l.trim() == "BC_FILL_60")?;
    std::thread::sleep(Duration::from_millis(800));
    // Variant 0: LIVE session grow — conhost keeps its content top-anchored;
    // the GUI grid must agree (no history pull) or the repaint kills the
    // cover and the pulled rows.
    run(id, (100, 30), (100, 44))?;
    // Put the session back at a known size before the restore variants.
    c.send(&C2D::Resize { id, cols: 100, rows: 40 })?;
    std::thread::sleep(Duration::from_millis(600));
    // Real-boot shape: the dead session left a full screen of output, so the
    // restored world has a rich PREFACE (GUI-side history) while the fresh
    // mirror has NONE — the divergent-reflow case.
    c.send(&C2D::KillTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
    })?;
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    // Let the restored shell print its first prompt + hooks.
    std::thread::sleep(Duration::from_millis(1800));

    // The boot pattern: attach unshrunk, corrective SHRINK by the strip rows.
    run(id, (100, 40), (100, 38))?;
    // And a GROW (window taller than the dead session's size).
    run(id, (100, 30), (100, 44))?;

    delete_terminal(&mut c, id);
    Ok(())
}

/// P4 §8.1: typeahead-reclaim extraction against REAL PSReadLine echo bytes,
/// through the REAL GUI path — a TermBackend rebuilt from the captured attach
/// sequence (Replay → StreamPos → Blocks → PromptState seed) with every live
/// Output frame fed via advance_live, exactly drain_ipc's order. Legs:
/// simple text, chunk-invariance (same bytes re-fed at 7-byte chunks),
/// wrapped input (WRAPLINE walk across a real conhost wrap), a multi-line
/// continuation buffer (refused — MultiLine), and the clean prompt (empty).
fn case_reclaim_extract() -> anyhow::Result<()> {
    use crate::gui::term_backend::{GridSize, Reclaim, TermBackend};
    use egui::{Key, Modifiers};

    const COLS: u16 = 120;
    const ROWS: u16 = 30;

    /// Feed live Output frames for `id` into the backend until `pred` holds.
    fn pump_until(
        c: &mut Conn,
        b: &mut TermBackend,
        id: Uuid,
        live: &mut Vec<u8>,
        secs: u64,
        what: &str,
        pred: impl Fn(&TermBackend) -> bool,
    ) -> anyhow::Result<()> {
        if pred(b) {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if let Ok(D2C::Output { id: rid, bytes }) = c.recv() {
                if rid == id {
                    live.extend_from_slice(&bytes);
                    b.advance_live(&bytes);
                    if pred(b) {
                        return Ok(());
                    }
                }
            }
        }
        let cur = b.term.grid().cursor.point;
        anyhow::bail!(
            "{what} not reached within {secs}s (cursor=({}, {}), prompt_end={:?}, reclaim={:?})",
            cur.line.0,
            cur.column.0,
            b.block_feed.as_ref().and_then(|f| f.prompt_end),
            b.reclaim_text()
        )
    }

    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_reclaim__")?;
    c.send(&C2D::Attach { id, cols: COLS, rows: ROWS })?;

    // Capture the attach sequence exactly as drain_ipc would see it.
    let (mut replay, mut off, mut epoch) = (None, None, 0u32);
    let seed = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            anyhow::ensure!(Instant::now() < deadline, "no PromptState within 15s");
            match c.recv() {
                Ok(D2C::Replay { id: rid, bytes }) if rid == id => replay = Some(bytes),
                Ok(D2C::StreamPos { id: rid, off: o }) if rid == id => off = Some(o),
                Ok(D2C::Blocks { id: rid, epoch: e, full: true, .. }) if rid == id => epoch = e,
                Ok(D2C::PromptState { id: rid, at_prompt, line, col, .. }) if rid == id => {
                    break at_prompt.then_some((line, col as usize));
                }
                _ => {}
            }
        }
    };
    let replay = replay.ok_or_else(|| anyhow::anyhow!("no Replay before PromptState"))?;
    let off = off.ok_or_else(|| anyhow::anyhow!("no StreamPos before PromptState"))?;
    anyhow::ensure!(epoch > 0, "probe shell must spawn hooked");

    // GUI boot replica (boot_cover's shape) + accumulated live bytes for the
    // chunk-invariance leg.
    let mk_backend = |seed: Option<(i32, usize)>| {
        let mut b = TermBackend::new(GridSize {
            cols: COLS,
            rows: ROWS,
            cell_width: 8.0,
            cell_height: 16.0,
        });
        b.advance(&replay);
        b.set_stream_pos(off);
        b.enable_block_scan();
        if let Some((l, cl)) = seed {
            b.seed_prompt_end(l, cl);
        }
        b
    };
    let mut b = mk_backend(seed);
    let mut live: Vec<u8> = Vec::new();
    let ctrl_c = crate::win32_input::encode_key(Key::C, Modifiers::CTRL).expect("ctrl+c encodes");

    // Reach a clean captured prompt WITHOUT sending anything: either the
    // PromptState seed already arms (prompt rendered pre-attach) or the
    // FIRST live prompt's pre + 133;B arrive as Output and are scanned. A
    // Ctrl+C here would be fatal — Running is set at spawn, and an interrupt
    // during the bootstrap's `-Command` dot-source kills the shell.
    pump_until(&mut c, &mut b, id, &mut live, 20, "initial clean prompt", |b| {
        b.cursor_at_prompt_end()
    })?;

    // Leg 1: plain stray typed text (NO enter) is exactly recoverable.
    c.send(&C2D::Input { id, bytes: b"RECLAIM_XYZ_77".to_vec() })?;
    pump_until(&mut c, &mut b, id, &mut live, 15, "leg1 echo reclaim", |b| {
        b.reclaim_text() == Reclaim::Text("RECLAIM_XYZ_77".into())
    })?;

    // Leg 2: chunk invariance — a second backend fed the SAME live bytes
    // re-chunked at 7 must agree (ModeScanner/BlockScanner ethos).
    {
        let mut b2 = mk_backend(seed);
        for chunk in live.chunks(7) {
            b2.advance_live(chunk);
        }
        anyhow::ensure!(
            b2.reclaim_text() == Reclaim::Text("RECLAIM_XYZ_77".into()),
            "7-byte re-chunk diverged: {:?}",
            b2.reclaim_text()
        );
    }

    // Leg 3: a wrapped input line (prompt 8 cols + 150 chars > 120 cols)
    // extracts in full via the WRAPLINE walk.
    let marker = format!("RQ_{}", "x".repeat(147));
    c.send(&C2D::Input { id, bytes: ctrl_c.clone() })?;
    pump_until(&mut c, &mut b, id, &mut live, 15, "post-leg1 clean prompt", |b| {
        b.cursor_at_prompt_end()
    })?;
    c.send(&C2D::Input { id, bytes: marker.clone().into_bytes() })?;
    {
        let want = Reclaim::Text(marker.clone());
        pump_until(&mut c, &mut b, id, &mut live, 15, "wrapped reclaim", |b| {
            b.reclaim_text() == want
        })?;
    }

    // Leg 4: an incomplete string + Enter puts PSReadLine into continuation
    // mode (hard newline in the span) — refusal, never a guessed strip.
    c.send(&C2D::Input { id, bytes: ctrl_c.clone() })?;
    pump_until(&mut c, &mut b, id, &mut live, 15, "post-leg3 clean prompt", |b| {
        b.cursor_at_prompt_end()
    })?;
    c.send(&C2D::Input { id, bytes: b"echo 'RECLAIM_ML\r".to_vec() })?;
    pump_until(&mut c, &mut b, id, &mut live, 15, "multi-line refusal", |b| {
        b.reclaim_text() == Reclaim::MultiLine
    })?;

    // Leg 5: Ctrl+C kills the whole buffer; the fresh clean prompt extracts
    // empty (totality of the clean case).
    c.send(&C2D::Input { id, bytes: ctrl_c })?;
    pump_until(&mut c, &mut b, id, &mut live, 15, "clean-extracts-empty", |b| {
        b.cursor_at_prompt_end() && b.reclaim_text() == Reclaim::Text(String::new())
    })?;

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// P4 §8.2: the cross-session history corpus is already client-side —
/// commands from TWO terminals, across a kill+restore epoch bump, all arrive
/// at a FRESH connection's Blocks syncs (the §3.1 zero-wire-change claim,
/// end-to-end, including the dead→restored sidecar path) — then the captured
/// lists drive the REAL `gui::history` index: dedupe, ×N counts, recency
/// order, and the tokenized AND filter.
fn case_history_cross_session() -> anyhow::Result<()> {
    use crate::gui::history::{build_index, filter};

    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let a = create_probe_terminal(&mut c, "__probe_hist_a__")?;
    let b = create_probe_terminal(&mut c, "__probe_hist_b__")?;

    c.send(&C2D::Attach { id: a, cols: 100, rows: 30 })?;
    c.send(&C2D::Input { id: a, bytes: b"echo HIST_A_1\r".to_vec() })?;
    c.await_blocks(a, 20, |recs| {
        recs.iter().any(|r| r.cmd.contains("HIST_A_1") && r.end_off.is_some())
    })?;
    c.send(&C2D::Attach { id: b, cols: 100, rows: 30 })?;
    c.send(&C2D::Input { id: b, bytes: b"echo HIST_B_1\r".to_vec() })?;
    c.await_blocks(b, 20, |recs| {
        recs.iter().any(|r| r.cmd.contains("HIST_B_1") && r.end_off.is_some())
    })?;

    // Kill + restore A: epoch bump; old-epoch records must persist.
    c.send(&C2D::KillTerminal { id: a })?;
    c.snapshot_until(10, |s| {
        s.terminal(a).is_some_and(|t| t.status == TermStatus::Dead)
    })?;
    c.send(&C2D::RestartTerminal { id: a })?;
    c.snapshot_until(10, |s| {
        s.terminal(a).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    // Let the restored shell reach its hooked prompt.
    std::thread::sleep(Duration::from_millis(1800));
    c.send(&C2D::Input { id: a, bytes: b"echo HIST_A_2\r".to_vec() })?;
    c.await_blocks(a, 20, |recs| {
        recs.iter().any(|r| r.cmd.contains("HIST_A_2") && r.end_off.is_some())
    })?;

    // A FRESH connection (GUI restart): the full corpus must arrive from the
    // attach Blocks syncs alone. Sequential attach — await_blocks discards
    // frames for other ids, and each terminal's full sync arrives once.
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    c2.send(&C2D::Attach { id: a, cols: 100, rows: 30 })?;
    let recs_a = c2.await_blocks(a, 15, |recs| {
        recs.iter().any(|r| r.cmd.contains("HIST_A_1"))
            && recs.iter().any(|r| r.cmd.contains("HIST_A_2"))
    })?;
    let ep1 = recs_a
        .iter()
        .find(|r| r.cmd.contains("HIST_A_1"))
        .map(|r| r.epoch)
        .unwrap();
    let ep2 = recs_a
        .iter()
        .find(|r| r.cmd.contains("HIST_A_2"))
        .map(|r| r.epoch)
        .unwrap();
    anyhow::ensure!(
        ep1 < ep2,
        "epochs must order across the restore (A_1 e{ep1} !< A_2 e{ep2})"
    );
    c2.send(&C2D::Attach { id: b, cols: 100, rows: 30 })?;
    let recs_b = c2.await_blocks(b, 15, |recs| {
        recs.iter().any(|r| r.cmd.contains("HIST_B_1") && r.end_off.is_some())
    })?;

    // The REAL GUI index over the captured lists.
    let lists: Vec<(Uuid, String, bool, &[BlockRec])> = vec![
        (a, "A".into(), false, recs_a.as_slice()),
        (b, "B".into(), true, recs_b.as_slice()), // fabricated dead flag
    ];
    let idx = build_index(&lists);
    anyhow::ensure!(
        idx.len() == 3,
        "expected exactly 3 entries, got {}: {:?}",
        idx.len(),
        idx.iter().map(|e| &e.cmd).collect::<Vec<_>>()
    );
    anyhow::ensure!(
        idx[0].cmd == "echo HIST_A_2" && idx[0].term == a,
        "recency order: newest (A_2, terminal A) first, got {:?}",
        idx[0].cmd
    );
    anyhow::ensure!(
        idx.iter().any(|e| e.cmd == "echo HIST_A_1" && e.term == a),
        "A_1 attributed to A"
    );
    anyhow::ensure!(
        idx.iter()
            .any(|e| e.cmd == "echo HIST_B_1" && e.term == b && e.term_dead),
        "B_1 attributed to B with the supplied dead flag"
    );
    let b1_last = idx
        .iter()
        .find(|e| e.cmd == "echo HIST_B_1")
        .map(|e| e.last_ms)
        .unwrap();

    // Dedupe leg: the same command again in B ⇒ ONE entry, count 2, newest
    // instance representing. await_blocks accumulates only frames arriving
    // AFTER the call (the old rec was consumed by the earlier await), so
    // await the NEW closed rec by key and merge with the captured list.
    let old_key = recs_b
        .iter()
        .find(|r| r.cmd.contains("HIST_B_1"))
        .map(|r| (r.epoch, r.start_off))
        .unwrap();
    c2.send(&C2D::Input { id: b, bytes: b"echo HIST_B_1\r".to_vec() })?;
    let fresh = c2.await_blocks(b, 20, move |recs| {
        recs.iter().any(|r| {
            r.cmd.contains("HIST_B_1")
                && r.end_off.is_some()
                && (r.epoch, r.start_off) != old_key
        })
    })?;
    let mut recs_b2 = recs_b.clone();
    for r in fresh {
        match recs_b2
            .iter_mut()
            .find(|x| (x.epoch, x.start_off) == (r.epoch, r.start_off))
        {
            Some(x) => *x = r,
            None => recs_b2.push(r),
        }
    }
    recs_b2.sort_by_key(|r| (r.epoch, r.start_off));
    let lists2: Vec<(Uuid, String, bool, &[BlockRec])> = vec![
        (a, "A".into(), false, recs_a.as_slice()),
        (b, "B".into(), false, recs_b2.as_slice()),
    ];
    let idx2 = build_index(&lists2);
    anyhow::ensure!(idx2.len() == 3, "dedupe: still 3 entries, got {}", idx2.len());
    let b1 = idx2
        .iter()
        .find(|e| e.cmd == "echo HIST_B_1")
        .ok_or_else(|| anyhow::anyhow!("B_1 entry vanished"))?;
    anyhow::ensure!(b1.count == 2, "×N badge count, got {}", b1.count);
    anyhow::ensure!(
        b1.last_ms >= b1_last,
        "the newest instance must represent (last_ms regressed)"
    );
    anyhow::ensure!(
        idx2[0].cmd == "echo HIST_B_1",
        "re-run moves B_1 to the top (recency), got {:?}",
        idx2[0].cmd
    );

    // Filter leg (pure): tokenized AND over cmd, case-insensitive, identity
    // on empty.
    let hits = filter(&idx2, "hist_a");
    anyhow::ensure!(
        hits.len() == 2
            && hits
                .iter()
                .all(|&i| idx2[i as usize].cmd.contains("HIST_A")),
        "filter 'hist_a' must hit exactly the two A entries"
    );
    let hits = filter(&idx2, "echo a_2");
    anyhow::ensure!(
        hits.len() == 1 && idx2[hits[0] as usize].cmd == "echo HIST_A_2",
        "tokenized AND 'echo a_2' must hit exactly A_2"
    );
    anyhow::ensure!(filter(&idx2, "").len() == 3, "empty query is identity");

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c2, a);
    delete_terminal(&mut c2, b);
    Ok(())
}

fn case_composer_gate_replay() -> anyhow::Result<()> {
    use crate::daemon::blocks::HookVerb;
    use crate::gui::composer::{gate, ComposerState, GateInputs, GateVerdict, RawReason};
    use crate::gui::term_backend::HookCounters;
    use egui::{Key, Modifiers};

    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_comp_gr__")?;
    c.send(&C2D::Attach {
        id,
        cols: 120,
        rows: 30,
    })?;

    // The StreamPos base makes buffer offsets absolute (P2 contract).
    let mut base_off: Option<u64> = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && base_off.is_none() {
        if let Ok(D2C::StreamPos { id: rid, off }) = c.recv() {
            if rid == id {
                base_off = Some(off);
            }
        }
    }
    let base_off = base_off.ok_or_else(|| anyhow::anyhow!("no StreamPos on attach"))?;

    let mut buf: Vec<u8> = Vec::new();
    let mut store: Vec<BlockRec> = Vec::new();
    let pump = |c: &mut Conn,
                    buf: &mut Vec<u8>,
                    store: &mut Vec<BlockRec>,
                    secs: u64,
                    what: &str,
                    done: &dyn Fn(&[u8], &[BlockRec]) -> bool|
     -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if done(buf, store) {
                return Ok(());
            }
            match c.recv() {
                Ok(D2C::Output { id: rid, bytes }) if rid == id => {
                    buf.extend_from_slice(&bytes);
                }
                Ok(D2C::Blocks {
                    id: rid,
                    full,
                    recs,
                    ..
                }) if rid == id => {
                    if full {
                        *store = recs;
                    } else {
                        merge_blocks(store, recs);
                    }
                }
                _ => {}
            }
        }
        anyhow::bail!("gate-replay capture stalled waiting for: {what}")
    };

    // A bare \r guarantees at least one LIVE pre+prompt render lands in the
    // capture even if the first prompt raced the attach (a serialized Replay
    // carries no hooks by design).
    c.send(&C2D::Input {
        id,
        bytes: b"\r".to_vec(),
    })?;
    pump(&mut c, &mut buf, &mut store, 20, "first live prompt", &|b, _| {
        scan_events(b, 4096)
            .iter()
            .any(|(v, _)| matches!(v, HookVerb::Pre { .. }))
    })?;

    c.send(&C2D::Input {
        id,
        bytes: b"ping -t 127.0.0.1\r".to_vec(),
    })?;
    pump(&mut c, &mut buf, &mut store, 30, "ping output + open block", &|b, s| {
        find_sub(b, b"Reply from").is_some()
            && s.iter().any(|r| r.cmd.contains("ping -t") && r.end_off.is_none())
    })?;
    let cc = crate::win32_input::encode_key(Key::C, Modifiers::CTRL).expect("ctrl+c encodes");
    c.send(&C2D::Input { id, bytes: cc })?;
    pump(&mut c, &mut buf, &mut store, 30, "interrupt closes the block", &|_, s| {
        s.iter().any(|r| r.cmd.contains("ping -t") && r.end_off.is_some())
    })?;
    c.send(&C2D::Input {
        id,
        bytes: b"echo GATE_END\r".to_vec(),
    })?;
    pump(&mut c, &mut buf, &mut store, 20, "GATE_END block closes", &|_, s| {
        s.iter()
            .any(|r| r.cmd == "echo GATE_END" && r.end_off.is_some())
    })?;
    // Trailing 133;B of the final prompt (the bootstrap emits it ~15ms after
    // the pre): every pre must end up paired.
    pump(&mut c, &mut buf, &mut store, 10, "trailing PromptEnd", &|b, _| {
        let evs = scan_events(b, 4096);
        let pres = evs
            .iter()
            .filter(|(v, _)| matches!(v, HookVerb::Pre { .. }))
            .count();
        let pends = evs
            .iter()
            .filter(|(v, _)| matches!(v, HookVerb::PromptEnd))
            .count();
        pres > 0 && pends >= pres
    })?;

    // ── Offline replay: shared scanner, 7-byte chunks, pure gate logic. ──
    let events = scan_events(&buf, 7);
    anyhow::ensure!(
        events == scan_events(&buf, 4096),
        "chunk size changed the scanned event stream"
    );
    let mut st = ComposerState::default();
    let now = Instant::now();
    let (mut pre_n, mut exec_n) = (0u64, 0u64);
    let gate_at = |st: &ComposerState, boff: usize| -> GateVerdict {
        let abs = base_off + boff as u64;
        gate(&GateInputs {
            exec_busy: false,
            hooked: true,
            running: true,
            alt: false,
            mouse: false,
            open_block: store
                .iter()
                .any(|r| r.start_off <= abs && r.end_off.is_none_or(|e| e > abs)),
            at_prompt: st.at_prompt_latched(),
            // Grid-free replay: the settle window and the cursor cell are
            // simulated (their real counterparts are unit-tested).
            settled: st.at_prompt_latched(),
            cursor_clean: true,
            episode_used: false,
            asleep: false,
            cli_session: false,
        })
    };
    anyhow::ensure!(
        gate_at(&st, 0) == GateVerdict::Blocked(RawReason::NoPrompt),
        "verdict before any pre must be Blocked(NoPrompt)"
    );
    let mut ping_exec_boff: Option<usize> = None;
    // D* (perf-wave-3): a pre that closes a block defers end_off to the
    // following 133;A, so at the pre's own offset the record still reads
    // open (Busy) — the AutoArm lands at the PromptStart that carries the
    // close. A pre with no open block (bare Enter, ^C at a prompt) still
    // AutoArms immediately.
    let mut arm_due_at_prompt_start = false;
    for (verb, boff) in &events {
        match verb {
            HookVerb::Pre { .. } => pre_n += 1,
            HookVerb::Exec { cmd } => {
                exec_n += 1;
                if cmd.contains("ping -t") {
                    ping_exec_boff = Some(*boff);
                }
            }
            _ => {}
        }
        // One hook event per iteration, so the interleave is exact: the
        // verb just counted IS the latest event in the stream.
        st.on_stream_events(
            match verb {
                HookVerb::Exec { .. } => HookCounters::exec_last(pre_n, exec_n),
                _ => HookCounters::prompt_last(pre_n, exec_n),
            },
            now,
        );
        let verdict = gate_at(&st, *boff);
        match verb {
            HookVerb::Pre { .. } => match verdict {
                GateVerdict::AutoArm => {}
                GateVerdict::Blocked(RawReason::Busy) => arm_due_at_prompt_start = true,
                v => anyhow::bail!(
                    "after a pre the gate must AutoArm (no open block) or stay \
                     Busy until the 133;A close anchor, got {v:?}"
                ),
            },
            HookVerb::PromptStart if arm_due_at_prompt_start => {
                arm_due_at_prompt_start = false;
                anyhow::ensure!(
                    verdict == GateVerdict::AutoArm,
                    "at the 133;A close anchor the gate must AutoArm, got {verdict:?}"
                );
            }
            HookVerb::Exec { .. } => {
                arm_due_at_prompt_start = false;
                anyhow::ensure!(
                    verdict == GateVerdict::Blocked(RawReason::Busy),
                    "after an exec the gate must be Busy, got {verdict:?}"
                );
            }
            _ => {}
        }
    }
    anyhow::ensure!(
        !arm_due_at_prompt_start,
        "a deferred pre close never met its 133;A anchor in the capture"
    );

    // The claude-safety property, on real bytes: exec disarms BEFORE the
    // interactive app's first output byte reaches the stream.
    let exec_boff =
        ping_exec_boff.ok_or_else(|| anyhow::anyhow!("no exec event for ping in the capture"))?;
    let ping_out = find_sub(&buf, b"Pinging")
        .ok_or_else(|| anyhow::anyhow!("ping banner missing from the capture"))?;
    anyhow::ensure!(
        exec_boff < ping_out,
        "exec ({exec_boff}) did not precede the app's first output ({ping_out})"
    );
    // Offset plumbing sanity: the GUI-style absolute exec offset IS the
    // daemon's record key (P2 §8.1 money assertion, re-walked here).
    let ping_rec = store
        .iter()
        .find(|r| r.cmd.contains("ping -t"))
        .ok_or_else(|| anyhow::anyhow!("ping record missing"))?;
    anyhow::ensure!(
        base_off + exec_boff as u64 == ping_rec.start_off,
        "captured exec offset {} != record key {}",
        base_off + exec_boff as u64,
        ping_rec.start_off
    );

    // PromptEnd leg: after every pre, the next hook event is a PromptEnd
    // (skipping the D* 133;A close anchor, which sits between the pre and
    // the prompt text), and the rendered prompt TEXT sits between them in
    // the stream — the ordering the composer's cursor capture is grounded on.
    let mut prior_end = 0usize;
    for (i, (verb, boff)) in events.iter().enumerate() {
        if !matches!(verb, HookVerb::Pre { .. }) {
            continue;
        }
        let next = events[i + 1..]
            .iter()
            .find(|(v, _)| !matches!(v, HookVerb::Init { .. } | HookVerb::PromptStart));
        match next {
            Some((HookVerb::PromptEnd, pe_boff)) => {
                let between = strip_ansi(&String::from_utf8_lossy(&buf[*boff..*pe_boff]));
                anyhow::ensure!(
                    between.contains("PS "),
                    "prompt text did not precede its 133;B (pre at {boff}, 133;B at {pe_boff}: {between:?})"
                );
                prior_end = *pe_boff;
            }
            other => anyhow::bail!(
                "pre at {boff} not followed by a PromptEnd (next hook: {other:?})"
            ),
        }
    }
    let _ = prior_end;
    // Inert verb: the daemon never warned about the tokenless 133;B.
    anyhow::ensure!(
        !log_since(log0).contains("wrong token"),
        "daemon logged a token warning during the case (PromptEnd must be inert)"
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

// ───────────────────────── P5 controller cases ─────────────────────────

fn master_token() -> anyhow::Result<String> {
    let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    Ok(info.token)
}

/// Run with retry while the bootstrap hasn't reported yet (hooks_unverified):
/// a freshly spawned shell needs a moment to dot-source and emit `init`.
fn ctl_run_retry(
    c: &mut Conn,
    req_id: &mut u64,
    id: Uuid,
    cmd: &str,
    wait: Option<RunWait>,
    secs: u64,
) -> anyhow::Result<CtlBody> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        *req_id += 1;
        let body = c.ctl(
            *req_id,
            CtlRequest::Run {
                id,
                cmd: cmd.into(),
                force: false,
                force_self: false,
                wait,
            },
            secs,
        )?;
        match &body {
            CtlBody::Err { code, .. } if code == "hooks_unverified" => {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "hooks never went live within {secs}s"
                );
                std::thread::sleep(Duration::from_millis(500));
            }
            _ => return Ok(body),
        }
    }
}

fn err_code(body: &CtlBody) -> Option<&str> {
    match body {
        CtlBody::Err { code, .. } => Some(code.as_str()),
        _ => None,
    }
}

/// §14.1 ctl_scope — token minting + scope enforcement + the legacy-frame
/// drop + the recursion guard.
fn case_ctl_scope() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut legacy = Conn::open()?;
    let _ = legacy.first_snapshot()?;
    let id = create_probe_terminal(&mut legacy, "__probe_ctl_scope__")?;
    let id2 = create_probe_terminal(&mut legacy, "__probe_ctl_scope2__")?;

    // 1. Mint scoped tokens via the master ctl channel.
    let mut mc = Conn::open_ctl(&master, None)?;
    let ro_token = match mc.ctl(
        1,
        CtlRequest::TokenCreate {
            name: "probe_ro".into(),
            scope: SCOPE_READ,
        },
        10,
    )? {
        CtlBody::Token { token, scope, .. } => {
            anyhow::ensure!(scope == SCOPE_READ, "minted scope mangled");
            token
        }
        other => anyhow::bail!("TokenCreate returned {other:?}"),
    };
    let _in_token = match mc.ctl(
        2,
        CtlRequest::TokenCreate {
            name: "probe_in".into(),
            scope: SCOPE_READ | crate::protocol::SCOPE_INPUT,
        },
        10,
    )? {
        CtlBody::Token { token, .. } => token,
        other => anyhow::bail!("TokenCreate returned {other:?}"),
    };
    let tok_file = crate::state::data_dir().join("ctl-tokens.json");
    let tok_text = std::fs::read_to_string(&tok_file)?;
    anyhow::ensure!(
        tok_text.contains("probe_ro") && tok_text.contains("probe_in"),
        "ctl-tokens.json missing minted names"
    );

    // 2. Read-scoped connection: List works, everything else is forbidden.
    let mut ro = Conn::open_ctl(&ro_token, None)?;
    match ro.ctl(10, CtlRequest::List, 10)? {
        CtlBody::Listing { terminals, .. } => {
            anyhow::ensure!(
                terminals.iter().any(|t| t.id == id),
                "read scope List missing the probe terminal"
            );
        }
        other => anyhow::bail!("scoped List returned {other:?}"),
    }
    for (rid, req) in [
        (
            11,
            CtlRequest::Run {
                id,
                cmd: "echo NO".into(),
                force: false,
                force_self: false,
                wait: None,
            },
        ),
        (
            12,
            CtlRequest::SendRaw {
                id,
                bytes: b"echo NO\r".to_vec(),
                force_self: false,
            },
        ),
        (
            13,
            CtlRequest::Kill {
                id,
                force_self: false,
            },
        ),
        (
            14,
            CtlRequest::TokenCreate {
                name: "ladder".into(),
                scope: SCOPE_READ,
            },
        ),
    ] {
        let body = ro.ctl(rid, req, 10)?;
        anyhow::ensure!(
            err_code(&body) == Some("forbidden"),
            "read scope req {rid} not refused: {body:?}"
        );
    }

    // 3. A scoped legacy frame is DROPPED (never reaches the PTY) and the
    //    connection survives.
    ro.send(&C2D::Input {
        id,
        bytes: b"echo LEAK_XYZ\r".to_vec(),
    })?;
    std::thread::sleep(Duration::from_secs(2));
    match mc.ctl(3, CtlRequest::ReadTail { id, lines: 200 }, 10)? {
        CtlBody::Tail { lines, .. } => {
            anyhow::ensure!(
                !lines.iter().any(|l| l.contains("LEAK_XYZ")),
                "scoped legacy Input leaked into the terminal"
            );
        }
        other => anyhow::bail!("ReadTail returned {other:?}"),
    }
    ro.assert_alive()?;
    anyhow::ensure!(
        log_since(log0).contains("scoped controller sent a non-Ctl frame"),
        "legacy-frame drop was not logged"
    );

    // 4. Recursion guard: a controller living inside `id` may not drive it…
    let mut selfc = Conn::open_ctl(&master, Some(id))?;
    let body = selfc.ctl(
        20,
        CtlRequest::Run {
            id,
            cmd: "echo CTL_SELF_NO".into(),
            force: false,
            force_self: false,
            wait: None,
        },
        10,
    )?;
    anyhow::ensure!(
        err_code(&body) == Some("self_target"),
        "self Run not refused: {body:?}"
    );
    let body = selfc.ctl(
        21,
        CtlRequest::Kill {
            id,
            force_self: false,
        },
        10,
    )?;
    anyhow::ensure!(
        err_code(&body) == Some("self_target"),
        "self Kill not refused: {body:?}"
    );
    // …unless forced (asserted via the block record the run produces)…
    let mut rid = 21u64;
    let deadline = Instant::now() + Duration::from_secs(20);
    let done = loop {
        rid += 1;
        let body = selfc.ctl(
            rid,
            CtlRequest::Run {
                id,
                cmd: "echo CTL_SELF_OK_9".into(),
                force: false,
                force_self: true,
                wait: Some(RunWait {
                    timeout_ms: 15_000,
                    tail_bytes: 4096,
                }),
            },
            20,
        )?;
        match &body {
            CtlBody::Err { code, .. } if code == "hooks_unverified" => {
                anyhow::ensure!(Instant::now() < deadline, "hooks never went live");
                std::thread::sleep(Duration::from_millis(500));
            }
            _ => break body,
        }
    };
    match done {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(exit == Some(0), "forced self run exit {exit:?}");
            anyhow::ensure!(
                output.contains("CTL_SELF_OK_9"),
                "forced self run output missing marker: {output:?}"
            );
        }
        other => anyhow::bail!("forced self Run returned {other:?}"),
    }
    // …and a DIFFERENT terminal is fair game for the same connection.
    match selfc.ctl(
        40,
        CtlRequest::Kill {
            id: id2,
            force_self: false,
        },
        10,
    )? {
        CtlBody::Done => {}
        other => anyhow::bail!("Kill other returned {other:?}"),
    }

    // 5. Revoke both; the list must be clean of probe names.
    for (rid, name) in [(50, "probe_ro"), (51, "probe_in")] {
        match mc.ctl(
            rid,
            CtlRequest::TokenRevoke { name: name.into() },
            10,
        )? {
            CtlBody::Done => {}
            other => anyhow::bail!("TokenRevoke returned {other:?}"),
        }
    }
    match mc.ctl(52, CtlRequest::TokenList, 10)? {
        CtlBody::Tokens { list } => anyhow::ensure!(
            !list.iter().any(|t| t.name.starts_with("probe_")),
            "revoked tokens still listed"
        ),
        other => anyhow::bail!("TokenList returned {other:?}"),
    }

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut legacy, id);
    delete_terminal(&mut legacy, id2);
    Ok(())
}

/// §14.2 ctl_run_wait — the composite round trip (the money case).
fn case_ctl_run_wait() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut legacy = Conn::open()?;
    let _ = legacy.first_snapshot()?;
    let id = create_probe_terminal(&mut legacy, "__probe_ctl_run__")?;
    let mut c = Conn::open_ctl(&master, None)?;
    let mut rid = 100u64;

    // 1+2. One Run → ONE RunDone with clean, block-exact output.
    let body = ctl_run_retry(
        &mut c,
        &mut rid,
        id,
        "echo CTL_RUN_OK_77",
        Some(RunWait {
            timeout_ms: 20_000,
            tail_bytes: 8192,
        }),
        25,
    )?;
    match &body {
        CtlBody::RunDone {
            exit,
            duration_ms,
            output,
            ..
        } => {
            anyhow::ensure!(*exit == Some(0), "exit {exit:?}");
            anyhow::ensure!(*duration_ms < 20_000, "duration {duration_ms}");
            anyhow::ensure!(
                output.contains("CTL_RUN_OK_77"),
                "output missing marker: {output:?}"
            );
            anyhow::ensure!(
                !output.contains('\u{1b}') && !output.contains('\u{7}') && !output.contains("7717"),
                "output not stripped: {output:?}"
            );
            anyhow::ensure!(
                output
                    .lines()
                    .all(|l| !l.trim_start().starts_with("PS ")),
                "prompt text leaked into the block range: {output:?}"
            );
        }
        other => anyhow::bail!("Run(wait) returned {other:?}"),
    }

    // 3. Prompt wait resolves (immediately at an idle prompt, or on the next
    //    live pre).
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::Wait {
            id,
            cond: WaitCond::Prompt,
            timeout_ms: 5000,
        },
        10,
    )? {
        CtlBody::Waited {
            hit: WaitHit::Prompt,
        } => {}
        other => anyhow::bail!("Wait(Prompt) returned {other:?}"),
    }

    // 4. Live OutputMatch: register on a second conn, then cause the output.
    let mut w = Conn::open_ctl(&master, None)?;
    w.send(&C2D::Ctl {
        req_id: 900,
        req: CtlRequest::Wait {
            id,
            cond: WaitCond::OutputMatch {
                pattern: "CTL_WM_9".into(),
                regex: false,
                from_off: None,
            },
            timeout_ms: 15_000,
        },
    })?;
    std::thread::sleep(Duration::from_millis(300)); // registration beats the run
    rid += 1;
    let at_off = match c.ctl(
        rid,
        CtlRequest::Run {
            id,
            cmd: "echo CTL_WM_9".into(),
            force: false,
            force_self: false,
            wait: None,
        },
        10,
    )? {
        CtlBody::RunStarted { at_off } => at_off,
        other => anyhow::bail!("Run(no wait) returned {other:?}"),
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let line = loop {
        anyhow::ensure!(Instant::now() < deadline, "live OutputMatch never resolved");
        if let Ok(D2C::Ctl { req_id: 900, body }) = w.recv() {
            match body {
                CtlBody::Waited {
                    hit: WaitHit::Output { line, .. },
                } => break line,
                other => anyhow::bail!("live wait returned {other:?}"),
            }
        }
    };
    anyhow::ensure!(line.contains("CTL_WM_9"), "matched line {line:?}");

    // 5. from_off leg: the same match resolves from journal HISTORY (the
    //    register-after-output race, closed).
    std::thread::sleep(Duration::from_millis(500));
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::Wait {
            id,
            cond: WaitCond::OutputMatch {
                pattern: "CTL_WM_9".into(),
                regex: false,
                from_off: Some(at_off),
            },
            timeout_ms: 5000,
        },
        10,
    )? {
        CtlBody::Waited {
            hit: WaitHit::Output { line, .. },
        } => anyhow::ensure!(line.contains("CTL_WM_9"), "history line {line:?}"),
        other => anyhow::bail!("from_off wait returned {other:?}"),
    }

    // 6. Timeout leg: sweeps run on the 250ms flush tick.
    rid += 1;
    let t0 = Instant::now();
    let body = c.ctl(
        rid,
        CtlRequest::Wait {
            id,
            cond: WaitCond::OutputMatch {
                pattern: "NEVER_MATCHES_42".into(),
                regex: false,
                from_off: None,
            },
            timeout_ms: 1200,
        },
        10,
    )?;
    let waited = t0.elapsed();
    anyhow::ensure!(
        err_code(&body) == Some("timeout"),
        "no-match wait returned {body:?}"
    );
    anyhow::ensure!(
        waited >= Duration::from_millis(1100) && waited <= Duration::from_secs(3),
        "timeout fired at {waited:?} (expected ~1.2–2.0s)"
    );

    // 7. Embedded newline is refused (each \r is a separate submission — one
    //    exit code for N commands would be a lie).
    rid += 1;
    let body = c.ctl(
        rid,
        CtlRequest::Run {
            id,
            cmd: "echo a\necho b".into(),
            force: false,
            force_self: false,
            wait: None,
        },
        10,
    )?;
    anyhow::ensure!(
        err_code(&body) == Some("multiline"),
        "multiline Run returned {body:?}"
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut legacy, id);
    Ok(())
}

/// §14.3 ctl_busy_gate — refuse-when-busy through a real shell, chord
/// interrupt, and the ungated raw path on a hookless terminal.
fn case_ctl_busy_gate() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut legacy = Conn::open()?;
    let _ = legacy.first_snapshot()?;
    let id = create_probe_terminal(&mut legacy, "__probe_ctl_busy__")?;
    let mut c = Conn::open_ctl(&master, None)?;
    let mut rid = 200u64;

    // 1. Open a long-running block.
    match ctl_run_retry(&mut c, &mut rid, id, "ping -t 127.0.0.1", None, 25)? {
        CtlBody::RunStarted { .. } => {}
        other => anyhow::bail!("ping Run returned {other:?}"),
    }
    let poll_blocks = |c: &mut Conn,
                       rid: &mut u64,
                       secs: u64,
                       pred: &dyn Fn(&[BlockRec]) -> bool|
     -> anyhow::Result<Vec<BlockRec>> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            *rid += 1;
            if let CtlBody::Blocks { recs } =
                c.ctl(*rid, CtlRequest::ReadBlocks { id, last: 20 }, 10)?
            {
                if pred(&recs) {
                    return Ok(recs);
                }
            }
            anyhow::ensure!(Instant::now() < deadline, "block condition not met in {secs}s");
            std::thread::sleep(Duration::from_millis(300));
        }
    };
    poll_blocks(&mut c, &mut rid, 20, &|recs| {
        recs.iter()
            .any(|r| r.cmd.contains("ping -t") && r.end_off.is_none())
    })?;

    // 2. A Run against the open block refuses with the offender named.
    rid += 1;
    let body = c.ctl(
        rid,
        CtlRequest::Run {
            id,
            cmd: "echo NOPE".into(),
            force: false,
            force_self: false,
            wait: None,
        },
        10,
    )?;
    match &body {
        CtlBody::Err { code, msg } if code == "busy" => {
            anyhow::ensure!(msg.contains("ping"), "busy msg lacks the command: {msg}");
        }
        other => anyhow::bail!("busy Run returned {other:?}"),
    }

    // 3. Daemon-encoded interrupt chord closes it (regression-tests chord
    //    encoding against whatever input mode conhost negotiated).
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::SendChord {
            id,
            chord: CtlChord::CtrlC,
            force_self: false,
        },
        10,
    )? {
        CtlBody::Done => {}
        other => anyhow::bail!("SendChord returned {other:?}"),
    }
    poll_blocks(&mut c, &mut rid, 20, &|recs| {
        recs.iter()
            .any(|r| r.cmd.contains("ping -t") && r.end_off.is_some())
    })?;

    // 4. The same Run now succeeds. NOTE `cmd /c echo`: a bare cmdlet echo
    //    would report the interrupted ping's stale $LASTEXITCODE
    //    (0xC000013A) — exit codes are documented best-effort for
    //    cmdlet-only pipelines; a native command sets a fresh one.
    let body = ctl_run_retry(
        &mut c,
        &mut rid,
        id,
        "cmd /c echo BUSY_CLEAR_5",
        Some(RunWait {
            timeout_ms: 15_000,
            tail_bytes: 4096,
        }),
        20,
    )?;
    match &body {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(*exit == Some(0), "post-interrupt run exit {exit:?}");
            anyhow::ensure!(output.contains("BUSY_CLEAR_5"), "output {output:?}");
        }
        other => anyhow::bail!("post-interrupt Run returned {other:?}"),
    }

    // 5. Hookless leg: cmd.exe refuses run but SendRaw is ungated by design.
    rid += 1;
    let cmd_id = match c.ctl(
        rid,
        CtlRequest::CreateTerminal {
            spec: NewTerminal {
                name: "__probe_ctl_cmd__".into(),
                folder: None,
                kind: TermKind::Custom,
                program: "cmd.exe".into(),
                args: vec![],
                cwd: "C:\\".into(),
                already_launched: false,
                shell_cfg: None,
            },
        },
        15,
    )? {
        CtlBody::Created { id } => id,
        other => anyhow::bail!("CreateTerminal returned {other:?}"),
    };
    // Wait for it to be Running (spawn is async relative to the reply).
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            rid += 1;
            if let CtlBody::Listing { terminals, .. } = c.ctl(rid, CtlRequest::List, 10)? {
                if terminals
                    .iter()
                    .any(|t| t.id == cmd_id && t.status == "running")
                {
                    break;
                }
            }
            anyhow::ensure!(Instant::now() < deadline, "cmd.exe terminal never ran");
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    rid += 1;
    let body = c.ctl(
        rid,
        CtlRequest::Run {
            id: cmd_id,
            cmd: "echo NOPE".into(),
            force: false,
            force_self: false,
            wait: None,
        },
        10,
    )?;
    anyhow::ensure!(
        err_code(&body) == Some("not_hooked"),
        "hookless Run returned {body:?}"
    );
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::SendRaw {
            id: cmd_id,
            bytes: b"echo RAW_OK_5\r".to_vec(),
            force_self: false,
        },
        10,
    )? {
        CtlBody::Done => {}
        other => anyhow::bail!("SendRaw returned {other:?}"),
    }
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            rid += 1;
            if let CtlBody::Tail { lines, .. } = c.ctl(
                rid,
                CtlRequest::ReadTail {
                    id: cmd_id,
                    lines: 100,
                },
                10,
            )? {
                // conhost renders cmd.exe line breaks as cursor positioning,
                // so the STRIPPED journal glues output to the next prompt
                // ("RAW_OK_5C:\>"): match the line START, and exclude the
                // echoed command line (which ends with the marker instead).
                if lines
                    .iter()
                    .any(|l| l.trim_start().starts_with("RAW_OK_5") && !l.contains("echo"))
                {
                    break;
                }
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "raw echo output never reached the journal"
            );
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut legacy, id);
    delete_terminal(&mut legacy, cmd_id);
    Ok(())
}

/// §14.4 ctl_read — the read surfaces + shared-helper equivalence + events.
fn case_ctl_read() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut legacy = Conn::open()?;
    let _ = legacy.first_snapshot()?;
    let id = create_probe_terminal(&mut legacy, "__probe_ctl_read__")?;
    let mut c = Conn::open_ctl(&master, None)?;
    let mut rid = 300u64;

    // 1. Two commands with distinct exits.
    let body = ctl_run_retry(
        &mut c,
        &mut rid,
        id,
        "echo CTL_READ_A",
        Some(RunWait {
            timeout_ms: 15_000,
            tail_bytes: 4096,
        }),
        25,
    )?;
    anyhow::ensure!(
        matches!(&body, CtlBody::RunDone { exit: Some(0), .. }),
        "echo run returned {body:?}"
    );
    let body = ctl_run_retry(
        &mut c,
        &mut rid,
        id,
        "cmd /c exit 3",
        Some(RunWait {
            timeout_ms: 15_000,
            tail_bytes: 4096,
        }),
        25,
    )?;
    anyhow::ensure!(
        matches!(&body, CtlBody::RunDone { exit: Some(3), .. }),
        "exit-3 run returned {body:?}"
    );

    // 2. ReadTail: stripped, seam-free.
    rid += 1;
    match c.ctl(rid, CtlRequest::ReadTail { id, lines: 100 }, 10)? {
        CtlBody::Tail { lines, .. } => {
            anyhow::ensure!(
                lines.iter().any(|l| l.trim() == "CTL_READ_A"),
                "tail missing output: {lines:?}"
            );
            let joined = lines.join("\n");
            anyhow::ensure!(
                !joined.contains('\u{1b}')
                    && !joined.contains('\u{7}')
                    && !joined.contains("7717")
                    && !joined.contains("tc:seam"),
                "tail not clean"
            );
        }
        other => anyhow::bail!("ReadTail returned {other:?}"),
    }

    // 3. ReadScreen: the live prompt is visible, cursor in range.
    rid += 1;
    match c.ctl(rid, CtlRequest::ReadScreen { id }, 10)? {
        CtlBody::Screen {
            lines,
            cursor_row,
            alt_screen,
            ..
        } => {
            anyhow::ensure!(!alt_screen, "shell reported alt-screen");
            anyhow::ensure!(
                lines.iter().any(|l| l.starts_with("PS ")),
                "no prompt on screen: {lines:?}"
            );
            anyhow::ensure!(
                (cursor_row as usize) < lines.len(),
                "cursor row {cursor_row} out of {} lines",
                lines.len()
            );
        }
        other => anyhow::bail!("ReadScreen returned {other:?}"),
    }

    // 4. ReadBlocks carries both records with their exits.
    rid += 1;
    let echo_rec = match c.ctl(rid, CtlRequest::ReadBlocks { id, last: 10 }, 10)? {
        CtlBody::Blocks { recs } => {
            anyhow::ensure!(
                recs.iter()
                    .any(|r| r.cmd.contains("CTL_READ_A") && r.exit == Some(0)),
                "echo rec missing"
            );
            anyhow::ensure!(
                recs.iter()
                    .any(|r| r.cmd.contains("exit 3") && r.exit == Some(3)),
                "exit-3 rec missing"
            );
            recs.iter()
                .find(|r| r.cmd.contains("CTL_READ_A"))
                .cloned()
                .unwrap()
        }
        other => anyhow::bail!("ReadBlocks returned {other:?}"),
    };

    // 5. Shared-helper equivalence: the Ctl reply and the legacy
    //    C2D::BlockText reply are the same text, byte for byte.
    rid += 1;
    let (ctl_text, ctl_trunc) = match c.ctl(
        rid,
        CtlRequest::ReadBlockText {
            id,
            start_off: echo_rec.start_off,
        },
        10,
    )? {
        CtlBody::BlockText { text, truncated } => (text, truncated),
        other => anyhow::bail!("ReadBlockText returned {other:?}"),
    };
    legacy.send(&C2D::BlockText {
        id,
        start_off: echo_rec.start_off,
    })?;
    let (legacy_text, legacy_trunc) = legacy.await_block_text(id, echo_rec.start_off, 10)?;
    anyhow::ensure!(
        ctl_text == legacy_text && ctl_trunc == legacy_trunc,
        "shared helper drift: ctl {:?} vs legacy {:?}",
        ctl_text,
        legacy_text
    );

    // 6. Events: Subscribe on a second conn, run a command, kill.
    let mut sub = Conn::open_ctl(&master, None)?;
    match sub.ctl(
        900,
        CtlRequest::Subscribe {
            ids: Some(vec![id]),
            kinds: EV_BLOCKS | EV_EXIT,
        },
        10,
    )? {
        CtlBody::Subscribed => {}
        other => anyhow::bail!("Subscribe returned {other:?}"),
    }
    // `cmd /c echo`: a cmdlet echo would inherit the stale $LASTEXITCODE
    // from the `cmd /c exit 3` above (best-effort exit semantics); the
    // closed-event exit assertion needs a native command's fresh 0.
    let body = ctl_run_retry(
        &mut c,
        &mut rid,
        id,
        "cmd /c echo CTL_EV_1",
        Some(RunWait {
            timeout_ms: 15_000,
            tail_bytes: 4096,
        }),
        20,
    )?;
    anyhow::ensure!(
        matches!(&body, CtlBody::RunDone { .. }),
        "event-leg run returned {body:?}"
    );
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::Kill {
            id,
            force_self: false,
        },
        10,
    )? {
        CtlBody::Done => {}
        other => anyhow::bail!("Kill returned {other:?}"),
    }
    // Collect until we have open→close for the command AND the exit.
    let deadline = Instant::now() + Duration::from_secs(20);
    let (mut opened_at, mut closed_at, mut exited) = (None, None, false);
    let mut n = 0usize;
    while Instant::now() < deadline && !(opened_at.is_some() && closed_at.is_some() && exited) {
        if let Ok(D2C::Ctl {
            req_id: 900,
            body: CtlBody::Event { ev },
        }) = sub.recv()
        {
            n += 1;
            match ev {
                CtlEvent::BlockOpened { rec, .. } if rec.cmd.contains("CTL_EV_1") => {
                    opened_at = Some(n);
                }
                CtlEvent::BlockClosed { rec, .. } if rec.cmd.contains("CTL_EV_1") => {
                    anyhow::ensure!(rec.exit == Some(0), "closed event exit {:?}", rec.exit);
                    closed_at = Some(n);
                }
                CtlEvent::Exited { id: eid, .. } if eid == id => exited = true,
                _ => {}
            }
        }
    }
    let (o, cl) = match (opened_at, closed_at) {
        (Some(o), Some(cl)) => (o, cl),
        _ => anyhow::bail!("missing block events (opened {opened_at:?}, closed {closed_at:?})"),
    };
    anyhow::ensure!(o < cl, "BlockClosed arrived before BlockOpened");
    anyhow::ensure!(exited, "no Exited event after Kill");

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut legacy, id);
    Ok(())
}

/// Hidden screenshot-verification helpers — never part of the default suite.
/// P2's in-grid chrome only forms for LIVE post-attach output, so verifying
/// it by screenshot without injecting input into the user's session takes
/// two steps: `--probe blocks_demo_create` (make a demo terminal and float
/// it to the sidebar top so a fresh GUI auto-selects it), launch the GUI,
/// then `--probe blocks_demo_run` (drive commands into that terminal over
/// IPC while the GUI watches). Clean up with `--probe sweep`.
fn case_blocks_demo_create() -> anyhow::Result<()> {
    let mut c = Conn::open()?;
    let state = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_blocks_demo__")?;
    // Sidebar order walks folders first: to be auto-selected by a fresh GUI
    // the demo must live in the FIRST folder (when one exists), at the top.
    let first_folder = {
        let mut fs = state.folders.clone();
        fs.sort_by_key(|f| f.order);
        fs.first().map(|f| f.id)
    };
    if let Some(fid) = first_folder {
        c.send(&C2D::MoveTerminal {
            id,
            folder: Some(fid),
        })?;
    }
    c.send(&C2D::ReorderTerminal { id, delta: -1000 })?;
    std::thread::sleep(Duration::from_millis(300));
    println!("demo terminal {id} ready");
    Ok(())
}

fn case_blocks_demo_run() -> anyhow::Result<()> {
    let mut c = Conn::open()?;
    let state = c.first_snapshot()?;
    let id = state
        .terminals
        .iter()
        .find(|t| t.name == "__probe_blocks_demo__")
        .ok_or_else(|| anyhow::anyhow!("run blocks_demo_create first"))?
        .id;
    c.send(&C2D::Attach { id, cols: 0, rows: 0 })?;
    for (cmd, marker) in [
        ("echo ok", "echo ok"),
        ("cmd /c exit 3", "exit 3"),
        ("Get-ChildItem C:\\ | Select-Object -First 4", "Select-Object"),
    ] {
        c.send(&C2D::Input {
            id,
            bytes: format!("{cmd}\r").into_bytes(),
        })?;
        let m = marker.to_string();
        c.await_blocks(id, 20, move |recs| {
            recs.iter().any(|r| r.cmd.contains(&m) && r.end_off.is_some())
        })?;
    }
    // Leave an OPEN block so the "separator only, nothing else" rule for
    // open blocks is photographable too.
    c.send(&C2D::Input {
        id,
        bytes: b"ping -t 127.0.0.1\r".to_vec(),
    })?;
    c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("ping -t") && r.end_off.is_none())
    })?;
    println!("demo commands done");
    Ok(())
}

/// Hidden screenshot helper (P3): interrupt whatever the demo terminal is
/// running with a win32 Ctrl+C. At an idle prompt this cancels the (empty)
/// line. Either way a FRESH prompt renders — live `pre` + `133;B` — so a
/// watching GUI's composer auto-arms, photographable without touching user
/// input. Pair with blocks_demo_create/run; clean up with `--probe sweep`.
fn case_composer_demo_arm() -> anyhow::Result<()> {
    use egui::{Key, Modifiers};
    let mut c = Conn::open()?;
    let state = c.first_snapshot()?;
    let id = state
        .terminals
        .iter()
        .find(|t| t.name == "__probe_blocks_demo__")
        .ok_or_else(|| anyhow::anyhow!("run blocks_demo_create first"))?
        .id;
    let cc = crate::win32_input::encode_key(Key::C, Modifiers::CTRL).expect("ctrl+c encodes");
    c.send(&C2D::Input { id, bytes: cc })?;
    std::thread::sleep(Duration::from_millis(1500));
    println!("demo prompt refreshed (a watching GUI's composer should now be armed)");
    Ok(())
}

// ─────────────────────────── P6a WSL cases ───────────────────────────

/// Marker error for environment-gated cases (P6 §12): the runner prints
/// `SKIP(<case>): <reason>` and counts it separately from passes.
fn skip(reason: String) -> anyhow::Error {
    anyhow::anyhow!("SKIP: {reason}")
}

/// The distro the WSL probes run in: the Lxss default, else the first
/// installed one (same enumerator the launcher uses — no `wsl -l` parse).
fn wsl_probe_distro() -> Option<String> {
    let name = std::env::var("TC_PROBE_WSL_DISTRO").ok()?;
    // The installed list is read only for an acceptable name (a user's
    // distro is never even looked up).
    if !wsl_probe_distro_ok(&name) {
        eprintln!("[probe] refusing WSL distro {name:?}: only a disposable pulse-probe-* distro imported for the run is used");
        return None;
    }
    let installed: Vec<String> = crate::gui::shells::wsl_distros().into_iter().map(|d| d.name).collect();
    wsl_probe_pick(Some(&name), &installed)
}

/// The distro the WSL probe runner uses (pure, J15/H1 at the caller): the
/// one NAMED, only when it is a disposable `pulse-probe-*` distro that is
/// installed — never any other, however it is named or installed.
fn wsl_probe_pick(named: Option<&str>, installed: &[String]) -> Option<String> {
    let name = named?;
    if !wsl_probe_distro_ok(name) {
        return None;
    }
    installed.iter().find(|d| d.as_str() == name).cloned()
}

/// H1: the WSL probes run ONLY in a distro named explicitly
/// (`TC_PROBE_WSL_DISTRO`) and disposable by name — never the default
/// distro, never a user's (Ubuntu, Ubuntu-24.04, docker-desktop, …).
fn wsl_probe_distro_ok(name: &str) -> bool {
    name.starts_with("pulse-probe-") && name.len() > "pulse-probe-".len()
}

/// Create a WslShell probe terminal (exactly the launcher's persisted shape:
/// program wsl.exe, args `-d <distro>` — the daemon synthesizes the
/// --cd/--exec tail) and wait until Running.
fn create_wsl_terminal(c: &mut Conn, name: &str, distro: &str) -> anyhow::Result<Uuid> {
    create_wsl_terminal_cfg(c, name, distro, None)
}

/// `create_wsl_terminal` with an explicit ShellCfg — the nested-shell-hooks
/// legs pin BOTH lanes: opted out (`auto_reestablish: false` ⇒ no hook
/// injection, the pre-v0.1.14 hookless nested contract) and the default
/// (injection on).
fn create_wsl_terminal_cfg(
    c: &mut Conn,
    name: &str,
    distro: &str,
    shell_cfg: Option<crate::state::ShellCfg>,
) -> anyhow::Result<Uuid> {
    c.send(&C2D::CreateTerminal {
        spec: NewTerminal {
            name: name.into(),
            folder: None,
            kind: TermKind::Shell,
            program: "wsl.exe".into(),
            args: vec!["-d".into(), distro.into()],
            cwd: "C:\\".into(),
            already_launched: false,
            shell_cfg,
        },
    })?;
    let state = c.snapshot_until(15, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == name && t.status == TermStatus::Running)
    })?;
    Ok(state.terminals.iter().find(|t| t.name == name).unwrap().id)
}

/// Await the daemon's first hooked prompt for `id` via the P5 wait engine
/// (resolves on a token-checked `pre` — proves hook delivery, token, and
/// hook grammar end-to-end for ANY hooked family: rcfile for WSL, PROMPT
/// env for cmd). Wait{Prompt} REFUSES registration with `hooks_unverified`
/// until the bootstrap's first event lands, so this retries through the
/// boot window (a cold distro takes seconds).
fn await_hooked_prompt(ctl: &mut Conn, rid: &mut u64, id: Uuid, secs: u64) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        *rid += 1;
        match ctl.ctl(
            *rid,
            CtlRequest::Wait {
                id,
                cond: WaitCond::Prompt,
                timeout_ms: 10_000,
            },
            20,
        )? {
            CtlBody::Waited {
                hit: WaitHit::Prompt,
            } => return Ok(()),
            CtlBody::Err { code, .. } if code == "hooks_unverified" || code == "timeout" => {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "shell never reached a hooked prompt within {secs}s (last: {code})"
                );
                std::thread::sleep(Duration::from_millis(500));
            }
            other => anyhow::bail!("Wait(Prompt) returned {other:?}"),
        }
    }
}

/// Fresh attach → the trailing PromptState (the composer's cold-arm input).
fn attach_prompt_state(id: Uuid, cols: u16, rows: u16) -> anyhow::Result<(bool, bool)> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    c.send(&C2D::Attach { id, cols, rows })?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        anyhow::ensure!(Instant::now() < deadline, "no PromptState within 15s");
        if let Ok(D2C::PromptState {
            id: rid,
            at_prompt,
            clean,
            ..
        }) = c.recv()
        {
            if rid == id {
                return Ok((at_prompt, clean));
            }
        }
    }
}

/// P6a P1 `wsl_hooks`: a WslShell terminal comes up HOOKED end-to-end —
/// token-checked init (with the bash-reported shell/home fields in the log),
/// a real block round-trip via `tc run` semantics (exit 0, output captured),
/// the POSIX cwd namespace in the record, and PromptState certifying the
/// composer gate inputs (at_prompt + clean) on a cold attach.
fn case_wsl_hooks() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_wsl_terminal(&mut c, "__probe_wsl_hooks__", &distro)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;

    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4000u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;

    // Token-checked init with the P6a fields (bash bootstrap reports them).
    let log = log_since(log0);
    anyhow::ensure!(
        log.contains(&format!("terminal {id}: block hooks active")),
        "no token-checked init in daemon.log"
    );
    anyhow::ensure!(
        log.contains("shell=bash") && log.contains("home=/"),
        "init did not carry the bash shell/home fields: {:?}",
        log.lines()
            .filter(|l| l.contains("block hooks active"))
            .collect::<Vec<_>>()
    );

    // One real block round-trip through the P5 run gate.
    let body = ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "echo TC_WSL_OK_1",
        Some(RunWait {
            timeout_ms: 30_000,
            tail_bytes: 8192,
        }),
        60,
    )?;
    match &body {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(*exit == Some(0), "bash $? should be 0, got {exit:?}");
            anyhow::ensure!(
                output.contains("TC_WSL_OK_1"),
                "block output missing marker: {output:?}"
            );
        }
        other => anyhow::bail!("Run(wait) on WSL returned {other:?}"),
    }
    // The record carries the POSIX cwd verbatim (namespace doctrine §4).
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("TC_WSL_OK_1") && r.end_off.is_some())
    })?;
    let rec = recs
        .iter()
        .find(|r| r.cmd.contains("TC_WSL_OK_1"))
        .unwrap();
    let cwd = rec.cwd.as_ref().map(|p| p.to_string_lossy().into_owned());
    anyhow::ensure!(
        cwd.as_deref().is_some_and(|c| c.starts_with('/')),
        "block cwd should be a POSIX path, got {cwd:?}"
    );
    anyhow::ensure!(rec.exit == Some(0), "record exit {:?}", rec.exit);

    // Composer gate inputs on a cold attach: at_prompt + clean.
    std::thread::sleep(Duration::from_millis(600));
    let (at_prompt, clean) = attach_prompt_state(id, 100, 28)?;
    anyhow::ensure!(at_prompt, "idle hooked WSL prompt must certify at_prompt");
    anyhow::ensure!(clean, "untouched WSL prompt must certify clean");

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// P6a P2 `wsl_composer_semantics`: the composer-facing signal contract on
/// bash — readline advertises bracketed paste (?2004h: the GUI's submit path
/// keys on TermMode::BRACKETED_PASTE), the Ctrl+C clear chord re-latches a
/// fresh clean prompt (bash re-runs PROMPT_COMMAND after ^C — pins D15), and
/// a bracketed multi-line submit yields ONE block carrying both lines.
fn case_wsl_composer_semantics() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_wsl_terminal(&mut c, "__probe_wsl_comp__", &distro)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4100u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;

    // Bracketed paste observed from the remote readline: the mode assertion
    // rides the serialized replay (modes re-asserted) or raw prompt bytes.
    std::thread::sleep(Duration::from_millis(400));
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let replay = c2.replay(id)?;
    anyhow::ensure!(
        String::from_utf8_lossy(&replay).contains("[?2004h"),
        "bash readline did not advertise bracketed paste (?2004h) in the replay"
    );
    drop(c2);

    // Dirty prompt: stray typed bytes ⇒ clean:false on a cold attach.
    c.send(&C2D::Input {
        id,
        bytes: b"tcjunk".to_vec(),
    })?;
    std::thread::sleep(Duration::from_millis(600));
    let (at1, clean1) = attach_prompt_state(id, 100, 28)?;
    anyhow::ensure!(at1, "typed junk must not clear the prompt latch");
    anyhow::ensure!(!clean1, "typed junk must report clean:false");

    // The clear chord: win32 Ctrl+C. bash aborts the line AND re-runs
    // PROMPT_COMMAND ⇒ a NEW pre + 133;B latch, clean again (D15).
    {
        use egui::{Key, Modifiers};
        let cc = crate::win32_input::encode_key(Key::C, Modifiers::CTRL).expect("ctrl+c encodes");
        c.send(&C2D::Input { id, bytes: cc })?;
    }
    std::thread::sleep(Duration::from_millis(1200));
    let (at2, clean2) = attach_prompt_state(id, 100, 28)?;
    anyhow::ensure!(at2, "Ctrl+C must re-latch a fresh prompt (new pre+133;B)");
    anyhow::ensure!(clean2, "the re-latched prompt must be clean");

    // Multi-line bracketed submit ⇒ ONE accept, ONE exec latch, ONE block.
    // Measured bash reality (deviates from the spec's history-1 claim): two
    // pasted SIMPLE commands land as separate history entries, so the block's
    // cmd carries the FIRST line — but both commands run inside the one block
    // and its OUTPUT range brackets both results. Compound commands (loops)
    // fold to one entry via cmdhist and would carry every line.
    c.send(&C2D::Input {
        id,
        bytes: b"\x1b[200~echo TC_ML_A\necho TC_ML_B\x1b[201~\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 30, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("TC_ML_A") && r.end_off.is_some())
    })?;
    let ml: Vec<_> = recs
        .iter()
        .filter(|r| r.cmd.contains("TC_ML_A") || r.cmd.contains("TC_ML_B"))
        .collect();
    anyhow::ensure!(
        ml.len() == 1,
        "multi-line paste must yield ONE block, got {:?}",
        ml.iter().map(|r| &r.cmd).collect::<Vec<_>>()
    );
    anyhow::ensure!(ml[0].exit == Some(0), "multi-line exit {:?}", ml[0].exit);
    // The ^C-at-prompt above must NOT have minted a block: bash re-runs
    // PROMPT_COMMAND after ^C and the DEBUG trap fires for the __tc_pre call
    // itself — the rcfile's name guard + disarm-first choreography is what
    // keeps that from emitting a spurious exec (labeled with stale history).
    anyhow::ensure!(
        recs.iter().all(|r| r.exit != Some(130)),
        "the ^C at an armed prompt minted a spurious block: {:?}",
        recs.iter().map(|r| (&r.cmd, r.exit)).collect::<Vec<_>>()
    );
    // The single block's output brackets BOTH commands' results.
    let start_off = ml[0].start_off;
    c.send(&C2D::BlockText { id, start_off })?;
    let (text, _) = c.await_block_text(id, start_off, 15)?;
    anyhow::ensure!(
        text.contains("TC_ML_A") && text.contains("TC_ML_B"),
        "one block must bracket both pasted commands' output: {text:?}"
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// nested-shell-hooks `wsl_nested_hooks` — the regression pin for the whole
/// feature, on a plain nested `bash` (the SAME signal class as the field's
/// `ssh` → `sudo su`, with no root and no password needed, so it runs
/// everywhere `wsl_hooks` does).
///
/// The field bug it locks down: Pulse's integration was delivered once, as a
/// self-deleting login rcfile, so a nested shell had no token, no hooks, no
/// blocks, no cwd, and therefore no inner-CLI attribution — which is why
/// every live ssh terminal carried `nested_chain.cli_cwd = null` and
/// v0.1.13's nested auto-resume could never arm.
///
/// Asserts, end to end through a real ConPTY:
///   - the WITNESSED episode arms an injection and the nested shell reports
///     its OWN token-checked init from a NEW shell pid;
///   - commands typed INSIDE it form real blocks with real exit codes and a
///     POSIX cwd (the block machinery is fully alive one level down);
///   - a prompt CERTIFIES inside it (the composer's integration signal — the
///     "no Pulse integration in this shell" lane is gone);
///   - the breadcrumb survives while the nested shell lives and is retired
///     by the OUTER shell's own prompt on `exit` (the nested `pre` must never
///     retire it — the scope rule);
///   - the QUIET contract: exactly ONE echoed reader line in the whole
///     journal, the base64 payload never echoed, and the injection line never
///     left in bash history.
fn case_wsl_nested_hooks() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_wsl_terminal(&mut c, "__probe_wsl_nesthook__", &distro)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4700u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(400));
    let outer_pid = hook_shell_pids(log0, id)
        .last()
        .copied()
        .ok_or_else(|| anyhow::anyhow!("no outer init in daemon.log"))?;

    // Enter a nested interactive bash — a WITNESSED episode (the outer
    // shell's exec hook), which is the ONE trigger for injection.
    c.send(&C2D::Input {
        id,
        bytes: b"bash\r".to_vec(),
    })?;

    // The nested shell announces ITSELF: a second token-checked init, from a
    // different shell pid. That is the whole feature in one assertion — the
    // hooks are alive in a shell Pulse did not spawn.
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let pids = hook_shell_pids(log0, id);
        if pids.iter().any(|p| *p != outer_pid) {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the nested shell never reported its own hooks: {:?}",
            log_since(log0)
                .lines()
                .filter(|l| l.contains("nested"))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    let log = log_since(log0);
    anyhow::ensure!(
        log.contains("nested-shell episode opened (bash)"),
        "no witnessed episode"
    );
    anyhow::ensure!(
        log.contains("nested hook injection armed (depth 1"),
        "injection never armed"
    );
    anyhow::ensure!(
        log.contains("nested shell hooked (depth 1"),
        "the injection never reported success"
    );

    // The breadcrumb is open and NOT retired by the nested shell's own
    // prompt (the scope rule: only the OUTER shell's `pre` ends the episode).
    let snap = c.snapshot_until(20, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.nested_chain.is_some())
    })?;
    let chain = snap
        .terminals
        .iter()
        .find(|t| t.id == id)
        .and_then(|t| t.nested_chain.clone())
        .expect("breadcrumb");
    anyhow::ensure!(chain.cmds == vec!["bash".to_string()], "chain {:?}", chain.cmds);

    // Blocks work INSIDE the nested shell: a real exit code and a POSIX cwd,
    // through the same P5 run gate the outer shell uses.
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "cd /tmp && echo TC_NESTHOOK_OK && false",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 8192 }),
        60,
    )? {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(
                exit == Some(1),
                "the nested shell's REAL exit code must ride the block, got {exit:?}"
            );
            anyhow::ensure!(
                output.contains("TC_NESTHOOK_OK"),
                "nested block output missing marker: {output:?}"
            );
        }
        other => anyhow::bail!("Run inside the nested shell returned {other:?}"),
    }
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("TC_NESTHOOK_OK") && r.end_off.is_some())
    })?;
    let rec = recs
        .iter()
        .find(|r| r.cmd.contains("TC_NESTHOOK_OK"))
        .unwrap();
    anyhow::ensure!(rec.exit == Some(1), "record exit {:?}", rec.exit);
    anyhow::ensure!(
        rec.cwd
            .as_ref()
            .is_some_and(|p| p.to_string_lossy().starts_with('/')),
        "nested block cwd should be a POSIX path, got {:?}",
        rec.cwd
    );
    // ...and the `bash` opener rec CLOSED (pre-injection it stayed open for
    // the whole visit — that open rec is exactly what made the GUI render
    // "no Pulse integration in this shell").
    let opener = recs.iter().find(|r| r.cmd.trim() == "bash").unwrap();
    anyhow::ensure!(
        opener.end_off.is_some(),
        "the nested shell's own hooked prompt must close the opener rec"
    );
    // A prompt CERTIFIES inside the nested shell (the composer integrates).
    std::thread::sleep(Duration::from_millis(600));
    let (at_prompt, _clean) = attach_prompt_state(id, 120, 30)?;
    anyhow::ensure!(
        at_prompt,
        "an injected nested shell must certify at_prompt (the composer's integration signal)"
    );

    // QUIET — the money assertion for the seam: NOTHING of the injection is
    // visible anywhere the user looks.
    //
    // `replay` is the daemon's own reconstruction (serialize.rs) — the exact
    // bytes a fresh attach paints — so this covers live view, scrollback and
    // restore in one shot:
    //   - the reader line was echoed, then wiped by our own erase payload
    //     (absolute CUP + erase-to-end-of-display, aimed by the mirror gate),
    //     so the rendered screen must not contain it at all;
    //   - the base64 payload lines were typed with echo off, so they never
    //     reached the screen in the first place. `X19UQ19UT0s` is base64 of
    //     the body's leading `__TC_TOK` — token-independent, a stable
    //     negative to assert on.
    let text = strip_ansi(&String::from_utf8_lossy(&c.replay(id)?));
    anyhow::ensure!(
        !text.contains("X19UQ19UT0s"),
        "the base64 hook payload was ECHOED into the scrollback"
    );
    anyhow::ensure!(
        !text.contains("stty -echo"),
        "the injected reader line survived into the render: {:?}",
        text.lines()
            .filter(|l| l.contains("stty -echo"))
            .collect::<Vec<_>>()
    );
    anyhow::ensure!(
        !text.contains("__pulse_"),
        "injection plumbing survived into the render"
    );
    // The user's OWN adjacent output is untouched by the erase — the region
    // wiped is only ever the row our echo started on and what followed it.
    anyhow::ensure!(
        text.contains("TC_NESTHOOK_OK"),
        "the erase ate real output that came after it"
    );
    // ...and the injection is not a BLOCK either: the sidebar, block history
    // and the composer's Ctrl-R/ghost corpus are all built from these
    // records, so an injected line appearing here would surface as a command
    // the user never ran. (It cannot: the line is typed into a shell whose
    // hooks are not installed yet, and the parent shell's DEBUG trap is
    // process-local to it.)
    let recs = c.await_blocks(id, 10, |_| true)?;
    anyhow::ensure!(
        !recs
            .iter()
            .any(|r| r.cmd.contains("__pulse_") || r.cmd.contains("stty -echo")),
        "the injected line was recorded as a block: {:?}",
        recs.iter().map(|r| r.cmd.as_str()).collect::<Vec<_>>()
    );
    // ...and it is not left in the nested shell's interactive history.
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        // The bracket keeps THIS command's own history entry from matching
        // the pattern it greps for (a self-match would always report 1).
        "builtin history | grep -c '__pulse_[b]' || true",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )? {
        CtlBody::RunDone { output, .. } => {
            anyhow::ensure!(
                output.lines().any(|l| l.trim() == "0"),
                "the injection line was left in bash history: {output:?}"
            );
        }
        other => anyhow::bail!("history check returned {other:?}"),
    }

    // `exit` hands the world back: the OUTER shell's prompt returns, the
    // breadcrumb retires, and the outer hooks keep working (the nested token
    // is dropped with the shell that owned it — no stale-token rejection).
    c.send(&C2D::Input {
        id,
        bytes: b"exit\r".to_vec(),
    })?;
    let snap = c.snapshot_until(30, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.nested_chain.is_none())
    })?;
    anyhow::ensure!(
        snap.terminals.iter().any(|t| t.id == id),
        "terminal vanished after exit"
    );
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "echo TC_NESTHOOK_BACK",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )? {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(exit == Some(0), "outer exit {exit:?}");
            anyhow::ensure!(output.contains("TC_NESTHOOK_BACK"), "outer output {output:?}");
        }
        other => anyhow::bail!("Run after exit returned {other:?}"),
    }
    anyhow::ensure!(
        !log_since(log0).contains("wrong token rejected"),
        "a nested hook token was rejected — the registry lost a live shell"
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// remote-completion: the app's listing cache, reduced to exactly what the
/// completer reads off it (`gui::CompCache` is private to the GUI and owns
/// TTLs this probe has no use for; what matters here is the SHAPE).
#[derive(Default)]
pub(crate) struct ProbeCompCache(
    std::collections::HashMap<String, crate::gui::complete::RemoteListing>,
);

impl crate::gui::complete::RemoteDirs for ProbeCompCache {
    fn listing(&self, dir: &str) -> Option<crate::gui::complete::RemoteListing> {
        self.0.get(dir).cloned()
    }
    fn declined(&self, _: &str) -> bool {
        false
    }
}

/// remote-completion: drive ONE real Tab through the REAL `ComposerState`
/// against the REAL listing the remote shell answers with — the half of the
/// lane v0.1.20 never exercised, and the half that was broken.
///
/// The daemon side was pinned from the start (`await_completion` asks it
/// directly and it answers), and the feature still did nothing in the field,
/// because the APP could not decide to ask: `central.rs` handed the completer
/// `comp_cache.get(&id)`, `None` until an entry existed, `None` reads as
/// "there is nothing to ask" — and the entry was only ever created BY an ask.
/// A closed circle, in every remote shape, with nothing in any log.
///
/// So this asserts, in order: the v0.1.20 dead end with no cache, the ask
/// with the empty cache the app now always hands over (`gui::comp_cache_for`),
/// the real round trip, the completed draft, and the next candidate.
/// Returns the filled cache so the caller can go on using it.
fn comp_app_lane(
    c: &mut Conn,
    id: Uuid,
    draft: &str,
    first: &str,
    second: Option<&str>,
) -> anyhow::Result<ProbeCompCache> {
    use crate::gui::complete::{self, Entry, RemoteListing};
    use crate::gui::composer::ComposerState;

    // The live terminal as the app sees it: the SPAWN family (which a typed
    // `ssh` never changes) and the tracked cwd (which is the whole witness).
    // Read over a FRESH connection — the daemon pushes a Snapshot on connect,
    // whereas the case's long-lived `c` only sees one when something changes,
    // and waiting on it here would both time out and swallow a `Completion`.
    // Retried: a connect that lands between pushes reads nothing and the
    // socket's own 3s timeout fires.
    let mut snap = None;
    for _ in 0..10 {
        if let Some(s) = Conn::open().ok().and_then(|mut cc| cc.first_snapshot().ok()) {
            snap = Some(s);
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let snap = snap.ok_or_else(|| anyhow::anyhow!("no snapshot for the app-lane check"))?;
    let t = snap
        .terminals
        .iter()
        .find(|t| t.id == id)
        .ok_or_else(|| anyhow::anyhow!("the probe terminal vanished"))?;
    let fam = complete::family_for(&crate::state::shell_family(&t.kind, &t.program, &t.args));
    let cwd = t
        .live_cwd
        .clone()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    anyhow::ensure!(
        cwd.starts_with('/'),
        "the tracked cwd must be the INNER POSIX one, got {cwd:?}"
    );

    let caret = draft.len();
    let mut comp = ComposerState::for_draft(draft, fam);
    // v0.1.20, exactly: no cache ⇒ no edit AND no ask. The silent no-op.
    anyhow::ensure!(
        comp.tab_press(Some(&cwd), caret, 1, None).is_none()
            && comp.take_comp_request().is_none(),
        "a cacheless Tab must not ask — that is the defect being pinned"
    );
    anyhow::ensure!(comp.draft == draft, "a cacheless Tab edited the draft");

    // With the cache the app now creates up front, the SAME press asks.
    let mut cache = ProbeCompCache::default();
    anyhow::ensure!(
        comp.tab_press(Some(&cwd), caret, 1, Some(&cache)).is_none(),
        "a cold Tab must not edit the draft"
    );
    let want = comp
        .take_comp_request()
        .ok_or_else(|| anyhow::anyhow!("the Tab parked no request at {cwd}"))?;

    // Ship it the way the app does, and fill the cache from the REAL answer
    // the remote shell gives over this link.
    let (resolved, found, trunc, entries) = c.await_completion(id, &want, 25)?;
    anyhow::ensure!(found && !trunc, "the app's own ask for {want} went unanswered");
    let listing = RemoteListing {
        entries: entries
            .into_iter()
            .map(|e| Entry { name: e.name, dir: e.dir })
            .collect(),
        trunc,
    };
    cache.0.insert(resolved, listing.clone());
    cache.0.insert(want, listing);

    // ...and the parked press completes, a frame later, for real.
    let moved = comp
        .tab_retry(Some(&cwd), None, Some(&cache))
        .ok_or_else(|| anyhow::anyhow!("the answered Tab still did nothing"))?;
    anyhow::ensure!(comp.draft == first, "expected {first:?}, got {:?}", comp.draft);
    anyhow::ensure!(moved == comp.draft.chars().count(), "caret {moved}");
    if let Some(second) = second {
        // A name that is a PREFIX of another must never swallow it.
        comp.tab_press(Some(&cwd), comp.draft.len(), 1, Some(&cache))
            .ok_or_else(|| anyhow::anyhow!("the cycle did not step"))?;
        anyhow::ensure!(
            comp.draft == second,
            "expected the sibling {second:?}, got {:?}",
            comp.draft
        );
    }
    Ok(cache)
}

/// remote-completion `nested_completion` — the live pin for the feature, in
/// a REAL nested POSIX shell, end to end through a real ConPTY.
///
/// The field bug: Tab did nothing once the user was inside a remote shell.
/// Completion is a local `read_dir` against the tracked cwd, and once that
/// cwd is a POSIX path on another machine there is no local call that can
/// answer — so `plan_win` returned None and the Tab was a silent no-op. The
/// only honest source is the shell standing in the directory, and this probe
/// asserts that both lanes to it work and that neither is visible.
///
/// It runs in exactly the field-reported SHAPE: an ordinary hooked PWSH
/// terminal that typed a CROSSING opener, with `wsl -d <distro>` standing in
/// for `ssh host` — the same class (a Windows-family terminal one step from a
/// POSIX world, hooked by `nesthook`'s injection, reporting a POSIX `$PWD`),
/// with no network, no host key and no password, exactly the substitution
/// `pwsh_typed_nested_hooks` already makes. So the terminal's `ShellFamily`
/// is Pwsh throughout, which is the whole point: the completer must follow
/// the tracked cwd, not the spawn. The real ssh link is field-proven on a
/// disposable rig.
///
/// Asserts:
///   - PREFETCH: a `cd` inside the nested shell publishes that directory's
///     listing with no request and no typing at all, and the entries carry
///     the dir/file split `ls -p` reports (which is what the dirs-first
///     ordering and the completed trailing separator are built on);
///   - QUERY: a directory the prefetch never visited is answered by the
///     bash-only typed lane, and `~` is resolved BY THE SHELL (the GUI never
///     guesses a remote home);
///   - the BOUND: a directory over `COMP_MAX_BYTES` comes back truncated
///     with NO entries — never a subset, which would over-complete;
///   - QUIET: the query's trigger line is nowhere in the daemon's own replay
///     reconstruction, nowhere in the block records (so nowhere in the
///     sidebar, block history or the Ctrl-R corpus), and nowhere in bash's
///     interactive history;
///   - the unanswerable case degrades honestly rather than hanging;
///   - THE APP'S OWN LANE (`comp_app_lane`) — the real `ComposerState`
///     driven through a real Tab against the real listing, which is the half
///     v0.1.20 shipped broken: the daemon answered perfectly and the app
///     could never bring itself to ask. Local completion is asserted inert
///     in the same breath;
///   - DEPTH 2 — the same gesture inside a `sudo su` on the far side, and
///     depth 1 still healthy after leaving it (skipped where sudo wants a
///     password: a probe never types a credential).
///
/// `TC_COMP_SSH_RIG=<a complete `ssh …` opener>` runs the whole case over a
/// REAL network ssh hop instead of the WSL stand-in.
fn case_nested_completion() -> anyhow::Result<()> {
    // TC_COMP_SSH_RIG=<a complete `ssh …` opener> runs this whole case over a
    // REAL network ssh hop instead of the WSL stand-in — the one transport the
    // lane was never exercised on before the v0.1.20 field report. Everything
    // below is transport-blind on purpose, so it is the same assertions.
    let opener = match std::env::var("TC_COMP_SSH_RIG") {
        Ok(o) if !o.trim().is_empty() => o.trim().to_string(),
        _ => {
            let Some(distro) = wsl_probe_distro() else {
                return Err(skip(
                    "no WSL distro in the Lxss registry and no TC_COMP_SSH_RIG opener".into(),
                ));
            };
            format!("wsl -d {distro}")
        }
    };
    anyhow::ensure!(
        crate::daemon::tracker::nested_shell_cmd(&opener),
        "the probe's own opener must classify as an interactive nested shell"
    );
    anyhow::ensure!(
        crate::daemon::tracker::crosses_to_posix(&opener),
        "the probe's own opener must classify as a crossing nested shell"
    );
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    // A PWSH terminal — the field-reported family. It stays Pwsh forever.
    let id = create_probe_terminal(&mut c, "__probe_comp_typed__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4950u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(400));
    let outer_pids = hook_shell_pids(log0, id);

    // The typed crossing opener — a WITNESSED episode from the pwsh exec
    // hook, which is what arms the injection that makes the POSIX world one
    // hop away completion-capable.
    c.send(&C2D::Input {
        id,
        bytes: format!("{opener}\r").into_bytes(),
    })?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let pids = hook_shell_pids(log0, id);
        if pids.iter().any(|p| !outer_pids.contains(p)) {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the crossed shell never reported its own hooks: {:?}",
            log_since(log0)
                .lines()
                .filter(|l| l.contains("nested"))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    anyhow::ensure!(
        log_since(log0).contains("nested shell hooked (depth 1"),
        "the injection never reported success"
    );
    // THE PRECONDITION the field report is made of: the terminal's tracked
    // cwd is now a POSIX path on the far side, while its family is still
    // pwsh. Everything local in the completer answers None here.
    let posix_cwd = || -> String {
        Conn::open()
            .ok()
            .and_then(|mut cc| cc.first_snapshot().ok())
            .and_then(|st| {
                st.terminals
                    .iter()
                    .find(|t| t.id == id)
                    .and_then(|t| t.live_cwd.clone())
            })
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let cwd = posix_cwd();
        if cwd.starts_with('/') {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the tracked cwd must be the INNER POSIX one, got {cwd:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }

    // A scratch tree with one of every shape the completer distinguishes:
    // directories, files, a dotfile, a spacey name, a symlink TO a directory
    // (`ls -L -p` must mark it as a directory, like the local completer's
    // follow-the-link branch), and a child directory the prefetch will never
    // visit. Under /tmp, removed at the end — no home, profile or rc file is
    // read or written anywhere in this probe.
    let root = "/tmp/__pulse_probe_comp__";
    let setup = format!(
        "rm -rf {root}; mkdir -p {root}/alpha/deeper {root}/bravo {root}/huge && \
         mkdir -p {root}/pre {root}/pre-migration-backup && \
         : > {root}/notes.txt && : > {root}/.hidden && mkdir -p '{root}/a dir' && \
         ln -sfn {root}/bravo {root}/linkdir && : > {root}/alpha/deeper/leaf.txt && \
         i=0; while [ $i -lt 400 ]; do : > {root}/huge/padded_name_entry_$i; i=$((i+1)); done;          echo TC_COMP_SETUP"
    );
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        &setup,
        Some(RunWait { timeout_ms: 60_000, tail_bytes: 4096 }),
        90,
    )? {
        CtlBody::RunDone { output, .. } => anyhow::ensure!(
            output.contains("TC_COMP_SETUP"),
            "scratch tree setup failed: {output:?}"
        ),
        other => anyhow::bail!("setup returned {other:?}"),
    }

    // ── PREFETCH ─────────────────────────────────────────────────────────
    // A `cd` is all it takes: the prompt hook publishes the new cwd's
    // listing on the channel it already uses, so the FIRST Tab there is a
    // cache hit. Nothing is typed, so there is nothing to erase or scrub.
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        &format!("cd {root} && echo TC_COMP_CD"),
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )? {
        CtlBody::RunDone { output, .. } => anyhow::ensure!(
            output.contains("TC_COMP_CD"),
            "cd into the scratch tree failed: {output:?}"
        ),
        other => anyhow::bail!("cd returned {other:?}"),
    }
    std::thread::sleep(Duration::from_millis(600));
    let (resolved, found, trunc, entries) = c.await_completion(id, root, 20)?;
    anyhow::ensure!(found && !trunc, "the prefetch must answer {root}");
    anyhow::ensure!(resolved == root, "resolved {resolved:?} for {root}");
    let dir_of = |n: &str| entries.iter().find(|e| e.name == n).map(|e| e.dir);
    for (name, want_dir) in [
        ("alpha", true),
        ("bravo", true),
        ("huge", true),
        ("a dir", true),
        ("linkdir", true), // a symlink TO a directory completes as one
        ("notes.txt", false),
        (".hidden", false), // -A keeps dotfiles; the GUI applies the rule
    ] {
        anyhow::ensure!(
            dir_of(name) == Some(want_dir),
            "{name}: expected dir={want_dir}, listing was {:?}",
            entries.iter().map(|e| (&e.name, e.dir)).collect::<Vec<_>>()
        );
    }
    anyhow::ensure!(
        !entries.iter().any(|e| e.name == "." || e.name == ".."),
        "`.`/`..` must never be candidates"
    );
    // The prefetch cost nothing in the user's shell: no query was typed.
    anyhow::ensure!(
        !log_since(log0).contains("remote completion query typed"),
        "the prefetch must not type anything"
    );

    // Each query's own seam — the echo, the erase and the repainted prompt —
    // re-bases the output-quiescence clock the gate reads, so back-to-back
    // queries need a settle gap. Human Tab cadence always has one; a probe
    // firing them in a tight loop does not, and a declined query is the
    // honest no-op, not a failure.
    let settle = || std::thread::sleep(Duration::from_millis(700));

    // ── QUERY ────────────────────────────────────────────────────────────
    // A directory the prefetch never visited (`cd alpha/deeper/<Tab>` is the
    // gesture) goes to the shell through the typed lane.
    let (resolved, found, _, entries) =
        c.await_completion(id, &format!("{root}/alpha/deeper"), 25)?;
    anyhow::ensure!(found, "the query lane must answer a non-cwd directory");
    anyhow::ensure!(resolved.ends_with("/alpha/deeper"), "resolved {resolved:?}");
    anyhow::ensure!(
        entries.iter().any(|e| e.name == "leaf.txt" && !e.dir),
        "query listing {:?}",
        entries.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
    // The answer itself is the proof that the QUERY lane ran: the prefetch
    // only ever publishes `$PWD`, and this directory was never the cwd. (The
    // lane also logs a line per query, but at DEBUG — asserting on it would
    // make this case pass or fail by log level.)
    // `~` is resolved by the SHELL: the GUI has no way to know a remote home
    // and must never guess one.
    settle();
    let (home, found, _, _) = c.await_completion(id, "~", 25)?;
    anyhow::ensure!(found, "`~` must be answerable");
    anyhow::ensure!(
        home.starts_with('/') && home != "~",
        "`~` must come back as the shell's own absolute $HOME, got {home:?}"
    );

    // -- THE APP'S OWN LANE -------------------------------------------
    // Everything above proves the DAEMON answers. v0.1.20 proved exactly that
    // much and still shipped a Tab that did nothing in the field, because the
    // half `comp_app_lane` covers -- the app deciding to ASK at all -- was
    // never exercised by anything.
    settle();
    let cache = comp_app_lane(&mut c, id, "cd pre", "cd pre/", Some("cd pre-migration-backup/"))?;

    // LOCAL completion is untouched by any of it: a Windows cwd never
    // consults the remote cache, never asks, and never leaves the local
    // `read_dir` -- even with a full remote cache sitting right there.
    {
        use crate::gui::composer::ComposerState;
        let mut loc = ComposerState::for_draft("cd pre", crate::gui::complete::Family::Pwsh);
        anyhow::ensure!(
            loc.tab_press(Some("C:\\Windows\\__tc_absent__"), 6, 1, Some(&cache))
                .is_none()
                && loc.take_comp_request().is_none(),
            "a local plan asked the remote lane"
        );
        anyhow::ensure!(loc.draft == "cd pre", "a local Tab edited the draft");
    }

    // ── DEPTH 2 ──────────────────────────────────────────────────────────
    // A `sudo su` INSIDE the remote shell: a second nested world, a second
    // hook scope, a second cache generation. It shares the whole lane with
    // depth 1, so it is where a scope-keying mistake would show up first —
    // so it is where a scope-keying mistake shows up first. Run only where
    // sudo elevates without a password; a probe must never type a credential,
    // so a password-gated sudo skips the section rather than failing the case.
    //
    // The verdict is read as an EXACT LINE, never `contains`: `ctl run` echoes
    // the command itself into the output, so a marker that appears in the
    // command text would always "match" and the section would run into a
    // password prompt (observed — the injection then correctly refused to type
    // into it, and the case failed).
    let sudo_free = matches!(
        ctl_run_retry(
            &mut ctl,
            &mut rid,
            id,
            "sudo -n true >/dev/null 2>&1 && echo SUDO-FREE || echo SUDO-GATED",
            Some(RunWait { timeout_ms: 30_000, tail_bytes: 2048 }),
            60,
        )?,
        CtlBody::RunDone { ref output, .. }
            if output.lines().any(|l| l.trim() == "SUDO-FREE")
    );
    if sudo_free {
        c.send(&C2D::Input { id, bytes: b"sudo su\r".to_vec() })?;
        let deadline = Instant::now() + Duration::from_secs(60);
        while !log_since(log0).contains("nested shell hooked (depth 2") {
            anyhow::ensure!(
                Instant::now() < deadline,
                "the depth-2 shell never hooked: {:?}",
                log_since(log0)
                    .lines()
                    .filter(|l| l.contains("depth 2"))
                    .collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        // Stand the root shell in the SAME scratch tree — it already holds
        // the two prefix-sharing directories, and reusing it means the
        // elevated world writes nothing of its own anywhere (notably not in
        // `/root`, which on a real WSL distro is the user's own).
        // R12 (integration): "hooked" is logged at the depth-2 shell's INIT;
        // its first prompt — whose hook closes the `sudo su` opener's record
        // (a foreign closer, landed at the 133;A anchor) — can still be in
        // the ingest then, and the run gate rightly answers "busy: sudo su
        // running" for that instant. Wait for the prompt (bounded), retrying
        // ONLY that busy verdict; any other answer is judged below.
        let busy_until = Instant::now() + Duration::from_secs(30);
        let depth2 = loop {
            let body = ctl_run_retry(
                &mut ctl,
                &mut rid,
                id,
                &format!("id -un && cd {root} && echo TC_COMP_ROOT"),
                Some(RunWait { timeout_ms: 30_000, tail_bytes: 2048 }),
                60,
            )?;
            match &body {
                CtlBody::Err { code, msg } if code == "busy" && msg.starts_with("sudo su running") && Instant::now() < busy_until => {
                    std::thread::sleep(Duration::from_millis(250));
                }
                _ => break body,
            }
        };
        match depth2 {
            CtlBody::RunDone { output, .. } => {
                anyhow::ensure!(
                    output.lines().any(|l| l.trim() == "TC_COMP_ROOT"),
                    "the depth-2 shell was not usable: {output:?}"
                );
                anyhow::ensure!(
                    output.lines().any(|l| l.trim() == "root"),
                    "`sudo su` did not land in a root shell: {output:?}"
                );
            }
            other => anyhow::bail!("the depth-2 check returned {other:?}"),
        }
        settle();
        let _ = comp_app_lane(&mut c, id, "cd pre", "cd pre/", Some("cd pre-migration-backup/"))?;
        c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
        // Back at depth 1, with its own world intact: the shallower shell
        // speaking wipes the deeper cache, so the lane below re-asks and
        // re-answers. `id -un` is the witness that the root world is gone —
        // asserted on the SHELL rather than on a snapshot push, which may
        // land before anyone is listening for it.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let out = match ctl_run_retry(
                &mut ctl,
                &mut rid,
                id,
                &format!("id -un && cd {root} && echo TC_COMP_BACK1"),
                Some(RunWait { timeout_ms: 30_000, tail_bytes: 2048 }),
                60,
            )? {
                CtlBody::RunDone { output, .. } => output,
                other => anyhow::bail!("depth-1 check returned {other:?}"),
            };
            let lines = || out.lines().map(str::trim);
            if lines().any(|l| l == "TC_COMP_BACK1") && !lines().any(|l| l == "root") {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "the depth-2 root shell never retired: {out:?}"
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        settle();
        let _ = comp_app_lane(&mut c, id, "cd pre", "cd pre/", Some("cd pre-migration-backup/"))?;
    }

    // ── THE BOUND ────────────────────────────────────────────────────────
    // 400 entries at ~22 bytes each blow COMP_MAX_BYTES: the shell DROPS the
    // listing rather than send a subset, and the answer says so. A common
    // prefix over a subset would over-complete, which is worse than no
    // completion at all. (The cap is on BYTES, not entries — a 900-entry
    // directory of short names rides the channel fine.)
    settle();
    let (_, found, trunc, entries) =
        c.await_completion(id, &format!("{root}/huge"), 25)?;
    anyhow::ensure!(found && trunc, "an over-cap directory must report truncated");
    anyhow::ensure!(
        entries.is_empty(),
        "a truncated listing must carry NO entries, got {}",
        entries.len()
    );

    // ── HONEST DEGRADE ───────────────────────────────────────────────────
    // A directory that does not exist answers "nothing" promptly — it never
    // hangs the asker and never invents a candidate.
    settle();
    let (_, found, _, entries) =
        c.await_completion(id, &format!("{root}/nope"), 25)?;
    anyhow::ensure!(
        entries.is_empty(),
        "a missing directory produced candidates: {:?}",
        entries.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
    let _ = found; // an empty listing is a legitimate answer for it

    // ── QUIET ────────────────────────────────────────────────────────────
    // `replay` is the daemon's own reconstruction — the exact bytes a fresh
    // attach paints — so this covers the live view, the scrollback and a
    // restore in one shot.
    let text = strip_ansi(&String::from_utf8_lossy(&c.replay(id)?));
    anyhow::ensure!(
        !text.contains("__tc_cq"),
        "the query trigger survived into the render: {:?}",
        text.lines().filter(|l| l.contains("__tc_cq")).collect::<Vec<_>>()
    );
    // The request itself rides an INVISIBLE payload line (echo already off),
    // so its base64 must appear nowhere. Asserted on the base64 — the
    // plaintext path legitimately appears, because the probe's own `mkdir`
    // was a real command the shell echoed.
    let req_b64 =
        crate::daemon::bootstrap::comp_query_payload(&format!("{root}/alpha/deeper"), None)[0]
            .clone();
    anyhow::ensure!(req_b64.len() > 24, "a request payload should not be this short");
    anyhow::ensure!(
        !text.contains(&req_b64[..24]),
        "the base64 request was ECHOED into the scrollback"
    );
    // The user's own adjacent output is untouched by the erase.
    anyhow::ensure!(
        text.contains("TC_COMP_CD"),
        "the erase ate real output that came after it"
    );
    // Not a BLOCK either: the sidebar, block history and the composer's
    // Ctrl-R/ghost corpus are all built from these records.
    let recs = c.await_blocks(id, 10, |_| true)?;
    anyhow::ensure!(
        !recs.iter().any(|r| r.cmd.contains("__tc_")),
        "a completion query was recorded as a block: {:?}",
        recs.iter().map(|r| r.cmd.as_str()).collect::<Vec<_>>()
    );
    // ...and not in the nested shell's interactive history. The bracket keeps
    // THIS command's own entry from matching the pattern it greps for.
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "builtin history | grep -c '__tc_c[q]' || true",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )? {
        CtlBody::RunDone { output, .. } => anyhow::ensure!(
            output.lines().any(|l| l.trim() == "0"),
            "a completion query was left in bash history: {output:?}"
        ),
        other => anyhow::bail!("history check returned {other:?}"),
    }

    // ── TAB, THEN ENTER ──────────────────────────────────────────────────
    // The user submits while a query is still waiting for its echo — the
    // composer's `cd pr<Tab><Enter>` at human speed. `__tc_cq` is parked in
    // its `read`s by then, so the submitted line must reach the shell AFTER
    // the payload, never INTO it: v0.1.20 let `read` swallow it, the command
    // silently never ran, and the requested path was `eval`ed in its place
    // (rig-reproduced). The input is fired the moment the trigger's echo is
    // on screen — inside the echo phase (the payload waits one settle and a
    // pump tick past that), and late enough for the mirror to vouch for the
    // erase. A try that misses the window still has to RUN the line; the
    // case only demands that one try actually lands in it.
    let mut raced = false;
    for (n, sub) in ["alpha", "bravo", "linkdir"].iter().enumerate() {
        settle();
        let typed0 = log_since(log0).matches("remote completion query typed").count();
        c.send(&C2D::RequestCompletion {
            id,
            dir: format!("{root}/{sub}"),
        })?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while log_since(log0).matches("remote completion query typed").count() == typed0
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !strip_ansi(&String::from_utf8_lossy(&c.replay(id)?)).contains("__tc_cq")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        let marker = format!("{root}/race_{n}");
        c.send(&C2D::Input {
            id,
            bytes: format!(": > {marker}\r").into_bytes(),
        })?;
        // Let the query resolve and the raced line run to its own prompt
        // before asking: `ctl run` fired into the middle of that would be
        // timing its own submission against ours, not checking the result.
        let answered = format!("remote completion listed {root}/{sub} ");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !log_since(log0).contains(&answered) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        settle();
        await_hooked_prompt(&mut ctl, &mut rid, id, 30)?;
        match ctl_run_retry(
            &mut ctl,
            &mut rid,
            id,
            &format!("test -e {marker} && echo RACE-RAN || echo RACE-LOST"),
            Some(RunWait { timeout_ms: 30_000, tail_bytes: 2048 }),
            60,
        )? {
            CtlBody::RunDone { output, .. } => anyhow::ensure!(
                output.lines().any(|l| l.trim() == "RACE-RAN"),
                "a line submitted during the echo phase never ran — the query \
                 reader swallowed it: {output:?}"
            ),
            other => anyhow::bail!("race check returned {other:?}"),
        }
        if log_since(log0).contains("input arrived while the completion query waited for its echo")
        {
            raced = true;
            break;
        }
    }
    anyhow::ensure!(raced, "no submission ever landed inside the echo phase");

    // ── SUBMIT, THEN TAB ─────────────────────────────────────────────────
    // The mirror image: a Tab right after a submit. For one round trip the
    // gate still sees a quiet prompt row (no echo, no exec hook yet), and a
    // trigger typed then lands in whatever the line started — a `sudo`
    // password prompt included. So a submit closes the lane until the next
    // prompt; and because that is only "not right now", the ask is parked and
    // answered once the prompt is back, instead of being declined with a
    // "nothing" the GUI would cache for three seconds.
    settle();
    let typed_before = log_since(log0).matches("remote completion query typed").count();
    c.send(&C2D::Input {
        id,
        bytes: b"true\r".to_vec(),
    })?;
    let (_, found, _, entries) = c.await_completion(id, &format!("{root}/a dir"), 15)?;
    anyhow::ensure!(
        found && entries.is_empty(),
        "an ask right after a submit must be answered once the prompt is back, \
         not declined (found={found}, {} entries)",
        entries.len()
    );
    anyhow::ensure!(
        log_since(log0).matches("remote completion query typed").count() > typed_before,
        "the parked ask never armed"
    );
    anyhow::ensure!(
        log_since(log0).contains("parked (DirtyInput)"),
        "the ask was never held back while the submitted line ran"
    );

    // Tear the scratch tree down, leave the nested world, and prove the
    // outer shell is still healthy.
    let _ = ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        &format!("cd / && rm -rf {root} && echo TC_COMP_CLEAN"),
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )?;
    c.send(&C2D::Input {
        id,
        bytes: b"exit\r".to_vec(),
    })?;
    let _ = c.snapshot_until(30, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.nested_chain.is_none())
    })?;
    // Back in the LOCAL pwsh shell: nothing about the remote lane leaked
    // into it, and the outer hooks still work (the nested token retired with
    // the shell that owned it — no stale-token rejection).
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "Write-Output TC_COMP_BACK",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )? {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(exit == Some(0), "outer exit {exit:?}");
            anyhow::ensure!(output.contains("TC_COMP_BACK"), "outer output {output:?}");
        }
        other => anyhow::bail!("Run after exit returned {other:?}"),
    }
    anyhow::ensure!(
        !log_since(log0).contains("wrong token rejected"),
        "a hook token was rejected during completion traffic"
    );
    anyhow::ensure!(
        !log_since(log0).contains("the completion query line stays visible"),
        "the mirror declined the erase — the query lane stood itself down"
    );
    c.assert_alive()?;

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// r2-04: the next `D2C::ShellHistory` for `id` that `ok` accepts.
fn await_shell_view(
    c: &mut Conn,
    id: Uuid,
    secs: u64,
    what: &str,
    mut ok: impl FnMut(&crate::protocol::ShellHistView) -> bool,
) -> anyhow::Result<crate::protocol::ShellHistView> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut last = None;
    while Instant::now() < deadline {
        if let Ok(D2C::ShellHistory { id: x, view }) = c.recv() {
            if x == id {
                if ok(&view) {
                    return Ok(view);
                }
                last = Some(view);
            }
        }
    }
    anyhow::bail!("{what}: no such shell-history view within {secs}s (last: {last:?})")
}

/// r2-04: what the composer's Up arrow walks for terminal `id` right now —
/// the REAL `ComposerState` with the daemon's view and records, `n` presses
/// from an empty draft.
fn app_up_walk(
    ctl: &mut Conn,
    rid: &mut u64,
    id: Uuid,
    view: &crate::protocol::ShellHistView,
    n: usize,
) -> anyhow::Result<Vec<String>> {
    let recs = ctl_read_blocks(ctl, rid, id)?;
    let mut st = crate::gui::composer::ComposerState::default();
    st.shell_hist = Some(std::sync::Arc::new(view.clone()));
    let scoped = st.scoped_recs(&recs);
    let recs: &[crate::state::BlockRec] = scoped.as_deref().map_or(&recs, |v| v.as_slice());
    let mut shown: Vec<String> = Vec::new();
    for _ in 0..n {
        st.recall_prev(recs);
        if shown.last() != Some(&st.draft) {
            shown.push(st.draft.clone());
        }
    }
    Ok(shown)
}

/// r2-04 `remote_history` — the live pin for the composer's Up arrow in a
/// remote shell, over a REAL ssh hop to the disposable rig ONLY
/// (`TC_COMP_SSH_RIG`; it never runs against a real distro or host).
///
/// The field report: "if i ssh in a server the composer does not have my up
/// arrow history". Asserts, end to end (the real hooks in real bash over
/// real sshd, the real daemon, the real composer walk):
///   - a typed `ssh` from PowerShell: the remote login shell reports its
///     world, and Up there never offers the local PowerShell commands;
///   - a nested shell with its own history file reports THAT history at its
///     first prompt — and the composer's first Ups are its commands, newest
///     first — with nothing typed, nothing visible, the history file
///     untouched and no plumbing in the shell's own history;
///   - `sudo su`: root's world, without the login user's commands; `exit`
///     brings the login world back;
///   - back at PowerShell: no remote command is offered;
///   - a NEW ssh tab to the same host (the reconnect / next-day case): its
///     login shell reports the server's history, which now holds what the
///     earlier session ran — Up offers it before anything ran in the tab.
fn case_remote_history() -> anyhow::Result<()> {
    let opener = match std::env::var("TC_COMP_SSH_RIG") {
        Ok(o) if !o.trim().is_empty() => o.trim().to_string(),
        _ => return Err(skip("no TC_COMP_SSH_RIG (the disposable rig's ssh opener)".into())),
    };
    anyhow::ensure!(crate::daemon::tracker::nested_shell_cmd(&opener), "the opener must classify as a nested shell");
    let rig_args: Vec<String> = opener.split_whitespace().skip(1).map(str::to_string).collect();
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open_v2()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_remote_history__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 9400u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    // A local PowerShell command the remote walk must never offer.
    match ctl_run_retry(&mut ctl, &mut rid, id, "echo R204_LOCAL_PWSH", Some(RunWait { timeout_ms: 30_000, tail_bytes: 1024 }), 60)? {
        CtlBody::RunDone { .. } => {}
        other => anyhow::bail!("the local command returned {other:?}"),
    }

    // ── typed ssh: the login shell's world ───────────────────────────────
    c.send(&C2D::Input { id, bytes: format!("{opener}\r").into_bytes() })?;
    let login = await_shell_view(&mut c, id, 90, "the remote login shell's report", |v| {
        v.front_nested && v.idents.iter().any(|(s, w)| *s == v.front && w.starts_with("tester@"))
    })?;
    let world = login.idents.iter().find(|(s, _)| *s == login.front).map(|(_, w)| w.clone()).unwrap_or_default();
    let host = world.trim_start_matches("tester@").to_string();

    // A history file of its own for a nested shell, in /tmp of the
    // disposable rig. Nothing here (or in Pulse) writes any account's
    // profile, rc or history file; the rig's bash saves its OWN history on
    // `exit`, as it always does — which the new-tab leg below relies on. (The
    // name avoids `__pulse_`: entries naming Pulse's plumbing are never
    // offered, `remote_hist::parse_listing`.)
    let seed = "/tmp/r204_probe_hist";
    let seed_body = "echo r204-seed-one\necho r204-seed-two\n";
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        &format!("printf 'echo r204-seed-one\\necho r204-seed-two\\n' > {seed} && echo R204_SEEDED"),
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 1024 }),
        60,
    )? {
        CtlBody::RunDone { output, .. } if output.lines().any(|l| l.trim() == "R204_SEEDED") => {}
        other => anyhow::bail!("seeding returned {other:?}"),
    }
    let before = log_since(log0).matches("shell history reported").count();
    c.send(&C2D::Input { id, bytes: format!("HISTFILE={seed} bash\r").into_bytes() })?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while log_since(log0).matches("shell history reported").count() <= before {
        anyhow::ensure!(Instant::now() < deadline, "the nested shell never reported its history");
        std::thread::sleep(Duration::from_millis(300));
    }
    let nested = await_shell_view(&mut c, id, 30, "the nested shell's history", |v| {
        v.front != login.front
            && v.worlds.iter().any(|(w, e)| *w == world && e.iter().any(|c| c == "echo r204-seed-two"))
    })?;
    let tail = &nested.worlds.iter().find(|(w, _)| *w == world).unwrap().1;
    anyhow::ensure!(
        tail.ends_with(&["echo r204-seed-one".to_string(), "echo r204-seed-two".to_string()]),
        "the nested shell's own history, in order: {tail:?}"
    );
    anyhow::ensure!(!tail.iter().any(|c| c.contains("__tc_") || c.contains("__pulse_")), "plumbing in the report: {tail:?}");
    // Nothing typed, nothing written: the history file is byte-for-byte the
    // seed, the shell's own history holds no plumbing, and the screen shows
    // nothing of it.
    // (The check's own line is in the history too: it is filtered out by
    // its marker.)
    let check = format!("cat {seed}; echo R204_CAT_END; history | grep -v R204_CAT_END | grep -c -e __tc_ -e __pulse_");
    match ctl_run_retry(&mut ctl, &mut rid, id, &check, Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }), 60)? {
        CtlBody::RunDone { output, .. } => {
            let file: String = output
                .lines()
                .skip_while(|l| !l.starts_with("echo r204-seed-one"))
                .take_while(|l| l.trim() != "R204_CAT_END")
                .map(|l| format!("{}\n", l.trim_end()))
                .collect();
            anyhow::ensure!(file == seed_body, "the history file changed: {file:?} (output {output:?})");
            let count = output.lines().rev().find(|l| !l.trim().is_empty()).map(str::trim).unwrap_or("");
            anyhow::ensure!(count == "0", "plumbing reached the shell's own history ({count}): {output:?}");
        }
        other => anyhow::bail!("the file check returned {other:?}"),
    }
    let screen = screen_lines(&mut ctl, &mut rid, id)?.join("\n");
    anyhow::ensure!(!screen.contains("__tc_hrep"), "the report was visible: {screen}");

    // The composer, in the nested shell: its own commands, newest first,
    // then the shell's history — never the PowerShell command.
    match ctl_run_retry(&mut ctl, &mut rid, id, "echo r204-live", Some(RunWait { timeout_ms: 30_000, tail_bytes: 1024 }), 60)? {
        CtlBody::RunDone { .. } => {}
        other => anyhow::bail!("the nested command returned {other:?}"),
    }
    let walked = app_up_walk(&mut ctl, &mut rid, id, &nested, 30)?;
    anyhow::ensure!(walked.first().map(String::as_str) == Some("echo r204-live"), "first Up: {walked:?}");
    let seed_at = walked.iter().position(|c| c == "echo r204-seed-two");
    anyhow::ensure!(seed_at.is_some(), "the shell's own history is beneath: {walked:?}");
    anyhow::ensure!(!walked.iter().any(|c| c.contains("R204_LOCAL_PWSH")), "a PowerShell command inside ssh: {walked:?}");

    // ── zsh: `fc -l`, its own history, a multi-line entry dropped ────────
    // ZDOTDIR in /tmp: an empty-but-present rc (no newuser wizard) that
    // names its own history file — no home file of any account is touched.
    let have_zsh = matches!(
        ctl_run_retry(&mut ctl, &mut rid, id, "command -v zsh >/dev/null && echo HAVE-ZSH || echo NO-ZSH",
            Some(RunWait { timeout_ms: 30_000, tail_bytes: 1024 }), 60)?,
        CtlBody::RunDone { ref output, .. } if output.lines().any(|l| l.trim() == "HAVE-ZSH")
    );
    if have_zsh {
        match ctl_run_retry(
            &mut ctl,
            &mut rid,
            id,
            "mkdir -p /tmp/r204z && printf 'HISTSIZE=100\\nHISTFILE=/tmp/r204z/hist\\n' > /tmp/r204z/.zshrc && \
             printf 'echo z204-one\\nfor i in 1 2; do\\\\\\necho $i\\\\\\ndone\\necho z204-two\\n' > /tmp/r204z/hist && echo R204_Z",
            Some(RunWait { timeout_ms: 30_000, tail_bytes: 1024 }),
            60,
        )? {
            CtlBody::RunDone { output, .. } if output.lines().any(|l| l.trim() == "R204_Z") => {}
            other => anyhow::bail!("the zsh setup returned {other:?}"),
        }
        c.send(&C2D::Input { id, bytes: b"ZDOTDIR=/tmp/r204z zsh\r".to_vec() })?;
        let z = match await_shell_view(&mut c, id, 60, "the nested zsh's history", |v| {
            v.worlds.iter().any(|(w, e)| *w == world && e.iter().any(|c| c == "echo z204-two"))
        }) {
            Ok(z) => z,
            // What the terminal showed when zsh never reported: the one
            // thing a CI log cannot otherwise tell.
            Err(e) => {
                let screen = screen_lines(&mut ctl, &mut rid, id).map(|l| l.join("\n")).unwrap_or_default();
                anyhow::bail!("{e}\n--- screen ---\n{screen:?}");
            }
        };
        let ztail = &z.worlds.iter().find(|(w, _)| *w == world).unwrap().1;
        anyhow::ensure!(
            ztail.ends_with(&["echo z204-one".to_string(), "echo z204-two".to_string()]),
            "zsh's own history, the multi-line entry dropped: {ztail:?}"
        );
        c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
        await_shell_view(&mut c, id, 60, "bash back in front after zsh", |v| v.front == nested.front)?;
        let _ = ctl_run_retry(&mut ctl, &mut rid, id, "rm -rf /tmp/r204z", Some(RunWait { timeout_ms: 30_000, tail_bytes: 512 }), 60)?;
    } else {
        println!("[probe]   (no zsh on the rig: zsh leg skipped)");
    }

    // ── sudo su: root's world, without the login user's commands ─────────
    let sudo_free = matches!(
        ctl_run_retry(&mut ctl, &mut rid, id, "sudo -n true >/dev/null 2>&1 && echo SUDO-FREE || echo SUDO-GATED",
            Some(RunWait { timeout_ms: 30_000, tail_bytes: 2048 }), 60)?,
        CtlBody::RunDone { ref output, .. } if output.lines().any(|l| l.trim() == "SUDO-FREE")
    );
    if sudo_free {
        c.send(&C2D::Input { id, bytes: b"sudo su\r".to_vec() })?;
        let root = await_shell_view(&mut c, id, 60, "root's report", |v| {
            v.front_nested && v.idents.iter().any(|(s, w)| *s == v.front && *w == format!("root@{host}"))
        })?;
        let busy_until = Instant::now() + Duration::from_secs(30);
        loop {
            match ctl_run_retry(&mut ctl, &mut rid, id, "echo r204-root", Some(RunWait { timeout_ms: 30_000, tail_bytes: 1024 }), 60)? {
                CtlBody::RunDone { .. } => break,
                CtlBody::Err { code, .. } if code == "busy" && Instant::now() < busy_until => {
                    std::thread::sleep(Duration::from_millis(250));
                }
                other => anyhow::bail!("the root command returned {other:?}"),
            }
        }
        let walked = app_up_walk(&mut ctl, &mut rid, id, &root, 30)?;
        anyhow::ensure!(walked.first().map(String::as_str) == Some("echo r204-root"), "root's first Up: {walked:?}");
        anyhow::ensure!(
            !walked.iter().any(|c| c.contains("r204-live") || c.contains("r204-seed") || c.contains("R204_LOCAL_PWSH")),
            "root's Up offered another world's commands: {walked:?}"
        );
        c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
        let back = await_shell_view(&mut c, id, 60, "the login world back in front", |v| v.front == nested.front)?;
        let walked = app_up_walk(&mut ctl, &mut rid, id, &back, 30)?;
        anyhow::ensure!(!walked.iter().any(|c| c.contains("r204-root")), "root's command followed the user out: {walked:?}");
        anyhow::ensure!(walked.iter().any(|c| c == "echo r204-live"), "the login world is back: {walked:?}");
    }

    // ── back at PowerShell ───────────────────────────────────────────────
    c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?; // the nested bash
    std::thread::sleep(Duration::from_millis(800));
    c.send(&C2D::Input { id, bytes: b"rm -f /tmp/r204_probe_hist; exit\r".to_vec() })?; // the login shell
    let pwsh = await_shell_view(&mut c, id, 60, "PowerShell back in front", |v| {
        !v.front_nested && !v.idents.iter().any(|(s, _)| *s == v.front)
    })?;
    await_hooked_prompt(&mut ctl, &mut rid, id, 60)?;
    let walked = app_up_walk(&mut ctl, &mut rid, id, &pwsh, 30)?;
    anyhow::ensure!(walked.iter().any(|c| c.contains("R204_LOCAL_PWSH")), "the local walk: {walked:?}");
    anyhow::ensure!(
        !walked.iter().any(|c| c.contains("r204-") || c.starts_with("HISTFILE=")),
        "a remote command at the PowerShell prompt: {walked:?}"
    );

    // ── a NEW ssh tab to the same host: the server's own history ─────────
    let args: Vec<&str> = rig_args.iter().map(String::as_str).collect();
    let tab = create_ssh_terminal(&mut c, "__probe_remote_history_tab__", &args)?;
    c.send(&C2D::Attach { id: tab, cols: 120, rows: 30 })?;
    let fresh = await_shell_view(&mut c, tab, 90, "the new tab's login shell report", |v| {
        !v.front_nested && v.idents.iter().any(|(s, w)| *s == v.front && *w == world)
    })?;
    let walked = app_up_walk(&mut ctl, &mut rid, tab, &fresh, 60)?;
    anyhow::ensure!(
        walked.iter().any(|c| c.starts_with("printf 'echo r204-seed-one")),
        "the earlier session's commands (saved by the server's bash) must be offered: {walked:?}"
    );
    anyhow::ensure!(!walked.iter().any(|c| c.contains("R204_LOCAL_PWSH")), "{walked:?}");

    // ── the HELD session across a daemon restart (a Pulse update) ────────
    // The held root shell is not restarted, so it never reports again: its
    // world and history must come back from Pulse's own record of them.
    // Only against an isolated daemon (the restart is real).
    let mut c = c;
    if sudo_free && crate::state::data_dir_overridden() && log_since(log0).contains("new held session") {
        c.send(&C2D::Input { id: tab, bytes: b"sudo su\r".to_vec() })?;
        let held_root = await_shell_view(&mut c, tab, 60, "root in the held tab", |v| {
            v.front_nested && v.idents.iter().any(|(s, w)| *s == v.front && *w == format!("root@{host}"))
        })?;
        let root_tail = held_root.worlds.iter().find(|(w, _)| *w == format!("root@{host}")).map(|(_, e)| e.clone());
        anyhow::ensure!(
            root_tail.as_ref().is_some_and(|e| e.iter().any(|c| c == "echo r204-root")),
            "root's own history (saved by root's bash at the earlier `exit`): {root_tail:?}"
        );
        std::thread::sleep(Duration::from_millis(2800));
        let log_r = daemon_log_len();
        drop(restart_isolated_daemon(c, false)?);
        c = Conn::open_v2()?;
        let _ = c.first_snapshot()?;
        c.send(&C2D::Attach { id: tab, cols: 120, rows: 30 })?;
        await_log(log_r, 120, "REATTACHED to the held session")?;
        let after = await_shell_view(&mut c, tab, 30, "the view after the restart", |v| v.front == held_root.front)?;
        anyhow::ensure!(after.front_nested, "the reattached front is still the root shell: {after:?}");
        anyhow::ensure!(
            after.worlds.iter().find(|(w, _)| *w == format!("root@{host}")).map(|(_, e)| e.clone()) == root_tail,
            "root's history survived the restart: {after:?}"
        );
        ctl = Conn::open_ctl(&master_token()?, None)?;
        let walked = app_up_walk(&mut ctl, &mut rid, tab, &after, 30)?;
        anyhow::ensure!(walked.iter().any(|c| c == "echo r204-root"), "root's Up after the restart: {walked:?}");
        anyhow::ensure!(!walked.iter().any(|c| c.contains("r204-seed") || c.contains("R204_LOCAL_PWSH")), "{walked:?}");
    }
    anyhow::ensure!(!log_since(log0).contains("remote completion query typed"), "nothing may be typed for history");
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, tab);
    delete_terminal(&mut c, id);
    Ok(())
}

/// typed-ssh-nested `pwsh_typed_nested_hooks` — the regression pin for the
/// FIELD REPORT this branch exists for: in an ordinary hooked LOCAL
/// PowerShell terminal the user typed `ssh 203.0.113.10`, the remote login
/// succeeded, and Pulse treated the whole thing as one long-running command —
/// the local cwd in the composer, `ssh 203.0.113.10 . 7.5 s - Enter queues`
/// in the lane, and no integration at all in the remote shell.
///
/// The root cause was that `tracker::nested_shell_argv` never classified
/// `ssh`, so no episode opened and v0.1.14's injection never armed. The fix
/// needed more than a classifier arm, though: the terminal's OWN family is
/// pwsh, which is not hook-fed, so the exec-hook router returned early, the
/// injection's family gate refused, and the Win32 tracker would have stamped
/// the local `C:\...` back over the remote cwd on every tick.
///
/// This case exercises exactly that path with `wsl` standing in for `ssh` —
/// the SAME crossing-opener class (a pwsh terminal one step from a POSIX
/// world), with no network, no host key and no password, so it runs wherever
/// `wsl_hooks` does. The ssh argv grammar itself is pinned exhaustively by
/// `tracker::tests::nested_shell_cmd_truth_table`, and the real ssh link is
/// field-proven on a disposable rig.
///
/// Asserts, end to end through a real ConPTY:
///   - a TYPED crossing opener in a PWSH terminal opens an episode and arms
///     an injection (pre-fix: `ArmVerdict::WrongFamily`, nothing at all);
///   - the POSIX shell one hop away reports its OWN token-checked init;
///   - the composer gets a PROMPT back, not a forever-Busy span: the opener
///     rec CLOSES and `at_prompt` certifies;
///   - the strip shows the INNER cwd — `live_cwd` is a POSIX path and STAYS
///     one across tracker ticks (the Win32 suppression);
///   - blocks work inside it, with real exit codes and POSIX cwds;
///   - DEPTH 2: a `bash` typed inside the crossed world hooks as well and
///     EXTENDS the chain (the `ssh` -> `sudo su` shape);
///   - `exit` all the way out retires the breadcrumb and hands the local
///     shell back, with no stale-token rejection anywhere.
fn case_pwsh_typed_nested_hooks() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let opener = format!("wsl -d {distro}");
    anyhow::ensure!(
        crate::daemon::tracker::nested_shell_cmd(&opener)
            && crate::daemon::tracker::crosses_to_posix(&opener),
        "the probe's own opener must classify as a crossing nested shell"
    );
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_typed_nest__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4900u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(400));
    let outer_pids = hook_shell_pids(log0, id);

    // The typed crossing opener — a WITNESSED episode from the pwsh exec
    // hook, which pre-fix went nowhere at all.
    c.send(&C2D::Input {
        id,
        bytes: format!("{opener}\r").into_bytes(),
    })?;

    // The POSIX shell one hop away announces ITSELF: a token-checked init
    // from a shell pid the local terminal never had.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let pids = hook_shell_pids(log0, id);
        if pids.iter().any(|p| !outer_pids.contains(p)) {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the crossed shell never reported its own hooks: {:?}",
            log_since(log0)
                .lines()
                .filter(|l| l.contains("nested"))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    let log = log_since(log0);
    anyhow::ensure!(
        log.contains(&format!("nested-shell episode opened ({opener})")),
        "a typed crossing opener must open an episode in a pwsh terminal"
    );
    anyhow::ensure!(
        log.contains("nested hook injection armed (depth 1"),
        "injection never armed (the pwsh family gate must not refuse a crossing opener)"
    );
    anyhow::ensure!(
        log.contains("nested shell hooked (depth 1"),
        "the injection never reported success"
    );

    // ITEM 4 — the composer consequence. The opener rec CLOSES at the crossed
    // shell's own hooked prompt (the field bug rendered it as a
    // forever-counting Busy span, "Enter queues"), and a prompt certifies.
    let recs = c.await_blocks(id, 23, |recs| {
        recs.iter()
            .any(|r| r.cmd.trim() == opener && r.end_off.is_some())
    })?;
    anyhow::ensure!(
        recs.iter()
            .any(|r| r.cmd.trim() == opener && r.end_off.is_some()),
        "the crossing opener rec must close - otherwise the lane stays Busy forever"
    );
    std::thread::sleep(Duration::from_millis(600));
    let (at_prompt, _clean) = attach_prompt_state(id, 120, 30)?;
    anyhow::ensure!(
        at_prompt,
        "a hooked crossed shell must certify at_prompt (the composer's integration signal)"
    );

    // ...and the strip's cwd is the INNER one. The Win32 tracker ticks about
    // once a second with the LOCAL pwsh PEB in hand, so sampling twice a
    // couple of seconds apart pins the suppression, not just the first report.
    // POLLED, not snapshot-driven: `live_cwd` settles while the injection
    // runs, and a quiet terminal broadcasts no further Snapshot to wake a
    // `snapshot_until` predicate. A fresh connection's first Snapshot is
    // always the CURRENT state.
    let posix_cwd = || -> String {
        Conn::open()
            .ok()
            .and_then(|mut cc| cc.first_snapshot().ok())
            .and_then(|st| {
                st.terminals
                    .iter()
                    .find(|t| t.id == id)
                    .and_then(|t| t.live_cwd.clone())
            })
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut first = posix_cwd();
    while !first.starts_with('/') {
        anyhow::ensure!(
            Instant::now() < deadline,
            "the strip must show the INNER cwd, got {first:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
        first = posix_cwd();
    }
    // ...and it STAYS the inner one across Win32 tracker ticks (~1s each):
    // that is the regression pin for the suppression, not just for the first
    // report.
    std::thread::sleep(Duration::from_millis(3500));
    let second = posix_cwd();
    anyhow::ensure!(
        second.starts_with('/'),
        "the Win32 tracker stamped the LOCAL cwd back over the inner one: {second:?}"
    );

    // Blocks work inside the crossed world, through the same P5 run gate.
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "cd /tmp && echo TC_TYPED_NEST_OK && false",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 8192 }),
        60,
    )? {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(exit == Some(1), "real exit code expected, got {exit:?}");
            anyhow::ensure!(output.contains("TC_TYPED_NEST_OK"), "output {output:?}");
        }
        other => anyhow::bail!("Run inside the crossed shell returned {other:?}"),
    }
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("TC_TYPED_NEST_OK") && r.end_off.is_some())
    })?;
    let rec = recs
        .iter()
        .find(|r| r.cmd.contains("TC_TYPED_NEST_OK"))
        .unwrap();
    anyhow::ensure!(
        rec.cwd
            .as_ref()
            .is_some_and(|p| p.to_string_lossy().starts_with('/')),
        "block cwd should be POSIX, got {:?}",
        rec.cwd
    );

    // DEPTH 2 — the `ssh` -> `sudo su` shape. A plain nested shell typed
    // INSIDE the crossed world is depth 2 and EXTENDS the chain (it must
    // never replace it with a bare one-link breadcrumb).
    c.send(&C2D::Input {
        id,
        bytes: b"bash\r".to_vec(),
    })?;
    let deadline = Instant::now() + Duration::from_secs(45);
    while !log_since(log0).contains("nested shell hooked (depth 2") {
        anyhow::ensure!(
            Instant::now() < deadline,
            "depth 2 never hooked: {:?}",
            log_since(log0)
                .lines()
                .filter(|l| l.contains("nested"))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    let snap = c.snapshot_until(21, |s| {
        s.terminals.iter().any(|t| {
            t.id == id
                && t.nested_chain
                    .as_ref()
                    .is_some_and(|ch| ch.cmds.len() == 2)
        })
    })?;
    let chain = snap
        .terminals
        .iter()
        .find(|t| t.id == id)
        .and_then(|t| t.nested_chain.clone())
        .expect("breadcrumb");
    anyhow::ensure!(
        chain.cmds == vec![opener.clone(), "bash".to_string()],
        "the depth-2 chain must EXTEND the crossing opener, got {:?}",
        chain.cmds
    );

    // The seam is quiet here too — the injection is neither rendered nor
    // recorded as a block, at either depth.
    let text = strip_ansi(&String::from_utf8_lossy(&c.replay(id)?));
    anyhow::ensure!(
        !text.contains("__pulse_") && !text.contains("X19UQ19UT0s"),
        "injection plumbing survived into the render"
    );
    let recs = c.await_blocks(id, 10, |_| true)?;
    anyhow::ensure!(
        !recs.iter().any(|r| r.cmd.contains("__pulse_")),
        "the injected line was recorded as a block"
    );

    // EXIT — all the way back to the local shell: the breadcrumb retires and
    // the LOCAL shell answers again.
    c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
    std::thread::sleep(Duration::from_millis(1500));
    c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
    let snap = c.snapshot_until(40, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.nested_chain.is_none())
    })?;
    anyhow::ensure!(
        snap.terminals.iter().any(|t| t.id == id),
        "terminal vanished after exit"
    );
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "Write-Output TC_TYPED_NEST_BACK",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )? {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(exit == Some(0), "local shell exit {exit:?}");
            anyhow::ensure!(
                output.contains("TC_TYPED_NEST_BACK"),
                "the LOCAL shell must answer again after exit: {output:?}"
            );
        }
        other => anyhow::bail!("Run after exit returned {other:?}"),
    }
    anyhow::ensure!(
        !log_since(log0).contains("wrong token rejected"),
        "a nested hook token was rejected - the registry lost a live shell"
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Shell pids from this terminal's token-checked `init` lines, in order —
/// the outer login shell first, then any injected nested shell.
fn hook_shell_pids(log0: u64, id: Uuid) -> Vec<u32> {
    let needle = format!("terminal {id}: block hooks active (shell pid ");
    log_since(log0)
        .lines()
        .filter_map(|l| {
            let rest = l.split_once(&needle)?.1;
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

/// Bug D pin `wsl_nested_shell` (option c — the recovery path), extended by
/// D2 (the heuristic composer's submission lane): a plain nested `bash` is
/// the SAME signal class as `sudo su` over ssh (staging-proven, no root
/// needed in CI) — the integration is process-local to the outer shell, so
/// the nested episode produces no hook events. Asserts the full episode
/// contract: the `bash` rec stays open (the honest raw-shell lane's feed)
/// while RAW-typed inner commands mint NO blocks and no prompt certifies;
/// D2 submissions ride SubmitCommand{write:true} — the daemon writes the
/// bytes and records synthetic inner recs (open at the pre-write head,
/// closed by the next submission, exit None throughout — including the LAST
/// one, which the returning login-shell pre must close WITHOUT stamping the
/// outer command's exit on it); the outer rec dangles closed at the first
/// inner submit; after `exit` the prompt re-certifies immediately
/// (Wait{Prompt} resolves — the composer's F7 re-attach signal) and one
/// more command forms and closes a normal hook block with a REAL exit code
/// — full machinery recovered, zero re-arm code.
fn case_wsl_nested_shell() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    // nested-shell-hooks: this case pins the HOOKLESS nested lane — the one
    // an opted-out terminal (and any shell the injection cannot hook) still
    // gets. `auto_reestablish: false` is the same switch that governs Pulse
    // typing into the user's shell at all, so opting out here keeps this
    // contract byte-identical to pre-v0.1.14. The hooked lane is
    // `wsl_nested_hooks`.
    let id = create_wsl_terminal_cfg(
        &mut c,
        "__probe_wsl_nested__",
        &distro,
        Some(crate::state::ShellCfg {
            auto_reestablish: false,
            ..Default::default()
        }),
    )?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4300u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(400));

    // Enter a nested interactive bash: the outer shell's DEBUG trap opens a
    // rec for it — and that rec must NOT close (its close signal is the next
    // tokened pre, which cannot arrive while we live inside the hookless
    // nested shell).
    c.send(&C2D::Input {
        id,
        bytes: b"bash\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 30, |recs| {
        recs.iter().any(|r| r.cmd.trim() == "bash" && r.end_off.is_none())
    })?;
    let bash_off = recs
        .iter()
        .find(|r| r.cmd.trim() == "bash")
        .map(|r| r.start_off)
        .unwrap();
    // The GUI-side classifier agrees this episode gets the honest raw-shell
    // lane, not the forever-counting Busy row (Bug D option a).
    anyhow::ensure!(
        crate::gui::composer::nested_shell_cmd("bash"),
        "the nested-shell classifier must match the rec cmd"
    );

    // Inside the nested shell: RAW-typed commands run but there are no
    // hooks — no rec may appear for them, and no prompt may certify (the
    // composer's daemon-side gate feed stays uncertified all visit).
    c.send(&C2D::Input {
        id,
        bytes: b"echo tc-nested-marker\r".to_vec(),
    })?;
    std::thread::sleep(Duration::from_millis(1500));
    let (at_in, _clean) = attach_prompt_state(id, 120, 30)?;
    anyhow::ensure!(
        !at_in,
        "no prompt may certify inside the hookless nested shell"
    );

    // D2: the heuristic composer SUBMITS in the nested shell through the
    // Cmd-family SubmitCommand{write:true} lane — the daemon writes the
    // bytes (bracketed-paste aware off its mirror) and opens a synthetic
    // rec at the pre-write journal head. The first inner submission
    // dangling-closes the outer `bash` rec (exit None at the inner start —
    // its exit can no longer be attributed once inner recs exist).
    c.send(&C2D::SubmitCommand {
        id,
        cmd: "echo tc-heur-inner".into(),
        write: true,
    })?;
    let recs = c.await_blocks(id, 30, |recs| {
        recs.iter().any(|r| r.cmd.contains("tc-heur-inner"))
    })?;
    let bash_rec = recs.iter().find(|r| r.start_off == bash_off).unwrap();
    anyhow::ensure!(
        bash_rec.end_off.is_some(),
        "the outer rec must dangling-close at the first inner submission"
    );
    anyhow::ensure!(
        bash_rec.exit.is_none(),
        "the dangled outer rec closes exit None (honest), got {:?}",
        bash_rec.exit
    );
    let inner1 = recs
        .iter()
        .find(|r| r.cmd.contains("tc-heur-inner"))
        .unwrap();
    anyhow::ensure!(
        inner1.start_off >= bash_rec.end_off.unwrap(),
        "the inner rec opens at the pre-write head, at/after the outer close"
    );
    anyhow::ensure!(
        inner1.end_off.is_none(),
        "the inner rec stays open until the next boundary"
    );
    let inner1_off = inner1.start_off;
    // The command actually RAN: its echoed output lands inside the rec.
    std::thread::sleep(Duration::from_millis(1200));
    // A second submission closes the first at its own pre-write head —
    // output attribution: everything between two submissions belongs to
    // the earlier one; exit stays None (no marker can prove it).
    c.send(&C2D::SubmitCommand {
        id,
        cmd: "echo tc-heur-inner2".into(),
        write: true,
    })?;
    let recs = c.await_blocks(id, 30, |recs| {
        recs.iter()
            .any(|r| r.start_off == inner1_off && r.end_off.is_some())
    })?;
    let inner1 = recs.iter().find(|r| r.start_off == inner1_off).unwrap();
    anyhow::ensure!(
        inner1.exit.is_none(),
        "inner recs carry exit None (honest degradation), got {:?}",
        inner1.exit
    );
    c.send(&C2D::BlockText {
        id,
        start_off: inner1_off,
    })?;
    let (text, _) = c.await_block_text(id, inner1_off, 15)?;
    anyhow::ensure!(
        text.contains("tc-heur-inner"),
        "the submitted inner command must have run: {text:?}"
    );
    let inner2_off = recs
        .iter()
        .find(|r| r.cmd.contains("tc-heur-inner2"))
        .map(|r| r.start_off)
        .unwrap();
    std::thread::sleep(Duration::from_millis(800));

    // `exit`: the OUTER shell's PROMPT_COMMAND fires again — the returning
    // tokened pre closes the LAST inner rec. It carries `bash`'s real exit
    // code (0), which belongs to the OUTER command — the D2 daemon flag
    // must keep it off the inner rec (exit None, no misattribution).
    c.send(&C2D::Input {
        id,
        bytes: b"exit\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 30, |recs| {
        recs.iter()
            .any(|r| r.start_off == inner2_off && r.end_off.is_some())
    })?;
    let inner2 = recs.iter().find(|r| r.start_off == inner2_off).unwrap();
    anyhow::ensure!(
        inner2.exit.is_none(),
        "the returning pre must NOT misattribute the outer exit to the last \
         inner command, got {:?}",
        inner2.exit
    );
    anyhow::ensure!(
        recs.iter().all(|r| !r.cmd.contains("tc-nested-marker")),
        "a RAW-typed command inside the hookless nested shell minted a block: {:?}",
        recs.iter().map(|r| &r.cmd).collect::<Vec<_>>()
    );
    // The prompt re-certifies immediately (Wait{Prompt} resolves once no
    // rec is open — the same signal the composer re-arms on).
    await_hooked_prompt(&mut ctl, &mut rid, id, 30)?;

    // Full recovery: the next command forms and closes a normal block.
    c.send(&C2D::Input {
        id,
        bytes: b"echo tc-after-return\r".to_vec(),
    })?;
    let recs = c.await_blocks(id, 30, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("tc-after-return") && r.end_off.is_some())
    })?;
    let after = recs
        .iter()
        .find(|r| r.cmd.contains("tc-after-return"))
        .unwrap();
    anyhow::ensure!(after.exit == Some(0), "post-return exit {:?}", after.exit);

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// v0.1.1 `wsl_hostile_prompt_command` (the Arch/systemd-257 phantom-block
/// class, reproduced on the default distro — CI never needs Arch): a foreign
/// PROMPT_COMMAND element appended at RUNTIME lands AFTER `__tc_arm` in the
/// array — exactly what /etc/profile.d/80-systemd-osc-context.sh (and
/// starship/direnv-style lazy installs) produce — and fires the armed DEBUG
/// trap at every prompt render. Without the new-history witness that opened
/// a never-closing block labeled with stale `history 1` (the field phantom
/// "exit" block) and busy-gated run/composer forever. Asserts: the latch
/// survives, no phantom open block exists, the setup line yields exactly ONE
/// record, and a real round-trip still works.
fn case_wsl_hostile_prompt_command() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_wsl_terminal(&mut c, "__probe_wsl_hostile__", &distro)?;
    c.send(&C2D::Attach { id, cols: 160, rows: 40 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4700u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;

    // Install the hostile shape from inside the running shell: an array
    // PROMPT_COMMAND whose foreign element runs after our arm. (Wrapped in
    // a setup function so the element name is NOT a prefix of the history
    // line — the witness's ignoredups escape must not be tripped by an
    // engineered name collision no real integration exhibits.)
    c.send(&C2D::Input {
        id,
        bytes: b"tc_hostile_setup() { __probe_foreign() { :; }; PROMPT_COMMAND+=(__probe_foreign); }; tc_hostile_setup\r"
            .to_vec(),
    })?;
    std::thread::sleep(Duration::from_millis(1500));
    // Render several more prompts: each one runs __probe_foreign at an armed
    // latch — the witness must swallow it (no exec, latch preserved).
    for _ in 0..3 {
        c.send(&C2D::Input { id, bytes: b"\r".to_vec() })?;
        std::thread::sleep(Duration::from_millis(400));
    }
    std::thread::sleep(Duration::from_millis(1200));

    // The setup line is ONE closed record; nothing labeled with the foreign
    // element, no stale-history duplicates, no open block.
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("tc_hostile_setup") && r.end_off.is_some())
    })?;
    let setup: Vec<_> = recs
        .iter()
        .filter(|r| r.cmd.contains("tc_hostile_setup"))
        .collect();
    anyhow::ensure!(
        setup.len() == 1,
        "stale-history phantom duplicated the setup line: {:?}",
        setup.iter().map(|r| (&r.cmd, r.end_off)).collect::<Vec<_>>()
    );
    anyhow::ensure!(
        recs.iter().all(|r| r.end_off.is_some()),
        "phantom never-closing block: {:?}",
        recs.iter()
            .filter(|r| r.end_off.is_none())
            .map(|r| &r.cmd)
            .collect::<Vec<_>>()
    );

    // The prompt latch survived the hostile element (an open phantom would
    // report at_prompt:false)…
    let (at_prompt, clean) = attach_prompt_state(id, 100, 28)?;
    anyhow::ensure!(
        at_prompt,
        "foreign precmd element must not kill the prompt latch"
    );
    anyhow::ensure!(clean, "the idle hostile prompt must still certify clean");

    // …and a real command still round-trips as exactly one block (the old
    // code busy-gated this behind the phantom).
    let body = ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "echo TC_HOSTILE_OK",
        Some(RunWait {
            timeout_ms: 30_000,
            tail_bytes: 4096,
        }),
        60,
    )?;
    match &body {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(*exit == Some(0), "exit {exit:?}");
            anyhow::ensure!(output.contains("TC_HOSTILE_OK"), "output {output:?}");
        }
        other => anyhow::bail!("Run(wait) returned {other:?}"),
    }
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("TC_HOSTILE_OK") && r.end_off.is_some())
    })?;
    let marker: Vec<_> = recs
        .iter()
        .filter(|r| r.cmd.contains("TC_HOSTILE_OK"))
        .collect();
    anyhow::ensure!(
        marker.len() == 1,
        "exactly one block for the real command, got {:?}",
        marker.iter().map(|r| &r.cmd).collect::<Vec<_>>()
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// P6a P4 `wsl_restore`: the POSIX cwd round-trip across a graceful daemon
/// restart — a `cd /tmp` inside the distro is hook-tracked into live_cwd
/// VERBATIM (never Windows-normalized), the restore respawn passes it back
/// through `wsl --cd /tmp`, the restored shell actually sits in /tmp, and the
/// seam rules hold (old output present, nothing visible leaked).
fn case_wsl_restore() -> anyhow::Result<()> {
    ensure_isolated_daemon("wsl_restore")?;

    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let master = master_token()?;
    let old_info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_wsl_terminal(&mut c, "__probe_wsl_restore__", &distro)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4200u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;

    // Move the shell, leave a marker, and wait for the tracker to fold the
    // hook-reported POSIX cwd into persisted state (300ms tick + save).
    for cmd in ["cd /tmp", "echo TC_WSLR_OLD_1"] {
        match ctl_run_retry(
            &mut ctl,
            &mut rid,
            id,
            cmd,
            Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
            60,
        )? {
            CtlBody::RunDone { .. } => {}
            other => anyhow::bail!("Run({cmd}) returned {other:?}"),
        }
    }
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let live: Option<String> = std::fs::read(state_path())
                .ok()
                .and_then(|b| serde_json::from_slice::<SharedState>(&b).ok())
                .and_then(|s| s.terminal(id).and_then(|t| t.live_cwd.clone()))
                .map(|p| p.to_string_lossy().into_owned());
            if live.as_deref() == Some("/tmp") {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "live_cwd never became the verbatim POSIX /tmp (got {live:?})"
            );
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    // Graceful restart: Shutdown with the request_shutdown linger, wait out
    // the lock, respawn exactly as --install does.
    let restart_log0 = daemon_log_len();
    c.send(&C2D::Shutdown)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if c.recv().is_err() {
            break;
        }
    }
    let lock = crate::state::data_dir().join("daemon.lock");
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    crate::detached_command(std::env::current_exe()?)
        .arg("--daemon")
        .spawn()?;
    let mut c2 = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            anyhow::ensure!(Instant::now() < deadline, "restarted daemon never came up");
            std::thread::sleep(Duration::from_millis(200));
            let fresh = std::fs::read(daemon_info_path())
                .ok()
                .and_then(|b| serde_json::from_slice::<DaemonInfo>(&b).ok())
                .is_some_and(|i| i.pid != old_info.pid);
            if !fresh {
                continue;
            }
            if let Ok(conn) = Conn::open() {
                break conn;
            }
        }
    };
    c2.snapshot_until(30, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;

    // The respawn argv passed the POSIX cwd back verbatim through --cd.
    let spawn_log = log_since(restart_log0);
    let spawn_line = spawn_log
        .lines()
        .find(|l| l.contains(&format!("spawned terminal {id}")))
        .ok_or_else(|| anyhow::anyhow!("no respawn line in daemon.log"))?;
    anyhow::ensure!(
        spawn_line.contains("\"--cd\", \"/tmp\""),
        "respawn argv missing --cd /tmp: {spawn_line}"
    );

    // The restored shell really sits in /tmp (first pre reports it), and the
    // record proves it end-to-end.
    let master2 = master_token()?;
    let mut ctl2 = Conn::open_ctl(&master2, None)?;
    let mut rid2 = 4300u64;
    await_hooked_prompt(&mut ctl2, &mut rid2, id, 90)?;
    match ctl_run_retry(
        &mut ctl2,
        &mut rid2,
        id,
        "pwd",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )? {
        CtlBody::RunDone { output, .. } => {
            anyhow::ensure!(
                output.lines().any(|l| l.trim() == "/tmp"),
                "restored shell not in /tmp: {output:?}"
            );
        }
        other => anyhow::bail!("Run(pwd) returned {other:?}"),
    }

    // Seam rules: old output survives the restore, nothing visible leaks.
    let mut c3 = Conn::open()?;
    let _ = c3.first_snapshot()?;
    let text = strip_ansi(&String::from_utf8_lossy(&c3.replay(id)?));
    anyhow::ensure!(
        text.contains("TC_WSLR_OLD_1"),
        "old WSL output missing after restore"
    );
    anyhow::ensure!(
        !text.contains("restored") && !text.contains("tc:seam"),
        "restore seam leaked visible text"
    );
    delete_terminal(&mut c3, id);
    Ok(())
}

// ─────────────────────────── P6c ssh case ───────────────────────────

/// Create an Ssh-family probe terminal (the launcher's persisted shape:
/// TermKind::Shell + ssh.exe + `[user flags…, host]`, EMPTY cwd — the daemon
/// writes the one-shot remote rc and spawn() synthesizes keepalives + the
/// remote command, or the TC_SSH_VIA_WSL transport stand-in) and wait until
/// Running.
fn create_ssh_terminal(c: &mut Conn, name: &str, args: &[&str]) -> anyhow::Result<Uuid> {
    create_ssh_terminal_cfg(c, name, args, None)
}

/// `create_ssh_terminal` with an explicit ShellCfg — the nested F1 legs pin
/// the MANUAL (hint-only) lane by opting out of auto_reestablish; every
/// other case keeps the serde default (auto ON).
fn create_ssh_terminal_cfg(
    c: &mut Conn,
    name: &str,
    args: &[&str],
    shell_cfg: Option<crate::state::ShellCfg>,
) -> anyhow::Result<Uuid> {
    c.send(&C2D::CreateTerminal {
        spec: NewTerminal {
            name: name.into(),
            folder: None,
            kind: TermKind::Shell,
            program: "ssh.exe".into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: std::path::PathBuf::new(),
            already_launched: false,
            shell_cfg,
        },
    })?;
    let state = c.snapshot_until(15, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == name && t.status == TermStatus::Running)
    })?;
    Ok(state.terminals.iter().find(|t| t.name == name).unwrap().id)
}

/// Shared body for both ssh variants once the terminal exists: hooked prompt
/// (token-checked init with the bash fields), one block round-trip with a
/// REAL remote exit code + POSIX cwd, the rc self-delete ($TC_RC exported by
/// the bootstrap body, file gone the moment the hooks are live), and the
/// composer's cold-attach PromptState.
fn assert_ssh_hooked_session(
    c: &mut Conn,
    ctl: &mut Conn,
    rid: &mut u64,
    id: Uuid,
    log0: u64,
    marker: &str,
) -> anyhow::Result<()> {
    await_hooked_prompt(ctl, rid, id, 90)?;
    let log = log_since(log0);
    anyhow::ensure!(
        log.contains(&format!("terminal {id}: block hooks active")),
        "no token-checked init in daemon.log"
    );
    anyhow::ensure!(
        log.contains("shell=bash") && log.contains("home=/"),
        "init did not carry the bash shell/home fields"
    );

    // One real block round-trip through the P5 run gate.
    let body = ctl_run_retry(
        ctl,
        rid,
        id,
        &format!("echo {marker}"),
        Some(RunWait {
            timeout_ms: 30_000,
            tail_bytes: 8192,
        }),
        60,
    )?;
    match &body {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(*exit == Some(0), "bash $? should be 0, got {exit:?}");
            anyhow::ensure!(
                output.contains(marker),
                "block output missing marker: {output:?}"
            );
        }
        other => anyhow::bail!("Run(wait) on ssh returned {other:?}"),
    }
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains(marker) && r.end_off.is_some())
    })?;
    let rec = recs.iter().find(|r| r.cmd.contains(marker)).unwrap();
    let cwd = rec.cwd.as_ref().map(|p| p.to_string_lossy().into_owned());
    anyhow::ensure!(
        cwd.as_deref().is_some_and(|c| c.starts_with('/')),
        "block cwd should be a POSIX path, got {cwd:?}"
    );

    // The one-shot rc self-deleted from the remote /tmp (§3.4.1): the
    // bootstrap body exported TC_RC before exec'ing bash, and the rc rm'd
    // itself right after the init emit — before any restore trailing runs.
    let body = ctl_run_retry(
        ctl,
        rid,
        id,
        "[ -n \"$TC_RC\" ] && [ ! -e \"$TC_RC\" ] && echo TC_RC_GONE",
        Some(RunWait {
            timeout_ms: 30_000,
            tail_bytes: 4096,
        }),
        60,
    )?;
    match &body {
        CtlBody::RunDone { output, .. } => anyhow::ensure!(
            output.contains("TC_RC_GONE"),
            "rc did not self-delete (or TC_RC missing): {output:?}"
        ),
        other => anyhow::bail!("Run(self-delete check) returned {other:?}"),
    }

    // Composer gate inputs on a cold attach: at_prompt + clean.
    std::thread::sleep(Duration::from_millis(600));
    let (at_prompt, clean) = attach_prompt_state(id, 100, 28)?;
    anyhow::ensure!(at_prompt, "idle hooked ssh prompt must certify at_prompt");
    anyhow::ensure!(clean, "untouched ssh prompt must certify clean");

    // v0.1.1 banner fidelity (NOTICE, never a hard fail — env-dependent):
    // if the host has motd content, its first line must have reached the
    // journal via the rc's pam_motd emulation (the MOTD_SHOWN=pam unset
    // fix); if wtmp holds a previous login, a "Last login:" line must too.
    let probe_line = |cmd: &str, tag: &str, ctl: &mut Conn, rid: &mut u64| -> Option<String> {
        match ctl_run_retry(
            ctl,
            rid,
            id,
            cmd,
            Some(RunWait {
                timeout_ms: 30_000,
                tail_bytes: 4096,
            }),
            60,
        ) {
            Ok(CtlBody::RunDone { output, .. }) => output
                .lines()
                .filter_map(|l| l.trim().strip_prefix(tag))
                .map(|v| v.trim().to_string())
                .find(|v| !v.is_empty()),
            _ => None,
        }
    };
    // Snapshot the journal BEFORE the probe commands run: the probe echoes
    // would otherwise plant the very strings the check looks for.
    let replay = {
        let mut c2 = Conn::open()?;
        let _ = c2.first_snapshot()?;
        String::from_utf8_lossy(&c2.replay(id)?).into_owned()
    };
    let motd_first = probe_line(
        "m=$(cat /run/motd.dynamic /etc/motd 2>/dev/null | head -n 1); echo \"TCMOTD>$m\"",
        "TCMOTD>",
        ctl,
        rid,
    );
    // Same NR==2 && NF>=9 guard as the rc's own awk: an empty/rotated wtmp
    // prints only the "wtmp begins …" trailer (NF 7), which is NOT a
    // previous login.
    let prev_login = probe_line(
        "p=$(last -2 -F -- \"$USER\" 2>/dev/null | awk 'NR==2 && NF>=9 {print $1}'); echo \"TCPREV>$p\"",
        "TCPREV>",
        ctl,
        rid,
    );
    if let Some(line) = motd_first {
        if !replay.contains(&line) {
            println!();
            println!(
                "  NOTICE(ssh banner): host motd first line {line:?} not found in the journal"
            );
        }
    }
    if prev_login.is_some() && !replay.contains("Last login:") {
        println!();
        println!(
            "  NOTICE(ssh banner): wtmp has a previous login but no \"Last login:\" line reached the journal"
        );
    }
    Ok(())
}

/// P6c §12 P6 `ssh_bootstrap_local`: the generated one-shot remote bootstrap
/// runs END-TO-END through a real ConPTY.
///
/// WSL-transport variant (needs `TC_SSH_VIA_WSL=tc-probe-host` on BOTH the
/// isolated daemon and this probe, plus a WSL distro — the knob's VALUE
/// names the ONE host the stand-in intercepts): an Ssh-family terminal is
/// created through the REAL launch()/write_bashrc_remote path; spawn()'s
/// stand-in executes the exact `sh -c` bootstrap body — mktemp + `base64 -d`
/// then `exec bash --rcfile` + self-delete — via `wsl.exe --exec /bin/sh -c`,
/// bypassing only the ssh link. If a localhost sshd answers port 22, the
/// full `ssh 127.0.0.1` variant ALSO runs on the REAL link (the stand-in
/// never matches that host; BatchMode: key/agent auth only — auth failure
/// prints a notice, never hangs on a password). Neither environment
/// available ⇒ SKIP-notice; the U4 goldens still pin the synthesized argv +
/// remote command string.
fn case_ssh_bootstrap_local() -> anyhow::Result<()> {
    let stand_in_host = std::env::var("TC_SSH_VIA_WSL")
        .ok()
        .filter(|v| !v.is_empty() && v != "127.0.0.1");
    let via_wsl = stand_in_host.is_some() && wsl_probe_distro().is_some();
    let sshd = TcpStream::connect_timeout(
        &"127.0.0.1:22".parse().unwrap(),
        Duration::from_millis(500),
    )
    .is_ok();
    if !via_wsl && !sshd {
        return Err(skip(
            "no WSL transport (set TC_SSH_VIA_WSL=tc-probe-host on daemon+probe, WSL required) and no localhost sshd".into(),
        ));
    }
    let master = master_token()?;
    let mut ran = Vec::new();

    if via_wsl {
        let host = stand_in_host.unwrap();
        let log0 = daemon_log_len();
        let mut c = Conn::open()?;
        let _ = c.first_snapshot()?;
        let id = create_ssh_terminal(&mut c, "__probe_ssh_wsl__", &[&host])?;
        c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
        // The stand-in must have engaged (never silently test the wrong path).
        let mut ctl = Conn::open_ctl(&master, None)?;
        let mut rid = 4300u64;
        assert_ssh_hooked_session(&mut c, &mut ctl, &mut rid, id, log0, "TC_SSH_OK_1")?;
        anyhow::ensure!(
            log_since(log0).contains("TC_SSH_VIA_WSL transport stand-in active"),
            "expected the WSL transport stand-in to engage"
        );
        ensure_no_new_panics(log0)?;
        delete_terminal(&mut c, id);
        ran.push("wsl-transport");
    }

    if sshd {
        let log0 = daemon_log_len();
        let mut c = Conn::open()?;
        let _ = c.first_snapshot()?;
        // BatchMode: key/agent auth only — an auth failure exits instead of
        // sitting at a password prompt the probe can never answer.
        let id = create_ssh_terminal(
            &mut c,
            "__probe_ssh_local__",
            &[
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "127.0.0.1",
            ],
        )?;
        c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
        let mut ctl = Conn::open_ctl(&master, None)?;
        let mut rid = 4400u64;
        // The stand-in only intercepts its named host, so this variant rides
        // the REAL ssh link (auth failure ⇒ notice, not a probe failure).
        match assert_ssh_hooked_session(&mut c, &mut ctl, &mut rid, id, log0, "TC_SSH_OK_2") {
            Ok(()) => {
                ensure_no_new_panics(log0)?;
                ran.push("ssh-127.0.0.1");
            }
            Err(e) => {
                println!();
                println!(
                    "  NOTICE(ssh_bootstrap_local): sshd answered but the session never \
                     reached a hooked prompt ({e:#}) — key/agent auth unavailable?"
                );
            }
        }
        delete_terminal(&mut c, id);
    }

    if ran.is_empty() {
        return Err(skip(
            "sshd answered but auth failed and no WSL transport was available".into(),
        ));
    }
    print!("[{}] ", ran.join("+"));
    Ok(())
}

/// SSH AUTO-RECONNECT (proto 10): a hooked ssh session whose transport dies
/// UNEXPECTEDLY reconnects by itself — supervision flag raised (Snapshot
/// `reconnecting:true`), launch() fires on the backoff engine, the fresh
/// link's first token-checked `pre` resolves it (flag drops, Running,
/// hooks re-armed). Uses the TC_SSH_VIA_WSL transport stand-in; the "link
/// death" is `kill -9 $$` in the remote shell (SIGKILL ⇒ nonzero exit —
/// exactly the not-a-clean-`exit` shape the qualification requires).
fn case_ssh_reconnect() -> anyhow::Result<()> {
    let stand_in_host = std::env::var("TC_SSH_VIA_WSL")
        .ok()
        .filter(|v| !v.is_empty() && v != "127.0.0.1");
    if stand_in_host.is_none() || wsl_probe_distro().is_none() {
        return Err(skip(
            "no WSL transport (set TC_SSH_VIA_WSL=tc-probe-host on daemon+probe, WSL required)"
                .into(),
        ));
    }
    let host = stand_in_host.unwrap();
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_ssh_terminal(&mut c, "__probe_ssh_rc__", &[&host])?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4500u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;

    // Kill the transport mid-session (raw bytes, like a real link death —
    // no block machinery involved).
    c.send(&C2D::Input {
        id,
        bytes: b"kill -9 $$\r".to_vec(),
    })?;

    // The supervision flag must rise (the lane's `reconnecting…` witness)…
    c.snapshot_until(20, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.reconnecting)
    })?;
    // …and resolve: Running again with the flag DOWN (first token-checked
    // pre of the fresh link). First attempt fires at +2s; WSL hooks arm in
    // well under a second after spawn.
    c.snapshot_until(60, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Running && !t.reconnecting)
    })?;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;

    // daemon.log evidence: scheduled + resolved (never guessed).
    let log = log_since(log0);
    anyhow::ensure!(
        log.contains("auto-reconnect in"),
        "no reconnect scheduling line in daemon.log"
    );
    anyhow::ensure!(
        log.contains("ssh reconnected (attempt"),
        "no reconnect resolution line in daemon.log"
    );

    // A DELIBERATE kill must NOT reconnect (the user's Kill fights back).
    ctl.send(&C2D::KillTerminal { id })?;
    let s = c.snapshot_until(15, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Dead)
    })?;
    anyhow::ensure!(
        s.terminals.iter().any(|t| t.id == id && !t.reconnecting),
        "a deliberate Kill must not raise the reconnect flag"
    );
    // Give the (absent) supervision a beat, then confirm it stayed Dead.
    std::thread::sleep(Duration::from_millis(3500));
    if let CtlBody::Listing { terminals, .. } = ctl.ctl(rid + 1, CtlRequest::List, 20)? {
        let t = terminals.iter().find(|t| t.id == id);
        anyhow::ensure!(
            t.is_some_and(|t| t.status == "dead"),
            "killed ssh must stay dead (no zombie reconnect): {:?}",
            t.map(|t| &t.status)
        );
    }
    rid += 1;

    // ── Dead-relaunch fix b: MANUAL bounded retry (C2D::RetryReconnect,
    // proto 13). The tab was DELIBERATELY killed, so the auto path
    // correctly refused supervision — `Retry ▸` is the user overriding
    // that by explicit consent (no hooks_were_live gate on the manual
    // entry). Round 1: enter supervision, cancel inside the 2s
    // pre-attempt window, verify a clean stop (flag down, still dead
    // after the would-be first rung).
    c.send(&C2D::RetryReconnect { id })?;
    c.snapshot_until(10, |s| {
        s.terminals.iter().any(|t| t.id == id && t.reconnecting)
    })?;
    c.send(&C2D::CancelReconnect { id })?;
    c.snapshot_until(10, |s| {
        s.terminals.iter().any(|t| t.id == id && !t.reconnecting)
    })?;
    std::thread::sleep(Duration::from_millis(3500));
    rid += 1;
    if let CtlBody::Listing { terminals, .. } = ctl.ctl(rid, CtlRequest::List, 20)? {
        let t = terminals.iter().find(|t| t.id == id);
        anyhow::ensure!(
            t.is_some_and(|t| t.status == "dead"),
            "cancelled manual retry must stop the ladder cleanly: {:?}",
            t.map(|t| &t.status)
        );
    }
    // Round 2: retry again and let it run — the WSL stand-in host is
    // alive, so the first attempt reconnects and the fresh link's
    // token-checked pre resolves supervision (flag drops on its own).
    let log1 = daemon_log_len();
    c.send(&C2D::RetryReconnect { id })?;
    c.snapshot_until(60, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Running && !t.reconnecting)
    })?;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    anyhow::ensure!(
        log_since(log1).contains("manual ssh reconnect requested"),
        "no manual-retry scheduling line in daemon.log"
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

// ───────────────────── remote CLI resume (task #27) ─────────────────────

/// Run a POSIX sh script in the DEFAULT WSL distro (the same one the
/// TC_SSH_VIA_WSL stand-in shells run in) and return its stdout. The script
/// is DELIVERED AS A FILE over /mnt — wsl.exe re-joins inline `sh -c`
/// argv through the default shell and destroys quoting (the documented §9.3
/// recipe trap). The child's stdout passes through wsl.exe verbatim (UTF-8)
/// — only wsl's OWN messages are UTF-16.
fn run_wsl_sh(script: &str) -> anyhow::Result<String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NONCE: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "tc-rr-{}-{}.sh",
        std::process::id(),
        NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    {
        // LF endings, UTF-8 no BOM.
        let mut f = std::fs::File::create(&path)?;
        f.write_all(script.replace("\r\n", "\n").as_bytes())?;
    }
    let mnt = crate::daemon::bootstrap::wsl_mnt_path(&path)
        .ok_or_else(|| anyhow::anyhow!("temp dir not /mnt-translatable"))?;
    let Some(distro) = wsl_probe_distro() else {
        let _ = std::fs::remove_file(&path);
        anyhow::bail!("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>) — never the default one");
    };
    let out = crate::hidden_command("wsl.exe")
        .args(["-d", distro.as_str(), "--", "sh", &mnt])
        .output();
    let _ = std::fs::remove_file(&path);
    let out = out?;
    anyhow::ensure!(
        out.status.success(),
        "wsl sh script failed: {script:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Environment gate shared by the ssh_cli_* cases: the WSL transport
/// stand-in (session leg), the sftp probe transport knob (probe leg), and
/// the staged fake claude (spec §9.2/§9.3 — WSL /tmp is volatile, re-stage
/// per session). Returns the stand-in host.
fn ssh_cli_env() -> anyhow::Result<String> {
    let host = std::env::var("TC_SSH_VIA_WSL")
        .ok()
        .filter(|v| !v.is_empty() && v != "127.0.0.1")
        .ok_or_else(|| skip("no WSL transport (set TC_SSH_VIA_WSL=tc-probe-host on daemon+probe)".into()))?;
    if wsl_probe_distro().is_none() {
        return Err(skip("no WSL distro installed".into()));
    }
    if std::env::var("TC_SSH_PROBE_TRANSPORT")
        .ok()
        .filter(|v| !v.is_empty())
        .is_none()
    {
        return Err(skip(
            "TC_SSH_PROBE_TRANSPORT not set on daemon+probe (point it at the staged \
             wsl sftp-server wrapper — spec §9.3 recipe)"
                .into(),
        ));
    }
    let staged = run_wsl_sh(
        "([ -x \"$HOME/bin/claude\" ] && [ -x /tmp/tcsftp/usr/lib/openssh/sftp-server ] \
         && [ -x /tmp/tcprobe-transport.sh ] && echo OK) || echo MISSING",
    )?;
    if !staged.contains("OK") {
        return Err(skip(
            "probe staging missing in the default distro (fake ~/bin/claude + /tmp/tcsftp \
             sftp-server + /tmp/tcprobe-transport.sh — spec §9.3 recipe; WSL /tmp is volatile)"
                .into(),
        ));
    }
    // Defensive: a crashed earlier run may have left flag files behind that
    // poison later cases — the auth-dead switch, and claude_beacon's beacon/
    // rotate flags (which flip fake-claude launches into Explicit-instead-of-
    // Correlated attribution). Clearing them here self-heals every gated run.
    let _ = run_wsl_sh("rm -f /tmp/tcprobe-authdead /tmp/tcprobe-beacon /tmp/tcprobe-rotate; exit 0");
    Ok(host)
}

/// The fake-claude store dir (home-relative) for a stand-in cwd.
fn ssh_cli_store_dir(cwd: &str) -> String {
    format!(
        ".claude/projects/{}",
        crate::state::claude_project_dir_name(std::path::Path::new(cwd))
    )
}

/// (name, size) store listing, NEWEST-FIRST (`ls -t`), via wsl. Empty when
/// the store dir does not exist.
fn ssh_cli_store_ls(cwd: &str) -> anyhow::Result<Vec<(String, u64)>> {
    let dir = ssh_cli_store_dir(cwd);
    let script = format!(
        "cd \"$HOME/{dir}\" 2>/dev/null || exit 0; \
         for f in $(ls -t 2>/dev/null); do printf '%s %s\\n' \"$f\" \"$(wc -c < \"$f\")\"; done"
    );
    let out = run_wsl_sh(&script)?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let (n, s) = l.trim().rsplit_once(' ')?;
            Some((n.to_string(), s.parse().ok()?))
        })
        .collect())
}

fn ssh_cli_wipe_store(cwd: &str) -> anyhow::Result<()> {
    let dir = ssh_cli_store_dir(cwd);
    run_wsl_sh(&format!("rm -rf \"$HOME/{dir}\"; exit 0")).map(|_| ())
}

/// Wait until the store holds exactly `files` entries and (optionally) has
/// been byte-stable for 1.5s — the fake claude's "active conversation went
/// quiet" edge the staggered acceptance scenario needs.
fn ssh_cli_wait_store(
    cwd: &str,
    files: usize,
    quiet: bool,
    secs: u64,
) -> anyhow::Result<Vec<(String, u64)>> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut stable: Option<(Vec<(String, u64)>, Instant)> = None;
    loop {
        let cur = ssh_cli_store_ls(cwd)?;
        if cur.len() == files {
            if !quiet {
                return Ok(cur);
            }
            match &stable {
                Some((prev, since)) if *prev == cur => {
                    if since.elapsed() >= Duration::from_millis(1500) {
                        return Ok(cur);
                    }
                }
                _ => stable = Some((cur, Instant::now())),
            }
        } else {
            stable = None;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "store {} never reached {files} quiet file(s): {:?}",
            ssh_cli_store_dir(cwd),
            ssh_cli_store_ls(cwd)
        );
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// CODEX-SESSION BEACON end-to-end (attribution, `codex_beacon`) — the codex
/// mirror of `claude_beacon`, over the WSL stand-in (a fake `codex` that
/// prints the tcbeacon OSC to /dev/tty then sleeps, so the exact pty →
/// journal → BlockScanner → `on_beacon` path is exercised).
/// A) a fake `$HOME/bin/codex` fires the bash exec hook (opening a codex
///    inner_cli, Ambiguous) then prints `tcbeacon;codex;SessionStart;startup;
///    <sid>` — the daemon upgrades the codex inner_cli to Explicit(<sid>)
///    with ZERO probes (the accept line is in daemon.log);
/// B) anti-spoof: a codex beacon printed at a PLAIN prompt (no open codex
///    block) is dropped — inner_cli stays absent.
/// SKIPs without a WSL distro. (The Windows-native lane — hook →
/// `tc __codex-hook` → ReportCliSession — and the ssh remote installer are
/// validated live off-probe; this pins the daemon-side beacon apply that is
/// unique to the codex adapter parameterization.)
fn case_codex_beacon() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let sid = Uuid::new_v4();
    // Stage the fake codex in an ISOLATED temp dir (never ~/bin — must not
    // clobber a real user codex) and invoke it by absolute path; analyze_cmdline
    // stems argv[0] to "codex" regardless. It prints the beacon (adapter-
    // carrying form) then holds the foreground so the exec-opened codex block
    // stays open when the beacon lands.
    let stage = format!(
        "mkdir -p /tmp/tc-codex-probe\n\
         cat > /tmp/tc-codex-probe/codex <<'EOF'\n\
         #!/bin/sh\n\
         printf '\\033]7717;tcbeacon;codex;SessionStart;startup;{sid}\\007' > /dev/tty 2>/dev/null || true\n\
         sleep 25\n\
         EOF\n\
         chmod +x /tmp/tc-codex-probe/codex\n"
    );
    run_wsl_sh(&stage)?;
    let result = codex_beacon_body(&distro, sid);
    // ALWAYS clean, pass or fail (r2 roll — same leak class as
    // claude_beacon: the old per-call cleanup closure was bypassed by the
    // `ensure!` exits). The `sleep 25` fake codex dies on its own; the
    // stage dir must not linger.
    let _ = run_wsl_sh("pkill -f tc-codex-probe 2>/dev/null; rm -rf /tmp/tc-codex-probe; exit 0");
    result
}

/// The codex_beacon case body — every early return routes through the
/// wrapper's unconditional stage cleanup above.
fn codex_beacon_body(distro: &str, sid: Uuid) -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_wsl_terminal(&mut c, "__probe_codex_beacon__", distro)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 5200u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;

    // ── A) fake codex → exec hook (codex Ambiguous) → beacon → Explicit(sid).
    c.send(&C2D::Input { id, bytes: b"/tmp/tc-codex-probe/codex\r".to_vec() })?;
    let want = sid.to_string();
    let res = ssh_cli_poll_state(60, |s| {
        s.terminals.iter().any(|t| {
            t.id == id
                && t.inner_cli.as_ref().is_some_and(|cli| {
                    cli.adapter == "codex"
                        && cli.confidence == CliConfidence::Explicit
                        && cli.resume_token.as_deref() == Some(want.as_str())
                })
        })
    });
    if let Err(e) = res {
        return Err(e.context("codex beacon never upgraded inner_cli to Explicit"));
    }
    anyhow::ensure!(
        log_since(log0).contains(&format!("terminal {id}: tcbeacon codex session {sid}")),
        "codex beacon accept line missing from daemon.log"
    );

    // Interrupt the sleeping fake codex → back to a plain hooked prompt (the
    // codex block closes; inner_cli clears via the close lifecycle). Killed
    // from OUTSIDE — the foreground fake codex would eat a typed ^C.
    let _ = run_wsl_sh("pkill -f tc-codex-probe 2>/dev/null; exit 0");
    ssh_cli_poll_state(20, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.inner_cli.is_none())
    })?;

    // ── B) anti-spoof: a codex beacon at a plain prompt (no open codex block)
    //    is dropped. Run a printf through the P5 run gate; its RunDone proves
    //    the bytes were scanned (ingest is ordered), yet no accept + no inner_cli.
    let spoof = Uuid::new_v4();
    let body = ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        &format!("printf '\\033]7717;tcbeacon;codex;SessionStart;startup;{spoof}\\007'"),
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )?;
    anyhow::ensure!(
        matches!(body, CtlBody::RunDone { .. }),
        "spoof printf never ran: {body:?}"
    );
    anyhow::ensure!(
        !log_since(log0).contains(&spoof.to_string()),
        "spoofed codex beacon must never be accepted"
    );
    let st: SharedState = serde_json::from_slice(&std::fs::read(state_path())?)?;
    anyhow::ensure!(
        st.terminals
            .iter()
            .find(|t| t.id == id)
            .is_some_and(|t| t.inner_cli.is_none()),
        "spoofed codex beacon must not mint an inner_cli"
    );

    delete_terminal(&mut c, id);
    // Stage cleanup lives in case_codex_beacon's wrapper (every exit path).
    ensure_no_new_panics(log0)?;
    Ok(())
}

/// Poll the persisted state.json for a predicate. inner_cli mutations are
/// capture-on-change SAVED but not Snapshot-BROADCAST (hook-fed families
/// skip the tracker tick that coalesces broadcasts), so snapshot_until can
/// never see them — the persisted file is the truthful witness.
fn ssh_cli_poll_state(
    secs: u64,
    pred: impl Fn(&SharedState) -> bool,
) -> anyhow::Result<SharedState> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Ok(bytes) = std::fs::read(state_path()) {
            if let Ok(s) = serde_json::from_slice::<SharedState>(&bytes) {
                if pred(&s) {
                    return Ok(s);
                }
            }
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "state.json never satisfied the predicate"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The M0 probe sidecar (probes\<id>.json), raw JSON.
fn ssh_cli_sidecar(id: Uuid) -> Option<serde_json::Value> {
    let p = crate::state::data_probes_dir().join(format!("{id}.json"));
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

fn ssh_cli_wait_sidecar(id: Uuid, secs: u64) -> anyhow::Result<serde_json::Value> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = ssh_cli_sidecar(id) {
            return Ok(v);
        }
        anyhow::ensure!(Instant::now() < deadline, "M0 sidecar never appeared for {id}");
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Hooked ssh terminal at a prompt in `cwd`, with the fake claude reachable.
fn ssh_cli_setup(
    c: &mut Conn,
    ctl: &mut Conn,
    rid: &mut u64,
    name: &str,
    host: &str,
    cwd: &str,
) -> anyhow::Result<Uuid> {
    ssh_cli_setup_cfg(c, ctl, rid, name, host, cwd, None)
}

/// `ssh_cli_setup` with an explicit ShellCfg (see `create_ssh_terminal_cfg`).
#[allow(clippy::too_many_arguments)]
fn ssh_cli_setup_cfg(
    c: &mut Conn,
    ctl: &mut Conn,
    rid: &mut u64,
    name: &str,
    host: &str,
    cwd: &str,
    shell_cfg: Option<crate::state::ShellCfg>,
) -> anyhow::Result<Uuid> {
    let id = create_ssh_terminal_cfg(c, name, &[host], shell_cfg)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    await_hooked_prompt(ctl, rid, id, 90)?;
    // Marker split with '' so the COMMAND ECHO (which the ConPTY reorder can
    // land inside the block range) never matches the assembled marker.
    let body = ctl_run_retry(
        ctl,
        rid,
        id,
        "command -v claude || echo TC_NO''CLAUDE",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )?;
    if let CtlBody::RunDone { output, .. } = &body {
        if output.contains("TC_NOCLAUDE") {
            return Err(skip(
                "fake claude staged but not on the stand-in shell's PATH \
                 (~/.profile must add ~/bin — spec §9.3 recipe)"
                    .into(),
            ));
        }
    }
    let body = ctl_run_retry(
        ctl,
        rid,
        id,
        &format!("mkdir -p {cwd} && cd {cwd}"),
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )?;
    anyhow::ensure!(
        matches!(body, CtlBody::RunDone { exit: Some(0), .. }),
        "cd {cwd} failed: {body:?}"
    );
    Ok(id)
}

/// Type a bare `claude` (the REAL user launch shape — raw bytes, no Run
/// machinery) and wait for the M0 evidence: inner_cli = claude/Ambiguous/
/// token-less (the D11 sanitize, live) + the snapshot sidecar.
fn ssh_cli_launch_bare(
    c: &mut Conn,
    id: Uuid,
    cwd: &str,
) -> anyhow::Result<serde_json::Value> {
    c.send(&C2D::Input { id, bytes: b"claude\r".to_vec() })?;
    // Generous windows: a real WSL bootstrap + fake-claude exec + the M0 sftp
    // probe chain is slow, and the full suite runs this after the flood case
    // on a possibly-loaded machine (60s, not 30 — the standalone-passes /
    // suite-flakes fingerprint).
    ssh_cli_poll_state(60, |s| {
        s.terminals.iter().any(|t| {
            t.id == id
                && t.inner_cli.as_ref().is_some_and(|cli| {
                    cli.adapter == "claude"
                        && cli.resume_token.is_none()
                        && cli.confidence == CliConfidence::Ambiguous
                        && cli.cwd == std::path::Path::new(cwd)
                })
        })
    })?;
    let sidecar = ssh_cli_wait_sidecar(id, 45)?;
    anyhow::ensure!(
        sidecar["adapter"] == "claude" && sidecar["cwd"] == cwd,
        "sidecar shape wrong: {sidecar}"
    );
    let dir = ssh_cli_store_dir(cwd);
    anyhow::ensure!(
        sidecar["listings"][0][0] == dir.as_str(),
        "sidecar listing dir wrong: {sidecar}"
    );
    Ok(sidecar)
}

/// The stand-in shell's LINUX pid, from the terminal's LAST init-hook log
/// line (`block hooks active (shell pid N…`) — the CLI holds the foreground,
/// so a typed `kill -9 $$` would go to IT, not bash; the link death is dealt
/// from outside, exactly like a real transport drop.
fn ssh_cli_shell_pid(id: Uuid) -> anyhow::Result<u32> {
    let needle = format!("terminal {id}: block hooks active (shell pid ");
    let text = log_since(0);
    let line = text
        .lines()
        .rev()
        .find(|l| l.contains(&needle))
        .ok_or_else(|| anyhow::anyhow!("no init-hook log line for {id}"))?;
    let tail = &line[line.find(&needle).unwrap() + needle.len()..];
    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    Ok(digits.parse()?)
}

/// Kill the remote shell FROM OUTSIDE (SIGKILL to the bash pid inside WSL —
/// the CLI is foreground, so this is the only honest link-death shape while
/// a claude runs) and ride the auto-reconnect back to Running (the M4 probe
/// fires inside the reconnect launch).
fn ssh_cli_kill_and_reconnect(c: &mut Conn, id: Uuid) -> anyhow::Result<()> {
    let pid = ssh_cli_shell_pid(id)?;
    run_wsl_sh(&format!("kill -9 {pid}; exit 0"))?;
    c.snapshot_until(20, |s| s.terminals.iter().any(|t| t.id == id && t.reconnecting))?;
    c.snapshot_until(60, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Running && !t.reconnecting)
    })?;
    // Fresh attach: launch() suspended-and-resynced this conn while the
    // waits above were still pending, so a later await_blocks would see no
    // frames at all — a re-attach delivers the full Blocks sync again.
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    Ok(())
}

/// REMOTE CLI RESUME end-to-end (remote-cli-resume-spec §9.2 `ssh_cli_resume`):
/// A) bare `claude` in an ssh terminal → M0 sidecar (bare-launch snapshot,
///    inner_cli Ambiguous token-less per D11) → link death → auto-reconnect's
///    correlate leg diffs the store over a FRESH sftp connection → the
///    respawn's first CLI block is `claude --resume <uuid>` and inner_cli is
///    Explicit again (the hour-long-claude case, minus the sleep).
/// B) /clear analog: the fake claude rotates onto a SECOND jsonl mid-run ⇒
///    R-NEWEST resumes the newest uuid.
/// C) THE NAMED ACCEPTANCE SCENARIO (staggered): two TC terminals, same
///    fabricated cwd, staggered starts (first conversation quiet before the
///    second starts), both blocks open at daemon shutdown ⇒ per-block diff
///    gives each terminal its correct verdict: the second Correlated to ITS
///    uuid and resumed; the first honestly Ambiguous (its window contains
///    both births — sibling gate holds R-NEWEST off) with both candidates
///    listed newest-first in the preface and inner_cli cleared.
/// D) simultaneous variant: both claudes still writing when each other's
///    snapshot lands ⇒ BOTH go Ambiguous-with-candidates — never guess.
fn case_ssh_cli_resume() -> anyhow::Result<()> {
    let host = ssh_cli_env()?;
    let master = master_token()?;
    let mut ran: Vec<&str> = Vec::new();

    // ── A) bare launch → kill → auto-reconnect resumes ──
    let log0 = daemon_log_len();
    let cwd = "/tmp/tcprobe-home/proj";
    ssh_cli_wipe_store(cwd)?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4700u64;
    let id = ssh_cli_setup(&mut c, &mut ctl, &mut rid, "__probe_sshcli_a__", &host, cwd)?;
    ssh_cli_launch_bare(&mut c, id, cwd)?;
    let store = ssh_cli_wait_store(cwd, 1, true, 40)?;
    let uuid_a = store[0].0.trim_end_matches(".jsonl").to_string();
    let size_a = store[0].1;

    ssh_cli_kill_and_reconnect(&mut c, id)?;
    let want_cmd = format!("claude --resume {uuid_a}");
    c.await_blocks(id, 40, |recs| recs.iter().any(|r| r.cmd == want_cmd))?;
    ssh_cli_poll_state(20, |s| {
        s.terminals.iter().any(|t| {
            t.id == id
                && t.inner_cli.as_ref().is_some_and(|cli| {
                    cli.confidence == CliConfidence::Explicit
                        && cli.resume_token.as_deref() == Some(uuid_a.as_str())
                })
        })
    })?;
    anyhow::ensure!(
        log_since(log0).contains(&format!("remote claude session correlated -> {uuid_a}")),
        "no correlate log line for {uuid_a}"
    );
    // The resumed fake claude appended to the SAME transcript (still ONE
    // file, larger) — resume semantics, not a fork.
    let store = ssh_cli_wait_store(cwd, 1, true, 40)?;
    anyhow::ensure!(
        store[0].1 > size_a,
        "resumed claude did not append to {uuid_a} ({} -> {})",
        size_a,
        store[0].1
    );

    // ── A2) SLEEP with the CLI running → wake resumes again (the user's
    // sleep→wake shape). The sleep kill is a dangling close: identity
    // (inner_cli + sidecar) must survive it, and the wake rides the
    // RestartTerminal probe lane — with ONE recent session this must NEVER
    // end in "identity was ambiguous". ──
    let log_a2 = daemon_log_len();
    let size_a2 = store[0].1;
    c.send(&C2D::SleepTerminal { id })?;
    c.snapshot_until(30, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Dead && t.asleep)
    })?;
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(60, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Running && !t.asleep)
    })?;
    // Same resync shape as the reconnect helper: re-attach for fresh Blocks.
    // Leg A's resume rec is in the sync too (closed by the sleep's dangling
    // close) — the wake's proof is an OPEN block with the resume command.
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    c.await_blocks(id, 40, |recs| {
        recs.iter().any(|r| r.cmd == want_cmd && r.end_off.is_none())
    })?;
    ssh_cli_poll_state(20, |s| {
        s.terminals.iter().any(|t| {
            t.id == id
                && t.inner_cli.as_ref().is_some_and(|cli| {
                    cli.confidence == CliConfidence::Explicit
                        && cli.resume_token.as_deref() == Some(uuid_a.as_str())
                })
        })
    })?;
    anyhow::ensure!(
        !log_since(log_a2).contains("definitively ambiguous"),
        "sleep→wake with one recent session must never go ambiguous"
    );
    let store = ssh_cli_wait_store(cwd, 1, true, 40)?;
    anyhow::ensure!(
        store[0].1 > size_a2,
        "wake-resumed claude did not append to {uuid_a} ({} -> {})",
        size_a2,
        store[0].1
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    ran.push("resume+sleepwake");

    // ── B) /clear rotation ⇒ R-NEWEST resumes the post-clear id ──
    let log0 = daemon_log_len();
    let cwd = "/tmp/tcprobe-home/proj2";
    ssh_cli_wipe_store(cwd)?;
    run_wsl_sh("touch /tmp/tcprobe-rotate")?;
    let rotate_off = |e: anyhow::Error| {
        let _ = run_wsl_sh("rm -f /tmp/tcprobe-rotate; exit 0");
        e
    };
    let id = ssh_cli_setup(&mut c, &mut ctl, &mut rid, "__probe_sshcli_b__", &host, cwd)
        .map_err(rotate_off)?;
    ssh_cli_launch_bare(&mut c, id, cwd).map_err(rotate_off)?;
    let store = ssh_cli_wait_store(cwd, 2, true, 60).map_err(rotate_off)?;
    run_wsl_sh("rm -f /tmp/tcprobe-rotate; exit 0")?;
    let uuid_b = store[0].0.trim_end_matches(".jsonl").to_string(); // newest = post-"/clear"
    ssh_cli_kill_and_reconnect(&mut c, id)?;
    let want_cmd = format!("claude --resume {uuid_b}");
    c.await_blocks(id, 40, |recs| recs.iter().any(|r| r.cmd == want_cmd))?;
    anyhow::ensure!(
        log_since(log0).contains(&format!("remote claude session correlated -> {uuid_b}")),
        "R-NEWEST did not pick the rotated id {uuid_b}"
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    ran.push("r-newest");

    // ── C) staggered acceptance: both blocks open at shutdown ──
    let cwd = "/tmp/tcprobe-home/projshared";
    ssh_cli_wipe_store(cwd)?;
    let t1 = ssh_cli_setup(&mut c, &mut ctl, &mut rid, "__probe_sshcli_c1__", &host, cwd)?;
    ssh_cli_launch_bare(&mut c, t1, cwd)?;
    // First conversation goes QUIET before the second starts — the
    // "separated starts" precondition that lets the second terminal's diff
    // exclude the first's transcript.
    let store = ssh_cli_wait_store(cwd, 1, true, 40)?;
    let uuid_c1 = store[0].0.trim_end_matches(".jsonl").to_string();
    let t2 = ssh_cli_setup(&mut c, &mut ctl, &mut rid, "__probe_sshcli_c2__", &host, cwd)?;
    let sidecar2 = ssh_cli_launch_bare(&mut c, t2, cwd)?;
    // T2's basis must already contain T1's transcript (the diff's whole point).
    anyhow::ensure!(
        sidecar2["listings"][0][1]
            .as_array()
            .is_some_and(|entries| entries
                .iter()
                .any(|e| e[0].as_str().is_some_and(|n| n.contains(&uuid_c1)))),
        "T2's M0 snapshot should already list T1's transcript: {sidecar2}"
    );
    let store = ssh_cli_wait_store(cwd, 2, true, 40)?;
    let uuid_c2 = store[0].0.trim_end_matches(".jsonl").to_string(); // newest = T2's
    anyhow::ensure!(uuid_c2 != uuid_c1, "store order did not surface T2's transcript first");

    // Graceful daemon restart with BOTH claude blocks open (M2: no probe at
    // shutdown; the persisted sidecars + boot-restore correlate cover it).
    let restart_log0 = daemon_log_len();
    let old_info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let _ = old_info;
    c.send(&C2D::Shutdown)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if c.recv().is_err() {
            break;
        }
    }
    let lock = crate::state::data_dir().join("daemon.lock");
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    {
        crate::detached_command(std::env::current_exe()?)
            .arg("--daemon")
            .spawn()?;
    }
    let mut c2 = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match Conn::open() {
                Ok(conn) => break conn,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(250))
                }
                Err(e) => return Err(e),
            }
        }
    };
    // Boot restore brings both back; T2 correlates to ITS transcript, T1 is
    // honestly ambiguous (its block window contains both births and the
    // sibling gate holds R-NEWEST off) with inner_cli cleared.
    c2.snapshot_until(60, |s| {
        [t1, t2].iter().all(|id| {
            s.terminals
                .iter()
                .any(|t| t.id == *id && t.status == TermStatus::Running)
        })
    })?;
    ssh_cli_poll_state(30, |s| {
        let t2_explicit = s.terminals.iter().any(|t| {
            t.id == t2
                && t.inner_cli.as_ref().is_some_and(|cli| {
                    cli.confidence == CliConfidence::Explicit
                        && cli.resume_token.as_deref() == Some(uuid_c2.as_str())
                })
        });
        let t1_cleared = s
            .terminals
            .iter()
            .any(|t| t.id == t1 && t.inner_cli.is_none());
        t2_explicit && t1_cleared
    })?;
    let want_cmd = format!("claude --resume {uuid_c2}");
    c2.send(&C2D::Attach { id: t2, cols: 120, rows: 30 })?;
    c2.await_blocks(t2, 40, |recs| recs.iter().any(|r| r.cmd == want_cmd))?;
    let log = log_since(restart_log0);
    anyhow::ensure!(
        log.contains(&format!("remote claude session correlated -> {uuid_c2}")),
        "T2 did not correlate to its own transcript"
    );
    anyhow::ensure!(
        log.contains(&format!(
            "terminal {t1}: remote claude correlation definitively ambiguous (2 candidate(s))"
        )),
        "T1 should be definitively ambiguous with 2 candidates"
    );
    // T1's preface: the §6.4 candidates block, newest-first, paste-able.
    let text = strip_ansi(&String::from_utf8_lossy(&c2.replay(t1)?));
    anyhow::ensure!(
        text.contains(&format!("multiple claude sessions found in {cwd}")),
        "T1 preface missing the candidates header: {text:?}"
    );
    let p_new = text.find(&format!("claude --resume {uuid_c2}"));
    let p_old = text.find(&format!("claude --resume {uuid_c1}"));
    anyhow::ensure!(
        p_new.is_some() && p_old.is_some() && p_new < p_old,
        "T1 preface should list both candidates newest-first"
    );
    anyhow::ensure!(
        text.contains("(newest)"),
        "T1 preface missing the (newest) annotation"
    );
    ensure_no_new_panics(restart_log0)?;
    delete_terminal(&mut c2, t1);
    delete_terminal(&mut c2, t2);
    ran.push("staggered");

    // ── D) simultaneous same-dir variant: BOTH ambiguous, never guess ──
    // The sub-case-C restart rotated the daemon's master token — re-read it.
    let master = master_token()?;
    let cwd = "/tmp/tcprobe-home/projshared";
    ssh_cli_wipe_store(cwd)?;
    let mut ctl2 = Conn::open_ctl(&master, None)?;
    let d1 = ssh_cli_setup(&mut c2, &mut ctl2, &mut rid, "__probe_sshcli_d1__", &host, cwd)?;
    let d2 = ssh_cli_setup(&mut c2, &mut ctl2, &mut rid, "__probe_sshcli_d2__", &host, cwd)?;
    // TRUE simultaneity, made deterministic (wall-clock overlap is racy —
    // the losing timing degrades to the staggered case): the fake claude
    // slow-starts (delays its first store write 2s) so BOTH M0 snapshots
    // capture an EMPTY store ⇒ at restore each diff carries BOTH files ⇒
    // the sibling gate holds R-NEWEST off for BOTH ⇒ both Ambiguous.
    run_wsl_sh("touch /tmp/tcprobe-slowstart")?;
    let slow_off = |e: anyhow::Error| {
        let _ = run_wsl_sh("rm -f /tmp/tcprobe-slowstart; exit 0");
        e
    };
    c2.send(&C2D::Input { id: d1, bytes: b"claude\r".to_vec() })
        .map_err(slow_off)?;
    c2.send(&C2D::Input { id: d2, bytes: b"claude\r".to_vec() })
        .map_err(slow_off)?;
    // Both snapshots land during the 2s pre-write sleep (empty store)…
    ssh_cli_wait_sidecar(d1, 30).map_err(slow_off)?;
    ssh_cli_wait_sidecar(d2, 30).map_err(slow_off)?;
    run_wsl_sh("rm -f /tmp/tcprobe-slowstart; exit 0")?;
    // …then both files are written and grow.
    let store = ssh_cli_wait_store(cwd, 2, true, 60)?;
    let (du_new, du_old) = (
        store[0].0.trim_end_matches(".jsonl").to_string(),
        store[1].0.trim_end_matches(".jsonl").to_string(),
    );
    let restart_log0 = daemon_log_len();
    c2.send(&C2D::Shutdown)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if c2.recv().is_err() {
            break;
        }
    }
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    {
        crate::detached_command(std::env::current_exe()?)
            .arg("--daemon")
            .spawn()?;
    }
    let mut c3 = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match Conn::open() {
                Ok(conn) => break conn,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(250))
                }
                Err(e) => return Err(e),
            }
        }
    };
    c3.snapshot_until(60, |s| {
        [d1, d2].iter().all(|id| {
            s.terminals
                .iter()
                .any(|t| t.id == *id && t.status == TermStatus::Running)
        })
    })?;
    ssh_cli_poll_state(30, |s| {
        [d1, d2].iter().all(|id| {
            s.terminals
                .iter()
                .any(|t| t.id == *id && t.inner_cli.is_none())
        })
    })?;
    for id in [d1, d2] {
        let text = strip_ansi(&String::from_utf8_lossy(&c3.replay(id)?));
        anyhow::ensure!(
            text.contains(&format!("multiple claude sessions found in {cwd}"))
                && text.contains(&format!("claude --resume {du_new}"))
                && text.contains(&format!("claude --resume {du_old}")),
            "terminal {id} preface should list BOTH candidates: {text:?}"
        );
    }
    let log = log_since(restart_log0);
    anyhow::ensure!(
        log.matches("definitively ambiguous (2 candidate(s))").count() >= 2,
        "both simultaneous terminals should be definitively ambiguous"
    );
    ensure_no_new_panics(restart_log0)?;
    delete_terminal(&mut c3, d1);
    delete_terminal(&mut c3, d2);
    let _ = run_wsl_sh("pkill -f 'sleep 86399'; exit 0");
    ran.push("simultaneous");

    print!("[{}] ", ran.join("+"));
    Ok(())
}

/// §5.2 no-snapshot fallback (`ssh_cli_resume_fallback`): with the M0
/// sidecar DELETED, exactly-one store entry in the cwd-scoped store still
/// correlates (claude only); a second entry ⇒ Ambiguous with candidates,
/// inner_cli cleared, and NO probe on the following restore (DO-NOT 9 — no
/// retry storms after a definitive verdict).
fn case_ssh_cli_resume_fallback() -> anyhow::Result<()> {
    let host = ssh_cli_env()?;
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4800u64;

    // Part 1: exactly-one fires.
    let cwd = "/tmp/tcprobe-home/projf";
    ssh_cli_wipe_store(cwd)?;
    let id = ssh_cli_setup(&mut c, &mut ctl, &mut rid, "__probe_sshcli_f1__", &host, cwd)?;
    ssh_cli_launch_bare(&mut c, id, cwd)?;
    let store = ssh_cli_wait_store(cwd, 1, true, 40)?;
    let uuid_a = store[0].0.trim_end_matches(".jsonl").to_string();
    std::fs::remove_file(crate::state::data_probes_dir().join(format!("{id}.json")))?;
    ssh_cli_kill_and_reconnect(&mut c, id)?;
    let want_cmd = format!("claude --resume {uuid_a}");
    c.await_blocks(id, 40, |recs| recs.iter().any(|r| r.cmd == want_cmd))?;
    anyhow::ensure!(
        log_since(log0).contains(&format!("remote claude session correlated -> {uuid_a}")),
        "fallback exactly-one did not correlate"
    );
    delete_terminal(&mut c, id);

    // Part 2: a second (old) entry ⇒ definitive Ambiguous, cleared, no retry.
    let cwd = "/tmp/tcprobe-home/projg";
    ssh_cli_wipe_store(cwd)?;
    let id = ssh_cli_setup(&mut c, &mut ctl, &mut rid, "__probe_sshcli_f2__", &host, cwd)?;
    ssh_cli_launch_bare(&mut c, id, cwd)?;
    let store = ssh_cli_wait_store(cwd, 1, true, 40)?;
    let uuid_live = store[0].0.trim_end_matches(".jsonl").to_string();
    let extra = Uuid::new_v4();
    run_wsl_sh(&format!(
        "echo extra > \"$HOME/{}/{extra}.jsonl\"",
        ssh_cli_store_dir(cwd)
    ))?;
    std::fs::remove_file(crate::state::data_probes_dir().join(format!("{id}.json")))?;
    ssh_cli_kill_and_reconnect(&mut c, id)?;
    ssh_cli_poll_state(20, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.inner_cli.is_none())
    })?;
    let text = strip_ansi(&String::from_utf8_lossy(&c.replay(id)?));
    anyhow::ensure!(
        text.contains(&format!("multiple claude sessions found in {cwd}"))
            && text.contains(&format!("claude --resume {uuid_live}"))
            && text.contains(&format!("claude --resume {extra}")),
        "fallback-ambiguous preface should list both candidates: {text:?}"
    );
    // No retry storm: with inner_cli cleared, the next death/reconnect must
    // not probe at all (the two-phase reconnect wait proves a full
    // death→launch cycle actually happened between the log marks).
    let mark = daemon_log_len();
    ssh_cli_kill_and_reconnect(&mut c, id)?;
    anyhow::ensure!(
        !log_since(mark).contains(&format!("[probe] {id}")),
        "a definitive Ambiguous must never re-probe on the next restore"
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// §4.6 password-auth cache (`ssh_cli_authdead`): the probe transport is
/// flipped to an auth-refusing stub (flag file consumed by the staged
/// wrapper), so M0 fails fast BatchMode-style ⇒ probes skip for the
/// terminal; the reconnect respawn's hooks CLEAR the cache (non-interactive
/// auth proven); with the stub off, the next restore correlates normally.
fn case_ssh_cli_authdead() -> anyhow::Result<()> {
    let host = ssh_cli_env()?;
    let master = master_token()?;
    let log0 = daemon_log_len();
    let cwd = "/tmp/tcprobe-home/projad";
    ssh_cli_wipe_store(cwd)?;
    run_wsl_sh("touch /tmp/tcprobe-authdead")?;
    let stub_off = |e: anyhow::Error| {
        let _ = run_wsl_sh("rm -f /tmp/tcprobe-authdead; exit 0");
        e
    };
    let body = (|| -> anyhow::Result<()> {
        let mut c = Conn::open()?;
        let _ = c.first_snapshot()?;
        let mut ctl = Conn::open_ctl(&master, None)?;
        let mut rid = 4900u64;
        let id = ssh_cli_setup(&mut c, &mut ctl, &mut rid, "__probe_sshcli_ad__", &host, cwd)?;
        c.send(&C2D::Input { id, bytes: b"claude\r".to_vec() })?;
        // M0 hits the auth wall: cache set, NO sidecar written.
        let deadline = Instant::now() + Duration::from_secs(30);
        while !log_since(log0).contains("M0 auth requires interaction") {
            anyhow::ensure!(Instant::now() < deadline, "M0 never hit the auth-dead path");
            std::thread::sleep(Duration::from_millis(300));
        }
        anyhow::ensure!(
            ssh_cli_sidecar(id).is_none(),
            "auth-dead M0 must not write a sidecar"
        );
        // Death → reconnect: the correlate leg is SKIPPED (cache), the shell
        // restores, inner_cli is KEPT (only transport certainty clears it)…
        ssh_cli_kill_and_reconnect(&mut c, id)?;
        let log = log_since(log0);
        anyhow::ensure!(
            log.contains(&format!("[probe] {id}: skipped (auth-dead cache)")),
            "reconnect launch should skip the probe while auth-dead"
        );
        ssh_cli_poll_state(20, |s| {
            s.terminals.iter().any(|t| {
                t.id == id
                    && t.inner_cli
                        .as_ref()
                        .is_some_and(|cli| cli.confidence == CliConfidence::Ambiguous)
            })
        })?;
        // …and the respawn's own hooks prove non-interactive auth ⇒ cleared.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !log_since(log0).contains(&format!("[probe] {id}: auth-dead cleared")) {
            anyhow::ensure!(
                Instant::now() < deadline,
                "hooks_live respawn never cleared the auth-dead cache"
            );
            std::thread::sleep(Duration::from_millis(300));
        }
        // Stub off ⇒ the next death correlates via the §5.2 fallback (no
        // sidecar ever existed) and resumes.
        run_wsl_sh("rm -f /tmp/tcprobe-authdead; exit 0")?;
        let store = ssh_cli_wait_store(cwd, 1, true, 40)?;
        let uuid_a = store[0].0.trim_end_matches(".jsonl").to_string();
        ssh_cli_kill_and_reconnect(&mut c, id)?;
        let want_cmd = format!("claude --resume {uuid_a}");
        c.await_blocks(id, 40, |recs| recs.iter().any(|r| r.cmd == want_cmd))?;
        ensure_no_new_panics(log0)?;
        delete_terminal(&mut c, id);
        Ok(())
    })();
    body.map_err(stub_off)
}

/// Bug 2 (stale input-lane cwd): a `cd` must reach the Snapshot's live_cwd
/// by the NEXT PROMPT RENDER — the token-checked pre hook folds it and
/// broadcasts one coalesced Snapshot (no other traffic may be needed to
/// carry it). PEB tracking can't produce this for pwsh (pwsh never updates
/// its process cwd on Set-Location), so a passing case proves the hook fold.
fn case_cwd_broadcast() -> anyhow::Result<()> {
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_cwd__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4600u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 60)?;

    // ENV-LINEAGE SCRUB (Bug 1 root cause): a spawned terminal must not
    // carry Claude-Code session markers, whatever spawned the daemon (a
    // marker makes any claude inside treat itself as a child session and
    // skip transcript persistence ⇒ unresumable). This probe process runs
    // inside agent sessions routinely, so the daemon under test usually
    // HAS the markers — the assertion is that the terminal does NOT.
    let body = ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "\"TC_ENV_SCRUB=[$env:CLAUDECODE][$env:CLAUDE_CODE_CHILD_SESSION][$env:CLAUDE_CODE_ENTRYPOINT]\"",
        Some(RunWait {
            timeout_ms: 30_000,
            tail_bytes: 4096,
        }),
        60,
    )?;
    match &body {
        CtlBody::RunDone { output, .. } => anyhow::ensure!(
            output.contains("TC_ENV_SCRUB=[][][]"),
            "claude session env markers leaked into the terminal: {output:?}"
        ),
        other => anyhow::bail!("Run(env scrub check) returned {other:?}"),
    }

    let target = std::env::temp_dir().join("tc_probe_cwd");
    std::fs::create_dir_all(&target)?;
    // Raw keystrokes, not ctl Run: the ONLY Snapshot-bearing event on this
    // path is the pre-hook cwd fold itself.
    c.send(&C2D::Input {
        id,
        bytes: format!("cd '{}'\r", target.display()).into_bytes(),
    })?;
    let want = target.to_string_lossy().to_lowercase();
    c.snapshot_until(10, |s| {
        s.terminals.iter().any(|t| {
            t.id == id
                && t.live_cwd
                    .as_ref()
                    .is_some_and(|p| p.to_string_lossy().to_lowercase() == want)
        })
    })?;
    delete_terminal(&mut c, id);
    let _ = std::fs::remove_dir(&target);
    Ok(())
}

/// Create a Cmd probe terminal (P6b first-class shape: TermKind::Shell +
/// cmd.exe, no args — launch() writes the PROMPT-env bootstrap and spawn()
/// injects it) and wait until Running.
fn create_cmd_terminal(c: &mut Conn, name: &str, cwd: &str) -> anyhow::Result<Uuid> {
    c.send(&C2D::CreateTerminal {
        spec: NewTerminal {
            name: name.into(),
            folder: None,
            kind: TermKind::Shell,
            program: "cmd.exe".into(),
            args: Vec::new(),
            cwd: cwd.into(),
            already_launched: false,
            shell_cfg: None,
        },
    })?;
    let state = c.snapshot_until(10, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == name && t.status == TermStatus::Running)
    })?;
    Ok(state.terminals.iter().find(|t| t.name == name).unwrap().id)
}

/// Ground-truth block records via the controller (poll — raw-typed commands
/// produce no Blocks frames to await).
fn ctl_read_blocks(ctl: &mut Conn, rid: &mut u64, id: Uuid) -> anyhow::Result<Vec<BlockRec>> {
    *rid += 1;
    match ctl.ctl(*rid, CtlRequest::ReadBlocks { id, last: 200 }, 10)? {
        CtlBody::Blocks { recs } => Ok(recs),
        other => anyhow::bail!("ReadBlocks returned {other:?}"),
    }
}

/// P6b P3 `cmd_hooks`: a Cmd terminal comes up first-class — PROMPT-env
/// hooks live (token-checked pre + 9;9 + 133;B, and NO exec, ever), the
/// SubmitCommand ledger records write:true round-trips (synthetic block
/// closed by the next pre; exit None — honest; duration + cwd real) and
/// write:false observations (journal head unmoved), multi-line is refused
/// with an Error frame, and the D14 run gate refuses while `ping -t` runs.
fn case_cmd_hooks() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_cmd_terminal(&mut c, "__probe_cmd_hooks__", "C:\\")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4400u64;
    // Hooks live: the first token-checked pre (rendered by the PROMPT env)
    // resolves Wait{Prompt} — proves env delivery, token, and grammar.
    await_hooked_prompt(&mut ctl, &mut rid, id, 30)?;

    // 1. SubmitCommand{write:true}: daemon writes the bytes AND opens a
    //    synthetic block; the NEXT pre closes it. The `ping -n 1` tail keeps
    //    the echo's output frame ahead of the prompt's OSC passthrough (the
    //    P2 ConPTY reorder — cmd's PROMPT cannot carry a drain sleep like
    //    the bash hook's, and its D* 133;A close anchor rides the same OSC
    //    burst as the pre, so a bare `echo`'s tail bytes can still clip
    //    past end_off; records stay correct, Copy-output is best-effort).
    c.send(&C2D::SubmitCommand {
        id,
        cmd: "echo CMD_OK_1& ping -n 1 127.0.0.1>nul".into(),
        write: true,
    })?;
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd.contains("CMD_OK_1") && r.end_off.is_some())
    })?;
    let rec = recs.iter().find(|r| r.cmd.contains("CMD_OK_1")).unwrap();
    anyhow::ensure!(
        rec.exit.is_none(),
        "cmd exit codes are permanently unavailable (D7), got {:?}",
        rec.exit
    );
    anyhow::ensure!(
        rec.ended_ms.is_some() && rec.ended_ms >= Some(rec.started_ms),
        "duration must be real: {:?}..{:?}",
        rec.started_ms,
        rec.ended_ms
    );
    // cwd rides the adjacent OSC 9;9 ($P) — the static pre payload is empty.
    let cwd = rec.cwd.as_ref().map(|p| p.to_string_lossy().into_owned());
    anyhow::ensure!(
        cwd.as_deref() == Some("C:\\"),
        "block cwd should be the 9;9-reported C:\\, got {cwd:?}"
    );
    let start_off = rec.start_off;
    c.send(&C2D::BlockText { id, start_off })?;
    let (text, _) = c.await_block_text(id, start_off, 15)?;
    anyhow::ensure!(
        text.contains("CMD_OK_1"),
        "block output missing marker: {text:?}"
    );

    // 2. NO exec hook, ever: a command typed RAW (no GUI observer here)
    //    leaves zero records — cmd cannot announce executions shell-side.
    c.send(&C2D::Input {
        id,
        bytes: b"echo CMD_RAW_2\r".to_vec(),
    })?;
    std::thread::sleep(Duration::from_millis(1500));
    let all = ctl_read_blocks(&mut ctl, &mut rid, id)?;
    anyhow::ensure!(
        all.iter().all(|r| !r.cmd.contains("CMD_RAW_2")),
        "a raw-typed cmd command must leave no record (no exec hook): {:?}",
        all.iter().map(|r| &r.cmd).collect::<Vec<_>>()
    );

    // 3. SubmitCommand{write:false}: records WITHOUT a PTY write — the
    //    journal head must not move (quiesce first: the raw echo above needs
    //    its prompt render to flush).
    std::thread::sleep(Duration::from_millis(700));
    let jpath = crate::state::journals_dir().join(format!("{id}.log"));
    let len0 = std::fs::metadata(&jpath)?.len();
    c.send(&C2D::SubmitCommand {
        id,
        cmd: "echo CMD_OBS_3".into(),
        write: false,
    })?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let all = ctl_read_blocks(&mut ctl, &mut rid, id)?;
        if let Some(r) = all.iter().find(|r| r.cmd == "echo CMD_OBS_3") {
            anyhow::ensure!(r.end_off.is_none(), "nothing ran yet — the record stays open");
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "write:false never produced a record"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let len1 = std::fs::metadata(&jpath)?.len();
    anyhow::ensure!(
        len1 == len0,
        "write:false must not move the journal head ({len0} -> {len1})"
    );
    // A bare Enter renders a fresh prompt; its pre closes the observed rec.
    c.send(&C2D::Input { id, bytes: b"\r".to_vec() })?;
    let _ = c.await_blocks(id, 15, |recs| {
        recs.iter()
            .any(|r| r.cmd == "echo CMD_OBS_3" && r.end_off.is_some())
    })?;

    // 4. Multi-line refused with an Error frame (Q2: no ledger queue in v1).
    c.send(&C2D::SubmitCommand {
        id,
        cmd: "echo A\necho B".into(),
        write: true,
    })?;
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            anyhow::ensure!(Instant::now() < deadline, "no refusal Error frame");
            if let Ok(D2C::Error { message }) = c.recv() {
                anyhow::ensure!(
                    message.contains("one line at a time"),
                    "unexpected error text: {message}"
                );
                break;
            }
        }
    }

    // 5. D14 run gate: while `ping -t` runs (typed raw — no open block
    //    exists to trip the ordinary busy gate), the cursor sits off the
    //    latched prompt-end column and output keeps flowing — Run refuses.
    c.send(&C2D::Input {
        id,
        bytes: b"ping -t 127.0.0.1\r".to_vec(),
    })?;
    std::thread::sleep(Duration::from_millis(1500));
    rid += 1;
    let body = ctl.ctl(
        rid,
        CtlRequest::Run {
            id,
            cmd: "echo NOPE".into(),
            force: false,
            force_self: false,
            wait: None,
        },
        10,
    )?;
    anyhow::ensure!(
        err_code(&body) == Some("busy"),
        "run gate must refuse while ping -t runs (D14), got {body:?}"
    );
    rid += 1;
    let _ = ctl.ctl(
        rid,
        CtlRequest::SendChord {
            id,
            chord: CtlChord::CtrlC,
            force_self: false,
        },
        10,
    )?;

    // 6. Back at an idle prompt, `tc run` semantics work end-to-end:
    //    RunStarted/RunDone through the synthetic ledger, exit None.
    {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            rid += 1;
            let body = ctl.ctl(
                rid,
                CtlRequest::Run {
                    id,
                    cmd: "echo CMD_RUN_4& ping -n 1 127.0.0.1>nul".into(),
                    force: false,
                    force_self: false,
                    wait: Some(RunWait {
                        timeout_ms: 20_000,
                        tail_bytes: 4096,
                    }),
                },
                30,
            )?;
            match &body {
                CtlBody::RunDone { exit, output, .. } => {
                    anyhow::ensure!(exit.is_none(), "cmd RunDone.exit must be None, got {exit:?}");
                    anyhow::ensure!(
                        output.contains("CMD_RUN_4"),
                        "RunDone output missing marker: {output:?}"
                    );
                    break;
                }
                CtlBody::Err { code, .. } if code == "busy" => {
                    anyhow::ensure!(
                        Instant::now() < deadline,
                        "run gate never re-opened after the interrupt"
                    );
                    std::thread::sleep(Duration::from_millis(500));
                }
                other => anyhow::bail!("Run(wait) on cmd returned {other:?}"),
            }
        }
    }

    // 7. Cold-attach PromptState: an idle hooked cmd prompt certifies
    //    at_prompt AND clean (clean carries the D14 quiet evidence for cmd).
    std::thread::sleep(Duration::from_millis(700));
    let (at_prompt, clean) = attach_prompt_state(id, 100, 28)?;
    anyhow::ensure!(at_prompt, "idle hooked cmd prompt must certify at_prompt");
    anyhow::ensure!(clean, "untouched cmd prompt must certify clean");

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// P6b P8 `cmd_restore`: kill + restore a Cmd terminal after a `cd` — the
/// 9;9-tracked live_cwd drives the respawn cwd, the PROMPT env is
/// re-injected (hooks live again in the new epoch), and the blocks sidecar
/// carries the old records across the epoch bump.
fn case_cmd_restore() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_cmd_terminal(&mut c, "__probe_cmd_restore__", "C:\\")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4500u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 30)?;

    // cd + a marker block in the first epoch.
    c.send(&C2D::SubmitCommand {
        id,
        cmd: "cd \\Windows".into(),
        write: true,
    })?;
    let recs = c.await_blocks(id, 20, |recs| {
        recs.iter()
            .any(|r| r.cmd == "cd \\Windows" && r.end_off.is_some())
    })?;
    let old_epoch = recs.iter().map(|r| r.epoch).max().unwrap_or(0);
    anyhow::ensure!(old_epoch >= 1, "hooked spawn must have a real epoch");
    // The post-cd prompt's 9;9 lands in live_cwd via the tracker fold.
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let live: Option<String> = std::fs::read(state_path())
                .ok()
                .and_then(|b| serde_json::from_slice::<SharedState>(&b).ok())
                .and_then(|s| s.terminal(id).and_then(|t| t.live_cwd.clone()))
                .map(|p| p.to_string_lossy().into_owned());
            if live.as_deref() == Some("C:\\Windows") {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "live_cwd never became C:\\Windows (got {live:?})"
            );
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    // Kill + restore (the GUI's Restart path).
    c.send(&C2D::KillTerminal { id })?;
    c.snapshot_until(10, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead)
    })?;
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(15, |s| {
        s.terminal(id).is_some_and(|t| t.status == TermStatus::Running)
    })?;

    // PROMPT env re-injected: the NEW epoch's hooks go live (Wait{Prompt}
    // refuses with hooks_unverified until the fresh token-checked pre).
    await_hooked_prompt(&mut ctl, &mut rid, id, 30)?;

    // Respawn cwd: cmd's bare `cd` prints the current directory.
    let body = {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            rid += 1;
            let b = ctl.ctl(
                rid,
                CtlRequest::Run {
                    id,
                    cmd: "cd& ping -n 1 127.0.0.1>nul".into(),
                    force: false,
                    force_self: false,
                    wait: Some(RunWait {
                        timeout_ms: 20_000,
                        tail_bytes: 4096,
                    }),
                },
                30,
            )?;
            match &b {
                CtlBody::Err { code, .. } if code == "busy" || code == "hooks_unverified" => {
                    anyhow::ensure!(Instant::now() < deadline, "restored cmd never idle");
                    std::thread::sleep(Duration::from_millis(500));
                }
                _ => break b,
            }
        }
    };
    match &body {
        CtlBody::RunDone { output, exit, .. } => {
            anyhow::ensure!(exit.is_none(), "cmd RunDone.exit must be None");
            anyhow::ensure!(
                output
                    .lines()
                    .any(|l| l.trim().eq_ignore_ascii_case("C:\\Windows")),
                "restored cmd not in C:\\Windows: {output:?}"
            );
        }
        other => anyhow::bail!("Run(cd) returned {other:?}"),
    }

    // Sidecar continuity: epoch bumped, old-epoch records intact.
    let all = ctl_read_blocks(&mut ctl, &mut rid, id)?;
    let new_epoch = all.iter().map(|r| r.epoch).max().unwrap_or(0);
    anyhow::ensure!(
        new_epoch > old_epoch,
        "restore must bump the epoch ({old_epoch} -> {new_epoch})"
    );
    anyhow::ensure!(
        all.iter()
            .any(|r| r.epoch == old_epoch && r.cmd == "cd \\Windows"),
        "old-epoch records must survive the restore: {:?}",
        all.iter().map(|r| (r.epoch, &r.cmd)).collect::<Vec<_>>()
    );

    // Scrollback continuity: the restore seam machinery is family-agnostic —
    // no visible seam text leaks, and the per-real-spawn Windows banner shows
    // exactly ONCE (each spawn honestly prints one; the seam banner dedupe +
    // preface opening splice collapse prior lifetimes' identical copies —
    // the "~15 stacked banners across restarts" field bug).
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let text = strip_ansi(&String::from_utf8_lossy(&c2.replay(id)?));
    anyhow::ensure!(!text.contains("tc:seam"), "restore seam leaked visible text");
    let banners = text
        .lines()
        .filter(|l| l.trim_start().starts_with("Microsoft Windows [Version"))
        .count();
    anyhow::ensure!(
        banners == 1,
        "expected exactly one cmd banner after the restore, found {banners}"
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

// ───────────────────────────── SLEEP probes ─────────────────────────────

/// `create_probe_terminal` with a folder assignment (folder-sleep cases).
fn create_probe_terminal_in(
    c: &mut Conn,
    name: &str,
    folder: Option<Uuid>,
) -> anyhow::Result<Uuid> {
    c.send(&C2D::CreateTerminal {
        spec: NewTerminal {
            name: name.into(),
            folder,
            kind: TermKind::Shell,
            program: "powershell.exe".into(),
            args: vec!["-NoLogo".into()],
            cwd: "C:\\".into(),
            already_launched: false,
            shell_cfg: None,
        },
    })?;
    let state = c.snapshot_until(10, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == name && t.status == TermStatus::Running)
    })?;
    Ok(state.terminals.iter().find(|t| t.name == name).unwrap().id)
}

/// The root shell pid of a probe terminal, found by its PEB command line —
/// the spawn dot-sources `bootstrap\<id>.ps1`, so the terminal id is in the
/// cmdline. Retries through the spawn window.
fn find_shell_pid(id: Uuid, secs: u64) -> anyhow::Result<u32> {
    let needle = id.to_string();
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        for (pid, _, exe) in crate::daemon::procinfo::snapshot_processes() {
            if !exe.eq_ignore_ascii_case("powershell.exe") {
                continue;
            }
            let hit = crate::daemon::procinfo::read_process_cmdline(pid)
                .is_some_and(|args| args.iter().any(|a| a.contains(&needle)));
            if hit {
                return Ok(pid);
            }
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "no powershell.exe cmdline mentions terminal {id} within {secs}s"
        );
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// conhost.exe children of the daemon process (ConPTY parents its conhost to
/// the pseudoconsole creator).
fn conhost_children(daemon_pid: u32) -> Vec<u32> {
    crate::daemon::procinfo::snapshot_processes()
        .into_iter()
        .filter(|(_, ppid, exe)| *ppid == daemon_pid && exe.eq_ignore_ascii_case("conhost.exe"))
        .map(|(pid, _, _)| pid)
        .collect()
}

/// The presented `status` string of one terminal from a controller Listing.
fn listing_status(ctl: &mut Conn, rid: &mut u64, id: Uuid) -> anyhow::Result<String> {
    *rid += 1;
    match ctl.ctl(*rid, CtlRequest::List, 10)? {
        CtlBody::Listing { terminals, .. } => terminals
            .into_iter()
            .find(|t| t.id == id)
            .map(|t| t.status)
            .ok_or_else(|| anyhow::anyhow!("terminal {id} missing from Listing")),
        other => anyhow::bail!("List returned {other:?}"),
    }
}

fn await_listing_status(
    ctl: &mut Conn,
    rid: &mut u64,
    id: Uuid,
    want: &str,
    secs: u64,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let got = listing_status(ctl, rid, id)?;
        if got == want {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "terminal {id} never reached status {want:?} (last {got:?}) within {secs}s"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// P-S1 `sleep_roundtrip` — the acceptance case: idle hooked shell sleeps
/// gate-free; the whole process tree is GONE (Toolhelp — the RAM-reclaim
/// proxy; RSS bands stay out of probes by design); journal + blocks sidecar
/// are byte-identical at rest; state.json persists the flag; a daemon
/// restart honors the boot skip (asleep stays asleep while an auto_restore
/// sibling respawns — both polarities); Ctl Wake restores a hooked prompt
/// with the pre-sleep block history intact and ReplayAnchors re-minting the
/// pre-sleep command's row hint on a fresh attach.
fn case_sleep_roundtrip() -> anyhow::Result<()> {
    ensure_isolated_daemon("sleep_roundtrip")?;
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut legacy = Conn::open()?;
    let _ = legacy.first_snapshot()?;
    let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    // Diff the daemon's conhost children around the TARGET terminal's spawn
    // alone (the sibling is created after the second snapshot) so the
    // session's conhost is attributable.
    let conhosts_before = conhost_children(info.pid);
    let id = create_probe_terminal(&mut legacy, "__probe_sleep_rt__")?;
    let session_conhosts: Vec<u32> = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let fresh: Vec<u32> = conhost_children(info.pid)
                .into_iter()
                .filter(|p| !conhosts_before.contains(p))
                .collect();
            if !fresh.is_empty() || Instant::now() >= deadline {
                break fresh;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let sib = create_probe_terminal(&mut legacy, "__probe_sleep_sib__")?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 6000u64;

    // One real block so wake can prove history survived.
    match ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "cmd /c echo SLEEP_MARK_1",
        Some(RunWait {
            timeout_ms: 15_000,
            tail_bytes: 4096,
        }),
        30,
    )? {
        CtlBody::RunDone { exit, output, .. } => {
            anyhow::ensure!(exit == Some(0), "pre-sleep run exit {exit:?}");
            anyhow::ensure!(output.contains("SLEEP_MARK_1"), "output {output:?}");
        }
        other => anyhow::bail!("pre-sleep Run returned {other:?}"),
    }
    let shell_pid = find_shell_pid(id, 10)?;

    // S7: idle = output-quiet ≥3s; wait it out so the no-force sleep is the
    // friction-free headline path.
    std::thread::sleep(Duration::from_millis(3200));
    let jpath = crate::state::journals_dir().join(format!("{id}.log"));
    let spath = crate::state::journals_dir().join(format!("{id}.blocks.json"));
    let jbytes = std::fs::read(&jpath)?;
    let sbytes = std::fs::read(&spath)?;

    rid += 1;
    match ctl.ctl(
        rid,
        CtlRequest::Sleep {
            id,
            force: false,
            force_self: false,
        },
        20,
    )? {
        CtlBody::Done => {}
        other => anyhow::bail!("idle Sleep refused: {other:?}"),
    }
    await_listing_status(&mut ctl, &mut rid, id, "asleep", 10)?;

    // Process absence — the deterministic reclaim proxy: the root shell,
    // anything whose cmdline mentions the terminal id, and the session's
    // conhost(s) are all gone.
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let table = crate::daemon::procinfo::snapshot_processes();
            let shell_alive = table.iter().any(|(p, ..)| *p == shell_pid);
            let conhost_alive = table
                .iter()
                .any(|(p, ..)| session_conhosts.contains(p));
            if !shell_alive && !conhost_alive {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "process tree survived sleep (shell={shell_alive} conhost={conhost_alive})"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
        let needle = id.to_string();
        let lingering = crate::daemon::procinfo::snapshot_processes()
            .iter()
            .filter(|(_, _, exe)| {
                exe.eq_ignore_ascii_case("powershell.exe")
                    || exe.eq_ignore_ascii_case("cmd.exe")
            })
            .any(|(pid, ..)| {
                crate::daemon::procinfo::read_process_cmdline(*pid)
                    .is_some_and(|args| args.iter().any(|a| a.contains(&needle)))
            });
        anyhow::ensure!(!lingering, "a process still references the slept terminal");
    }

    // Persistence identity (inv. 1): the pre-sleep journal is a byte-exact
    // PREFIX of the post-sleep journal, and the only appended bytes are
    // conhost's ConPTY-teardown mode resets (observed: ?9001l + ?1004l) —
    // escape sequences with ZERO visible text (the reader journals them
    // because mirror purity forbids dropping real conhost output; a daemon
    // shutdown simply exits before reading them). The sidecar is
    // byte-identical outright.
    {
        let jafter = std::fs::read(&jpath)?;
        anyhow::ensure!(
            jafter.len() >= jbytes.len() && jafter[..jbytes.len()] == jbytes[..],
            "pre-sleep journal is not a prefix of the post-sleep journal"
        );
        let suffix = &jafter[jbytes.len()..];
        anyhow::ensure!(
            suffix.len() <= 64,
            "sleep appended {} bytes to the journal (teardown resets are ~16)",
            suffix.len()
        );
        let mut stripped = Vec::new();
        let mut stripper = crate::strip::AnsiStripper::default();
        stripper.feed_bytes(suffix, &mut stripped);
        let text = String::from_utf8_lossy(&stripped);
        anyhow::ensure!(
            text.trim().is_empty(),
            "sleep appended VISIBLE journal content: {text:?}"
        );
    }
    anyhow::ensure!(
        std::fs::read(&spath)? == sbytes,
        "blocks sidecar changed across sleep"
    );
    // state.json carries the flag (what a reboot restores from).
    {
        let sj: serde_json::Value = serde_json::from_slice(&std::fs::read(state_path())?)?;
        let flag = sj["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["id"] == id.to_string())
            .and_then(|t| t["asleep"].as_bool());
        anyhow::ensure!(flag == Some(true), "state.json asleep flag: {flag:?}");
    }

    // Boot skip, both polarities: restart the daemon; the sibling
    // auto-restores, the asleep terminal stays down.
    let old_pid = info.pid;
    legacy.send(&C2D::Shutdown)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if legacy.recv().is_err() {
            break;
        }
    }
    let lock = crate::state::data_dir().join("daemon.lock");
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    {
        crate::detached_command(std::env::current_exe()?)
            .arg("--daemon")
            .spawn()?;
    }
    let mut c2 = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            anyhow::ensure!(Instant::now() < deadline, "restarted daemon never came up");
            std::thread::sleep(Duration::from_millis(200));
            let fresh = std::fs::read(daemon_info_path())
                .ok()
                .and_then(|b| serde_json::from_slice::<DaemonInfo>(&b).ok())
                .is_some_and(|i| i.pid != old_pid);
            if !fresh {
                continue;
            }
            if let Ok(conn) = Conn::open() {
                break conn;
            }
        }
    };
    c2.snapshot_until(30, |s| {
        s.terminal(sib).is_some_and(|t| t.status == TermStatus::Running)
    })?;
    // Give the restore lanes a beat, then pin both polarities.
    std::thread::sleep(Duration::from_millis(1000));
    let st = c2.snapshot_until(5, |_| true).or_else(|_| {
        // No fresh broadcast pending — ask via a state-mutating no-op-free
        // path: reconnect for a Hello snapshot.
        Conn::open().and_then(|mut c| c.first_snapshot())
    })?;
    let t = st
        .terminal(id)
        .ok_or_else(|| anyhow::anyhow!("asleep terminal vanished across restart"))?;
    anyhow::ensure!(
        t.status == TermStatus::Dead && t.asleep,
        "boot restore did not skip the asleep terminal (status {:?}, asleep {})",
        t.status,
        t.asleep
    );
    {
        let needle = id.to_string();
        let respawned = crate::daemon::procinfo::snapshot_processes()
            .iter()
            .filter(|(_, _, exe)| exe.eq_ignore_ascii_case("powershell.exe"))
            .any(|(pid, ..)| {
                crate::daemon::procinfo::read_process_cmdline(*pid)
                    .is_some_and(|args| args.iter().any(|a| a.contains(&needle)))
            });
        anyhow::ensure!(!respawned, "boot restore respawned the asleep terminal");
    }

    // Wake: launch()-verbatim — hooked prompt back, history intact, anchors
    // re-mint. (Spec asks ≤5s to prompt; asserted at ≤10s here because the
    // suite runs on a live user machine — the measured value prints.)
    let master2 = master_token()?;
    let mut ctl2 = Conn::open_ctl(&master2, None)?;
    let mut rid2 = 6050u64;
    let wake_t0 = Instant::now();
    rid2 += 1;
    match ctl2.ctl(rid2, CtlRequest::Wake { id }, 20)? {
        CtlBody::Done => {}
        other => anyhow::bail!("Wake returned {other:?}"),
    }
    await_hooked_prompt(&mut ctl2, &mut rid2, id, 15)?;
    let wake_ms = wake_t0.elapsed().as_millis();
    println!("(wake→hooked-prompt {wake_ms}ms) ");
    anyhow::ensure!(wake_ms <= 10_000, "wake to prompt took {wake_ms}ms");
    let recs = ctl_read_blocks(&mut ctl2, &mut rid2, id)?;
    let pre_rec = recs
        .iter()
        .find(|r| r.cmd.contains("SLEEP_MARK_1"))
        .ok_or_else(|| anyhow::anyhow!("pre-sleep block lost across sleep/wake"))?;
    let pre_off = pre_rec.start_off;
    await_listing_status(&mut ctl2, &mut rid2, id, "running", 10)?;
    // Fresh attach: Replay→StreamPos→Blocks→…→ReplayAnchors with a hint for
    // the pre-sleep command (covers re-mint — history-parity machinery).
    std::thread::sleep(Duration::from_millis(600));
    let vb = attach_view(id, 120, 30, 20)?;
    anyhow::ensure!(
        vb.recs.iter().any(|r| r.start_off == pre_off),
        "attach Blocks full-sync lost the pre-sleep record"
    );
    anyhow::ensure!(
        vb.hints
            .iter()
            .any(|h| h.kind == ANCHOR_BLOCK && h.start_off == pre_off),
        "no ReplayAnchors block hint for the pre-sleep command (hints: {:?})",
        vb.hints.len()
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c2, id);
    delete_terminal(&mut c2, sib);
    Ok(())
}

/// P-S2 `sleep_busy_gate`: an open block gates a no-force sleep with the
/// offender named; --force sleeps anyway and the dangling block closes
/// exit=None (reboot parity); Wake on a running sibling refuses not_asleep;
/// Run AND SendRaw against the asleep terminal refuse "asleep" (S9 — input
/// never wakes).
fn case_sleep_busy_gate() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut legacy = Conn::open()?;
    let _ = legacy.first_snapshot()?;
    let id = create_probe_terminal(&mut legacy, "__probe_sleep_busy__")?;
    let sib = create_probe_terminal(&mut legacy, "__probe_sleep_busy_sib__")?;
    let mut c = Conn::open_ctl(&master, None)?;
    let mut rid = 6100u64;

    // Open a long-running block.
    match ctl_run_retry(&mut c, &mut rid, id, "ping -t 127.0.0.1", None, 25)? {
        CtlBody::RunStarted { .. } => {}
        other => anyhow::bail!("ping Run returned {other:?}"),
    }
    {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let recs = ctl_read_blocks(&mut c, &mut rid, id)?;
            if recs
                .iter()
                .any(|r| r.cmd.contains("ping -t") && r.end_off.is_none())
            {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "ping block never opened");
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    // Gate: no-force refuses, naming the command.
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::Sleep {
            id,
            force: false,
            force_self: false,
        },
        10,
    )? {
        CtlBody::Err { code, msg } if code == "busy" => {
            anyhow::ensure!(msg.contains("ping"), "busy msg lacks the command: {msg}");
        }
        other => anyhow::bail!("busy Sleep returned {other:?}"),
    }
    // Wake on the RUNNING sibling refuses not_asleep (never surprise-restart).
    rid += 1;
    match c.ctl(rid, CtlRequest::Wake { id: sib }, 10)? {
        CtlBody::Err { code, .. } if code == "not_asleep" => {}
        other => anyhow::bail!("Wake(running) returned {other:?}"),
    }
    // --force sleeps through the open block.
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::Sleep {
            id,
            force: true,
            force_self: false,
        },
        20,
    )? {
        CtlBody::Done => {}
        other => anyhow::bail!("forced Sleep returned {other:?}"),
    }
    await_listing_status(&mut c, &mut rid, id, "asleep", 10)?;
    // S9: input verbs refuse "asleep" — never auto-wake.
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::Run {
            id,
            cmd: "echo NO".into(),
            force: false,
            force_self: false,
            wait: None,
        },
        10,
    )? {
        CtlBody::Err { code, msg } if code == "asleep" => {
            anyhow::ensure!(msg.contains("wake"), "asleep msg should name the fix: {msg}");
        }
        other => anyhow::bail!("Run(asleep) returned {other:?}"),
    }
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::SendRaw {
            id,
            bytes: b"x".to_vec(),
            force_self: false,
        },
        10,
    )? {
        CtlBody::Err { code, .. } if code == "asleep" => {}
        other => anyhow::bail!("SendRaw(asleep) returned {other:?}"),
    }
    // Sleeping again refuses "asleep" (idempotence is a refusal, not a kill).
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::Sleep {
            id,
            force: true,
            force_self: false,
        },
        10,
    )? {
        CtlBody::Err { code, .. } if code == "asleep" => {}
        other => anyhow::bail!("double Sleep returned {other:?}"),
    }
    // Wake; the dangling ping block closed exit=None (the reboot-mid-command
    // shape) and the shell is interactive again.
    rid += 1;
    match c.ctl(rid, CtlRequest::Wake { id }, 20)? {
        CtlBody::Done => {}
        other => anyhow::bail!("Wake returned {other:?}"),
    }
    await_hooked_prompt(&mut c, &mut rid, id, 15)?;
    let recs = ctl_read_blocks(&mut c, &mut rid, id)?;
    let ping = recs
        .iter()
        .find(|r| r.cmd.contains("ping -t"))
        .ok_or_else(|| anyhow::anyhow!("ping record lost across forced sleep"))?;
    anyhow::ensure!(
        ping.end_off.is_some() && ping.exit.is_none(),
        "dangling block should close exit=None (end {:?}, exit {:?})",
        ping.end_off,
        ping.exit
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut legacy, id);
    delete_terminal(&mut legacy, sib);
    Ok(())
}

/// P-S3 `sleep_waiters_folder`: a folder sleep fails the target's non-Exit
/// waiters with code "asleep" while its Exit waiter resolves Exited (S11);
/// both members go down off ONE shared drain window (wall-clock bound);
/// WakeFolder staggers both back to hooked prompts; the folder's dead
/// (non-asleep) third member is untouched in both directions (S16).
fn case_sleep_waiters_folder() -> anyhow::Result<()> {
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut legacy = Conn::open()?;
    let _ = legacy.first_snapshot()?;
    let fname = "__probe_sleep_folder__";
    legacy.send(&C2D::CreateFolder {
        name: fname.into(),
    })?;
    let st = legacy.snapshot_until(10, |s| s.folders.iter().any(|f| f.name == fname))?;
    let fid = st.folders.iter().find(|f| f.name == fname).unwrap().id;
    let a = create_probe_terminal_in(&mut legacy, "__probe_slf_a__", Some(fid))?;
    let b = create_probe_terminal_in(&mut legacy, "__probe_slf_b__", Some(fid))?;
    let d = create_probe_terminal_in(&mut legacy, "__probe_slf_dead__", Some(fid))?;

    let mut c = Conn::open_ctl(&master, None)?;
    let mut rid = 6200u64;
    await_hooked_prompt(&mut c, &mut rid, a, 30)?;
    await_hooked_prompt(&mut c, &mut rid, b, 30)?;
    // The dead-not-asleep member (S16: dead means "died", not "shelved").
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::Kill {
            id: d,
            force_self: false,
        },
        10,
    )? {
        CtlBody::Done => {}
        other => anyhow::bail!("Kill returned {other:?}"),
    }
    legacy.snapshot_until(10, |s| {
        s.terminal(d).is_some_and(|t| t.status == TermStatus::Dead)
    })?;

    // Park two waiters on `a` from a separate controller conn: a BlockClose
    // that can never resolve (after u64::MAX) and an Exit.
    let mut w = Conn::open_ctl(&master, None)?;
    w.send(&C2D::Ctl {
        req_id: 1,
        req: CtlRequest::Wait {
            id: a,
            cond: WaitCond::BlockClose {
                after_off: u64::MAX,
            },
            timeout_ms: 60_000,
        },
    })?;
    w.send(&C2D::Ctl {
        req_id: 2,
        req: CtlRequest::Wait {
            id: a,
            cond: WaitCond::Exit,
            timeout_ms: 60_000,
        },
    })?;
    std::thread::sleep(Duration::from_millis(300)); // registration settles

    // Folder sleep (force — the CLI bulk spelling P-S3 pins): ONE shared
    // drain window, so the Done lands well inside a single 2s cap.
    let t0 = Instant::now();
    rid += 1;
    match c.ctl(
        rid,
        CtlRequest::SleepFolder {
            folder: fid,
            force: true,
        },
        20,
    )? {
        CtlBody::Done => {}
        other => anyhow::bail!("SleepFolder returned {other:?}"),
    }
    let wall = t0.elapsed();
    anyhow::ensure!(
        wall < Duration::from_secs(4),
        "folder sleep took {wall:?} — the drain window is not shared"
    );

    // Waiter outcomes (S11): BlockClose fails "asleep" BEFORE the kill;
    // Exit resolves truthfully.
    {
        let (mut saw_fail, mut saw_exit) = (false, false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !(saw_fail && saw_exit) {
            match w.recv() {
                Ok(D2C::Ctl { req_id: 1, body }) => match body {
                    CtlBody::Err { code, .. } if code == "asleep" => saw_fail = true,
                    other => anyhow::bail!("BlockClose waiter got {other:?}"),
                },
                Ok(D2C::Ctl { req_id: 2, body }) => match body {
                    CtlBody::Waited {
                        hit: WaitHit::Exited { .. },
                    } => saw_exit = true,
                    other => anyhow::bail!("Exit waiter got {other:?}"),
                },
                _ => {}
            }
        }
        anyhow::ensure!(saw_fail, "BlockClose waiter never failed 'asleep'");
        anyhow::ensure!(saw_exit, "Exit waiter never resolved Exited");
    }

    await_listing_status(&mut c, &mut rid, a, "asleep", 10)?;
    await_listing_status(&mut c, &mut rid, b, "asleep", 10)?;
    anyhow::ensure!(
        listing_status(&mut c, &mut rid, d)? == "dead",
        "folder sleep touched the dead member"
    );

    // WakeFolder: both members return to hooked prompts (staggered); the
    // dead member stays dead (wake resurrects what sleep suspended, S16).
    rid += 1;
    match c.ctl(rid, CtlRequest::WakeFolder { folder: fid }, 10)? {
        CtlBody::Done => {}
        other => anyhow::bail!("WakeFolder returned {other:?}"),
    }
    // The wake is staggered on daemon worker lanes (Done returns before the
    // spawns land): wait for Running before asking for a hooked prompt.
    await_listing_status(&mut c, &mut rid, a, "running", 20)?;
    await_listing_status(&mut c, &mut rid, b, "running", 20)?;
    await_hooked_prompt(&mut c, &mut rid, a, 30)?;
    await_hooked_prompt(&mut c, &mut rid, b, 30)?;
    anyhow::ensure!(
        listing_status(&mut c, &mut rid, d)? == "dead",
        "folder wake resurrected the dead member"
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut legacy, a);
    delete_terminal(&mut legacy, b);
    delete_terminal(&mut legacy, d);
    let _ = legacy.send(&C2D::DeleteFolder { id: fid });
    Ok(())
}

/// P-S4 `sleep_freeze_frame` (sleep-spec §17): the freeze-frame pipeline
/// end-to-end on a synthetic quiet alt-screen TUI that STAYS RUNNING (open
/// block — the `tc run claude` shape). (1) The S7 refinement lets the
/// no-force sleep pass despite the open block; (2) the pre-kill capture
/// lands in journals/<id>.frame, crc-valid, alt-flagged, holding the TUI's
/// row text; (3) a fresh attach replay carries the serialized underlay THEN
/// `?1049h` + the frame bytes, with ReplayAnchors hints skipped under the
/// overlay; (4) wake removes the sidecar, restores a hooked prompt, and the
/// dangling block closed exit=None.
fn case_sleep_freeze_frame() -> anyhow::Result<()> {
    ensure_isolated_daemon("sleep_freeze_frame")?;
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut legacy = Conn::open()?;
    let _ = legacy.first_snapshot()?;
    let id = create_probe_terminal(&mut legacy, "__probe_sleep_frz__")?;
    let mut c = Conn::open_ctl(&master, None)?;
    let mut rid = 6300u64;

    // A synthetic idle TUI: enter the alt screen, print rows, park. Runs via
    // a temp script so no escape bytes need to survive prompt quoting.
    let script = std::env::temp_dir().join("tc_probe_freeze_tui.ps1");
    std::fs::write(
        &script,
        concat!(
            "$e=[char]27\n",
            "[Console]::Write(\"$e[?1049h$e[2J$e[H\")\n",
            "[Console]::Write(\"FRZ ROW ONE`r`nFRZ ROW TWO`r`n\")\n",
            "[Console]::Write(\"$e[5;3HFRZ DEEP CELL\")\n",
            "Start-Sleep 120\n",
        ),
    )?;
    match ctl_run_retry(
        &mut c,
        &mut rid,
        id,
        &format!(
            "powershell -NoProfile -ExecutionPolicy Bypass -File \"{}\"",
            script.display()
        ),
        None,
        25,
    )? {
        CtlBody::RunStarted { .. } => {}
        other => anyhow::bail!("TUI Run returned {other:?}"),
    }
    // Alt screen live in the daemon mirror, rows drawn, block open.
    {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            rid += 1;
            let alt_live = match c.ctl(rid, CtlRequest::ReadScreen { id }, 10)? {
                CtlBody::Screen { lines, alt_screen, .. } => {
                    alt_screen && lines.iter().any(|l| l.contains("FRZ ROW ONE"))
                }
                other => anyhow::bail!("ReadScreen returned {other:?}"),
            };
            let block_open = ctl_read_blocks(&mut c, &mut rid, id)?
                .iter()
                .any(|r| r.cmd.contains("tc_probe_freeze_tui") && r.end_off.is_none());
            if alt_live && block_open {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "synthetic TUI never settled (alt={alt_live} open={block_open})"
            );
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    // §17.5: quiet ≥ SLEEP_QUIET_MS ⇒ the open block does NOT gate. Busy
    // retries only ride out the quiet window (the TUI parks for 120s, so a
    // REGRESSED gate stays busy past the deadline and still fails here).
    std::thread::sleep(Duration::from_millis(3200));
    {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            rid += 1;
            match c.ctl(
                rid,
                CtlRequest::Sleep { id, force: false, force_self: false },
                20,
            )? {
                CtlBody::Done => break,
                CtlBody::Err { code, .. } if code == "busy" && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(500));
                }
                other => anyhow::bail!(
                    "no-force sleep of a quiet alt-screen TUI must pass (S7 refinement): {other:?}"
                ),
            }
        }
    }
    await_listing_status(&mut c, &mut rid, id, "asleep", 10)?;

    // The frame sidecar: present, decodable, alt-flagged, rows intact.
    let fpath = crate::daemon::frame::path(id);
    let f = crate::daemon::frame::decode(&std::fs::read(&fpath)?)
        .ok_or_else(|| anyhow::anyhow!("frame sidecar failed to decode"))?;
    anyhow::ensure!(f.alt, "frame must be alt-flagged");
    anyhow::ensure!(f.cols >= 2 && f.rows >= 2, "frame geometry {}x{}", f.cols, f.rows);
    let ftext = String::from_utf8_lossy(&f.bytes).into_owned();
    for needle in ["FRZ ROW ONE", "FRZ ROW TWO", "FRZ DEEP CELL"] {
        anyhow::ensure!(ftext.contains(needle), "frame lost {needle:?}: {ftext:?}");
    }

    // Attach replay: underlay first, then ?1049h + the frame; hints skipped.
    let vb = attach_view_tolerant(id, 120, 30, 20)?;
    let rtext = String::from_utf8_lossy(&vb.replay).into_owned();
    let alt_pos = rtext
        .find("\x1b[?1049h")
        .ok_or_else(|| anyhow::anyhow!("asleep attach replay carries no alt overlay"))?;
    anyhow::ensure!(alt_pos > 0, "the overlay must FOLLOW a serialized underlay");
    let frame_pos = rtext
        .rfind("FRZ DEEP CELL")
        .ok_or_else(|| anyhow::anyhow!("frame rows missing from the replay"))?;
    anyhow::ensure!(
        frame_pos > alt_pos,
        "frame rows must land after the alt enter (frame {frame_pos} vs alt {alt_pos})"
    );
    anyhow::ensure!(
        vb.hints.is_empty(),
        "hints must be skipped under a frame overlay (rows point into the hidden primary)"
    );

    // Wake: sidecar gone, hooked prompt back, dangling block closed honest.
    rid += 1;
    match c.ctl(rid, CtlRequest::Wake { id }, 20)? {
        CtlBody::Done => {}
        other => anyhow::bail!("Wake returned {other:?}"),
    }
    await_hooked_prompt(&mut c, &mut rid, id, 15)?;
    anyhow::ensure!(
        !fpath.exists(),
        "frame sidecar must be removed by the wake's success path"
    );
    let recs = ctl_read_blocks(&mut c, &mut rid, id)?;
    let tui = recs
        .iter()
        .find(|r| r.cmd.contains("tc_probe_freeze_tui"))
        .ok_or_else(|| anyhow::anyhow!("TUI block lost across sleep/wake"))?;
    anyhow::ensure!(
        tui.end_off.is_some() && tui.exit.is_none(),
        "dangling TUI block should close exit=None (end {:?}, exit {:?})",
        tui.end_off,
        tui.exit
    );
    ensure_no_new_panics(log0)?;
    let _ = std::fs::remove_file(&script);
    delete_terminal(&mut legacy, id);
    Ok(())
}

/// P-S5 `frame_corrupt_degrade` (sleep-spec §17.2): a primary-screen sleep
/// writes NO frame; a planted garbage sidecar and a truncated-real-encode
/// sidecar each degrade the asleep attach to the plain serialize_dead replay
/// (no `?1049h`), are REMOVED on first read, and never surface an error or
/// block the wake.
fn case_frame_corrupt_degrade() -> anyhow::Result<()> {
    ensure_isolated_daemon("frame_corrupt_degrade")?;
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut legacy = Conn::open()?;
    let _ = legacy.first_snapshot()?;
    let id = create_probe_terminal(&mut legacy, "__probe_frame_corrupt__")?;
    let mut c = Conn::open_ctl(&master, None)?;
    let mut rid = 6400u64;

    // Idle primary-screen sleep: no frame by design (v1 scope). The fresh
    // spawn's boot output can hold the quiet window open — ride it out.
    std::thread::sleep(Duration::from_millis(3200));
    {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            rid += 1;
            match c.ctl(
                rid,
                CtlRequest::Sleep { id, force: false, force_self: false },
                20,
            )? {
                CtlBody::Done => break,
                CtlBody::Err { code, .. } if code == "busy" && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(500));
                }
                other => anyhow::bail!("idle Sleep refused: {other:?}"),
            }
        }
    }
    await_listing_status(&mut c, &mut rid, id, "asleep", 10)?;
    let fpath = crate::daemon::frame::path(id);
    anyhow::ensure!(
        !fpath.exists(),
        "a primary-screen sleep must not write a frame sidecar"
    );

    // Plant garbage; the attach must degrade cleanly and remove it.
    std::fs::write(&fpath, b"PFRZ this is not a frame at all")?;
    let vb = attach_view_tolerant(id, 120, 30, 20)?;
    anyhow::ensure!(
        !vb.replay.windows(8).any(|w| w == b"\x1b[?1049h"),
        "corrupt sidecar must not produce an alt overlay"
    );
    anyhow::ensure!(!fpath.exists(), "corrupt sidecar removed on first read");

    // Truncated REAL encode (torn write shape): same degrade.
    let enc = crate::daemon::frame::encode(80, 24, true, b"\x1b[1;1HFRZ FAKE")
        .expect("tiny payload under cap");
    std::fs::write(&fpath, &enc[..enc.len() - 2])?;
    let vb2 = attach_view_tolerant(id, 120, 30, 20)?;
    anyhow::ensure!(
        !vb2.replay.windows(8).any(|w| w == b"\x1b[?1049h"),
        "truncated sidecar must not produce an alt overlay"
    );
    anyhow::ensure!(!fpath.exists(), "truncated sidecar removed on first read");

    // The wake is untouched by any of it.
    rid += 1;
    match c.ctl(rid, CtlRequest::Wake { id }, 20)? {
        CtlBody::Done => {}
        other => anyhow::bail!("Wake returned {other:?}"),
    }
    await_hooked_prompt(&mut c, &mut rid, id, 15)?;
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut legacy, id);
    Ok(())
}

/// CLAUDE-SESSION BEACON end-to-end (attribution Layer 3, `claude_beacon`):
/// the staged fake claude prints the tcbeacon OSC to /dev/tty inside the
/// WSL stand-in — the exact byte path a consent-installed remote hook
/// script rides (pty → transport → ConPTY → journal → BlockScanner).
/// A) SessionStart(startup) upgrades the bare launch's Ambiguous inner_cli
///    to Explicit(<sid>) with ZERO probes, then the /clear analog
///    (SessionEnd(clear) + SessionStart(clear), NEW sid) switches the token
///    LIVE — the daemon.log carries both accepts;
/// B) sleep → wake resumes the SWITCHED conversation directly (`claude
///    --resume <new>` — Explicit skips the correlate leg entirely; no
///    "correlated ->", no "definitively ambiguous");
/// C) anti-spoof: a beacon emitted at a plain prompt (no open claude-family
///    block) is dropped — inner_cli stays untouched;
/// D) the remote installer (`install_remote` over the staged transport):
///    fresh install lands an executable ~/.tc/claude-hook.sh + merges the
///    hook entries into ~/.claude/settings.json non-destructively; a re-run
///    reports Already (idempotent). Pre-existing remote settings.json bytes
///    are restored verbatim afterwards.
fn case_claude_beacon() -> anyhow::Result<()> {
    let host = ssh_cli_env()?;
    // The staged fake claude must speak the beacon dialect (rr-stage4).
    let staged = run_wsl_sh("grep -q tcbeacon \"$HOME/bin/claude\" && echo OK || echo OLD")?;
    if !staged.contains("OK") {
        return Err(skip(
            "fake claude predates the beacon (re-run the rr-stage4 recipe)".into(),
        ));
    }
    // Beacon + rotate BEFORE launch: the fake claude then emits
    // SessionStart(startup, u1) → …3s… → SessionEnd(clear, u1) +
    // SessionStart(clear, u2) — the in-TUI /clear switch shape.
    run_wsl_sh("touch /tmp/tcprobe-beacon /tmp/tcprobe-rotate")?;
    let result = claude_beacon_body(&host);
    // ALWAYS clean, pass or fail (r2 roll: `ensure!`/`?` exits used to
    // bypass the old per-call cleanup closure, leaving the beacon flag to
    // poison every later fake-claude launch into Explicit-instead-of-
    // Correlated, plus a ~24h `sleep 86399` fake claude). ssh_cli_env's
    // defensive pre-clean is the second belt.
    let _ = run_wsl_sh(
        "rm -f /tmp/tcprobe-beacon /tmp/tcprobe-rotate; pkill -f 'sleep 86399'; exit 0",
    );
    result
}

/// The claude_beacon case body — every early return routes through the
/// wrapper's unconditional flag cleanup above.
fn claude_beacon_body(host: &str) -> anyhow::Result<()> {
    let host = host.to_string();
    let master = master_token()?;
    let log0 = daemon_log_len();
    let cwd = "/tmp/tcprobe-home/beacon";
    ssh_cli_wipe_store(cwd)?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 4900u64;
    let id = ssh_cli_setup(&mut c, &mut ctl, &mut rid, "__probe_beacon__", &host, cwd)?;
    c.send(&C2D::Input { id, bytes: b"claude\r".to_vec() })?;

    // ── A) startup beacon → Explicit(u1); clear-switch beacon → Explicit(u2).
    let store = ssh_cli_wait_store(cwd, 2, true, 60)?;
    run_wsl_sh("rm -f /tmp/tcprobe-rotate; exit 0")?;
    let sid_new = store[0].0.trim_end_matches(".jsonl").to_string(); // newest = post-"/clear"
    let sid_old = store[1].0.trim_end_matches(".jsonl").to_string();
    anyhow::ensure!(sid_new != sid_old, "rotate produced one file");
    ssh_cli_poll_state(30, |s| {
        s.terminals.iter().any(|t| {
            t.id == id
                && t.inner_cli.as_ref().is_some_and(|cli| {
                    cli.adapter == "claude"
                        && cli.confidence == CliConfidence::Explicit
                        && cli.resume_token.as_deref() == Some(sid_new.as_str())
                })
        })
    })?;
    let log = log_since(log0);
    // Accept-line shape: task #30 added the adapter word (the beacon verb is
    // shared with codex) — `tcbeacon claude session …`.
    anyhow::ensure!(
        log.contains(&format!("terminal {id}: tcbeacon claude session {sid_old} (source=startup)")),
        "startup beacon accept line missing"
    );
    anyhow::ensure!(
        log.contains(&format!("terminal {id}: tcbeacon claude session {sid_new} (source=clear)")),
        "clear-switch beacon accept line missing"
    );

    // ── B) sleep → wake resumes the SWITCHED conversation, zero probes. ──
    let wake_log0 = daemon_log_len();
    let size_new = store[0].1;
    c.send(&C2D::SleepTerminal { id })?;
    c.snapshot_until(30, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Dead && t.asleep)
    })?;
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(60, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Running && !t.asleep)
    })?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let want_cmd = format!("claude --resume {sid_new}");
    c.await_blocks(id, 60, |recs| {
        recs.iter().any(|r| r.cmd == want_cmd && r.end_off.is_none())
    })?;
    // The resumed fake claude appends to the SWITCHED transcript…
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let cur = ssh_cli_store_ls(cwd)?;
        if cur.iter().any(|(n, s)| n.starts_with(&sid_new) && *s > size_new) {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "wake never appended to the switched transcript {sid_new}"
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    // …and the Explicit identity made the whole wake probe-free.
    let wake_log = log_since(wake_log0);
    anyhow::ensure!(
        !wake_log.contains("remote claude session correlated")
            && !wake_log.contains("definitively ambiguous"),
        "an Explicit beacon identity must skip the correlate leg entirely"
    );
    // The resume itself re-fires SessionStart(resume, u2) through the
    // beacon — same sid, change-gated to a no-op, but the exec-hook block
    // must exist for it to have been gated AT ALL rather than dropped
    // (hooks_live + open-CLI-block both true on the wake path).
    delete_terminal(&mut c, id);

    // ── C) anti-spoof: a beacon with NO open claude block is dropped. ──
    let spoof = Uuid::new_v4();
    let id2 = ssh_cli_setup(&mut c, &mut ctl, &mut rid, "__probe_beacon_spoof__", &host, cwd)?;
    let body = ctl_run_retry(
        &mut ctl,
        &mut rid,
        id2,
        &format!("printf '\\033]7717;tcbeacon;SessionStart;spoof;{spoof}\\007'"),
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )?;
    anyhow::ensure!(
        matches!(body, CtlBody::RunDone { .. }),
        "spoof printf never ran: {body:?}"
    );
    // RunDone ⇒ the block closed ⇒ the beacon bytes were already scanned
    // (ingest is ordered). The printf block is not claude-family, so the
    // beacon must have been dropped: no accept line, no inner_cli.
    anyhow::ensure!(
        !log_since(log0).contains(&spoof.to_string()),
        "spoofed beacon must never be accepted"
    );
    let state: SharedState = serde_json::from_slice(&std::fs::read(state_path())?)?;
    anyhow::ensure!(
        state
            .terminals
            .iter()
            .find(|t| t.id == id2)
            .is_some_and(|t| t.inner_cli.is_none()),
        "spoofed beacon must not mint an inner_cli"
    );
    delete_terminal(&mut c, id2);

    // ── D) remote installer end-to-end over the staged transport. ──
    // Snapshot the remote settings.json + ~/.tc state for exact restore.
    let orig_b64 = run_wsl_sh(
        "base64 -w0 \"$HOME/.claude/settings.json\" 2>/dev/null || echo TC_ABSENT",
    )?;
    let orig_b64 = orig_b64.trim().to_string();
    let had_tc_dir = run_wsl_sh("[ -e \"$HOME/.tc\" ] && echo YES || echo NO")?
        .contains("YES");
    let restore_remote = || {
        let put_back = if orig_b64.contains("TC_ABSENT") {
            "rm -f \"$HOME/.claude/settings.json\"".to_string()
        } else {
            format!(
                "printf %s {orig_b64} | base64 -d > \"$HOME/.claude/settings.json\""
            )
        };
        let tc_clean = if had_tc_dir {
            "rm -f \"$HOME/.tc/claude-hook.sh\""
        } else {
            "rm -rf \"$HOME/.tc\""
        };
        let _ = run_wsl_sh(&format!("{put_back}\n{tc_clean}\nexit 0"));
    };
    let installed = crate::claude_hooks::install_remote("ssh", std::slice::from_ref(&host))
        .map_err(|e| {
            restore_remote();
            anyhow::anyhow!("install_remote failed: {e}")
        })?;
    anyhow::ensure!(
        installed == crate::claude_hooks::Outcome::Installed,
        "first install should be Fresh, got {installed:?}"
    );
    let check = run_wsl_sh(
        "[ -x \"$HOME/.tc/claude-hook.sh\" ] && head -1 \"$HOME/.tc/claude-hook.sh\"; \
         grep -c 'claude-hook.sh' \"$HOME/.claude/settings.json\"",
    )
    .inspect_err(|_| restore_remote())?;
    anyhow::ensure!(
        check.contains("#!/bin/sh"),
        "remote script missing/not executable: {check:?}"
    );
    anyhow::ensure!(
        check.lines().any(|l| l.trim().parse::<u32>().map(|n| n >= 2).unwrap_or(false)),
        "settings.json should reference the hook for both events: {check:?}"
    );
    // Idempotence against the REAL uploaded state.
    let again = crate::claude_hooks::install_remote("ssh", std::slice::from_ref(&host));
    restore_remote();
    anyhow::ensure!(
        again == Ok(crate::claude_hooks::Outcome::AlreadyInstalled),
        "re-install should be Already, got {again:?}"
    );
    // Flag/reaper cleanup lives in case_claude_beacon's wrapper — it runs
    // on EVERY exit path, not just success.
    ensure_no_new_panics(log0)?;
    Ok(())
}

/// F1 NESTED-SHELL CLAUDE BREADCRUMB (`ssh_nested_claude`, nested-resume
/// spec §7): the user's `ssh → sudo su → cd → claude` chain over the WSL
/// stand-in, both restore classes.
/// A) beacon-less episode: the hook-witnessed `sudo su` opens the
///    breadcrumb (nested_chain == ["sudo su"], inner_cli None) and a
///    beacon-LESS nested claude changes nothing (no hooks in there — no
///    guessing); sleep → wake restores SHELL-ONLY (I1: no `--resume` block,
///    "shell-only restore" in daemon.log) with the variant-C re-establish
///    preface riding the re-attach replay (I4: loss is never silent); one
///    real Run later the first token-checked pre retires the breadcrumb
///    (one-shot honesty, §2.5).
/// B) beacon episode: a fake ROOT claude prints the v2 tcbeacon
///    (hex(cwd)="/") ⇒ inner_cli{claude, Explicit, nested:true} +
///    chain.cli_cwd witnessed; a full daemon RESTART boot-restores with the
///    variant-A preface (`re-establish: sudo su; cd '/'; claude --resume
///    <sid>`), STILL no resume block, and the identity survives INTO the
///    restored session — the log ORDER (shell-only restore, THEN
///    hooked-prompt retirement) proves the §2c erase-on-failed-resume path
///    is unreachable (no resume was ever attempted).
/// C) anti-spoof: plain-prompt beacons stay covered by claude_beacon leg C;
///    the non-nested-overwrite/Claude-kind refusals are pinned unit-level.
/// Needs the ssh_cli_env staging + passwordless sudo in the distro; SKIPs
/// without. Root-side writes: NONE — the fake claude carries its own beacon
/// (byte-identical on the wire to a root-installed hook script), staged
/// under /tmp only.
fn case_ssh_nested_claude() -> anyhow::Result<()> {
    let host = ssh_cli_env()?;
    ensure_isolated_daemon("ssh_nested_claude")?;
    let sudo_ok = run_wsl_sh("sudo -n true >/dev/null 2>&1 && echo OK || echo NO")?;
    if !sudo_ok.contains("OK") {
        return Err(skip(
            "passwordless sudo unavailable in the default distro".into(),
        ));
    }
    let sid = Uuid::new_v4();
    // Stage under /tmp only: a QUIET nested claude (leg A) and a v2-beacon
    // claude (leg B; hex("/") = 2f). Both hold the foreground like the real
    // TUI would.
    let stage = format!(
        "mkdir -p /tmp/tc-nested-probe\n\
         cat > /tmp/tc-nested-probe/claude-quiet <<'EOF'\n\
         #!/bin/sh\n\
         sleep 300\n\
         EOF\n\
         cat > /tmp/tc-nested-probe/claude <<'EOF'\n\
         #!/bin/sh\n\
         printf '\\033]7717;tcbeacon;claude;SessionStart;startup;{sid};2f\\007' > /dev/tty 2>/dev/null || true\n\
         sleep 300\n\
         EOF\n\
         chmod +x /tmp/tc-nested-probe/claude-quiet /tmp/tc-nested-probe/claude\n"
    );
    run_wsl_sh(&stage)?;
    let result = ssh_nested_claude_body(&host, sid);
    // ALWAYS clean, pass or fail (the fake root claude outlives the pty —
    // root-owned, so the reap needs sudo -n; the stage dir must not linger).
    let _ = run_wsl_sh(
        "sudo -n pkill -f tc-nested-probe 2>/dev/null; rm -rf /tmp/tc-nested-probe; exit 0",
    );
    result
}

/// The ssh_nested_claude case body — every early return routes through the
/// wrapper's unconditional stage cleanup above.
fn ssh_nested_claude_body(host: &str, sid: Uuid) -> anyhow::Result<()> {
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 5400u64;
    let cwd = "/tmp/tcprobe-home/nested";
    let chain_open = |id: Uuid, secs: u64| {
        ssh_cli_poll_state(secs, |s| {
            s.terminals.iter().any(|t| {
                t.id == id
                    && t.nested_chain
                        .as_ref()
                        .is_some_and(|n| n.cmds == ["sudo su"])
            })
        })
    };

    // Both legs pin the F1 MANUAL (hint-only) lane: auto_reestablish OFF,
    // so the restore prints the manual preface variants and the first
    // hooked pre retires the breadcrumb (the pre-F2 one-shot contract,
    // byte-identical). The AUTO lane — chain re-type + breadcrumb
    // persistence + the final inner-CLI resume — is `ssh_nested_reestablish`.
    let manual_cfg = || {
        Some(crate::state::ShellCfg {
            auto_reestablish: false,
            ..Default::default()
        })
    };

    // ── A) beacon-less nested episode → honest shell-only sleep/wake. ──
    let id = ssh_cli_setup_cfg(
        &mut c,
        &mut ctl,
        &mut rid,
        "__probe_nested_a__",
        host,
        cwd,
        manual_cfg(),
    )?;
    c.send(&C2D::Input { id, bytes: b"sudo su\r".to_vec() })?;
    chain_open(id, 30).map_err(|e| e.context("breadcrumb never opened (leg A)"))?;
    let st: SharedState = serde_json::from_slice(&std::fs::read(state_path())?)?;
    anyhow::ensure!(
        st.terminals
            .iter()
            .find(|t| t.id == id)
            .is_some_and(|t| t.inner_cli.is_none()),
        "opening a nested shell must not mint an identity"
    );
    // Inside the hookless root shell: cd + a beacon-less claude — nothing
    // may change (raw-typed lines are invisible by design).
    c.send(&C2D::Input { id, bytes: b"cd /\r".to_vec() })?;
    std::thread::sleep(Duration::from_millis(400));
    c.send(&C2D::Input {
        id,
        bytes: b"/tmp/tc-nested-probe/claude-quiet\r".to_vec(),
    })?;
    std::thread::sleep(Duration::from_millis(1500));
    let st: SharedState = serde_json::from_slice(&std::fs::read(state_path())?)?;
    anyhow::ensure!(
        st.terminals
            .iter()
            .find(|t| t.id == id)
            .is_some_and(|t| t.inner_cli.is_none()),
        "a beacon-less nested claude must not mint an identity (zero accepts)"
    );
    let wake0 = daemon_log_len();
    c.send(&C2D::SleepTerminal { id })?;
    c.snapshot_until(30, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Dead && t.asleep)
    })?;
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(60, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Running && !t.asleep)
    })?;
    // The variant-C preface rides the re-attach replay (Session.preface).
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    c.await_output(id, 30, |l| {
        l.contains("this terminal had a nested shell (sudo su)")
            && l.contains("re-establish it manually")
    })
    .map_err(|e| e.context("variant-C preface never rendered (leg A)"))?;
    let wake_log = log_since(wake0);
    anyhow::ensure!(
        wake_log.contains("shell-only restore (no auto-resume across a privilege boundary)"),
        "wake must log the shell-only restore"
    );
    anyhow::ensure!(
        !wake_log.contains("claude --resume"),
        "a bare nested chain must never compose a resume (I1)"
    );
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    let recs = c.await_blocks(id, 30, |_| true)?;
    anyhow::ensure!(
        recs.iter().all(|r| !r.cmd.contains("--resume")),
        "no resume block may exist after a nested wake: {:?}",
        recs.iter().map(|r| &r.cmd).collect::<Vec<_>>()
    );
    // §2.5 one-shot: a real round-trip (token-checked pre) retires the chain.
    let body = ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "echo tc-nested-done",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )?;
    anyhow::ensure!(
        matches!(body, CtlBody::RunDone { .. }),
        "post-wake run failed: {body:?}"
    );
    ssh_cli_poll_state(20, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.nested_chain.is_none())
    })
    .map_err(|e| e.context("the first hooked prompt must retire the breadcrumb"))?;
    delete_terminal(&mut c, id);

    // ── B) v2-beacon episode → daemon restart → variant-A preface, no
    //       resume, identity survives into the restored session. ──
    let idb = ssh_cli_setup_cfg(
        &mut c,
        &mut ctl,
        &mut rid,
        "__probe_nested_b__",
        host,
        cwd,
        manual_cfg(),
    )?;
    c.send(&C2D::Input { id: idb, bytes: b"sudo su\r".to_vec() })?;
    chain_open(idb, 30).map_err(|e| e.context("breadcrumb never opened (leg B)"))?;
    c.send(&C2D::Input { id: idb, bytes: b"cd /\r".to_vec() })?;
    std::thread::sleep(Duration::from_millis(400));
    c.send(&C2D::Input {
        id: idb,
        bytes: b"/tmp/tc-nested-probe/claude\r".to_vec(),
    })?;
    let sid_s = sid.to_string();
    ssh_cli_poll_state(60, |s| {
        s.terminals.iter().any(|t| {
            t.id == idb
                && t.inner_cli.as_ref().is_some_and(|cli| {
                    cli.adapter == "claude"
                        && cli.nested
                        && cli.confidence == CliConfidence::Explicit
                        && cli.resume_token.as_deref() == Some(sid_s.as_str())
                })
                && t.nested_chain
                    .as_ref()
                    .is_some_and(|n| n.cli_cwd.as_deref() == Some(std::path::Path::new("/")))
        })
    })
    .map_err(|e| e.context("nested beacon never minted the tagged identity"))?;
    anyhow::ensure!(
        log_since(log0).contains(&format!(
            "terminal {idb}: tcbeacon claude session {sid} tagged nested (source=startup)"
        )),
        "nested-beacon accept line missing"
    );

    // Graceful daemon restart with chain + nested identity persisted.
    let restart0 = daemon_log_len();
    c.send(&C2D::Shutdown)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if c.recv().is_err() {
            break;
        }
    }
    let lock = crate::state::data_dir().join("daemon.lock");
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    {
        crate::detached_command(std::env::current_exe()?)
            .arg("--daemon")
            .spawn()?;
    }
    let mut c2 = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match Conn::open() {
                Ok(conn) => break conn,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(250))
                }
                Err(e) => return Err(e),
            }
        }
    };
    let _ = c2.first_snapshot()?;
    c2.snapshot_until(90, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == idb && t.status == TermStatus::Running)
    })?;
    // Variant-A preface: the exact copy-pasteable chain, uuid included.
    c2.send(&C2D::Attach { id: idb, cols: 120, rows: 30 })?;
    c2.await_output(idb, 30, |l| {
        l.contains("re-establish: sudo su; cd '/'; claude --resume") && l.contains(&sid_s)
    })
    .map_err(|e| e.context("variant-A preface never rendered (leg B)"))?;
    let mut ctl2 = Conn::open_ctl(&master, None)?;
    let mut rid2 = 5600u64;
    await_hooked_prompt(&mut ctl2, &mut rid2, idb, 90)?;
    let recs = c2.await_blocks(idb, 30, |_| true)?;
    anyhow::ensure!(
        recs.iter().all(|r| !r.cmd.contains("--resume")),
        "no resume block may exist after a nested boot restore: {:?}",
        recs.iter().map(|r| &r.cmd).collect::<Vec<_>>()
    );
    let rlog = log_since(restart0);
    anyhow::ensure!(
        rlog.contains("shell-only restore (no auto-resume across a privilege boundary)"),
        "boot restore must log the shell-only lane"
    );
    anyhow::ensure!(
        !rlog.contains(&format!("claude --resume {sid}")),
        "the nested identity must never reach a restore command (I1)"
    );
    // §2c non-erasure, structurally: the identity survived INTO the restored
    // session and retired at the first hooked prompt — restore line strictly
    // BEFORE the retirement line, and no resume failure anywhere between.
    let pos_restore = rlog
        .find("shell-only restore")
        .ok_or_else(|| anyhow::anyhow!("no restore line"))?;
    let pos_retire = rlog
        .find("nested-shell breadcrumb retired (hooked prompt returned)")
        .ok_or_else(|| anyhow::anyhow!("no retirement line — identity never survived the restore"))?;
    anyhow::ensure!(
        pos_restore < pos_retire,
        "retirement must come from the restored session's own prompt, after the restore"
    );
    ssh_cli_poll_state(20, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == idb && t.nested_chain.is_none() && t.inner_cli.is_none())
    })?;
    delete_terminal(&mut c2, idb);
    ensure_no_new_panics(log0)?;
    Ok(())
}

/// NESTED-CLI-RESUME regression probe (`ssh_nested_reestablish`): the
/// post-v0.1.12 tracking gap, end-to-end over the WSL stand-in. Flow:
/// `ssh → sudo su → cd / → claude` (v2 beacon ⇒ nested identity + witnessed
/// cli_cwd), then the transport is killed from OUTSIDE (link death, exit
/// 137) and the auto-reconnect + auto-re-establish run with the DEFAULT
/// config (auto ON). Asserts:
///   - JOB 1 (breadcrumb persistence): the armed relaunch's trigger pre
///     does NOT retire the breadcrumb — the log shows the composed resume
///     step (`cd '/' && claude --resume <sid>`), which can only exist if
///     sid + cli_cwd SURVIVED the seam; the state still carries both; and
///     no retirement line precedes the re-establish.
///   - JOB 1 (attribution): the relaunched claude's beacon is ACCEPTED
///     during the re-opened episode (a second "tagged nested" accept).
///   - JOB 2 (auto-resume): the fake claude's argv log proves it was
///     re-launched AS ROOT, in `/`, with `--resume <sid>` — typed by the
///     engine strictly after the chain settled; and the seam notice reads
///     the full-sequence wording.
///
/// Needs ssh_cli_env staging + passwordless sudo; additionally stages a
/// root-resolvable `claude` at /usr/local/bin (GUARDED: skips when one
/// already exists there — never clobbers a real install; removed
/// unconditionally, content-checked, in cleanup).
fn case_ssh_nested_reestablish() -> anyhow::Result<()> {
    let host = ssh_cli_env()?;
    ensure_isolated_daemon("ssh_nested_reestablish")?;
    let sudo_ok = run_wsl_sh("sudo -n true >/dev/null 2>&1 && echo OK || echo NO")?;
    if !sudo_ok.contains("OK") {
        return Err(skip(
            "passwordless sudo unavailable in the default distro".into(),
        ));
    }
    let existing = run_wsl_sh("[ -e /usr/local/bin/claude ] && echo EXISTS || echo FREE")?;
    if existing.contains("EXISTS") {
        return Err(skip(
            "/usr/local/bin/claude already exists in the default distro — refusing to clobber".into(),
        ));
    }
    let sid = Uuid::new_v4();
    let sid2 = Uuid::new_v4();
    // The fake nested claude: logs argv (probe marker tc-nested-probe2),
    // emits the v2 beacon with its REAL cwd hex, holds the foreground. A
    // `--resume` launch beacons a FORKED session id (sid2) — real claude
    // forks on resume, and the changed identity makes the post-seam accept
    // observable (a same-sid re-accept is change-gated and logs nothing).
    let stage = format!(
        "mkdir -p /tmp/tc-nested-probe2\n\
         cat > /tmp/tc-nested-probe2/claude <<'EOF'\n\
         #!/bin/sh\n\
         # tc-nested-probe2 fake claude\n\
         printf 'user=%s cwd=%s argv=[%s]\\n' \"$(id -un)\" \"$PWD\" \"$*\" >> /tmp/tc-nested-probe2/argv.log 2>/dev/null || true\n\
         chmod 666 /tmp/tc-nested-probe2/argv.log 2>/dev/null || true\n\
         if [ \"$1\" = \"--resume\" ]; then sid={sid2}; else sid={sid}; fi\n\
         cwdhex=$(printf '%s' \"$PWD\" | od -An -v -tx1 | tr -d ' \\n')\n\
         {{ printf '\\033]7717;tcbeacon;claude;SessionStart;startup;%s;%s\\007' \"$sid\" \"$cwdhex\" > /dev/tty; }} 2>/dev/null || true\n\
         sleep 300\n\
         EOF\n\
         chmod 755 /tmp/tc-nested-probe2/claude\n\
         sudo -n cp /tmp/tc-nested-probe2/claude /usr/local/bin/claude\n\
         sudo -n chmod 755 /usr/local/bin/claude\n"
    );
    run_wsl_sh(&stage)?;
    let result = ssh_nested_reestablish_body(&host, sid, sid2);
    // ALWAYS clean, pass or fail: reap the root-owned fake, remove the
    // staging, and remove /usr/local/bin/claude ONLY if it is ours
    // (content-checked marker).
    let _ = run_wsl_sh(
        "sudo -n pkill -f tc-nested-probe2 2>/dev/null; \
         grep -q tc-nested-probe2 /usr/local/bin/claude 2>/dev/null && sudo -n rm -f /usr/local/bin/claude; \
         rm -rf /tmp/tc-nested-probe2; exit 0",
    );
    result
}

/// The ssh_nested_reestablish case body — every early return routes through
/// the wrapper's unconditional cleanup above. `sid` = the fresh-launch
/// session, `sid2` = the forked id the `--resume` relaunch beacons.
fn ssh_nested_reestablish_body(host: &str, sid: Uuid, sid2: Uuid) -> anyhow::Result<()> {
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 5800u64;
    let cwd = "/tmp/tcprobe-home/nested-re";
    let sid_s = sid.to_string();

    // Default cfg: auto_reestablish ON — the lane under test.
    let id = ssh_cli_setup(&mut c, &mut ctl, &mut rid, "__probe_nested_re__", host, cwd)?;
    // The OUTER shell's pid — the from-outside link-kill target.
    let body = ctl_run_retry(
        &mut ctl,
        &mut rid,
        id,
        "echo TC''OUTERPID $$",
        Some(RunWait { timeout_ms: 30_000, tail_bytes: 4096 }),
        60,
    )?;
    let outer_pid: u32 = match &body {
        CtlBody::RunDone { output, .. } => output
            .lines()
            .find_map(|l| l.trim().strip_prefix("TCOUTERPID ")?.trim().parse().ok())
            .ok_or_else(|| anyhow::anyhow!("outer pid marker not found in: {output:?}"))?,
        other => anyhow::bail!("pid probe failed: {other:?}"),
    };

    // Build the chain + identity: sudo su → cd / → fake claude (v2 beacon).
    c.send(&C2D::Input { id, bytes: b"sudo su\r".to_vec() })?;
    ssh_cli_poll_state(30, |s| {
        s.terminals.iter().any(|t| {
            t.id == id
                && t.nested_chain
                    .as_ref()
                    .is_some_and(|n| n.cmds == ["sudo su"])
        })
    })
    .map_err(|e| e.context("breadcrumb never opened"))?;
    c.send(&C2D::Input { id, bytes: b"cd /\r".to_vec() })?;
    std::thread::sleep(Duration::from_millis(400));
    c.send(&C2D::Input { id, bytes: b"claude\r".to_vec() })?;
    ssh_cli_poll_state(60, |s| {
        s.terminals.iter().any(|t| {
            t.id == id
                && t.inner_cli.as_ref().is_some_and(|cli| {
                    cli.adapter == "claude"
                        && cli.nested
                        && cli.resume_token.as_deref() == Some(sid_s.as_str())
                })
                && t.nested_chain
                    .as_ref()
                    .is_some_and(|n| n.cli_cwd.as_deref() == Some(std::path::Path::new("/")))
        })
    })
    .map_err(|e| e.context("nested beacon never minted the identity + cli_cwd"))?;

    // Link death from OUTSIDE (the field seam): kill the outer stand-in
    // shell as root — its whole session (sudo/su/claude) dies with the pty.
    let seam0 = daemon_log_len();
    run_wsl_sh(&format!("sudo -n kill -9 {outer_pid} 2>/dev/null; exit 0"))?;
    c.snapshot_until(30, |s| {
        s.terminals.iter().any(|t| t.id == id && t.reconnecting)
    })
    .map_err(|e| e.context("auto-reconnect never scheduled"))?;
    c.snapshot_until(90, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.status == TermStatus::Running && !t.reconnecting)
    })
    .map_err(|e| e.context("reconnect never resolved"))?;

    // JOB 2: the engine re-types the chain, then the composed resume step —
    // its very existence in the log proves the breadcrumb (sid + cli_cwd)
    // SURVIVED the seam into the relaunch (JOB 1), because it is composed
    // at launch from the persisted meta, before any fresh beacon.
    let resume_line = format!("resuming the inner CLI: cd '/' && claude --resume {sid}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if log_since(seam0).contains(&resume_line) {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "resume step never typed; log tail: {}",
            log_since(seam0).chars().rev().take(2000).collect::<String>().chars().rev().collect::<String>()
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    let slog = log_since(seam0);
    // JOB 1: the armed relaunch must NOT have retired the breadcrumb before
    // re-establishing it (the old first-pre clear — the tracking gap).
    let retire = slog.find("nested-shell breadcrumb retired");
    let reest = slog
        .find("nested chain re-established")
        .ok_or_else(|| anyhow::anyhow!("no re-establish completion line"))?;
    anyhow::ensure!(
        retire.is_none_or(|r| r > reest),
        "the trigger pre retired the breadcrumb (tracking gap regressed)"
    );
    // JOB 2 ground truth: the fake claude really ran — as root, in /, with
    // --resume <sid> (the argv log is written by the process itself).
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let argv = run_wsl_sh("cat /tmp/tc-nested-probe2/argv.log 2>/dev/null; exit 0")?;
        if argv
            .lines()
            .any(|l| l.contains("user=root") && l.contains("cwd=/ ") && l.contains(&format!("--resume {sid}")))
        {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "resumed claude argv proof never appeared: {argv:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    // JOB 1 attribution: the relaunched claude's beacon was ACCEPTED during
    // the re-opened episode (not diverted to the ordinary lane, not
    // dropped) — the forked sid makes the accept loggable and the identity
    // hand-off observable.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !log_since(seam0).contains(&format!("tcbeacon claude session {sid2} tagged nested")) {
        anyhow::ensure!(
            Instant::now() < deadline,
            "the re-established episode never accepted the forked-session beacon"
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    // State: breadcrumb + the FORKED identity present after the full cycle
    // (the next seam would resume sid2 — the live conversation).
    let sid2_s = sid2.to_string();
    ssh_cli_poll_state(30, |s| {
        s.terminals.iter().any(|t| {
            t.id == id
                && t.inner_cli.as_ref().is_some_and(|cli| {
                    cli.nested && cli.resume_token.as_deref() == Some(sid2_s.as_str())
                })
                && t.nested_chain
                    .as_ref()
                    .is_some_and(|n| n.cli_cwd.as_deref() == Some(std::path::Path::new("/")))
        })
    })
    .map_err(|e| e.context("breadcrumb/forked identity missing after the cycle"))?;
    // The seam notice reads the full-sequence wording (attach replay).
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    c.await_output(id, 30, |l| {
        l.contains("and resuming its claude session automatically")
    })
    .map_err(|e| e.context("full-sequence seam notice never rendered"))?;
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Delete every `__probe_*` terminal currently in the daemon's state. Runs
/// before the suite (sweeps leftovers from prior/failed runs) and after every
/// case (so cleanup happens even when a case fails or times out) — probe
/// terminals must never pollute the user's real sidebar.
/// Screenshot rig for Shiro report #1 (see run()'s hidden-verb match): the
/// same real composition as `case_launcher_claude_cwd`, but the terminal
/// survives (demo name, not `__probe_`-prefixed) for a GUI capture.
fn case_claude_cwd_demo_create() -> anyhow::Result<()> {
    let dir = std::path::PathBuf::from(
        std::env::var("TC_PROBE_CLAUDE_DIR")
            .map_err(|_| anyhow::anyhow!("set TC_PROBE_CLAUDE_DIR to the chosen directory"))?,
    );
    std::fs::create_dir_all(&dir)?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let (nt, _) = crate::gui::launcher::claude_dir_spec(&dir, None, &[])
        .expect("'claude' is a known tag");
    let name = nt.name.clone();
    c.send(&C2D::CreateTerminal { spec: nt })?;
    let state = c.snapshot_until(15, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == name && t.status == TermStatus::Running)
    })?;
    let meta = state.terminals.iter().find(|t| t.name == name).unwrap();
    anyhow::ensure!(meta.cwd == dir, "state cwd mismatch");
    println!("[claude_cwd_demo] created '{}' id={} cwd={}", name, meta.id, dir.display());
    Ok(())
}

/// Shiro report #1 end-to-end: the launcher's typed-path claude row picks
/// the session's working directory. The case drives the REAL composition fn
/// (`claude_dir_spec` — exactly what the row's activation sends) into a real
/// daemon spawn and proves the cwd at the PTY level. Contract with the
/// staged fake claude.exe: it prints `FAKECLAUDE_CWD=<process cwd>` and one
/// `FAKECLAUDE_ARG=<arg>` line per argv entry, then blocks on stdin (stays
/// Running until deleted).
fn case_launcher_claude_cwd() -> anyhow::Result<()> {
    if std::env::var("TC_PROBE_FAKE_CLAUDE").ok().as_deref() != Some("1") {
        return Err(skip(
            "needs a fake claude.exe FIRST on the daemon's PATH (opt in with \
             TC_PROBE_FAKE_CLAUDE=1 on such a rig)"
            .into(),
        ));
    }
    let dir =
        std::env::temp_dir().join(format!("tcprobe-claude-cwd-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;

    // The REAL launcher composition — the typed-path claude row's activation.
    let (mut nt, sp) = crate::gui::launcher::claude_dir_spec(&dir, None, &[])
        .expect("'claude' is a known tag");
    anyhow::ensure!(
        sp.kind_tag == "claude" && sp.cwd == dir,
        "the recorded SpawnSpec must carry the chosen dir"
    );
    let sid = match &nt.kind {
        TermKind::Claude { session_id, .. } => *session_id,
        _ => anyhow::bail!("claude_dir_spec must compose a Claude-kind terminal"),
    };
    nt.name = "__probe_claude_cwd__".into(); // sweepable
    c.send(&C2D::CreateTerminal { spec: nt })?;
    let state = c.snapshot_until(15, |s| {
        s.terminals
            .iter()
            .any(|t| t.name == "__probe_claude_cwd__" && t.status == TermStatus::Running)
    })?;
    let meta = state
        .terminals
        .iter()
        .find(|t| t.name == "__probe_claude_cwd__")
        .unwrap();
    let id = meta.id;
    anyhow::ensure!(
        meta.cwd == dir,
        "the state (every cwd display surface reads it) must record the chosen dir"
    );

    // PTY-level proof: the launched process's OWN idea of its cwd, plus the
    // launch_command lane (a fresh `--session-id <sid>` composed per spawn).
    c.send(&C2D::Attach { id, cols: 160, rows: 40 })?;
    let want_cwd = format!("FAKECLAUDE_CWD={}", dir.display());
    let want_sid = format!("FAKECLAUDE_ARG={sid}");
    let mut collected = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        anyhow::ensure!(
            Instant::now() < deadline,
            "fake claude never printed `{want_cwd}` + `{want_sid}` \
             (got {} bytes)",
            collected.len()
        );
        match c.recv() {
            Ok(D2C::Replay { id: rid, bytes }) | Ok(D2C::Output { id: rid, bytes })
                if rid == id =>
            {
                collected.extend_from_slice(&bytes);
                let text = String::from_utf8_lossy(&collected).replace("\r\n", "\n");
                if text.contains(&want_cwd) && text.contains(&want_sid) {
                    break;
                }
            }
            _ => {}
        }
    }
    delete_terminal(&mut c, id);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn sweep_probes() {
    let Ok(mut c) = Conn::open() else { return };
    let Ok(state) = c.first_snapshot() else { return };
    let mut deleted = false;
    for t in &state.terminals {
        if t.name.starts_with("__probe_") {
            let _ = c.send(&C2D::DeleteTerminal { id: t.id });
            deleted = true;
        }
    }
    if deleted {
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// r2 roll (probe policy): the daemon-killing/restarting cases target
/// whatever daemon THIS data dir's daemon.json names. Against the installed
/// daemon that is the user's live workspace — a hard TerminateProcess (or a
/// shutdown+respawn) plus flood/restore churn on real sessions. The standing
/// rule ("never probe the user's live daemon") was enforced only by operator
/// discipline; this makes it structural: such cases SKIP unless the data dir
/// is overridden (TC_DATA_DIR staging daemon) or the operator explicitly
/// opts in with TC_PROBE_LIVE=1.
fn ensure_isolated_daemon(what: &str) -> anyhow::Result<()> {
    if crate::state::data_dir_overridden()
        || std::env::var("TC_PROBE_LIVE").is_ok_and(|v| v == "1")
    {
        return Ok(());
    }
    Err(skip(format!(
        "{what} kills/restarts the daemon this data dir points at — refusing against \
         the installed daemon (run with TC_DATA_DIR staging, or TC_PROBE_LIVE=1 to override)"
    )))
}

/// Is an OpenSSH client available? `case_nested_death_reinstate` drives a
/// REAL ssh to get a real 255; without one the case skips honestly.
fn ssh_client_present() -> bool {
    std::env::var_os("PATH")
        .map(|p| {
            std::env::split_paths(&p).any(|d| d.join("ssh.exe").is_file())
        })
        .unwrap_or(false)
}

/// typed-ssh-nested, cmd lane (field report, second user): a crossing opener
/// run in a **cmd.exe** terminal must open a nested-shell episode.
///
/// Pre-fix it did not, and could not: `open_nested_chain` fires only from
/// `track_hook_exec`, i.e. only from an EXEC hook, and cmd.exe has no exec
/// hook at all (`bootstrap::cmd_prompt_value` — a `PROMPT` macro is the only
/// per-prompt code cmd has and it cannot carry a payload). So every `ssh …`
/// he ran inside cmd was invisible: no breadcrumb, no hook injection, no
/// recovery. His four terminals all show `nested_chain: null` after 16-hour
/// ssh sessions. v0.1.15's `pwsh_typed_nested_hooks` covered the pwsh lane
/// only, which is why this went unnoticed.
///
/// The SubmitCommand ledger is cmd's substitute for the exec hook and carries
/// the same fact. `wsl -d <distro>` stands in for `ssh host` — the same two
/// classifiers (`nested_shell_cmd` + `crosses_to_posix`) accept both, and it
/// needs no network or credentials.
fn case_cmd_nested_episode() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let opener = format!("wsl -d {distro}");
    anyhow::ensure!(
        crate::daemon::tracker::nested_shell_cmd(&opener)
            && crate::daemon::tracker::crosses_to_posix(&opener),
        "the probe's own opener must classify as a crossing nested shell"
    );
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_cmd_terminal(&mut c, "__probe_cmd_nest__", "C:\\")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 9700u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 60)?;

    // No episode yet — the terminal is a plain hooked cmd.
    let snap = c.snapshot_until(10, |s| s.terminals.iter().any(|t| t.id == id))?;
    anyhow::ensure!(
        snap.terminals
            .iter()
            .find(|t| t.id == id)
            .is_some_and(|t| t.nested_chain.is_none()),
        "a fresh cmd terminal must carry no breadcrumb"
    );

    // The crossing opener, through the ledger the composer uses.
    c.send(&C2D::SubmitCommand {
        id,
        cmd: opener.clone(),
        write: true,
    })?;

    // THE REGRESSION: pre-fix this snapshot never arrives.
    let snap = c.snapshot_until(45, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.nested_chain.is_some())
    })?;
    let chain = snap
        .terminals
        .iter()
        .find(|t| t.id == id)
        .and_then(|t| t.nested_chain.clone())
        .expect("breadcrumb");
    anyhow::ensure!(
        chain.cmds == vec![opener.clone()],
        "the breadcrumb must record the opener VERBATIM, got {:?}",
        chain.cmds
    );
    let log = log_since(log0);
    anyhow::ensure!(
        log.contains(&format!("nested-shell episode opened ({opener})")),
        "a crossing opener submitted in a cmd terminal must open an episode: {:?}",
        log.lines()
            .filter(|l| l.contains("nested"))
            .collect::<Vec<_>>()
    );

    // Leaving it the ordinary way retires the breadcrumb — a deliberate exit
    // keeps today's behaviour exactly (cmd reports no exit status at all, so
    // the death verdict can never fire here; see `nested_end_verdict`).
    c.send(&C2D::Input {
        id,
        bytes: b"exit\r".to_vec(),
    })?;
    c.snapshot_until(45, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.nested_chain.is_none())
    })?;
    let log = log_since(log0);
    anyhow::ensure!(
        !log.contains("nested shell died under a live outer shell"),
        "a cmd terminal must NEVER auto-replay: it has no exit status to judge"
    );
    Ok(())
}

/// nested-death reinstate, H1: a FIRST connect that fails is a failed
/// command, not a dropped link, and must never be replayed.
///
/// ssh exits 255 for an unresolvable host, a refused connection, a rejected
/// key and a host-key failure exactly as it does for a dropped link. v0.1.19
/// replayed all of them — a typo'd `ssh usr@hots` was retyped into the
/// user's shell at 2s, 10s, then forever, and a revoked key produced failed
/// logins fast enough to trip fail2ban. (This case used to REQUIRE that
/// replay, twice.) The opener carries a quoted path with spaces, the field
/// shape, so it still classifies as a crossing nested shell.
fn case_nested_failed_connect_is_not_a_death() -> anyhow::Result<()> {
    if !ssh_client_present() {
        return Err(skip("no ssh.exe on PATH".into()));
    }
    let opener = concat!(
        r#"ssh -i "C:\tc probe keys\nosuch.pem" "#,
        "-o BatchMode=yes -o ConnectTimeout=2 ",
        "tc-probe-nosuchhost.invalid"
    )
    .to_string();
    anyhow::ensure!(
        crate::daemon::tracker::nested_shell_cmd(&opener)
            && crate::daemon::tracker::crosses_to_posix(&opener),
        "the probe's own opener must classify as a crossing nested shell"
    );

    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_nest_failconnect__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 9800u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(400));

    c.send(&C2D::Input {
        id,
        bytes: format!("{opener}\r").into_bytes(),
    })?;
    // The episode opens at exec time (that part is right — it is how the
    // injection gets armed), then ssh fails and the outer prompt returns.
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let log = log_since(log0);
        if log.contains("before its shell was ever reached") {
            break;
        }
        anyhow::ensure!(
            !log.contains("nested shell died under a live outer shell"),
            "a failed FIRST connect was armed for replay: {:?}",
            log.lines().filter(|l| l.contains("nested")).collect::<Vec<_>>()
        );
        anyhow::ensure!(
            Instant::now() < deadline,
            "the failed connect was never judged: {:?}",
            log.lines().filter(|l| l.contains("nested")).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    // The breadcrumb retires, and nothing is typed on the ladder's first
    // rungs either (2s, then 10s).
    c.snapshot_until(30, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.nested_chain.is_none())
    })?;
    std::thread::sleep(Duration::from_secs(4));
    let log = log_since(log0);
    anyhow::ensure!(
        !log.contains("nested shell died under a live outer shell"),
        "a failed FIRST connect must never be replayed"
    );
    anyhow::ensure!(
        log.matches("nested-shell episode opened").count() == 1,
        "the opener was typed again: {:?}",
        log.lines().filter(|l| l.contains("episode opened")).collect::<Vec<_>>()
    );
    Ok(())
}

/// nested-death reinstate (field report, second user): when the link under
/// an ESTABLISHED nested ssh dies while the outer shell stays alive, Pulse
/// puts the nested world back, replaying the opener verbatim — and a replay
/// the server REJECTS ends the ladder instead of feeding fail2ban.
///
/// Needs a real sshd (`TC_COMP_SSH_RIG=<a complete ssh opener>`, the same
/// disposable rig `nested_completion` uses): "established" means the far
/// side's shell was reached and hooked, which no stand-in can fake. The link
/// is killed from the far side (`kill -9 $PPID` takes down the session's
/// sshd), so ssh exits 255 exactly as on a dropped connection.
fn case_nested_death_reinstate() -> anyhow::Result<()> {
    let opener = match std::env::var("TC_COMP_SSH_RIG") {
        Ok(o) if !o.trim().is_empty() => o.trim().to_string(),
        _ => {
            return Err(skip(
                "needs a real sshd: set TC_COMP_SSH_RIG to a complete ssh opener".into(),
            ))
        }
    };
    // BatchMode: when the key is taken away below, the refusal must be the
    // immediate "Permission denied (publickey…)" an unattended ladder meets,
    // not a password prompt (the re-establish engine already stops at those).
    let opener = opener.replacen("ssh ", "ssh -o BatchMode=yes ", 1);
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_nest_death__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 9850u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(400));
    let hooked = |n: usize| -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let log = log_since(log0);
            if log.matches("nested shell hooked (depth 1").count() >= n {
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "nested shell hook #{n} never arrived: {:?}",
                log.lines().filter(|l| l.contains("nested")).collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(300));
        }
    };

    // Reach the far side.
    c.send(&C2D::Input {
        id,
        bytes: format!("{opener}\r").into_bytes(),
    })?;
    hooked(1)?;
    std::thread::sleep(Duration::from_millis(800));

    // Drop the link from the far side: ssh exits 255, the outer shell lives.
    c.send(&C2D::Input {
        id,
        bytes: b"kill -9 $PPID\r".to_vec(),
    })?;
    // An ESTABLISHED session's death is replayed — verbatim — and the replay
    // reaches the far side again, which resets the ladder.
    hooked(2)?;
    let log = log_since(log0);
    anyhow::ensure!(
        log.contains("nested shell died under a live outer shell"),
        "an established session's dropped link must be replayed"
    );
    anyhow::ensure!(
        log.contains(&format!("verbatim: {opener}")),
        "the replay must name the opener byte-exact"
    );
    anyhow::ensure!(
        log.contains("nested replay ladder reset"),
        "a replay that came back must reset its ladder"
    );
    std::thread::sleep(Duration::from_millis(800));

    // THE AUTH WALL: take the key away, drop the link again. The replay is
    // refused ("Permission denied (publickey)", exit 255), and the ladder
    // must stop right there. The key comes back by itself 8s later, so the
    // rig stays usable — and no later rung may use it.
    let died_before = log_since(log0).matches("nested shell died under a live outer shell").count();
    c.send(&C2D::Input {
        id,
        bytes: b"setsid sh -c 'sleep 8; mv ~/.ssh/ak.tc-probe ~/.ssh/authorized_keys' >/dev/null 2>&1 </dev/null & mv ~/.ssh/authorized_keys ~/.ssh/ak.tc-probe && kill -9 $PPID\r".to_vec(),
    })?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let log = log_since(log0);
        if log.contains("nested ssh was refused") {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "a refused replay must stop the ladder: {:?}",
            log.lines().filter(|l| l.contains("nested")).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    // Past the key's return and the next rungs (2s, 10s): no further replay.
    std::thread::sleep(Duration::from_secs(14));
    let log = log_since(log0);
    anyhow::ensure!(
        log.matches("nested shell died under a live outer shell").count() == died_before + 1,
        "the ladder kept replaying after the server refused the key: {:?}",
        log.lines().filter(|l| l.contains("nested shell died")).collect::<Vec<_>>()
    );
    anyhow::ensure!(
        !log.contains("(attempt 2,"),
        "a rejected key must never reach a second rung"
    );
    delete_terminal(&mut c, id);
    Ok(())
}

/// nested-death reinstate, the other half: a DELIBERATE exit must keep
/// today's behaviour exactly — the breadcrumb retires and nothing is ever
/// replayed. A session the user closed on purpose must never come back.
fn case_nested_exit_is_not_a_death() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let opener = format!("wsl -d {distro}");
    let log0 = daemon_log_len();
    let master = master_token()?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_nest_exit__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 9900u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(400));

    c.send(&C2D::Input {
        id,
        bytes: format!("{opener}\r").into_bytes(),
    })?;
    c.snapshot_until(60, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.nested_chain.is_some())
    })?;
    // Give the nested shell a moment to finish hooking, then leave on purpose.
    std::thread::sleep(Duration::from_secs(2));
    c.send(&C2D::Input {
        id,
        bytes: b"exit\r".to_vec(),
    })?;

    // The breadcrumb retires, exactly as before this feature.
    c.snapshot_until(60, |s| {
        s.terminals
            .iter()
            .any(|t| t.id == id && t.nested_chain.is_none())
    })?;
    let log = log_since(log0);
    anyhow::ensure!(
        !log.contains("nested shell died under a live outer shell"),
        "a deliberate exit must NEVER arm a replay: {:?}",
        log.lines()
            .filter(|l| l.contains("nested"))
            .collect::<Vec<_>>()
    );
    anyhow::ensure!(
        log.contains("nested-shell breadcrumb retired"),
        "a deliberate exit must retire the breadcrumb as it always did"
    );
    Ok(())
}

// ─────────────────────────── remote persistence ───────────────────────────

/// The rig the held-session probes run against: `TC_PERSIST_RIG` = the ssh
/// args of a DISPOSABLE Linux host with key auth and a passwordless-sudo
/// user (space separated, e.g. `-i C:\rig\key -o UserKnownHostsFile=C:\rig\kh
/// -p 2298 tester@127.0.0.1`). Never a real host: the probes run `sudo su`,
/// kill the session holder and end sessions there. SKIPs without it.
fn persist_rig() -> Option<Vec<String>> {
    let v = std::env::var("TC_PERSIST_RIG").ok()?;
    let args: Vec<String> = v.split_whitespace().map(str::to_string).collect();
    (!args.is_empty()).then_some(args)
}

/// TerminateProcess every ssh.exe the daemon spawned (an abrupt link death
/// — what a dead Wi-Fi or a closed lid does to the transport).
fn kill_daemon_ssh_children() -> anyhow::Result<usize> {
    let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let kids: Vec<u32> = crate::daemon::procinfo::snapshot_processes()
        .into_iter()
        .filter(|(_, ppid, exe)| *ppid == info.pid && exe.eq_ignore_ascii_case("ssh.exe"))
        .map(|(pid, _, _)| pid)
        .collect();
    for pid in &kids {
        crate::ssh_transport::kill_pid(*pid);
    }
    Ok(kids.len())
}

fn screen_lines(ctl: &mut Conn, rid: &mut u64, id: Uuid) -> anyhow::Result<Vec<String>> {
    *rid += 1;
    match ctl.ctl(*rid, CtlRequest::ReadScreen { id }, 10)? {
        CtlBody::Screen { lines, .. } => Ok(lines),
        other => anyhow::bail!("ReadScreen returned {other:?}"),
    }
}

/// Poll the daemon mirror until `pred` holds on its screen.
fn await_screen(
    ctl: &mut Conn,
    rid: &mut u64,
    id: Uuid,
    secs: u64,
    what: &str,
    pred: impl Fn(&[String]) -> bool,
) -> anyhow::Result<Vec<String>> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let lines = screen_lines(ctl, rid, id)?;
        if pred(&lines) {
            return Ok(lines);
        }
        anyhow::ensure!(Instant::now() < deadline, "{what} never showed on screen:\n{}", lines.join("\n"));
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn last_nonblank(lines: &[String]) -> String {
    lines
        .iter()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim_end().to_string())
        .unwrap_or_default()
}

fn ctl_term(ctl: &mut Conn, rid: &mut u64, id: Uuid) -> anyhow::Result<crate::protocol::CtlTerm> {
    *rid += 1;
    match ctl.ctl(*rid, CtlRequest::List, 20)? {
        CtlBody::Listing { terminals, .. } => terminals
            .into_iter()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow::anyhow!("terminal {id} not listed")),
        other => anyhow::bail!("List returned {other:?}"),
    }
}

/// Wait for `needle` in daemon.log after `from`.
fn await_log(from: u64, secs: u64, needle: &str) -> anyhow::Result<String> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let log = log_since(from);
        if log.contains(needle) {
            return Ok(log);
        }
        anyhow::ensure!(Instant::now() < deadline, "daemon.log never said {needle:?}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// R16 (A8, Astra 16b): wait until terminal `id`'s NEXT nested hook
/// injection after `anchor` (a line of that terminal) is ACKNOWLEDGED — the
/// shell hooked, or its "no hooks here" stand-down — or, when the shell in
/// front acknowledged ITSELF (its own "block hooks active" after the
/// anchor), until the injection still pending is retired after that —
/// judged on that terminal's own lines only. A bare "stopped" (no
/// acknowledgement) or another terminal's line never counts. When the daemon's lines carry the
/// injection's serial (`#N` — a format B2 may add), the resolution must name
/// the same one.
fn wait_injection_acked(from: u64, id: Uuid, anchor: &str, secs: u64) -> anyhow::Result<String> {
    let mine = format!("terminal {id}: ");
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let log = log_since(from);
        let lines: Vec<&str> = log.lines().filter(|l| l.contains(&mine)).collect();
        let after: Vec<&str> = lines.iter().position(|l| l.contains(anchor)).map(|i| lines[i + 1..].to_vec()).unwrap_or_default();
        if let Some(armed) = after.iter().position(|l| l.contains("nested hook injection armed")) {
            let serial = |l: &str| l.split("injection #").nth(1).and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next()).map(str::to_string);
            let want = serial(after[armed]);
            let acked = after[armed + 1..].iter().find(|l| {
                (l.contains("nested shell hooked (depth") || l.contains("nested hook injection stood down")) && (want.is_none() || serial(l) == want)
            });
            if let Some(l) = acked {
                return Ok(l.to_string());
            }
        }
        // The shell in front reported ITS OWN hooks (a live acknowledgement
        // of that very shell: "block hooks active") and the injection still
        // pending for it was retired after that: nothing waits on input any
        // more — the shell reads it.
        if let Some(own) = after.iter().position(|l| l.contains("block hooks active")) {
            if let Some(l) = after[own + 1..].iter().find(|l| l.contains("nested hook injection stopped")) {
                return Ok(l.to_string());
            }
        }
        anyhow::ensure!(Instant::now() < deadline, "terminal {id}: the injection after {anchor:?} was never acknowledged:\n{}", after.join("\n"));
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// REMOTE PERSISTENCE — the headline and invariants 1, 2 and 5, against a
/// real sshd (`TC_PERSIST_RIG`):
///
///   - a Pulse ssh terminal runs inside a session holder; `sudo su`, then a
///     CANARY (`cat > file`: every byte anyone types lands in the file);
///   - the link dies abruptly (ssh.exe TerminateProcess'd) → the reconnect
///     REATTACHES: same root shell, the canary's block still open, and the
///     canary file EMPTY — nothing (no `sudo su`, no launch line, no hook
///     injection) was typed into the running program (invariant 1);
///   - the holder is killed remotely (a server reboot, as far as Pulse can
///     tell) → the next reconnect finds it gone and falls back to exactly
///     today's behaviour: F2 re-types `sudo su` into the FRESH shell
///     (invariant 2);
///   - `exit` twice ends the session: Dead, never reconnecting, the holder
///     gone (invariant 5).
fn case_held_ssh() -> anyhow::Result<()> {
    let Some(rig) = persist_rig() else {
        return Err(skip(
            "no TC_PERSIST_RIG (ssh args of a disposable key-auth host with passwordless sudo)".into(),
        ));
    };
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let args: Vec<&str> = rig.iter().map(String::as_str).collect();
    let id = create_ssh_terminal(&mut c, "__probe_held_ssh__", &args)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 9100u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    let log = await_log(log0, 10, "new held session")?;
    anyhow::ensure!(!log.contains("not persistent"), "the rig session is not held:\n{log}");

    // sudo su → a hooked root shell (nested injection runs as today).
    let log1 = daemon_log_len();
    ctl_send(&mut ctl, &mut rid, id, b"sudo su\r")?;
    await_screen(&mut ctl, &mut rid, id, 20, "the root prompt", |l| last_nonblank(l).ends_with('#'))?;
    await_log(log1, 20, "nested hook payload written")?;
    std::thread::sleep(Duration::from_millis(800));
    let canary = format!("/tmp/pulse-canary-{}", &id.simple().to_string()[..8]);
    ctl_send(&mut ctl, &mut rid, id, format!("echo ROOT1=$$; cat > {canary}\r").as_bytes())?;
    let before = await_screen(&mut ctl, &mut rid, id, 15, "ROOT1", |l| l.iter().any(|x| x.starts_with("ROOT1=")))?;
    let root1 = before.iter().find_map(|l| l.strip_prefix("ROOT1=")).unwrap_or("").trim().to_string();
    std::thread::sleep(Duration::from_millis(1500)); // the open block + a durable mark
    // The rig's root shell is bash, so the injected nested hooks report the
    // canary as the open block.
    let open = ctl_term(&mut ctl, &mut rid, id)?.open_block.map(|b| b.cmd);
    anyhow::ensure!(
        open.as_deref().is_some_and(|c| c.contains("cat >")),
        "the canary is not the open block (is the rig's root shell bash?): {open:?}"
    );

    // ── 1. link death → REATTACH, nothing typed.
    let log2 = daemon_log_len();
    anyhow::ensure!(kill_daemon_ssh_children()? >= 1, "no ssh.exe to kill");
    // While the link is down (the first reconnect rung is 2s away) the
    // still-running remote program keeps its OPEN block — a dead link is not
    // a finished command.
    await_log(log2, 10, "auto-reconnect in")?;
    let gap = ctl_term(&mut ctl, &mut rid, id)?;
    anyhow::ensure!(
        gap.open_block.as_ref().is_some_and(|b| b.cmd.contains("cat >")),
        "the link death closed the remote program's block: {:?} (status {})",
        gap.open_block.map(|b| b.cmd),
        gap.status
    );
    await_log(log2, 60, "REATTACHED to the held session")?;
    std::thread::sleep(Duration::from_secs(4)); // any (wrong) F2 / injection would have typed by now
    let t = ctl_term(&mut ctl, &mut rid, id)?;
    anyhow::ensure!(t.status == "running", "not running after the reattach: {}", t.status);
    anyhow::ensure!(
        t.open_block.as_ref().is_some_and(|b| b.cmd.contains("cat >")),
        "the reattach closed the canary's block: {:?}",
        t.open_block.map(|b| b.cmd)
    );
    let late = log_since(log2);
    for forbidden in [
        "nested chain re-establish armed",
        "typing step",
        "injecting Pulse hooks",
        "block hook with wrong token rejected",
    ] {
        anyhow::ensure!(!late.contains(forbidden), "after the reattach the daemon logged {forbidden:?}:\n{late}");
    }
    // End the canary (EOF) and read what it captured: it must be EMPTY.
    ctl_send(&mut ctl, &mut rid, id, b"\x04")?;
    await_screen(&mut ctl, &mut rid, id, 15, "the root prompt after the canary", |l| last_nonblank(l).ends_with('#'))?;
    ctl_send(&mut ctl, &mut rid, id, format!("echo CANARY=$(wc -c < {canary}) ROOT2=$$ ME=$(whoami)\r").as_bytes())?;
    let after = await_screen(&mut ctl, &mut rid, id, 15, "CANARY", |l| l.iter().any(|x| x.starts_with("CANARY=")))?;
    let line = after.iter().find(|l| l.starts_with("CANARY=")).cloned().unwrap_or_default();
    anyhow::ensure!(
        line.starts_with("CANARY=0 "),
        "bytes were typed into the reattached program: {line}"
    );
    anyhow::ensure!(
        line.contains(&format!("ROOT2={root1} ")) && line.contains("ME=root"),
        "not the same root shell after the reattach: {line} (was ROOT1={root1})"
    );
    // The nested token survived (no rotation): the root shell's prompt hook
    // closed the canary's block.
    std::thread::sleep(Duration::from_millis(800));
    anyhow::ensure!(
        ctl_term(&mut ctl, &mut rid, id)?.open_block.is_none(),
        "the root shell's hooks were not accepted after the reattach (rotated token?)"
    );

    // ── 1b. the re-delivery window types NOTHING: `sudo su` started right
    // before the link died (after the last checkpoint) is re-delivered in
    // the image — its exec hook must not arm a hook injection into the
    // (live, reattached) root shell.
    ctl_send(&mut ctl, &mut rid, id, b"exit\r")?;
    await_screen(&mut ctl, &mut rid, id, 15, "the login prompt", |l| last_nonblank(l).ends_with('$'))?;

    // ── 1c. an exec that ran UNSEEN — `sudo su` read as type-ahead after a
    // short sleep, while the link was already down — comes back in the
    // reattach image. A re-delivered exec is history: no episode opens and
    // nothing (no hook injection) is typed into the reattached shell.
    std::thread::sleep(Duration::from_millis(2600)); // a durable, idle checkpoint at the bare prompt
    let log1c = daemon_log_len();
    ctl_send(&mut ctl, &mut rid, id, b"sleep 1.5\rsudo su\r")?;
    // Kill once the sleep is known to run remotely (its exec hook arrived):
    // `sudo su` then execs ~1.5 s later, inside the reconnect's 2 s wait.
    let t1c = Instant::now();
    while !ctl_term(&mut ctl, &mut rid, id)?.open_block.is_some_and(|b| b.cmd.contains("sleep 1.5")) {
        anyhow::ensure!(t1c.elapsed() < Duration::from_secs(1), "the sleep's exec hook never arrived (1c)");
        std::thread::sleep(Duration::from_millis(15));
    }
    anyhow::ensure!(kill_daemon_ssh_children()? >= 1, "no ssh.exe to kill (1c)");
    let reattached = await_log(log1c, 60, "REATTACHED to the held session")?;
    let (before, _) = reattached.split_at(reattached.find("REATTACHED to the held session").unwrap_or(0));
    anyhow::ensure!(
        !before.contains("episode opened (sudo su)") && redelivered_hooks(&reattached) >= 1,
        "1c did not exercise the re-delivery window (the exec was seen live):\n{reattached}"
    );
    let since_reattach = daemon_log_len();
    std::thread::sleep(Duration::from_secs(5));
    let late = log_since(since_reattach);
    anyhow::ensure!(
        !late.contains("episode opened") && !late.contains("injecting Pulse hooks") && !late.contains("nested hook injection armed") && !late.contains("typing step"),
        "a re-delivered (unseen) exec acted on the reattached shell:\n{reattached}\n---\n{late}"
    );
    await_screen(&mut ctl, &mut rid, id, 15, "the unhooked root prompt (1c)", |l| last_nonblank(l).ends_with('#'))?;
    ctl_send(&mut ctl, &mut rid, id, b"exit\r")?;
    await_screen(&mut ctl, &mut rid, id, 15, "the login prompt (1c)", |l| last_nonblank(l).ends_with('$'))?;

    std::thread::sleep(Duration::from_millis(2600)); // a durable, idle checkpoint at the bare prompt
    let log1b = daemon_log_len();
    ctl_send(&mut ctl, &mut rid, id, b"sudo su\r")?;
    await_log(log1b, 10, "nested-shell episode opened (sudo su)")?;
    anyhow::ensure!(kill_daemon_ssh_children()? >= 1, "no ssh.exe to kill (1b)");
    let reattached = await_log(log1b, 60, "REATTACHED to the held session")?;
    let since_reattach = daemon_log_len();
    std::thread::sleep(Duration::from_secs(5));
    let late = log_since(since_reattach);
    anyhow::ensure!(
        !late.contains("injecting Pulse hooks") && !late.contains("nested hook injection armed") && !late.contains("typing step"),
        "a re-delivered exec typed into the reattached shell:\n{reattached}\n---\n{late}"
    );
    await_screen(&mut ctl, &mut rid, id, 15, "the root prompt (1b)", |l| last_nonblank(l).ends_with('#'))?;
    ctl_send(&mut ctl, &mut rid, id, b"echo WHO1B=$(whoami)\r")?;
    await_screen(&mut ctl, &mut rid, id, 15, "WHO1B=root", |l| l.iter().any(|x| x.starts_with("WHO1B=root")))?;

    // ── 2. the holder is gone (server restarted) → today's fallback.
    let log3 = daemon_log_len();
    ctl_send(&mut ctl, &mut rid, id, format!("pkill -9 -f 'pulse-hold attach.*--id {}'\r", hold_id_of(id)).as_bytes())?;
    await_log(log3, 90, "the held session was gone")?;
    await_log(log3, 60, "typing step 1/1: sudo su")?;
    await_screen(&mut ctl, &mut rid, id, 60, "the re-established root prompt", |l| last_nonblank(l).ends_with('#'))?;
    ctl_send(&mut ctl, &mut rid, id, b"echo WHO=$(whoami)\r")?;
    await_screen(&mut ctl, &mut rid, id, 15, "WHO=root", |l| l.iter().any(|x| x.starts_with("WHO=root")))?;

    // ── 2b. the holder is gone AND the user types while it reconnects: the
    // user is driving — the chain re-establish must not type `sudo su`
    // onto (or after) what they typed.
    let log2b = daemon_log_len();
    ctl_send(&mut ctl, &mut rid, id, format!("pkill -9 -f 'pulse-hold attach.*--id {}'\r", hold_id_of(id)).as_bytes())?;
    // ONE key, typed while the link is down (the 2 s reconnect wait: no
    // session at all) — the user is driving from that moment on.
    await_log(log2b, 30, "auto-reconnect in")?;
    anyhow::ensure!(
        !log_since(log2b).contains("ssh reconnect attempt"),
        "2b: the reconnect started before the key could be typed in the down window"
    );
    c.send(&C2D::Input { id, bytes: b"x".to_vec() })?;
    await_log(log2b, 30, "the held session was gone")?;
    std::thread::sleep(Duration::from_secs(5));
    let after2b = log_since(log2b);
    anyhow::ensure!(
        !after2b.contains("typing step"),
        "the chain re-establish typed after the user typed while connecting:\n{after2b}"
    );
    anyhow::ensure!(after2b.contains("you typed while it connected"), "the type-ahead was not seen:\n{after2b}");
    ctl_send(&mut ctl, &mut rid, id, b"\x15echo WHO2B=$(whoami)\r")?;
    await_screen(&mut ctl, &mut rid, id, 15, "WHO2B=tester", |l| l.iter().any(|x| x.starts_with("WHO2B=") && !x.contains("root")))?;

    // ── 5. a deliberate exit ends it: no reconnect, holder gone — even
    // right after a large burst of output (its `hexit` arrives behind the
    // burst, possibly after ssh has already exited).
    let log4 = daemon_log_len();
    // A NON-zero status on purpose: today's ladder reads any non-zero ssh
    // exit as a possible link death; only the holder's `hexit` tells it the
    // session ended deliberately.
    ctl_send(&mut ctl, &mut rid, id, b"seq 1 400000; exit 3\r")?;
    c.snapshot_until(20, |s| {
        s.terminals.iter().any(|t| t.id == id && t.status == TermStatus::Dead)
    })?;
    await_log(log4, 10, "the remote session ended")?;
    std::thread::sleep(Duration::from_secs(5));
    let t = ctl_term(&mut ctl, &mut rid, id)?;
    anyhow::ensure!(t.status == "dead", "an exited held session came back: {}", t.status);
    anyhow::ensure!(
        !log_since(log4).contains("auto-reconnect in"),
        "a deliberate exit scheduled a reconnect"
    );

    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// TerminateProcess every ssh.exe a shell the daemon spawned started (the
/// link death of a TYPED ssh inside a pwsh/cmd tab).
fn kill_daemon_shell_ssh() -> anyhow::Result<usize> {
    let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let procs = crate::daemon::procinfo::snapshot_processes();
    let shells: Vec<u32> = procs
        .iter()
        .filter(|(_, ppid, exe)| *ppid == info.pid && ["powershell.exe", "pwsh.exe", "cmd.exe"].iter().any(|e| exe.eq_ignore_ascii_case(e)))
        .map(|(pid, _, _)| *pid)
        .collect();
    let kids: Vec<u32> = procs
        .iter()
        .filter(|(_, ppid, exe)| shells.contains(ppid) && exe.eq_ignore_ascii_case("ssh.exe"))
        .map(|(pid, _, _)| *pid)
        .collect();
    for pid in &kids {
        // Exit 255: what ssh itself reports when its connection drops.
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
        // SAFETY: plain Win32 calls on a pid just listed; handle closed.
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, *pid) {
                let _ = TerminateProcess(h, 255);
                let _ = CloseHandle(h);
            }
        }
    }
    Ok(kids.len())
}

/// remote-persistence round 1: the TYPED lane end to end — a typed `ssh`
/// in a pwsh tab, promoted after consent, `sudo su`, link death, the
/// opener replayed, REATTACH: the root shell's hooks are accepted (its
/// token subtree restored), completion works, nothing re-typed; then a
/// deliberate `exit 255` is NOT replayed (ssh's 255 reads like a dead link).
fn case_typed_held_ssh() -> anyhow::Result<()> {
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (ssh args of a disposable key-auth host with passwordless sudo)".into()));
    };
    let opener = format!("ssh {}", rig.join(" "));
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_typed_held__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 9600u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(500));
    // LOCAL history before the episode: the typed splice must keep it.
    c.send(&C2D::Input { id, bytes: b"Write-Output ('LOC' + 'AL0=' + 42)\r".to_vec() })?;
    await_screen(&mut ctl, &mut rid, id, 15, "LOCAL0", |l| l.iter().any(|x| x.starts_with("LOCAL0=42")))?;
    std::thread::sleep(Duration::from_millis(300));
    c.send(&C2D::Input { id, bytes: format!("{opener}\r").into_bytes() })?;
    await_log(log0, 60, "nested shell hooked (depth 1")?;
    // Ask once (the probe's data dir has no answer for this host yet), then
    // allow — through the ctl verb the sidebar menu uses.
    std::thread::sleep(Duration::from_millis(800));
    rid += 1;
    match ctl.ctl(rid, CtlRequest::PersistHost { id, allow: true, host: None }, 20)? {
        CtlBody::Done => {}
        other => anyhow::bail!("PersistHost returned {other:?}"),
    }
    await_log(log0, 120, "new held session")?;
    await_screen(&mut ctl, &mut rid, id, 30, "the promoted prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_millis(800));
    let log1 = daemon_log_len();
    c.send(&C2D::Input { id, bytes: b"sudo su\r".to_vec() })?;
    await_log(log1, 30, "nested shell hooked (depth 2")?;
    await_screen(&mut ctl, &mut rid, id, 20, "the root prompt", |l| last_nonblank(l).ends_with('#'))?;
    std::thread::sleep(Duration::from_millis(600));
    c.send(&C2D::Input { id, bytes: b"echo ROOT1=$$\r".to_vec() })?;
    let before = await_screen(&mut ctl, &mut rid, id, 15, "ROOT1", |l| l.iter().any(|x| x.starts_with("ROOT1=")))?;
    let root1 = before.iter().find_map(|l| l.strip_prefix("ROOT1=")).unwrap_or("").trim().to_string();
    std::thread::sleep(Duration::from_millis(2800)); // a durable, idle checkpoint (tokens included)
    // A REMOTE command running when the link dies, printing past that
    // checkpoint (never idle for a mark): the tab journal has its output AND
    // the holder's image re-sends it — the splice must leave it there once.
    // (Lines, so TAIL1 scrolls into the history before the link dies — the
    // image repaints the screen, a duplicate shows up in the history.)
    c.send(&C2D::Input { id, bytes: b"echo TAIL1=$((40+2)); while :; do echo LOOP; sleep 0.05; done\r".to_vec() })?;
    await_screen(&mut ctl, &mut rid, id, 15, "TAIL1", |l| l.iter().any(|x| x.starts_with("TAIL1=42")))?;
    await_screen(&mut ctl, &mut rid, id, 15, "TAIL1 scrolled off", |l| l.iter().all(|x| !x.starts_with("TAIL1=42")))?;

    // Link death → pwsh's reconnect ladder replays the opener → REATTACH.
    let log2 = daemon_log_len();
    anyhow::ensure!(kill_daemon_shell_ssh()? >= 1, "no typed ssh.exe to kill");
    let reattached = await_log(log2, 90, "REATTACHED the typed ssh session")?;
    anyhow::ensure!(
        redelivered_hooks(&reattached) >= 1,
        "the tail was checkpointed before the kill — nothing to splice:\n{reattached}"
    );
    std::thread::sleep(Duration::from_secs(4));
    let late = log_since(log2);
    for forbidden in ["block hook with wrong token rejected", "typing step 2", "sudo su\" typed"] {
        anyhow::ensure!(!late.contains(forbidden), "after the typed reattach the daemon logged {forbidden:?}:\n{late}");
    }
    // The splice reset every attached client (discard-and-replace): attach
    // again, as the GUI does on Reset.
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    // The loop is still running in the same root shell: stop it.
    c.send(&C2D::Input { id, bytes: vec![0x03] })?;
    await_screen(&mut ctl, &mut rid, id, 15, "the root prompt after ^C", |l| last_nonblank(l).ends_with('#'))?;
    std::thread::sleep(Duration::from_millis(400));
    // The ROOT shell's hooks are accepted: its exec opens a block and its
    // prompt closes it.
    c.send(&C2D::Input { id, bytes: b"echo HOOKED=$$-$(whoami)\r".to_vec() })?;
    let recs = c.await_blocks(id, 23, |recs| recs.iter().any(|r| r.cmd.contains("echo HOOKED=") && r.end_off.is_some()))?;
    anyhow::ensure!(
        recs.iter().any(|r| r.cmd.contains("echo HOOKED=") && r.end_off.is_some()),
        "the reattached root shell's hooks are rejected (no block for its command)"
    );
    let shot = screen_lines(&mut ctl, &mut rid, id)?;
    let hooked = shot.iter().find_map(|l| l.strip_prefix("HOOKED=")).unwrap_or("").trim().to_string();
    anyhow::ensure!(hooked == format!("{root1}-root"), "not the same root shell after the typed reattach: {hooked} (was {root1})");
    // The episode's part of the tab was spliced (#21): what printed after
    // the checkpoint is there ONCE, not once more for the holder's image;
    // the remote rows on screen at the checkpoint at most twice (one
    // screen, bounded); the local history before the episode is kept.
    let replay = strip_ansi(&String::from_utf8_lossy(&c.replay(id)?));
    let tail = replay.matches("TAIL1=42").count();
    anyhow::ensure!(tail == 1, "the post-checkpoint line appears {tail} times after the typed reattach (the tab was not spliced)");
    let seen = replay.matches(&format!("ROOT1={root1}")).count();
    anyhow::ensure!((1..=2).contains(&seen), "`ROOT1={root1}` appears {seen} times after the typed reattach");
    let local = replay.matches("LOCAL0=42").count();
    anyhow::ensure!(local == 1, "the tab's local history before the episode appears {local} times after the splice");
    // Remote Tab completion still works in it.
    let (_, found, _, entries) = c.await_completion(id, "/etc", 30)?;
    anyhow::ensure!(found && !entries.is_empty(), "remote completion is dead after the typed reattach");
    anyhow::ensure!(!log_since(log2).contains("block hook with wrong token rejected"), "a hook was rejected after all");

    // A deliberate `exit 255` of the held login shell: ended on purpose,
    // never replayed (ssh passes 255 on, which reads like a dead link).
    c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
    await_screen(&mut ctl, &mut rid, id, 15, "the login prompt", |l| last_nonblank(l).ends_with('$'))?;
    let log3 = daemon_log_len();
    c.send(&C2D::Input { id, bytes: b"exit 255\r".to_vec() })?;
    await_log(log3, 20, "the held session was ended on purpose")?;
    std::thread::sleep(Duration::from_secs(6));
    let end = log_since(log3);
    anyhow::ensure!(
        !end.contains("replaying the opener") && !end.contains("typing step"),
        "a deliberate exit 255 was replayed:\n{end}"
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// The remote session id of the LIVE holder incarnation of a checkpoint
/// (`journals/<file id>.remote.json`): a new id per session, never reused.
fn hold_id_of(file_id: Uuid) -> String {
    let path = crate::state::journals_dir().join(format!("{file_id}.remote.json"));
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["hold_id"].as_str().map(str::to_string))
        .unwrap_or_else(|| file_id.to_string())
}

/// The "N hook(s) re-delivered" count of the (last) REATTACHED log line.
fn redelivered_hooks(log: &str) -> usize {
    log.lines()
        .rev()
        .find(|l| l.contains("REATTACHED"))
        .and_then(|l| l.split(" hook(s) re-delivered").next())
        .and_then(|head| head.rsplit(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

// ───────────── remote persistence, review round 2: end-to-end invariants ─────────────


/// Stop the isolated daemon and start it again. `power_cut`: no Shutdown —
/// its shells and their ssh are killed with it first (a PC that lost power);
/// otherwise a graceful Shutdown (an update / restart). Returns a new
/// connection to the restarted daemon.
fn restart_isolated_daemon(c: Conn, power_cut: bool) -> anyhow::Result<Conn> {
    let old: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    if power_cut {
        drop(c);
        let _ = kill_daemon_shell_ssh();
        let _ = kill_daemon_ssh_children();
        let kids: Vec<u32> = crate::daemon::procinfo::snapshot_processes()
            .into_iter()
            .filter(|(_, ppid, _)| *ppid == old.pid)
            .map(|(pid, _, _)| pid)
            .collect();
        for pid in kids.into_iter().chain([old.pid]) {
            terminate_pid(pid);
        }
    } else {
        let mut c = c;
        c.send(&C2D::Shutdown)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if c.recv().is_err() {
                break;
            }
        }
    }
    let lock = crate::state::data_dir().join("daemon.lock");
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    crate::detached_command(std::env::current_exe()?)
        .arg("--daemon")
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        anyhow::ensure!(Instant::now() < deadline, "restarted daemon never came up");
        std::thread::sleep(Duration::from_millis(200));
        let fresh = std::fs::read(daemon_info_path())
            .ok()
            .and_then(|b| serde_json::from_slice::<DaemonInfo>(&b).ok())
            .is_some_and(|i| i.pid != old.pid);
        if !fresh {
            continue;
        }
        if let Ok(mut conn) = Conn::open() {
            let _ = conn.first_snapshot()?;
            return Ok(conn);
        }
    }
}

/// The tab's replay as a NEW client would get it (a long-lived connection's
/// queue may still hold an older Replay frame).
fn fresh_replay(id: Uuid) -> anyhow::Result<Vec<u8>> {
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    c.replay(id)
}

/// Keep a probe's evidence next to its data dir (diagnosis of a failure).
fn save_probe_text(name: &str, text: &str) {
    let _ = std::fs::write(crate::state::data_dir().join(name), text);
}

fn terminate_pid(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    // SAFETY: plain Win32 calls on a pid just listed; handle closed.
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(h, 1);
            let _ = CloseHandle(h);
        }
    }
}

/// Run `cmd` on the rig host over a side ssh (BatchMode) and return stdout.
fn rig_ssh(rig: &[String], cmd: &str) -> anyhow::Result<String> {
    let out = crate::hidden_command("ssh.exe")
        .args(["-o", "BatchMode=yes", "-T"])
        .args(rig)
        .arg(cmd)
        .output()?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// (screen lines, alt screen?) of the daemon mirror.
fn screen_alt(ctl: &mut Conn, rid: &mut u64, id: Uuid) -> anyhow::Result<(Vec<String>, bool)> {
    *rid += 1;
    match ctl.ctl(*rid, CtlRequest::ReadScreen { id }, 10)? {
        CtlBody::Screen { lines, alt_screen, .. } => Ok((lines, alt_screen)),
        other => anyhow::bail!("ReadScreen returned {other:?}"),
    }
}

/// The root shell's hooks are accepted (its command opens AND closes a
/// block) and it is still the shell `root_pid` — after whatever just happened.
fn assert_root_hooked(c: &mut Conn, ctl: &mut Conn, rid: &mut u64, id: Uuid, root_pid: &str, tag: &str) -> anyhow::Result<()> {
    await_screen(ctl, rid, id, 30, "the root prompt", |l| last_nonblank(l).ends_with('#'))?;
    // A reattach's splice resets attached clients: (re)attach, as the GUI
    // does on Reset, so this connection sees the new blocks.
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    std::thread::sleep(Duration::from_millis(300));
    let marker = format!("HK{tag}");
    c.send(&C2D::Input { id, bytes: format!("echo {marker}=$$-$(whoami)\r").into_bytes() })?;
    let recs = c.await_blocks(id, 23, |recs| recs.iter().any(|r| r.cmd.contains(&marker) && r.end_off.is_some()))?;
    anyhow::ensure!(
        recs.iter().any(|r| r.cmd.contains(&marker) && r.end_off.is_some()),
        "{tag}: the root shell's hooks are rejected (no block for its command)"
    );
    let shot = screen_lines(ctl, rid, id)?;
    let got = shot.iter().find_map(|l| l.strip_prefix(&format!("{marker}="))).unwrap_or("").trim().to_string();
    anyhow::ensure!(got == format!("{root_pid}-root"), "{tag}: not the same root shell: {got} (was {root_pid})");
    Ok(())
}

/// A pwsh tab with a PROMOTED typed ssh to the rig (consent given), `sudo su`
/// hooked at depth 2. Returns (tab id, conn, ctl, rid, opener, root pid).
fn typed_root_episode(name: &str) -> anyhow::Result<(Uuid, Conn, Conn, u64, String, String)> {
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (ssh args of a disposable key-auth host with passwordless sudo)".into()));
    };
    let opener = format!("ssh {}", rig.join(" "));
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, name)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    let mut rid = 9800u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(500));
    c.send(&C2D::Input { id, bytes: format!("{opener}\r").into_bytes() })?;
    await_log(log0, 60, "nested shell hooked (depth 1")?;
    // Answer the host question only if THIS tab asks it (an earlier case in
    // the same daemon may have allowed the host already: then it promotes
    // on its own, and an unasked answer is rightly refused as stale).
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(4) && !log_since(log0).contains(&format!("terminal {id}: typed ssh to")) {
        std::thread::sleep(Duration::from_millis(200));
    }
    if log_since(log0).contains(&format!("terminal {id}: typed ssh to")) {
        std::thread::sleep(Duration::from_millis(300));
        rid += 1;
        match ctl.ctl(rid, CtlRequest::PersistHost { id, allow: true, host: None }, 20)? {
            CtlBody::Done => {}
            other => anyhow::bail!("PersistHost returned {other:?}"),
        }
    }
    await_log(log0, 120, "new held session")?;
    await_screen(&mut ctl, &mut rid, id, 30, "the promoted prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_millis(800));
    let log1 = daemon_log_len();
    c.send(&C2D::Input { id, bytes: b"sudo su\r".to_vec() })?;
    await_log(log1, 30, "nested shell hooked (depth 2")?;
    await_screen(&mut ctl, &mut rid, id, 20, "the root prompt", |l| last_nonblank(l).ends_with('#'))?;
    std::thread::sleep(Duration::from_millis(400));
    c.send(&C2D::Input { id, bytes: b"echo ROOTP=$$\r".to_vec() })?;
    let shot = await_screen(&mut ctl, &mut rid, id, 15, "ROOTP", |l| l.iter().any(|x| x.starts_with("ROOTP=")))?;
    let root = shot.iter().find_map(|l| l.strip_prefix("ROOTP=")).unwrap_or("").trim().to_string();
    Ok((id, c, ctl, rid, opener, root))
}

/// Round 2 (A1, A2; C "daemon and GUI restart while held", Pulse ssh lane):
///   - a GUI-CONNECTION restart (every GUI client connection closes and a
///     new one attaches — what the daemon sees of a GUI restart; the GUI
///     process itself is not run here) touches nothing;
///   - a DAEMON restart reattaches the very same root shell, hooks accepted,
///     remote completion alive;
///   - a lost (corrupted) checkpoint never kills the session it lost, and
///     (R15, B3 / Astra 7: an unreadable record is never a first creation)
///     never starts a new one either: the relaunch is not persistent this
///     time and says why; the old holder lives on, listed as an orphan of
///     this PC (Pulse cannot prove it owns it any more) and attachable.
fn case_held_restart() -> anyhow::Result<()> {
    ensure_isolated_daemon("held_restart")?;
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG".into()));
    };
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let args: Vec<&str> = rig.iter().map(String::as_str).collect();
    let id = create_ssh_terminal(&mut c, "__probe_held_restart__", &args)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    let mut rid = 9900u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    await_log(log0, 10, "new held session")?;
    let log1 = daemon_log_len();
    ctl_send(&mut ctl, &mut rid, id, b"sudo su\r")?;
    await_screen(&mut ctl, &mut rid, id, 20, "the root prompt", |l| last_nonblank(l).ends_with('#'))?;
    await_log(log1, 20, "nested shell hooked (depth 1")?;
    std::thread::sleep(Duration::from_millis(500));
    ctl_send(&mut ctl, &mut rid, id, b"echo ROOTP=$$\r")?;
    let shot = await_screen(&mut ctl, &mut rid, id, 15, "ROOTP", |l| l.iter().any(|x| x.starts_with("ROOTP=")))?;
    let root = shot.iter().find_map(|l| l.strip_prefix("ROOTP=")).unwrap_or("").trim().to_string();
    std::thread::sleep(Duration::from_millis(2800));

    // GUI-connection restart: every client connection gone, then back.
    // Nothing happens remotely.
    let log_g = daemon_log_len();
    drop(c);
    std::thread::sleep(Duration::from_millis(1500));
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    std::thread::sleep(Duration::from_millis(1000));
    let g = log_since(log_g);
    anyhow::ensure!(!g.contains(&format!("terminal {id} exited")) && !g.contains("REATTACHED"), "a GUI-connection restart touched the session:\n{g}");
    assert_root_hooked(&mut c, &mut ctl, &mut rid, id, &root, "GUI")?;

    // DAEMON restart (graceful): the same root shell comes back.
    std::thread::sleep(Duration::from_millis(2800));
    let log_r = daemon_log_len();
    let mut c = restart_isolated_daemon(c, false)?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let after = await_log(log_r, 120, "REATTACHED to the held session")?;
    anyhow::ensure!(!after.contains("new held session"), "the daemon restart started a new session:\n{after}");
    // J3: right after the (idle) reattach — BEFORE any command runs in the
    // root shell — completion works and automation is not refused.
    await_screen(&mut ctl, &mut rid, id, 30, "the root prompt", |l| last_nonblank(l).ends_with('#'))?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let (_, found, _, entries) = c.await_completion(id, "/etc", 30)?;
    anyhow::ensure!(found && !entries.is_empty(), "remote completion is dead right after the daemon restart (before any command)");
    rid += 1;
    let run = ctl.ctl(rid, CtlRequest::Run { id, cmd: "true".into(), force: false, force_self: false, wait: None }, 20)?;
    anyhow::ensure!(
        !matches!(&run, CtlBody::Err { code, .. } if code == "hooks_unverified"),
        "automation refused right after an idle reattach: {run:?}"
    );
    assert_root_hooked(&mut c, &mut ctl, &mut rid, id, &root, "DAEMON")?;

    // A LOST checkpoint (corrupted on disk), then a restart: Pulse cannot
    // prove it owns that session any more — it leaves the old one running
    // (an orphan to list and end), never kills it. R15 (B3, Astra 7): an
    // unreadable record is never taken for a first creation, so no new
    // session starts either (R2..R14 started one).
    let old_hold = hold_id_of(id);
    std::thread::sleep(Duration::from_millis(1000));
    let log_c = daemon_log_len();
    let mut c = restart_isolated_daemon_with(c, || {
        let p = crate::state::journals_dir().join(format!("{id}.remote.json"));
        let _ = std::fs::write(p, b"{ not json");
    })?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let lost = await_log(log_c, 120, "the remote checkpoint could not be read")?;
    anyhow::ensure!(!lost.contains("new held session"), "a lost checkpoint was taken for a new session:
{lost}");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut said = false;
    while Instant::now() < deadline && !said {
        if let Ok(D2C::Snapshot { state }) = c.recv() {
            said = state.terminal(id).and_then(|t| t.persist.as_ref()).is_some_and(|p| !p.held && p.note.contains("could not be read"));
        }
    }
    anyhow::ensure!(said, "the tab never said why it is not persistent this time");
    std::thread::sleep(Duration::from_secs(2));
    let alive = rig_ssh(&rig, &format!("pgrep -f '[p]ulse-hold.*{old_hold}' >/dev/null && echo OLDALIVE"))?;
    anyhow::ensure!(alive.contains("OLDALIVE"), "the session whose checkpoint was lost was killed (old id {old_hold})");
    // E2: the in-app list shows it as an orphan of THIS PC, attachable.
    let list = remote_list(&mut c, C2D::RemoteSessions { id }, id, 60)?;
    let orphan = list.iter().find(|s| s.session == old_hold);
    anyhow::ensure!(
        orphan.is_some_and(|s| s.orphan && s.adoptable),
        "the list does not offer the lost session {old_hold} as an attachable orphan: {list:?}"
    );
    let before: std::collections::HashSet<Uuid> = Conn::open()?.first_snapshot()?.terminals.iter().map(|t| t.id).collect();
    let _ = remote_list(&mut c, C2D::RemoteAdopt { id, session: old_hold.clone() }, id, 90)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut adopted: Option<Uuid> = None;
    while Instant::now() < deadline && adopted.is_none() {
        if let Ok(D2C::Snapshot { state }) = c.recv() {
            adopted = state.terminals.iter().find(|t| !before.contains(&t.id) && t.name.ends_with("(recovered)")).map(|t| t.id);
        }
    }
    let Some(nid) = adopted else { anyhow::bail!("attaching the orphan created no terminal") };
    c.send(&C2D::Attach { id: nid, cols: 120, rows: 30 })?;
    // It is the ORPHAN itself: the very root shell, not a new session.
    await_screen(&mut ctl, &mut rid, nid, 60, "the recovered root prompt", |l| last_nonblank(l).ends_with('#'))?;
    ctl_send(&mut ctl, &mut rid, nid, b"echo ROOTQ=$$\r")?;
    let shot = await_screen(&mut ctl, &mut rid, nid, 20, "ROOTQ", |l| l.iter().any(|x| x.starts_with("ROOTQ=")))?;
    let got = shot.iter().find_map(|l| l.strip_prefix("ROOTQ=")).unwrap_or("").trim().to_string();
    anyhow::ensure!(got == root, "the recovered terminal is not the orphan's root shell (pid {got}, orphan's {root})");
    anyhow::ensure!(hold_id_of(nid) == old_hold, "the recovered terminal does not hold the orphan's id");
    // Its shells' identity is unknown (G2): no automation — `run` is refused
    // with the hooks-unverified gate, nothing typed.
    rid += 1;
    let refused = ctl.ctl(rid, CtlRequest::Run { id: nid, cmd: "echo SHOULD-NOT-RUN".into(), force: false, force_self: false, wait: None }, 20)?;
    anyhow::ensure!(
        matches!(&refused, CtlBody::Err { code, .. } if code == "hooks_unverified"),
        "an adopted orphan accepted automation: {refused:?}"
    );
    // Deleting it ends the orphan on its own id.
    delete_terminal(&mut c, nid);
    let gone = Instant::now() + Duration::from_secs(40);
    let mut ended = false;
    while Instant::now() < gone && !ended {
        std::thread::sleep(Duration::from_millis(1000));
        ended = !rig_ssh(&rig, &format!("pgrep -f '[p]ulse-hold.*{old_hold}' >/dev/null && echo OLDALIVE"))?.contains("OLDALIVE");
    }
    if !ended {
        let _ = rig_ssh(&rig, &format!("pkill -9 -f '[p]ulse-hold.*{old_hold}'"));
        anyhow::bail!("deleting the recovered terminal did not end the orphan {old_hold}");
    }
    ensure_no_new_panics(0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Send an E2 list request / action and wait for the host's list.
fn remote_list(c: &mut Conn, req: C2D, id: Uuid, secs: u64) -> anyhow::Result<Vec<crate::protocol::CtlRemoteSession>> {
    c.send(&req)?;
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if let Ok(D2C::RemoteSessions { id: rid, sessions, error, .. }) = c.recv() {
            if rid == id {
                anyhow::ensure!(error.is_empty(), "the host's session list reported: {error}");
                return Ok(sessions);
            }
        }
    }
    anyhow::bail!("no session list within {secs}s")
}


/// Run `body` with the probe switch `name` present in the isolated data dir.
fn with_probe_flag<T>(name: &str, body: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    let flag = crate::state::data_dir().join(name);
    std::fs::write(&flag, b"1")?;
    let r = body();
    let _ = std::fs::remove_file(&flag);
    r
}

/// The `<file id>.remote.json` checkpoint, parsed.
fn checkpoint_json(file_id: Uuid) -> serde_json::Value {
    std::fs::read(crate::state::journals_dir().join(format!("{file_id}.remote.json")))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Round 3 (D2): a POWER CUT (daemon, ssh and all) right after `sudo su`
/// hooked, before ANY checkpoint was ever published — the premise is
/// enforced (`test-no-checkpoint`) and asserted (the checkpoint has no
/// mark). The held shells' identity was written when it changed, so the
/// reattached root shell's hooks are accepted.
fn case_held_cut_before_checkpoint() -> anyhow::Result<()> {
    ensure_isolated_daemon("held_cut_before_checkpoint")?;
    let Some(rig) = persist_rig() else { return Err(skip("no TC_PERSIST_RIG".into())) };
    with_probe_flag("test-no-checkpoint", || {
        let log0 = daemon_log_len();
        let mut c = Conn::open()?;
        let _ = c.first_snapshot()?;
        let args: Vec<&str> = rig.iter().map(String::as_str).collect();
        let id = create_ssh_terminal(&mut c, "__probe_cut_nockpt__", &args)?;
        c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
        let mut ctl = Conn::open_ctl(&master_token()?, None)?;
        let mut rid = 15100u64;
        await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
        await_log(log0, 10, "new held session")?;
        let log1 = daemon_log_len();
        ctl_send(&mut ctl, &mut rid, id, b"sudo su\r")?;
        await_log(log1, 30, "nested shell hooked (depth 1")?;
        ctl_send(&mut ctl, &mut rid, id, b"echo ROOTP=$$\r")?;
        let shot = await_screen(&mut ctl, &mut rid, id, 15, "ROOTP", |l| l.iter().any(|x| x.starts_with("ROOTP=")))?;
        let root = shot.iter().find_map(|l| l.strip_prefix("ROOTP=")).unwrap_or("").trim().to_string();
        // The premise, asserted: no checkpoint mark was ever published, and
        // the root shell's identity is on disk all the same.
        let f = checkpoint_json(id);
        anyhow::ensure!(f["mark"].is_null(), "premise: a checkpoint was published ({})", f["mark"]);
        anyhow::ensure!(
            f["nested_tokens"].as_array().is_some_and(|a| !a.is_empty()),
            "the hooked root shell's token is not in the checkpoint before any mark: {f}"
        );
        let log2 = daemon_log_len();
        let mut c = restart_isolated_daemon(c, true)?;
        let mut ctl = Conn::open_ctl(&master_token()?, None)?;
        c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
        let after = await_log(log2, 150, "REATTACHED to the held session")?;
        anyhow::ensure!(!after.contains("new held session"), "the power cut lost the session:\n{after}");
        assert_root_hooked(&mut c, &mut ctl, &mut rid, id, &root, "CUT")?;
        ensure_no_new_panics(0)?;
        delete_terminal(&mut c, id);
        Ok(())
    })
}

/// Round 3 (D1): a typed session with NO checkpoint (enforced and
/// asserted) whose output overflowed the holder's history (13 000 lines):
/// the reattach must not replace the tab's history with the image's tail —
/// the episode's first line is still in the tab journal afterwards.
fn case_typed_nockpt_history() -> anyhow::Result<()> {
    with_probe_flag("test-no-checkpoint", || {
        let (id, mut c, mut ctl, mut rid, _opener, _root) = typed_root_episode("__probe_typed_nockpt_hist__")?;
        ctl_send(&mut ctl, &mut rid, id, b"echo FIRST-D1-$((40+2)); seq 1 13000; echo DONE-D1-$((1+1))\r")?;
        await_screen(&mut ctl, &mut rid, id, 90, "DONE-D1-2", |l| l.iter().any(|x| x.starts_with("DONE-D1-2")))?;
        let sid = typed_sid_of(id)?;
        let f = checkpoint_json(sid);
        anyhow::ensure!(f["mark"].is_null(), "premise: a checkpoint was published ({})", f["mark"]);
        let journal = crate::state::journals_dir().join(format!("{id}.log"));
        let before = String::from_utf8_lossy(&std::fs::read(&journal)?).contains("FIRST-D1-42");
        anyhow::ensure!(before, "premise: the first line never reached the journal");
        let log2 = daemon_log_len();
        anyhow::ensure!(kill_daemon_shell_ssh()? >= 1, "no typed ssh.exe to kill");
        await_log(log2, 120, "REATTACHED the typed ssh session")?;
        // The splice and the image are done once the re-delivery ended —
        // observed, not slept for.
        await_log(log2, 60, &format!("terminal {id}: the reattach's re-delivery is complete"))?;
        let text = String::from_utf8_lossy(&std::fs::read(&journal)?).into_owned();
        anyhow::ensure!(text.contains("FIRST-D1-42"), "the reattach dropped the episode's history (its first line is gone)");
        anyhow::ensure!(text.contains("DONE-D1-2"), "the episode's last line is gone");
        ensure_no_new_panics(0)?;
        delete_terminal(&mut c, id);
        Ok(())
    })
}

/// Round 3 (D3 + E1): the output pipeline of a held spawn does not drain
/// in time after its exit (enforced: `test-stall-drain`), so its end is
/// unknown — it may have been ended on purpose. It is NEVER reconnected on
/// its own; the tab offers Retry; Retry reattaches the very same shell.
fn case_held_unconfirmed_retry() -> anyhow::Result<()> {
    ensure_isolated_daemon("held_unconfirmed_retry")?;
    let Some(rig) = persist_rig() else { return Err(skip("no TC_PERSIST_RIG".into())) };
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let args: Vec<&str> = rig.iter().map(String::as_str).collect();
    let id = create_ssh_terminal(&mut c, "__probe_unconfirmed__", &args)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    let mut rid = 15300u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    await_log(log0, 10, "new held session")?;
    ctl_send(&mut ctl, &mut rid, id, b"echo SHELLP=$$\r")?;
    let shot = await_screen(&mut ctl, &mut rid, id, 15, "SHELLP", |l| l.iter().any(|x| x.starts_with("SHELLP=")))?;
    let pid = shot.iter().find_map(|l| l.strip_prefix("SHELLP=")).unwrap_or("").trim().to_string();
    let log1 = daemon_log_len();
    with_probe_flag("test-stall-drain", || {
        anyhow::ensure!(kill_daemon_ssh_children()? >= 1, "no ssh.exe to kill");
        await_log(log1, 30, "did not drain within")?;
        Ok(())
    })?;
    await_log(log1, 30, "end could not be confirmed")?;
    // Nothing reconnects on its own, for well past the first backoff.
    std::thread::sleep(Duration::from_secs(15));
    let quiet = log_since(log1);
    anyhow::ensure!(!quiet.contains("auto-reconnect in") && !quiet.contains("REATTACHED"), "an unconfirmed end was reconnected:\n{quiet}");
    let snap = Conn::open()?.first_snapshot()?;
    let t = snap.terminal(id).ok_or_else(|| anyhow::anyhow!("terminal gone"))?;
    anyhow::ensure!(t.status == TermStatus::Dead && t.persist.as_ref().is_some_and(|p| p.retry), "no Retry offered: {:?}", t.persist);
    // Retry (the row's "Retry here" sends exactly this).
    let log2 = daemon_log_len();
    c.send(&C2D::RestartTerminal { id })?;
    await_log(log2, 120, "REATTACHED to the held session")?;
    std::thread::sleep(Duration::from_secs(2));
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    ctl_send(&mut ctl, &mut rid, id, b"echo SHELLQ=$$\r")?;
    let shot = await_screen(&mut ctl, &mut rid, id, 20, "SHELLQ", |l| l.iter().any(|x| x.starts_with("SHELLQ=")))?;
    let again = shot.iter().find_map(|l| l.strip_prefix("SHELLQ=")).unwrap_or("").trim().to_string();
    anyhow::ensure!(again == pid, "Retry did not reattach the same shell ({again} vs {pid})");
    let snap = Conn::open()?.first_snapshot()?;
    anyhow::ensure!(snap.terminal(id).and_then(|t| t.persist.as_ref()).is_some_and(|p| !p.retry), "Retry stays offered after the reattach");
    ensure_no_new_panics(0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Round 3 (E1 + F4 smoke for `hkick` / exit 4 and `persist_end_remote`):
/// a second terminal attaches the same held session (as another device
/// would): the first is told "attached elsewhere", is NOT reconnected,
/// and offers Retry; Retry takes the session back (the other one is now
/// the one elsewhere).
fn case_held_elsewhere_retry() -> anyhow::Result<()> {
    ensure_isolated_daemon("held_elsewhere_retry")?;
    let Some(rig) = persist_rig() else { return Err(skip("no TC_PERSIST_RIG".into())) };
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let args: Vec<&str> = rig.iter().map(String::as_str).collect();
    let a = create_ssh_terminal(&mut c, "__probe_elsewhere_a__", &args)?;
    c.send(&C2D::Attach { id: a, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    let mut rid = 15500u64;
    await_hooked_prompt(&mut ctl, &mut rid, a, 90)?;
    await_log(log0, 10, "new held session")?;
    ctl_send(&mut ctl, &mut rid, a, b"echo SHELLA=$$\r")?;
    let shot = await_screen(&mut ctl, &mut rid, a, 15, "SHELLA", |l| l.iter().any(|x| x.starts_with("SHELLA=")))?;
    let pid = shot.iter().find_map(|l| l.strip_prefix("SHELLA=")).unwrap_or("").trim().to_string();
    // "Another device": a second terminal, its own session ended (Kill —
    // persist_end_remote), then pointed at A's session with A's secret.
    let b = create_ssh_terminal(&mut c, "__probe_elsewhere_b__", &args)?;
    await_hooked_prompt(&mut ctl, &mut rid, b, 90)?;
    let log1 = daemon_log_len();
    c.send(&C2D::KillTerminal { id: b })?;
    await_log(log1, 30, &format!("terminal {b} exited"))?;
    std::thread::sleep(Duration::from_secs(2));
    let fa = checkpoint_json(a);
    let mut fb = fa.clone();
    fb["owner"] = serde_json::Value::Null;
    std::fs::write(crate::state::journals_dir().join(format!("{b}.remote.json")), serde_json::to_vec(&fb)?)?;
    let log2 = daemon_log_len();
    c.send(&C2D::RestartTerminal { id: b })?;
    await_log(log2, 90, "taken over by")?;
    await_log(log2, 30, &format!("terminal {a} exited"))?;
    std::thread::sleep(Duration::from_secs(12));
    let quiet = log_since(log2);
    anyhow::ensure!(!quiet.contains(&format!("terminal {a}: unexpected ssh death")), "the taken-over terminal reconnected:\n{quiet}");
    let snap = Conn::open()?.first_snapshot()?;
    let ta = snap.terminal(a).ok_or_else(|| anyhow::anyhow!("terminal a gone"))?;
    anyhow::ensure!(
        ta.status == TermStatus::Dead && ta.persist.as_ref().is_some_and(|p| p.elsewhere && p.retry),
        "A is not 'attached elsewhere' with Retry: {:?}",
        ta.persist
    );
    // Retry on A takes it back.
    let log3 = daemon_log_len();
    c.send(&C2D::RestartTerminal { id: a })?;
    await_log(log3, 120, &format!("terminal {a}: REATTACHED"))?;
    await_log(log3, 30, &format!("terminal {b}: the remote session was taken over"))?;
    std::thread::sleep(Duration::from_secs(2));
    c.send(&C2D::Attach { id: a, cols: 120, rows: 30 })?;
    ctl_send(&mut ctl, &mut rid, a, b"echo SHELLB=$$\r")?;
    let shot = await_screen(&mut ctl, &mut rid, a, 20, "SHELLB", |l| l.iter().any(|x| x.starts_with("SHELLB=")))?;
    let again = shot.iter().find_map(|l| l.strip_prefix("SHELLB=")).unwrap_or("").trim().to_string();
    anyhow::ensure!(again == pid, "Retry did not take the same session back ({again} vs {pid})");
    ensure_no_new_panics(0)?;
    // B's checkpoint names A's session: forget it locally before deleting B
    // (deleting it must not end the session A holds).
    let _ = std::fs::remove_file(crate::state::journals_dir().join(format!("{b}.remote.json")));
    delete_terminal(&mut c, b);
    delete_terminal(&mut c, a);
    Ok(())
}


/// Round 3 (D0, field): the formerly deadlocking operations OVERLAPPED on
/// a real held session for 40 s — Tab completion every 30 ms (completion
/// lock + journal), a steady output flood (journal flush ticks and
/// checkpoint certification), keystrokes (writer → sessions), a queued
/// remote kill pumped in the background (its ssh) — while a third
/// connection pings the daemon: every Pong must come back within 2 s.
fn case_lockorder_soak() -> anyhow::Result<()> {
    ensure_isolated_daemon("lockorder_soak")?;
    let Some(rig) = persist_rig() else { return Err(skip("no TC_PERSIST_RIG".into())) };
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let args: Vec<&str> = rig.iter().map(String::as_str).collect();
    let id = create_ssh_terminal(&mut c, "__probe_lock_soak__", &args)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    let mut rid = 15700u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    await_log(log0, 10, "new held session")?;
    // A kill queued for a session that does not exist: the pump runs its
    // ssh in the background during the soak (verified absent, then gone).
    let queue = crate::state::data_dir().join("holder-pending-kills.json");
    let ghost = Uuid::new_v4();
    let entry = serde_json::json!([{
        "id": ghost.to_string(), "program": "ssh.exe", "args": rig.clone(), "hashes": [], "at_ms": 0,
        "tries": 0, "interactive": false, "next_ms": 0, "handed_ms": 0
    }]);
    std::fs::write(&queue, serde_json::to_vec(&entry)?)?;
    // Output flowing for the whole soak.
    ctl_send(&mut ctl, &mut rid, id, b"for i in $(seq 1 400); do seq 1 300; sleep 0.1; done\r")?;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tab = {
        let stop = stop.clone();
        std::thread::spawn(move || -> anyhow::Result<u32> {
            let mut a = Conn::open()?;
            let _ = a.first_snapshot()?;
            let mut n = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                a.send(&C2D::RequestCompletion { id, dir: "/etc".into() })?;
                n += 1;
                std::thread::sleep(Duration::from_millis(30));
            }
            Ok(n)
        })
    };
    let keys = {
        let stop = stop.clone();
        std::thread::spawn(move || -> anyhow::Result<u32> {
            let mut k = Conn::open()?;
            let _ = k.first_snapshot()?;
            let mut n = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                k.send(&C2D::Input { id, bytes: b"x\x7f".to_vec() })?;
                n += 1;
                std::thread::sleep(Duration::from_millis(15));
            }
            Ok(n)
        })
    };
    let mut p = Conn::open()?;
    let _ = p.first_snapshot()?;
    let t0 = Instant::now();
    let mut worst = Duration::ZERO;
    let mut pings = 0u32;
    while t0.elapsed() < Duration::from_secs(40) {
        let t = Instant::now();
        p.send(&C2D::Ping)?;
        let mut ok = false;
        while t.elapsed() < Duration::from_secs(2) {
            if let Ok(D2C::Pong) = p.recv() {
                ok = true;
                break;
            }
        }
        if !ok {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            anyhow::bail!("the daemon froze: no Pong within 2 s after {:?} of overlapping operations", t0.elapsed());
        }
        worst = worst.max(t.elapsed());
        pings += 1;
        std::thread::sleep(Duration::from_millis(200));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let tabs = tab.join().map_err(|_| anyhow::anyhow!("tab thread"))??;
    let typed = keys.join().map_err(|_| anyhow::anyhow!("keys thread"))??;
    println!("[probe]   soak: {pings} pings (worst {worst:?}), {tabs} completion requests, {typed} keystroke frames");
    let log = log_since(log0);
    anyhow::ensure!(!log.contains("panicked"), "a panic during the soak:\n{log}");
    ensure_no_new_panics(0)?;
    ctl_send(&mut ctl, &mut rid, id, b"\x03")?;
    delete_terminal(&mut c, id);
    let _ = std::fs::remove_file(&queue);
    Ok(())
}


/// Round 3 (D4, field): the typed ssh DIES while the in-band upload is
/// streaming (its batches stalled behind a frozen remote reader, as on a
/// slow link) — the tty belongs to the LOCAL pwsh again. Whatever was
/// already handed to conhost reaches pwsh; nothing of it may RUN (every
/// streamed line is a comment), nothing more is written, and the local
/// shell works normally afterwards.
fn case_inband_ssh_death() -> anyhow::Result<()> {
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (a disposable rig with the pwuser password account)".into()));
    };
    let opener = rig_pw_opener(&rig).replacen(" pwuser@", " -o ServerAliveCountMax=6 pwuser@", 1);
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_inband_death__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 15900u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(500));
    pw_login(&mut c, &mut ctl, &mut rid, id, &opener)?;
    await_screen(&mut ctl, &mut rid, id, 30, "the remote prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_secs(3));
    rig_script(
        &rig,
        "nohup sh -c 'i=0; while [ $i -lt 4000 ]; do p=$(pgrep -u pwuser -f pulse-up-end); \
         if [ -n \"$p\" ]; then kill -STOP $p; exit 0; fi; i=$((i+1)); sleep 0.02; done' >/dev/null 2>&1 &\n",
        true,
    )?;
    rid += 1;
    match ctl.ctl(rid, CtlRequest::PersistHost { id, allow: true, host: Some("pwuser@127.0.0.1".into()) }, 20)? {
        CtlBody::Done => {}
        other => anyhow::bail!("PersistHost returned {other:?}"),
    }
    await_log(log0, 150, "streaming the session holder through the ssh session")?;
    // Premise, observed (not slept for): the host's reader is STOPPED
    // (process state T) …
    let t0 = Instant::now();
    let st = loop {
        let st = rig_ssh(&rig, "for p in $(pgrep -u pwuser -f pulse-up-end); do ps -o stat= -p $p; done")?;
        if st.contains('T') || t0.elapsed() > Duration::from_secs(60) {
            break st;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    anyhow::ensure!(st.contains('T'), "premise: the host's reader is not stopped ({})", st.trim());
    // … and the stream is held at its window (the daemon says so when it
    // first waits for the host's acknowledgements): it never finished
    // writing, and nothing was installed.
    await_log(log0, 60, &format!("terminal {id}: the holder stream waits at its window"))?;
    let so_far = log_since(log0);
    anyhow::ensure!(
        !so_far.contains("installed through the ssh session"),
        "premise: the upload finished before the ssh could die (the remote reader was not frozen)"
    );
    anyhow::ensure!(!so_far.contains("the holder stream is written"), "premise: the stream was not held at its window");
    // The link dies under the stream: pwsh is in front again.
    let log1 = daemon_log_len();
    anyhow::ensure!(kill_daemon_shell_ssh()? >= 1, "no typed ssh.exe to kill");
    // A dropped link: the nested-death reinstate replays the opener — never
    // raced (the probe types nothing until it did). What ssh had not read
    // yet when it died is still queued in the console's input ahead of it:
    // pwsh works through those comment lines first, then the replayed ssh
    // asks for the password, and Ctrl-C hands the tab back to pwsh.
    await_log(log1, 30, "nested chain re-establish — typing step 1/1")?;
    await_screen(&mut ctl, &mut rid, id, 120, "the replayed opener's password prompt", |l| {
        last_nonblank(l).to_lowercase().contains("password")
    })?;
    ctl_send(&mut ctl, &mut rid, id, b"\x03")?;
    await_screen(&mut ctl, &mut rid, id, 30, "the local prompt", |l| last_nonblank(l).trim_end().ends_with('>'))?;
    ctl_send(&mut ctl, &mut rid, id, b"Write-Output ('LOCAL' + 'OK=' + (6*7))\r")?;
    await_screen(&mut ctl, &mut rid, id, 60, "LOCALOK=42", |l| l.iter().any(|x| x.contains("LOCALOK=42")))?;
    // Deterministic leg (whether this run's ssh died with a line half-read
    // is timing): remainders of real streamed lines, typed into this pwsh —
    // every one rejected as a syntax error, none run.
    let typed = type_stream_remainders(&mut c, &mut ctl, &mut rid, id, b"Write-Output ('REM' + 'DONE=' + 7)\r", "REMDONE=7")?;
    let screen = screen_lines(&mut ctl, &mut rid, id)?.join("\n");
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let replay = strip_ansi(&String::from_utf8_lossy(&c2.replay(id)?));
    let leaked = replay.matches("> #").count();
    // A line ssh had half-read when it died reaches pwsh without its `#`:
    // its tail makes it a syntax error — rejected before anything runs.
    // Every remainder is rejected: a syntax error, or (` <` / `<` only, in
    // Windows PowerShell) a lookup of the command `<`, which cannot exist.
    let lt_lookups = replay.matches("The term '<' is not recognized").count();
    let syntax = replay.matches("Unexpected token ')'").count();
    anyhow::ensure!(syntax + lt_lookups >= typed, "the typed remainders were not all rejected ({syntax} syntax errors, {lt_lookups} `<` lookups, {typed} typed)");
    let rejected = (syntax + lt_lookups).saturating_sub(typed);
    println!(
        "[probe]   {leaked} streamed comment line(s) and {rejected} half-read remainder(s) reached the local pwsh after the ssh died; none ran"
    );
    anyhow::ensure!(
        leaked + rejected <= crate::daemon::persist::INBAND_WINDOW + 4,
        "more than the flow-control window reached the local shell ({leaked} + {rejected} lines)"
    );
    // A word that RAN is looked up as a command: never (other than `<`).
    let lookups = replay.matches("is not recognized").count();
    if lookups > lt_lookups {
        let at = replay.find("is not recognized").unwrap_or(0);
        let from = replay.floor_char_boundary(at.saturating_sub(1200));
        anyhow::bail!("a streamed line RAN in the local shell (a word was looked up as a command):\n{}", &replay[from..]);
    }
    let after = log_since(log1);
    let _ = rig_script(&rig, "pkill -KILL -u pwuser\n", true);
    anyhow::ensure!(
        screen.matches("is not recognized").count() <= screen.matches("The term '<' is not recognized").count(),
        "a streamed line RAN in the local shell:\n{screen}"
    );
    anyhow::ensure!(
        !after.contains("the holder stream is written"),
        "the stream kept writing after its ssh died:\n{after}"
    );
    anyhow::ensure!(
        after.contains("in-band holder install stopped") || after.contains("ended with its session"),
        "the upload did not end with its ssh:\n{after}"
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Like `restart_isolated_daemon` (graceful), with `between` run while the
/// daemon is down.
fn restart_isolated_daemon_with(c: Conn, between: impl FnOnce()) -> anyhow::Result<Conn> {
    let old: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let mut c = c;
    c.send(&C2D::Shutdown)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if c.recv().is_err() {
            break;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && crate::daemon::procinfo::snapshot_processes().iter().any(|(p, _, _)| *p == old.pid) {
        std::thread::sleep(Duration::from_millis(100));
    }
    between();
    let lock = crate::state::data_dir().join("daemon.lock");
    for _ in 0..50 {
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    crate::detached_command(std::env::current_exe()?)
        .arg("--daemon")
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        anyhow::ensure!(Instant::now() < deadline, "restarted daemon never came up");
        std::thread::sleep(Duration::from_millis(200));
        let fresh = std::fs::read(daemon_info_path())
            .ok()
            .and_then(|b| serde_json::from_slice::<DaemonInfo>(&b).ok())
            .is_some_and(|i| i.pid != old.pid);
        if fresh {
            if let Ok(mut conn) = Conn::open() {
                let _ = conn.first_snapshot()?;
                return Ok(conn);
            }
        }
    }
}

/// Round 2 (A1; C "daemon restart while held", typed lane): a PC that lost
/// power — daemon, pwsh and ssh all gone at once — then a restart: the
/// tab's typed ssh reattaches the SAME root shell (its checkpoint survived
/// the boot reaper; nothing was killed blind), hooks accepted. Then a GUI
/// restart on that lane touches nothing.
fn case_typed_restart() -> anyhow::Result<()> {
    ensure_isolated_daemon("typed_restart")?;
    let (id, c, _ctl, mut rid, _opener, root) = typed_root_episode("__probe_typed_restart__")?;
    std::thread::sleep(Duration::from_millis(2800));
    let log_r = daemon_log_len();
    let mut c = restart_isolated_daemon(c, true)?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let after = await_log(log_r, 150, "REATTACHED the typed ssh session")?;
    anyhow::ensure!(!after.contains("new held session"), "the PC restart started a new typed session:\n{after}");
    assert_root_hooked(&mut c, &mut ctl, &mut rid, id, &root, "PCUT")?;
    // GUI-connection restart on the typed lane.
    let log_g = daemon_log_len();
    drop(c);
    std::thread::sleep(Duration::from_millis(1500));
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    std::thread::sleep(Duration::from_millis(1000));
    let g = log_since(log_g);
    anyhow::ensure!(!g.contains("REATTACHED") && !g.contains("nested shell died"), "a GUI-connection restart touched the typed session:\n{g}");
    assert_root_hooked(&mut c, &mut ctl, &mut rid, id, &root, "TGUI")?;
    ensure_no_new_panics(0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Round 2 (A3; C "disconnect before any checkpoint"): the link dies right
/// after `sudo su` hooked — before any checkpoint could record its token.
/// The reattached root shell's hooks are accepted and remote completion
/// works, on BOTH lanes.
fn case_held_no_checkpoint() -> anyhow::Result<()> {
    // Typed lane.
    let (id, mut c, mut ctl, mut rid, _opener, root) = typed_root_episode("__probe_typed_nockpt__")?;
    let log2 = daemon_log_len();
    anyhow::ensure!(kill_daemon_shell_ssh()? >= 1, "no typed ssh.exe to kill");
    await_log(log2, 90, "REATTACHED the typed ssh session")?;
    std::thread::sleep(Duration::from_secs(3));
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    assert_root_hooked(&mut c, &mut ctl, &mut rid, id, &root, "TNC")?;
    let (_, found, _, entries) = c.await_completion(id, "/etc", 30)?;
    anyhow::ensure!(found && !entries.is_empty(), "typed: remote completion is dead after a no-checkpoint reattach");
    delete_terminal(&mut c, id);

    // Pulse ssh lane.
    let Some(rig) = persist_rig() else { return Err(skip("no TC_PERSIST_RIG".into())) };
    let log0 = daemon_log_len();
    let args: Vec<&str> = rig.iter().map(String::as_str).collect();
    let id = create_ssh_terminal(&mut c, "__probe_held_nockpt__", &args)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    await_log(log0, 10, "new held session")?;
    std::thread::sleep(Duration::from_millis(2800)); // a checkpoint BEFORE the sudo su
    let log1 = daemon_log_len();
    ctl_send(&mut ctl, &mut rid, id, b"sudo su\r")?;
    await_log(log1, 30, "nested shell hooked (depth 1")?;
    ctl_send(&mut ctl, &mut rid, id, b"echo ROOTP=$$\r")?;
    let shot = await_screen(&mut ctl, &mut rid, id, 15, "ROOTP", |l| l.iter().any(|x| x.starts_with("ROOTP=")))?;
    let root = shot.iter().find_map(|l| l.strip_prefix("ROOTP=")).unwrap_or("").trim().to_string();
    // Completion learns the root shell, then the link dies at once.
    let (_, found, _, _) = c.await_completion(id, "/etc", 30)?;
    anyhow::ensure!(found, "completion never worked before the disconnect");
    let log2 = daemon_log_len();
    anyhow::ensure!(kill_daemon_ssh_children()? >= 1, "no ssh.exe to kill");
    await_log(log2, 60, "REATTACHED to the held session")?;
    std::thread::sleep(Duration::from_secs(3));
    // The splice reset attached clients: attach again, as the GUI does.
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    assert_root_hooked(&mut c, &mut ctl, &mut rid, id, &root, "PNC")?;
    let (_, found, _, entries) = c.await_completion(id, "/etc", 30)?;
    anyhow::ensure!(found && !entries.is_empty(), "ssh lane: remote completion is dead after the reattach");
    ensure_no_new_panics(0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Round 2 (A3; C "holder gone → replacement → reconnect", typed lane): the
/// holder is killed on the host; the reconnect STARTS A NEW session (its
/// shell carries this connection's token); `sudo su` in it; the link dies;
/// the reattach accepts the new root shell's hooks — the stale creation
/// token of the dead session must not be what gets restored.
fn case_typed_holder_replaced() -> anyhow::Result<()> {
    let (id, mut c, mut ctl, mut rid, _opener, _root) = typed_root_episode("__probe_typed_replaced__")?;
    let log2 = daemon_log_len();
    c.send(&C2D::Input { id, bytes: format!("pkill -9 -f 'pulse-hold.*{}'\r", hold_id_of(typed_sid_of(id)?)).into_bytes() })?;
    await_log(log2, 120, "the held session was gone")?;
    await_screen(&mut ctl, &mut rid, id, 60, "the replacement's prompt", |l| last_nonblank(l).ends_with('$') || last_nonblank(l).ends_with('#'))?;
    // The chain re-establish may have re-typed `sudo su`; be at the login shell.
    std::thread::sleep(Duration::from_secs(4));
    if last_nonblank(&screen_lines(&mut ctl, &mut rid, id)?).ends_with('#') {
        c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
        await_screen(&mut ctl, &mut rid, id, 15, "the login prompt", |l| last_nonblank(l).ends_with('$'))?;
    }
    let log3 = daemon_log_len();
    c.send(&C2D::Input { id, bytes: b"sudo su\r".to_vec() })?;
    await_log(log3, 30, "nested shell hooked (depth 2")?;
    std::thread::sleep(Duration::from_millis(400));
    c.send(&C2D::Input { id, bytes: b"echo ROOTQ=$$\r".to_vec() })?;
    let shot = await_screen(&mut ctl, &mut rid, id, 15, "ROOTQ", |l| l.iter().any(|x| x.starts_with("ROOTQ=")))?;
    let root = shot.iter().find_map(|l| l.strip_prefix("ROOTQ=")).unwrap_or("").trim().to_string();
    std::thread::sleep(Duration::from_millis(2800));
    let log4 = daemon_log_len();
    anyhow::ensure!(kill_daemon_shell_ssh()? >= 1, "no typed ssh.exe to kill");
    await_log(log4, 90, "REATTACHED the typed ssh session")?;
    std::thread::sleep(Duration::from_secs(3));
    let late = log_since(log4);
    anyhow::ensure!(!late.contains("block hook with wrong token rejected"), "the replacement's hooks are rejected after the reattach:\n{late}");
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    assert_root_hooked(&mut c, &mut ctl, &mut rid, id, &root, "REPL")?;
    ensure_no_new_panics(0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// The typed session's checkpoint file id for tab `id` (the one typed file).
fn typed_sid_of(id: Uuid) -> anyhow::Result<Uuid> {
    for e in std::fs::read_dir(crate::state::journals_dir())?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let Some(stem) = n.strip_suffix(".remote.json") else { continue };
        let Ok(sid) = Uuid::parse_str(stem) else { continue };
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(e.path())?).unwrap_or_default();
        if v["owner"].as_str() == Some(&id.to_string()) {
            return Ok(sid);
        }
    }
    anyhow::bail!("no typed checkpoint owned by {id}")
}

/// Round 2 (A2; C "kill → restart with a delayed kill"): Kill sends the end
/// of the session on a SLOW side lane; Restart starts a new session before
/// that kill lands. The kill must end only the incarnation it was aimed at —
/// the replacement lives on.
fn case_held_kill_restart() -> anyhow::Result<()> {
    ensure_isolated_daemon("held_kill_restart")?;
    let Some(rig) = persist_rig() else { return Err(skip("no TC_PERSIST_RIG".into())) };
    let delay = crate::state::data_dir().join("test-kill-delay-ms");
    std::fs::write(&delay, b"8000")?;
    let res = (|| -> anyhow::Result<()> {
        let master = master_token()?;
        let log0 = daemon_log_len();
        let mut c = Conn::open()?;
        let _ = c.first_snapshot()?;
        let args: Vec<&str> = rig.iter().map(String::as_str).collect();
        let id = create_ssh_terminal(&mut c, "__probe_kill_restart__", &args)?;
        c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
        let mut ctl = Conn::open_ctl(&master, None)?;
        let mut rid = 9950u64;
        await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
        await_log(log0, 10, "new held session")?;
        let first = hold_id_of(id);
        let log1 = daemon_log_len();
        rid += 1;
        let _ = ctl.ctl(rid, CtlRequest::Kill { id, force_self: false }, 20)?;
        std::thread::sleep(Duration::from_millis(1500));
        rid += 1;
        let _ = ctl.ctl(rid, CtlRequest::Restart { id, force_self: false }, 20)?;
        await_log(log1, 60, "new held session")?;
        await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
        let second = hold_id_of(id);
        anyhow::ensure!(second != first, "the restart reused the killed session's id {first}");
        // The delayed kill lands now.
        await_log(log1, 30, &format!("remote session {first} ended"))?;
        std::thread::sleep(Duration::from_secs(2));
        let since = log_since(log1);
        anyhow::ensure!(
            !since.contains(&format!("remote session {second}")) && since.matches(&format!("terminal {id} exited")).count() <= 1,
            "the delayed kill reached the replacement:\n{since}"
        );
        ctl_send(&mut ctl, &mut rid, id, b"echo ALIVE=$((20+22))\r")?;
        await_screen(&mut ctl, &mut rid, id, 15, "ALIVE=42", |l| l.iter().any(|x| x.starts_with("ALIVE=42")))?;
        let alive = rig_ssh(&rig, &format!("pgrep -f '[p]ulse-hold.*{second}' >/dev/null && echo NEWALIVE"))?;
        anyhow::ensure!(alive.contains("NEWALIVE"), "the replacement's holder is gone");
        delete_terminal(&mut c, id);
        Ok(())
    })();
    let _ = std::fs::remove_file(&delay);
    res
}

/// Round 2 (A8; C "A → B → A typed history"): the link to held host A dies;
/// the user (instead of the reconnect) visits host B — an unhooked password
/// session — and leaves it, then returns to A. Reattaching A must not
/// splice B's whole session out of the tab.
fn case_typed_aba() -> anyhow::Result<()> {
    let Some(rig) = persist_rig() else { return Err(skip("no TC_PERSIST_RIG".into())) };
    // Host B: the rig's password-only account (never consented: stays unhooked).
    let port = rig.iter().position(|a| a == "-p").and_then(|i| rig.get(i + 1)).cloned().unwrap_or_else(|| "22".into());
    let kh = rig.iter().position(|a| a == "-o").and_then(|i| rig.get(i + 1)).cloned().unwrap_or_default();
    let b_opener = format!(
        "ssh -o {kh} -o PubkeyAuthentication=no -o PreferredAuthentications=password,keyboard-interactive -p {port} pwuser@127.0.0.1"
    );
    let (id, mut c, mut ctl, mut rid, opener, _root) = typed_root_episode("__probe_typed_aba__")?;
    c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
    await_screen(&mut ctl, &mut rid, id, 15, "the login prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_millis(2800));
    let log2 = daemon_log_len();
    anyhow::ensure!(kill_daemon_shell_ssh()? >= 1, "no typed ssh.exe to kill");
    await_log(log2, 30, "nested shell died")?;
    // The user takes the tab back before the replay and goes to host B.
    c.send(&C2D::Input { id, bytes: format!("{b_opener}\r").into_bytes() })?;
    await_screen(&mut ctl, &mut rid, id, 30, "B's password prompt", |l| last_nonblank(l).to_lowercase().contains("password"))?;
    c.send(&C2D::Input { id, bytes: b"rig-pass-7731\r".to_vec() })?;
    await_screen(&mut ctl, &mut rid, id, 30, "B's prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_millis(500));
    c.send(&C2D::Input { id, bytes: b"echo BHOST=$((6*7))\r".to_vec() })?;
    await_screen(&mut ctl, &mut rid, id, 15, "BHOST=42", |l| l.iter().any(|x| x.starts_with("BHOST=42")))?;
    c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
    await_screen(&mut ctl, &mut rid, id, 20, "the local prompt", |l| last_nonblank(l).trim_end().ends_with('>'))?;
    std::thread::sleep(Duration::from_millis(800));
    let log3 = daemon_log_len();
    c.send(&C2D::Input { id, bytes: format!("{opener}\r").into_bytes() })?;
    await_log(log3, 90, "REATTACHED the typed ssh session")?;
    std::thread::sleep(Duration::from_secs(3));
    let replay = strip_ansi(&String::from_utf8_lossy(&fresh_replay(id)?));
    save_probe_text("typed_aba-replay.txt", &replay);
    let b = replay.matches("BHOST=42").count();
    anyhow::ensure!(b >= 1, "host B's session was spliced out of the tab when A reattached ({b} copies)");
    ensure_no_new_panics(0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Round 2 (A9; C "TUI checkpoint + detached exit", typed lane): the last
/// checkpoint is taken INSIDE a full-screen program; the link dies; the
/// program exits while detached; the reattach must leave the tab on the
/// PRIMARY screen with the shell's output there (not painted into a stale
/// alternate screen).
fn case_typed_tui_detached_exit() -> anyhow::Result<()> {
    let (id, mut c, mut ctl, mut rid, opener, _root) = typed_root_episode("__probe_typed_tui__")?;
    c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
    await_screen(&mut ctl, &mut rid, id, 15, "the login prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_millis(800));
    c.send(&C2D::Input {
        id,
        bytes: b"printf '\\033[?1049h'; echo INALT; sleep 6; printf '\\033[?1049l'; echo TUIDONE\r".to_vec(),
    })?;
    let t = Instant::now();
    loop {
        let (lines, alt) = screen_alt(&mut ctl, &mut rid, id)?;
        if alt && lines.iter().any(|l| l.starts_with("INALT")) {
            break;
        }
        anyhow::ensure!(t.elapsed() < Duration::from_secs(15), "never saw the alternate screen");
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(2500)); // a quiet checkpoint INSIDE the TUI
    let log2 = daemon_log_len();
    anyhow::ensure!(kill_daemon_shell_ssh()? >= 1, "no typed ssh.exe to kill");
    await_log(log2, 30, "nested shell died")?;
    // Take the tab back (no automatic replay) and reconnect after the TUI is gone.
    c.send(&C2D::Input { id, bytes: vec![0x1b] })?;
    std::thread::sleep(Duration::from_secs(5));
    c.send(&C2D::Input { id, bytes: format!("{opener}\r").into_bytes() })?;
    await_log(log2, 90, "REATTACHED the typed ssh session")?;
    std::thread::sleep(Duration::from_secs(3));
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    c.send(&C2D::Input { id, bytes: b"echo AFTER=$((2+3))\r".to_vec() })?;
    let t = Instant::now();
    loop {
        let (lines, alt) = screen_alt(&mut ctl, &mut rid, id)?;
        if lines.iter().any(|l| l.starts_with("AFTER=5")) {
            anyhow::ensure!(!alt, "the tab is still on the alternate screen after the TUI exited while detached");
            break;
        }
        anyhow::ensure!(t.elapsed() < Duration::from_secs(20), "AFTER=5 never appeared (alt={alt})");
        std::thread::sleep(Duration::from_millis(150));
    }
    let replay = strip_ansi(&String::from_utf8_lossy(&fresh_replay(id)?));
    save_probe_text("typed_tui-replay.txt", &replay);
    anyhow::ensure!(replay.contains("TUIDONE") && replay.contains("AFTER=5"), "the replay lost the post-TUI output");
    // The JOURNAL (what a restore replays) must be on the primary screen
    // too — not still inside the dead TUI's screen the splice cut into.
    let journal = std::fs::read(crate::state::journals_dir().join(format!("{id}.log")))?;
    anyhow::ensure!(
        !pulse_hold::engine::ends_in_alt(&journal),
        "the tab's journal is left on the alternate screen after the reattach (a restore would paint into it)"
    );
    ensure_no_new_panics(0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// Round 2 (A12, end to end): a held session on a PASSWORD-only host whose
/// tab is killed cannot be ended over the side lane (no key auth) — the
/// kill is queued, never retried on a timer. The next typed ssh to that host
/// carries it in-band BEFORE promoting: the old session ends, the holder
/// acknowledges it, and only then is the kill retired; the new connection
/// is promoted as usual.
fn case_typed_inband_kill() -> anyhow::Result<()> {
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (a disposable rig with the pwuser password account)".into()));
    };
    let opener = rig_pw_opener(&rig);
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 9990u64;
    // 1. A held session on the password host.
    let t1 = create_probe_terminal(&mut c, "__probe_inband_kill_1__")?;
    c.send(&C2D::Attach { id: t1, cols: 120, rows: 30 })?;
    await_hooked_prompt(&mut ctl, &mut rid, t1, 90)?;
    std::thread::sleep(Duration::from_millis(500));
    pw_login(&mut c, &mut ctl, &mut rid, t1, &opener)?;
    await_screen(&mut ctl, &mut rid, t1, 30, "the remote prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_secs(2));
    rid += 1;
    let _ = ctl.ctl(rid, CtlRequest::PersistHost { id: t1, allow: true, host: Some("pwuser@127.0.0.1".into()) }, 20)?;
    await_log(log0, 180, "new held session")?;
    let hold1 = hold_id_of(typed_sid_of(t1)?);
    // 2. Kill the tab: the side lane is refused (password host) — queued.
    let log1 = daemon_log_len();
    c.send(&C2D::KillTerminal { id: t1 })?;
    await_log(log1, 60, "the host needs a password")?;
    let queued = std::fs::read_to_string(crate::state::data_dir().join("holder-pending-kills.json")).unwrap_or_default();
    anyhow::ensure!(queued.contains(&hold1), "the refused kill was not queued");
    let alive = rig_ssh(&rig, &format!("pgrep -f '[p]ulse-hold.*{hold1}' >/dev/null && echo H1ALIVE"))?;
    anyhow::ensure!(alive.contains("H1ALIVE"), "the session ended without the kill (test premise)");
    delete_terminal(&mut c, t1);
    // 3. A new typed ssh to the same host: the kill runs in-band first.
    let t2 = create_probe_terminal(&mut c, "__probe_inband_kill_2__")?;
    c.send(&C2D::Attach { id: t2, cols: 120, rows: 30 })?;
    await_hooked_prompt(&mut ctl, &mut rid, t2, 90)?;
    std::thread::sleep(Duration::from_millis(500));
    let log2 = daemon_log_len();
    pw_login(&mut c, &mut ctl, &mut rid, t2, &opener)?;
    await_log(log2, 120, &format!("queued remote session {hold1} acknowledged ended"))?;
    await_log(log2, 120, "new held session")?;
    std::thread::sleep(Duration::from_secs(1));
    let gone = rig_ssh(&rig, &format!("pgrep -f '[p]ulse-hold.*{hold1}' >/dev/null && echo H1ALIVE || echo H1GONE"))?;
    anyhow::ensure!(gone.contains("H1GONE"), "the in-band kill did not end the old session");
    let queued = std::fs::read_to_string(crate::state::data_dir().join("holder-pending-kills.json")).unwrap_or_default();
    anyhow::ensure!(!queued.contains(&hold1), "an acknowledged kill stayed queued");
    let _ = rig_script(&rig, "pkill -KILL -u pwuser\n", true);
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, t2);
    Ok(())
}

fn ctl_send(ctl: &mut Conn, rid: &mut u64, id: Uuid, bytes: &[u8]) -> anyhow::Result<()> {
    *rid += 1;
    match ctl.ctl(
        *rid,
        CtlRequest::SendRaw {
            id,
            bytes: bytes.to_vec(),
            force_self: false,
        },
        10,
    )? {
        CtlBody::Done => Ok(()),
        other => anyhow::bail!("SendRaw returned {other:?}"),
    }
}

pub fn run(case: Option<&str>) -> anyhow::Result<()> {
    // Probes are measurement tools: a hidden background probe gets parked on
    // E-cores under foreground load, corrupting flood/latency numbers on the
    // client side just like the daemon's own demotion did on the ingest side.
    crate::daemon::procinfo::set_high_qos(std::process::id());
    // Hidden screenshot helpers: run WITHOUT the sweeps (the demo terminal
    // must survive between invocations; `--probe sweep` cleans up).
    match case {
        Some("blocks_demo_create") => return case_blocks_demo_create(),
        // Screenshot rig (Shiro report #1): a Claude-kind terminal composed
        // through the REAL `claude_dir_spec` into $TC_PROBE_CLAUDE_DIR,
        // left alive (non-__probe_ name) so a GUI capture can show the cwd
        // chip + the fake claude's own FAKECLAUDE_CWD line.
        Some("claude_cwd_demo_create") => return case_claude_cwd_demo_create(),
        Some("blocks_demo_run") => return case_blocks_demo_run(),
        // Hidden byte-level diagnosis for the respawn seam (never swept in).
        Some("banner_diag") => {
            sweep_probes();
            let r = case_banner_diag();
            sweep_probes();
            return r;
        }
        Some("composer_demo_arm") => return case_composer_demo_arm(),
        // R16 (A9): `update_keeps_sessions`' updater process — the GUI's own
        // update handoff (`daemon_gate::hand_off_update`: the gate, the
        // quiesce, the update-in-progress marker), then the process EXITS
        // holding it, exactly as the GUI hands off to Update.exe.
        Some("update_handoff_child") => update_handoff_child(),
        // Hidden ops helper (perf-wave-3): gracefully stop the daemon this
        // data dir's daemon.json points at — Shutdown frame with the
        // request_shutdown linger, then wait out the lock release exactly
        // like --install. Lets lifecycle scripts (boot-restore, downtime
        // measurement) stop an isolated daemon through the REAL clean path
        // (output drain + journal flush) instead of TerminateProcess.
        Some("shutdown") => {
            let _ = crate::gui::ipc::request_shutdown();
            let lock = crate::state::data_dir().join("daemon.lock");
            for _ in 0..100 {
                if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            println!("[shutdown] daemon stopped");
            return Ok(());
        }
        // Hidden perf-measurement cases (report-only, never in the sweep).
        Some("perf_attach") => {
            sweep_probes();
            let r = case_perf_attach();
            sweep_probes();
            return r;
        }
        Some("dump_attach") => return case_dump_attach(),
        Some("perf_idle") => {
            sweep_probes();
            let r = case_perf_idle();
            sweep_probes();
            return r;
        }
        _ => {}
    }
    type ProbeCase = (&'static str, fn() -> anyhow::Result<()>);
    let cases: Vec<ProbeCase> = vec![
        ("basic", case_basic),
        ("restore", case_restore),
        ("dead_relaunch", case_dead_relaunch),
        ("dead_retry_manual", case_dead_retry_manual),
        ("remnant", case_remnant),
        ("banner", case_banner),
        ("folders", case_folders),
        ("backpressure", case_backpressure),
        ("resize_owner", case_resize_owner),
        ("peb", case_peb),
        ("tracker", case_tracker),
        ("resize_stress", case_resize_stress),
        ("resize_race", case_resize_race),
        ("journal_reap", case_journal_reap),
        ("replay_cap", case_replay_cap),
        ("keys", case_keys),
        ("paste_stuck_child", case_paste_stuck_child),
        ("latency", case_latency),
        ("flood", case_flood),
        ("blocks_roundtrip", case_blocks_roundtrip),
        ("blocks_restore", case_blocks_restore),
        ("blocks_antispoof", case_blocks_antispoof),
        ("blocks_compact_evict", case_blocks_compact_evict),
        ("blocks_stream_pos", case_blocks_stream_pos),
        ("blocks_text", case_blocks_text),
        ("blocks_rerun_gate", case_blocks_rerun_gate),
        ("blocks_hookless_silent", case_blocks_hookless_silent),
        ("composer_submit", case_composer_submit),
        ("composer_multiline", case_composer_multiline),
        ("composer_gate_replay", case_composer_gate_replay),
        ("cold_attach", case_cold_attach),
        ("restore_fidelity", case_restore_fidelity),
        ("width_mismatch_replay", case_width_mismatch_replay),
        ("attach_alt_flood", case_attach_alt_flood),
        ("compact_crash", case_compact_crash),
        ("boot_cover", case_boot_cover),
        ("reclaim_extract", case_reclaim_extract),
        ("history_cross_session", case_history_cross_session),
        ("ctl_scope", case_ctl_scope),
        ("ctl_run_wait", case_ctl_run_wait),
        ("ctl_busy_gate", case_ctl_busy_gate),
        ("ctl_read", case_ctl_read),
        ("wsl_hooks", case_wsl_hooks),
        ("wsl_composer_semantics", case_wsl_composer_semantics),
        ("wsl_nested_shell", case_wsl_nested_shell),
        ("wsl_nested_hooks", case_wsl_nested_hooks),
        ("nested_completion", case_nested_completion),
        ("remote_history", case_remote_history),
        ("pwsh_typed_nested_hooks", case_pwsh_typed_nested_hooks),
        ("wsl_hostile_prompt_command", case_wsl_hostile_prompt_command),
        ("wsl_restore", case_wsl_restore),
        ("cmd_hooks", case_cmd_hooks),
        ("cmd_restore", case_cmd_restore),
        ("ssh_bootstrap_local", case_ssh_bootstrap_local),
        ("ssh_reconnect", case_ssh_reconnect),
        ("ssh_cli_resume", case_ssh_cli_resume),
        ("ssh_cli_resume_fallback", case_ssh_cli_resume_fallback),
        ("ssh_cli_authdead", case_ssh_cli_authdead),
        ("claude_beacon", case_claude_beacon),
        ("ssh_nested_claude", case_ssh_nested_claude),
        ("ssh_nested_reestablish", case_ssh_nested_reestablish),
        ("codex_beacon", case_codex_beacon),
        ("cwd_broadcast", case_cwd_broadcast),
        ("history_parity", case_history_parity),
        ("history_parity_wsl", case_history_parity_wsl),
        ("sleep_roundtrip", case_sleep_roundtrip),
        ("sleep_busy_gate", case_sleep_busy_gate),
        ("sleep_waiters_folder", case_sleep_waiters_folder),
        ("sleep_freeze_frame", case_sleep_freeze_frame),
        ("frame_corrupt_degrade", case_frame_corrupt_degrade),
        ("launcher_claude_cwd", case_launcher_claude_cwd),
        ("cmd_nested_episode", case_cmd_nested_episode),
        ("nested_failed_connect_is_not_a_death", case_nested_failed_connect_is_not_a_death),
        ("nested_death_reinstate", case_nested_death_reinstate),
        ("nested_exit_is_not_a_death", case_nested_exit_is_not_a_death),
        ("held_ssh", case_held_ssh),
        ("typed_held_ssh", case_typed_held_ssh),
        ("held_restart", case_held_restart),
        ("typed_restart", case_typed_restart),
        ("held_no_checkpoint", case_held_no_checkpoint),
        ("held_cut_before_checkpoint", case_held_cut_before_checkpoint),
        ("typed_nockpt_history", case_typed_nockpt_history),
        ("held_unconfirmed_retry", case_held_unconfirmed_retry),
        ("held_elsewhere_retry", case_held_elsewhere_retry),
        ("lockorder_soak", case_lockorder_soak),
        ("inband_ssh_death", case_inband_ssh_death),
        ("typed_holder_replaced", case_typed_holder_replaced),
        ("held_kill_restart", case_held_kill_restart),
        ("typed_aba", case_typed_aba),
        ("typed_tui_detached_exit", case_typed_tui_detached_exit),
        ("typed_inband_kill", case_typed_inband_kill),
        ("persist_trust_hostile", case_persist_trust_hostile),
        ("generated_scripts", case_generated_scripts),
        ("generated_scripts_reader", case_generated_scripts_reader),
        ("generated_scripts_fish_ash", case_generated_scripts_fish_ash),
        ("generated_scripts_stray", case_generated_scripts_stray),
        ("generated_scripts_secret", case_generated_scripts_secret),
        ("inband_restart_isolated", case_inband_restart_isolated),
        ("typed_consent_binding", case_typed_consent_binding),
        ("wsl_inband_upload", case_wsl_inband_upload),
        ("typed_lane_off", case_typed_lane_off),
        ("nohook_after_sudo_su", case_nohook_after_sudo_su),
        ("nohook_fish", case_nohook_fish),
        ("hook_semantics", case_hook_semantics),
        ("nohook_ash", case_nohook_ash),
        ("held_attach_only", case_held_attach_only),
        ("update_keeps_sessions", case_update_keeps_sessions),
    ];

    let selected: Vec<_> = match case {
        None | Some("all") => cases,
        Some("sweep") => Vec::new(), // just clean up leftovers
        // One case, or a comma-separated list (the full suite outgrew one
        // foreground run; it is driven in chunks).
        Some(name) => {
            let wanted: Vec<&str> = name.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
            for w in &wanted {
                anyhow::ensure!(cases.iter().any(|(n, _)| n == w), "unknown probe case: {w}");
            }
            cases.into_iter().filter(|(n, _)| wanted.contains(n)).collect()
        }
    };

    // Clear any artifacts left by an earlier interrupted run.
    sweep_probes();

    let mut failures = 0;
    let mut skipped: Vec<String> = Vec::new();
    for (name, f) in selected {
        print!("[probe] {name} … ");
        use std::io::Write;
        let _ = std::io::stdout().flush();
        // R13 (A5): the typed-ssh lane is experimental and OFF unless the
        // daemon runs with `PULSE_TYPED_LANE=1`: its cases run against a
        // daemon started with it, `typed_lane_off` against one without.
        let started = std::time::Instant::now();
        let result = prepare_typed_lane(name).and_then(|()| f());
        // Cleanup runs regardless of pass/fail so nothing leaks into the sidebar.
        sweep_probes();
        // Each case's wall time (CI balances its probe shards on these).
        let secs = started.elapsed().as_secs_f64();
        match result {
            Ok(()) => println!("PASS ({secs:.1}s)"),
            Err(e) => {
                // Environment-gated cases (P6 §12 discipline): a skip is
                // printed with its reason and counted separately — it never
                // masquerades as green.
                let msg = format!("{e:#}");
                match msg.strip_prefix("SKIP: ") {
                    Some(reason) => {
                        println!("SKIP({name}): {reason}");
                        skipped.push(name.to_string());
                    }
                    None => {
                        println!("FAIL ({secs:.1}s): {msg}");
                        failures += 1;
                    }
                }
            }
        }
    }
    if failures > 0 {
        anyhow::bail!("{failures} probe case(s) failed");
    }
    if skipped.is_empty() {
        println!("[probe] all cases PASS");
    } else {
        println!(
            "[probe] all run cases PASS; {} SKIPPED (not passes): {}",
            skipped.len(),
            skipped.join(", ")
        );
    }
    Ok(())
}

// ───────────── review round 13 (A5): the typed-ssh lane's opt-in ─────────────

/// The cases that drive the TYPED-ssh persistence lane (an ssh typed in a
/// pwsh/cmd/WSL tab, promoted): experimental, off unless the daemon runs
/// with `PULSE_TYPED_LANE=1` — they keep running with it so the lane does
/// not rot. (`held_no_checkpoint` has a typed leg.)
const TYPED_LANE_CASES: [&str; 12] = [
    "typed_held_ssh",
    "typed_restart",
    "typed_nockpt_history",
    "held_no_checkpoint",
    "typed_holder_replaced",
    "typed_aba",
    "typed_tui_detached_exit",
    "typed_inband_kill",
    "inband_ssh_death",
    "inband_restart_isolated",
    "typed_consent_binding",
    "wsl_inband_upload",
];

/// The typed lane's opt-in, as the daemon reads it (agreed with r13-b).
const TYPED_LANE_ENV: &str = "PULSE_TYPED_LANE";

/// What the isolated daemon was last started with by THIS probe (None: it
/// was started by someone else — its environment is not known).
static TYPED_LANE_STARTED: std::sync::Mutex<Option<bool>> = std::sync::Mutex::new(None);

/// R13 (A5): before a case that needs one, the isolated daemon runs with
/// the typed lane ON (`TYPED_LANE_CASES`) or OFF (`typed_lane_off`): the
/// probe sets or clears `PULSE_TYPED_LANE` in its own environment (every
/// daemon it starts — here or in a case's restart — inherits it) and
/// restarts the daemon unless it started it that way itself. A daemon it
/// did not start (unknown environment) is restarted too; an installed
/// daemon is never touched (`ensure_isolated_daemon`).
fn prepare_typed_lane(name: &str) -> anyhow::Result<()> {
    let want = if TYPED_LANE_CASES.contains(&name) {
        true
    } else if name == "typed_lane_off" {
        false
    } else {
        return Ok(());
    };
    if want {
        std::env::set_var(TYPED_LANE_ENV, "1");
    } else {
        std::env::remove_var(TYPED_LANE_ENV);
    }
    let mut started = TYPED_LANE_STARTED.lock().unwrap_or_else(|e| e.into_inner());
    if *started == Some(want) {
        return Ok(());
    }
    ensure_isolated_daemon(name)?;
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    drop(restart_isolated_daemon(c, false)?);
    *started = Some(want);
    println!("[probe]   (isolated daemon restarted with the typed lane {})", if want { "ON" } else { "OFF" });
    Ok(())
}

/// R16 (A8, Astra 12): the host inventory's shell functions (POSIX sh).
/// `gone P`: P is PROVEN absent — its parent was entered and listed and P
/// is not in the listing, or (recursively) the parent itself is proven
/// absent; a parent that cannot be entered or listed proves nothing.
/// `inv P`: `ABSENT P` (proven), `DIR P` + its entries, or `UNREADABLE P:
/// why` (an enumeration or a traversal that failed — never "absent").
const HOST_INVENTORY: &str = "gone() { q=${1%/*}; [ -z \"$q\" ] && q=/; m=${1##*/}; \
     if l=$(cd \"$q\" 2>/dev/null && ls -1A . 2>/dev/null); then if printf '%s\\n' \"$l\" | grep -qxF -- \"$m\"; then return 1; fi; return 0; fi; \
     [ \"$q\" = / ] && return 1; gone \"$q\"; }; \
     inv() { if [ ! -e \"$1\" ] && [ ! -L \"$1\" ]; then if gone \"$1\"; then echo \"ABSENT $1\"; else echo \"UNREADABLE $1: an ancestor could not be searched\"; fi; return; fi; \
     if l=$(ls -1A \"$1\" 2>&1); then echo \"DIR $1\"; printf '%s\\n' \"$l\" | sort | sed 's/^/  /'; else echo \"UNREADABLE $1: $l\"; fi; };";

/// R13 (A5; the user's decision of 2026-12-02): with `PULSE_TYPED_LANE`
/// UNSET, a typed ssh in a pwsh tab behaves as v0.1.22 did — a plain ssh
/// whose shell gets Pulse's nested hooks, and nothing else:
///   - the daemon says the lane is off (r13-b's log line) and asks nothing
///     (no "could be kept running" question; the tab's persist status
///     stays empty), and a consent given anyway is refused
///     (`typed_lane_off`);
///   - nothing is promoted, uploaded or answered: no promotion, no holder
///     install or stream, no held session — and on the host the shell is
///     NOT under a holder (`PULSE_HOLD_ID` unset);
///   - the remote shell is hooked (the v0.1.22 nested injection) and runs
///     what the user types.
fn case_typed_lane_off() -> anyhow::Result<()> {
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (ssh args of a disposable key-auth host)".into()));
    };
    anyhow::ensure!(std::env::var_os(TYPED_LANE_ENV).is_none(), "premise: the probe runs this case with {TYPED_LANE_ENV} unset");
    let opener = format!("ssh {}", rig.join(" "));
    // R14 (A4, Astra 15): what the typed lane would leave on the HOST — a
    // holder session (a socket) or an uploaded build — read before and
    // after the episode: nothing may appear.
    // R15 (A7, Astra 12): every directory is reported as ABSENT, or listed
    // (`DIR` + its entries) — an enumeration that FAILED is `UNREADABLE`
    // and fails the case (R14's `2>/dev/null` read it as empty).
    // R16 (A8, Astra 12): ABSENT only on a successful traversal of its
    // parent (`HOST_INVENTORY`'s `gone`) — `! -e && ! -L` both held when an
    // ancestor could not be searched (R15 then reported a hidden directory
    // as absent).
    let host_state = || {
        rig_run(
            &rig,
            &format!("{HOST_INVENTORY} inv \"$HOME/.pulse/rt\"; inv \"$HOME/.pulse/run\"; for m in \"$HOME\"/.pulse/run/*/; do [ -d \"$m\" ] && inv \"${{m%/}}\"; done; echo HOST-STATE-END"),
            b"",
        )
    };
    let before = host_state()?;
    anyhow::ensure!(before.contains("HOST-STATE-END") && !before.contains("UNREADABLE"), "premise: the host's Pulse state is readable: {before:?}");
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_typed_lane_off__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    let mut rid = 13500u64;
    // Barrier: the local shell is at a hooked prompt (R14: no settle sleep —
    // what is typed now is read by that prompt).
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    c.send(&C2D::Input { id, bytes: format!("{opener}\r").into_bytes() })?;
    // v0.1.22: the remote shell is hooked — THIS terminal's (R14: scoped).
    await_log(log0, 60, &format!("terminal {id}: nested shell hooked (depth 1"))?;
    // The daemon's own word that the lane is off (once per depth-1 init).
    await_log(log0, 30, &format!("terminal {id}: typed ssh — the typed-ssh persistence lane is off"))?;
    // A consent given anyway is refused.
    rid += 1;
    match ctl.ctl(rid, CtlRequest::PersistHost { id, allow: true, host: None }, 20)? {
        CtlBody::Err { code, .. } if code == "typed_lane_off" => {}
        other => anyhow::bail!("PersistHost with the typed lane off returned {other:?} (expected the typed_lane_off refusal)"),
    }
    // The remote shell runs what is typed — and is not under a holder. (The
    // injection is acknowledged — hooked, above — so input is the shell's:
    // no settle sleep.)
    await_screen(&mut ctl, &mut rid, id, 30, "the remote prompt", |l| last_nonblank(l).ends_with('$'))?;
    c.send(&C2D::Input { id, bytes: b"echo LANEOFF=$((6*7)) HOLD=${PULSE_HOLD_ID-none}\r".to_vec() })?;
    let shot = await_screen(&mut ctl, &mut rid, id, 20, "LANEOFF", |l| l.iter().any(|x| x.starts_with("LANEOFF=42")))?;
    let line = shot.iter().find(|x| x.starts_with("LANEOFF=42")).cloned().unwrap_or_default();
    anyhow::ensure!(line.trim_end() == "LANEOFF=42 HOLD=none", "the typed ssh's shell runs under a holder: {line:?}");
    // Everything the daemon did for this tab: hooks, and nothing of the
    // typed lane.
    let seen = log_since(log0);
    let mine: String = seen.lines().filter(|l| l.contains(&id.to_string())).collect::<Vec<_>>().join("\n");
    for forbidden in [
        "could be kept running while the PC is off",
        "typed-ssh persistence allowed",
        "typed-ssh promotion",
        "in-band holder install",
        "the holder stream",
        "new held session",
        "REATTACHED",
    ] {
        anyhow::ensure!(!mine.contains(forbidden), "with the typed lane off the daemon logged {forbidden:?} for the tab:\n{mine}");
    }
    // R14: the tab's state AFTER every action above — a request answered
    // now (R13 accepted any snapshot, possibly one queued before the
    // episode).
    let t = ctl_term(&mut ctl, &mut rid, id)?;
    anyhow::ensure!(t.persist.is_none(), "the tab carries a persist status with the lane off: {:?}", t.persist);
    // R14: and on the host, nothing of the lane: no holder session, no
    // upload.
    let after = host_state()?;
    anyhow::ensure!(after.contains("HOST-STATE-END") && !after.contains("UNREADABLE"), "the host's Pulse state could not be read after the episode: {after:?}");
    anyhow::ensure!(after == before, "with the typed lane off the host's Pulse state changed:\nbefore {before:?}\nafter  {after:?}");
    ensure_no_new_panics(log0)?;
    c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// R13 (integration: A4's reader note × B2's dispatch, end to end). In a
/// Pulse ssh terminal, `sudo su -s <dash>` opens a nested shell Pulse's
/// hook bodies do not fit (dash is neither bash nor zsh). Its injection's
/// REAL reader runs in that dash and says "no hooks here" (`hnote`
/// `{"kind":"nohook"}` under the injection's own token); the daemon takes it
/// as the injection's acknowledgement and releases what the user typed while
/// the injection was in flight — the dash runs it — instead of holding it
/// for INIT_TIMEOUT (10 s) and discarding it (R12).
///
/// R14 (A4, Astra 15): the line is PROVEN held. R13 typed it at "armed",
/// where a submitted line still goes straight to the shell (`BeforeReader`).
/// Now a gate on the host holds the reader between its reads and its note:
/// the `stty echo` it runs right after its last read (a wrapper first on
/// root's PATH, armed for this case only) says "in the reads" and waits. The
/// line is typed only then — its payload read, its acknowledgement not yet
/// sent — and must not be in the shell's tty (`FIONREAD` 0: the daemon holds
/// it). The gate opens; the note comes; the daemon reports the held bytes
/// DELIVERED on that acknowledgement — exactly the line's bytes — and only
/// then does the shell's output show it.
fn case_nohook_after_sudo_su() -> anyhow::Result<()> {
    nohook_held_case("dash", "__probe_nohook__", 13700)
}

/// R14 (A4, Astra 15): the same, in FISH — its own reader (the polyglot
/// head of the reader line) says "no hooks here"; R13's fish never
/// answered (the line was held for the 10 s backstop and dropped).
fn case_nohook_fish() -> anyhow::Result<()> {
    nohook_held_case("fish", "__probe_nohook_fish__", 13900)
}

/// R15 (A9, Opus B R14-1): the main use case on Alpine — plain `sudo su`
/// into root's OWN login shell, busybox ash (the rig's root shell is ash
/// for this case: it is switched from the rig's bash, and back after). R14's
/// 2583-byte reader line overflowed ash's line editor and wedged it in a
/// `> ` continuation (the payload and the user's commands swallowed).
fn case_nohook_ash() -> anyhow::Result<()> {
    nohook_held_case("ash", "__probe_nohook_ash__", 14100)
}

/// R16 (A9): the update handoff of `update_keeps_sessions`, in a process of
/// its own (`--probe update_handoff_child`; `PULSE_PROBE_UPDATE_FROM`/`_TO`):
/// the GUI's `hand_off_update`, then `exit` while holding the gate — the
/// marker stays, starts are held until the replacement is deployed.
fn update_handoff_child() -> ! {
    let from = std::env::var("PULSE_PROBE_UPDATE_FROM").unwrap_or_default();
    let to = std::env::var("PULSE_PROBE_UPDATE_TO").unwrap_or_default();
    match crate::gui::daemon_gate::hand_off_update(&crate::state::data_dir(), &from, &to) {
        Ok(h) => {
            println!("HANDOFF-OK");
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            h.exit(0)
        }
        Err(e) => {
            println!("HANDOFF-FAILED {e:#}");
            std::process::exit(3)
        }
    }
}

/// The daemon of this data dir now: (pid, its executable path as started).
fn daemon_now() -> anyhow::Result<(u32, String)> {
    let info: DaemonInfo = serde_json::from_slice(&std::fs::read(daemon_info_path())?)?;
    let exe = crate::daemon::procinfo::read_process_cmdline(info.pid).and_then(|a| a.into_iter().next()).unwrap_or_default();
    Ok((info.pid, exe.trim_matches('"').to_string()))
}

/// Deploy `exe` as `version` into this data dir's `bin\` (the GUI's
/// bin-sync: under the service gate, the running service quiesced, the
/// copies verified, `.version` committed, an update's hold ended), then
/// start the service the way the GUI's connect does (`connect_or_spawn`:
/// the installed `bin\pulse.exe`, through the gate's admission).
fn deploy_and_start(exe: &std::path::Path, version: &str) -> anyhow::Result<Conn> {
    let dir = crate::state::data_dir();
    let deployed = crate::bin_sync_in(&dir, exe, version).map_err(|e| anyhow::anyhow!("{e}"))?;
    anyhow::ensure!(deployed, "bin-sync of v{version} deployed nothing");
    let client = crate::gui::ipc::connect_or_spawn(egui::Context::default(), None)?;
    drop(client);
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    Ok(c)
}

/// R16 (A9) — USER REQUIREMENT (2026-12-02): updating Pulse never ends a
/// remote session. A held Pulse ssh session started by build N (its holder
/// N, deployed in `bin\` and started the GUI's way), a long-lived marker
/// process in it and a job that prints WHILE Pulse is down; then the REAL
/// update path — the GUI's handoff (`hand_off_update` in its own process,
/// which exits holding the gate: the quiesce and the update-in-progress
/// marker), the new GUI's bin-sync of build N+1 (`TC_PROBE_NEXT_EXE`, a
/// pulse.exe embedding a DIFFERENT holder build) and its connect, which
/// starts the new service from `bin\`. Asserted:
///  - the SAME holder instance (`ls`), the marker pid alive, the tab
///    reattached ("REATTACHED", never "new held session"), the screen
///    restored by the holder (the line printed while Pulse was down shows);
///  - NO kill: none queued, the holder never asked to end;
///  - the first reattach runs the old build's own attach (the daemon
///    reattaches through the live holder's build at once and delivers N+1
///    in the background); once N+1 is delivered, a reattach (the link cut)
///    goes through the SKEW path: N+1's attach client re-exec'd the OLD
///    build's binary with NO `--create` (its argv) — same instance, nothing
///    created, no kill; and N+1's gc keeps the old build ("a session runs
///    it").
fn case_update_keeps_sessions() -> anyhow::Result<()> {
    ensure_isolated_daemon("update_keeps_sessions")?;
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG".into()));
    };
    let Some(next) = std::env::var_os("TC_PROBE_NEXT_EXE").map(std::path::PathBuf::from) else {
        return Err(skip("no TC_PROBE_NEXT_EXE (a pulse.exe embedding a different holder build: scripts/persist-rig/update-probe.ps1 builds it)".into()));
    };
    let me = std::env::current_exe()?;
    let (ver_n, ver_n1) = (format!("{}-probe-n", env!("CARGO_PKG_VERSION")), format!("{}-probe-n1", env!("CARGO_PKG_VERSION")));
    let bin_exe = crate::state::data_dir().join("bin").join("pulse.exe");
    let log0 = daemon_log_len();
    // Build N, installed and started the way a user's Pulse runs.
    let mut c = deploy_and_start(&me, &ver_n)?;
    let (pid_n, exe_n) = daemon_now()?;
    anyhow::ensure!(std::path::Path::new(&exe_n) == bin_exe, "premise: build N's service runs from bin\\ ({exe_n})");
    let args: Vec<&str> = rig.iter().map(String::as_str).collect();
    let id = create_ssh_terminal(&mut c, "__probe_update_keeps__", &args)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    let mut rid = 16500u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    await_log(log0, 10, "new held session")?;
    let sid = hold_id_of(id);
    let tag = &id.simple().to_string()[..8];
    // The held session's build N (its holder's sidecar), and its instance.
    let ls_line = |rig: &[String]| -> anyhow::Result<Option<serde_json::Value>> {
        let (_, out, _) = rig_exec(rig, "for b in \"$HOME\"/.pulse/rt/*/pulse-hold; do \"$b\" ls && break; done", b"")?;
        Ok(out.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).find(|v| v["id"].as_str() == Some(sid.as_str())))
    };
    let (_, side, _) = rig_exec(&rig, &format!("cat \"$HOME\"/.pulse/run/*/{sid}.json"), b"")?;
    let sc: serde_json::Value = serde_json::from_str(side.trim()).map_err(|e| anyhow::anyhow!("the session's sidecar ({side:?}): {e}"))?;
    let (build_n, inst0) = (sc["build"].as_str().unwrap_or("").to_string(), sc["inst"].as_str().unwrap_or("").to_string());
    anyhow::ensure!(build_n.len() == 64 && !inst0.is_empty(), "premise: the holder named its build and instance: {sc}");
    let n12 = build_n[..12].to_string();
    // The marker, and a job that prints only once Pulse is down.
    let flag = format!("/tmp/pulse-upd-{tag}");
    ctl_send(&mut ctl, &mut rid, id, format!("sleep 100000 & echo MARK=$!; (while [ ! -e {flag} ]; do sleep 0.2; done; echo DURING-UPDATE-{tag}; : > {flag}.done) &\r").as_bytes())?;
    let shot = await_screen(&mut ctl, &mut rid, id, 20, "MARK", |l| l.iter().any(|x| x.starts_with("MARK=")))?;
    let mark = shot.iter().find_map(|l| l.strip_prefix("MARK=")).unwrap_or("").trim().to_string();
    anyhow::ensure!(mark.parse::<u32>().is_ok(), "premise: the marker's pid: {mark:?}");
    std::thread::sleep(Duration::from_millis(2800)); // a durable, idle checkpoint

    // ── the update: the GUI's handoff, in a process that exits holding it.
    let log_u = daemon_log_len();
    drop(ctl);
    drop(c);
    let out = crate::hidden_command(&me)
        .args(["--probe", "update_handoff_child"])
        .env("PULSE_PROBE_UPDATE_FROM", &ver_n)
        .env("PULSE_PROBE_UPDATE_TO", &ver_n1)
        .stdin(std::process::Stdio::null())
        .output()?;
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    anyhow::ensure!(said.contains("HANDOFF-OK"), "the update handoff failed: {said}");
    anyhow::ensure!(crate::state::data_dir().join("update-pending.json").exists(), "premise: the handoff's marker holds starts");
    anyhow::ensure!(matches!(crate::daemon::procinfo::process_image(pid_n), crate::daemon::procinfo::ProcImage::Gone), "premise: build N's service was quiesced");
    // Pulse is down: the session keeps running, and prints.
    rig_run(&rig, &format!("touch {flag}"), b"")?;
    // Barrier: the job printed (its own word after the line).
    let printed = rig_run(&rig, &format!("n=0; while [ ! -e {flag}.done ] && [ $n -lt 300 ]; do sleep 0.1; n=$((n+1)); done; test -e {flag}.done && echo PRINTED"), b"")?;
    anyhow::ensure!(printed.contains("PRINTED"), "premise: the session printed while Pulse was down");
    // ── the new GUI: bin-sync of build N+1 (ends the update's hold), connect.
    let mut c = deploy_and_start(&next, &ver_n1)?;
    anyhow::ensure!(!crate::state::data_dir().join("update-pending.json").exists(), "the deploy of the update's target ended its hold");
    let (_, exe_n1) = daemon_now()?;
    anyhow::ensure!(std::path::Path::new(&exe_n1) == bin_exe && std::fs::read(&bin_exe)? == std::fs::read(&next)?, "the new service is build N+1, from bin\\ ({exe_n1})");
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let after = await_log(log_u, 180, "REATTACHED to the held session")?;
    anyhow::ensure!(!after.contains("new held session"), "the update started a NEW session:\n{after}");
    await_screen(&mut ctl, &mut rid, id, 30, "the line printed while Pulse was down", |l| l.iter().any(|x| x.contains(&format!("DURING-UPDATE-{tag}"))))?;
    let t = ctl_term(&mut ctl, &mut rid, id)?;
    anyhow::ensure!(t.status == "running" && t.persist.as_ref().is_some_and(|p| p.held), "the tab is reattached and held: {} {:?}", t.status, t.persist);
    // The same instance; the marker alive; nothing asked to end it.
    let now = ls_line(&rig)?;
    anyhow::ensure!(now.as_ref().and_then(|v| v["inst"].as_str()) == Some(inst0.as_str()), "not the same holder instance: {now:?} (was {inst0})");
    let alive = rig_run(&rig, &format!("kill -0 {mark} && echo MARK-ALIVE"), b"")?;
    anyhow::ensure!(alive.contains("MARK-ALIVE"), "the marker process {mark} died in the update");
    let (_, hlog, _) = rig_exec(&rig, &format!("cat \"$HOME\"/.pulse/run/*/{sid}.log"), b"")?;
    anyhow::ensure!(!hlog.contains("kill requested") && !hlog.contains("kill REFUSED"), "a kill reached the holder:\n{hlog}");
    anyhow::ensure!(!crate::state::data_dir().join("holder-pending-kills.json").exists(), "a kill was queued in the update");
    // The skew path: the attach client now is the OLD build's binary,
    // re-exec'd WITHOUT --create; and the new build's gc keeps the old one.
    // (The holder itself — forked from the CREATING attach, never exec'd —
    // still shows that attach's argv: it is left out by its pid.)
    let holder_pid = sc["pid"].as_i64().unwrap_or(-1).to_string();
    let skew_attach = |rig: &[String]| -> anyhow::Result<String> {
        let (_, ps_out, _) = rig_exec(rig, "ps -eo pid=,args=", b"")?;
        Ok(ps_out
            .lines()
            .map(str::trim)
            .filter(|l| l.contains(" attach ") && l.contains(&sid) && l.split_whitespace().next() != Some(holder_pid.as_str()))
            .collect::<Vec<_>>()
            .join("\n"))
    };
    // The first reattach after the update runs the live holder's OWN build
    // (the daemon reattaches through it at once and delivers N+1 in the
    // background — `persist_plan`): the old build's attach to its own live
    // holder (a plain reattach: it never creates beside a live holder).
    // R16 integration (A10 x B3): and ATTACH-ONLY — the record names a live,
    // settled session, so the daemon's command carries no `--create` (R15's
    // reattach command could create if it found nothing).
    let attach = skew_attach(&rig)?;
    anyhow::ensure!(
        attach.lines().count() >= 1 && attach.lines().all(|l| l.contains(&format!("/rt/{n12}/pulse-hold attach")) && !l.contains("--create")),
        "the first reattach did not run the old build's attach, attach-only: {attach:?}"
    );
    let n1 = {
        let out = crate::hidden_command(&next).arg("--holders").stdin(std::process::Stdio::null()).output()?;
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        v.as_array().and_then(|a| a.iter().find(|b| b["arch"] == "x86_64")).and_then(|b| b["sha"].as_str()).map(|s| s.chars().take(12).collect::<String>()).unwrap_or_default()
    };
    anyhow::ensure!(n1.len() == 12 && n1 != n12, "premise: N+1 embeds a DIFFERENT holder build ({n1:?} vs {n12})");
    // N+1 delivered (recorded for the host, after the background upload):
    // from now on a reattach goes through N+1's attach client — the SKEW
    // path (`maybe_reexec`) into the old build, attach-only.
    let n1_full = {
        let hosts = || std::fs::read_to_string(crate::state::data_dir().join("holder-hosts.json")).unwrap_or_default();
        let t0 = Instant::now();
        while !hosts().contains(&format!("\"{n1}")) {
            anyhow::ensure!(t0.elapsed() < Duration::from_secs(180), "N+1's holder was never delivered for the host: {}", hosts());
            std::thread::sleep(Duration::from_millis(500));
        }
        hosts()
    };
    anyhow::ensure!(rig_run(&rig, &format!("test -x \"$HOME/.pulse/rt/{n1}/pulse-hold\" && echo N1-THERE"), b"")?.contains("N1-THERE"), "premise: N+1's holder is on the host ({n1_full})");
    // N+1's gc keeps the old build while its holder runs.
    let (_, gc, _) = rig_exec(&rig, &format!("\"$HOME/.pulse/rt/{n1}/pulse-hold\" gc; test -x \"$HOME/.pulse/rt/{n12}/pulse-hold\" && echo OLD-BUILD-KEPT"), b"")?;
    anyhow::ensure!(gc.contains(&format!("kept {n12}: a session runs it")) && gc.contains("OLD-BUILD-KEPT"), "the new build's gc did not keep the running old build:\n{gc}");
    // A second reattach (the link cut): through the skew path, creating nothing.
    let log_2 = daemon_log_len();
    anyhow::ensure!(kill_daemon_ssh_children()? >= 1, "no ssh.exe to kill");
    let again = await_log(log_2, 90, "REATTACHED to the held session")?;
    anyhow::ensure!(!again.contains("new held session"), "the second reattach created a session:\n{again}");
    // (The killed link's attach may still be ending: wait for the skewed one.)
    let t0 = Instant::now();
    let attach = loop {
        let a = skew_attach(&rig)?;
        if a.lines().count() == 1 || t0.elapsed() > Duration::from_secs(30) {
            break a;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    anyhow::ensure!(
        attach.lines().count() == 1 && attach.contains(&format!("/rt/{n12}/pulse-hold attach")) && !attach.contains("--create"),
        "the reattach after N+1's delivery did not go through the skew path (re-exec of the old build, attach-only): {attach:?}"
    );
    let (_, hlog, _) = rig_exec(&rig, &format!("cat \"$HOME\"/.pulse/run/*/{sid}.log"), b"")?;
    anyhow::ensure!(!hlog.contains("kill requested") && !hlog.contains("kill REFUSED"), "a kill reached the holder:\n{hlog}");
    anyhow::ensure!(ls_line(&rig)?.as_ref().and_then(|v| v["inst"].as_str()) == Some(inst0.as_str()), "the second reattach changed the instance");
    anyhow::ensure!(rig_run(&rig, &format!("kill -0 {mark} && echo MARK-ALIVE"), b"")?.contains("MARK-ALIVE"), "the marker died");
    println!("[probe]   update N ({n12}) -> N+1 ({n1}): same instance {inst0}, marker {mark} alive, reattached through the old build (attach-only), no kill");
    ensure_no_new_panics(log0)?;
    // Done: the session is ended (Delete), and the isolated service goes
    // back to this probe's own executable.
    let _ = rig_run(&rig, &format!("kill {mark}; rm -f {flag} {flag}.done"), b"");
    delete_terminal(&mut c, id);
    drop(ctl);
    let _ = restart_isolated_daemon(c, false)?;
    Ok(())
}

/// The pipe frames in `bytes` (what a pipe-lane attach printed).
fn pipe_frames(bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut dec = pulse_hold::wire::pipe::Decoder::default();
    dec.push(bytes);
    let mut v = Vec::new();
    while let Ok(Some(f)) = dec.pop() {
        v.push(f);
    }
    v
}

/// The JSON payloads of the holder verb `verb` in `bytes`, stamped `tok`.
fn holder_verbs(bytes: &[u8], tok: &str, verb: &str) -> Vec<serde_json::Value> {
    let text = String::from_utf8_lossy(bytes);
    let pre = format!("\x1b]7717;{tok};{verb};");
    text.match_indices(&pre)
        .filter_map(|(i, _)| {
            let rest = &text[i + pre.len()..];
            let hex = &rest[..rest.find('\x07')?];
            serde_json::from_slice(&pulse_hold::unhex(hex)?).ok()
        })
        .collect()
}

/// R16 (A10; the contract for r16-b's Astra 4 item): the Pulse lane's
/// ATTACH-ONLY held commands (`HeldMode::AttachOnly`: a session id Pulse
/// already knows), GENERATED as Pulse sends them and run by the rig's sshd
/// against the REAL holder this pulse.exe embeds (installed through the
/// generated upload):
///  - a known id whose holder is there: the tty and pipe lanes ATTACH
///    (`hattach` created:false) — nothing new is created;
///  - the holder gone: both lanes end with the distinct "absent" exit
///    (`ATTACH_ABSENT_RC`) — the tty lane's in-band `hnote` absent stamped
///    with the launch's nonce, the pipe lane's REFUSED `"absent":true` — and
///    NO shell runs the launch's rc, nothing is created;
///  - no usable holder binary: the attach-only body ends 8 (no shell);
///    control: the creating body falls through to today's plain shell.
fn case_held_attach_only() -> anyhow::Result<()> {
    use crate::daemon::bootstrap as bs;
    use crate::daemon::persist as ps;
    use pulse_hold::verbs;
    use pulse_hold::wire::pipe as pf;
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (ssh args of a disposable key-auth host)".into()));
    };
    let Some(bin) = ps::bin_for_machine("x86_64") else { anyhow::bail!("this pulse.exe bundles no x86_64 holder (run scripts/build-holder.ps1)") };
    let (_, up, err) = rig_exec(&rig, &ps::sh_c(&ps::upload_body(bin.h12(), bin.sha)), bin.bytes)?;
    let (_, have, _) = rig_exec(&rig, &format!("test -x \"$HOME/.pulse/rt/{}/pulse-hold\" && echo HAVE-HOLDER", bin.h12()), b"")?;
    anyhow::ensure!(have.contains("HAVE-HOLDER"), "premise: the real holder is installed through the generated upload ({up:?} {err:?})");
    let h = format!("\"$HOME/.pulse/rt/{}/pulse-hold\"", bin.h12());
    let sid = Uuid::new_v4();
    let tag = &sid.simple().to_string()[..8];
    let rc = format!("echo RC-RAN-{tag}\n");
    let mut secret = [0u8; 32];
    secret[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    secret[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    let held = bs::HeldSpawn { id: sid, htok: "0123456789abcdef".into(), since: None, hashes: vec![bin.h12().to_string()], reap_days: 0 };
    let hello = pf::frame(pf::HELLO, serde_json::json!({ "secret": pulse_hold::hex(&secret), "cols": 100, "rows": 30, "term": "xterm-256color", "htok": "fedcba9876543210" }).to_string().as_bytes());
    let mut credential = verbs::secret_line(&secret, "fedcba9876543210").trim_end_matches('\r').as_bytes().to_vec();
    credential.extend_from_slice(verbs::SECRET_INERT_TRAILER);
    let listed = || -> anyhow::Result<Vec<String>> {
        let (_, out, _) = rig_exec(&rig, &format!("{h} ls"), b"")?;
        Ok(out.lines().filter(|l| l.contains(&sid.to_string())).map(str::to_string).collect())
    };
    let ran_rc = |out: &[u8]| String::from_utf8_lossy(out).contains(&format!("RC-RAN-{tag}"));
    let run_b = |cmd: &str, stdin: &[u8]| -> anyhow::Result<(Option<i32>, Vec<u8>, String)> {
        // (The frames are binary: stdout as bytes.)
        use std::io::Write as _;
        let mut child = crate::hidden_command("ssh.exe")
            .args(["-o", "BatchMode=yes", "-T"])
            .args(&rig)
            .arg(cmd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        if let Some(mut i) = child.stdin.take() {
            let _ = i.write_all(stdin);
        }
        let out = child.wait_with_output()?;
        Ok((out.status.code(), out.stdout, String::from_utf8_lossy(&out.stderr).into_owned()))
    };

    // The session, created through the CREATING pipe command.
    let (_, out, err) = run_b(&bs::ssh_pipe_command_held(rc.as_bytes(), &held), &hello)?;
    let frames = pipe_frames(&out);
    anyhow::ensure!(frames.iter().any(|(k, _)| *k == pf::OUTPUT), "premise: the creating command attached: {frames:?} {err:?}");
    let first = listed()?;
    let inst = first.first().and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok()).and_then(|v| v["inst"].as_str().map(str::to_string));
    let Some(inst) = inst else { anyhow::bail!("premise: the created session is listed with its instance: {first:?}") };

    // 1. Known id, holder there: the attach-only commands ATTACH.
    let (code, out, err) = run_b(&bs::ssh_pipe_command_held_as(rc.as_bytes(), &held, bs::HeldMode::AttachOnly), &hello)?;
    let frames = pipe_frames(&out);
    let image: Vec<u8> = frames.iter().filter(|(k, _)| *k == pf::OUTPUT).flat_map(|(_, p)| p.clone()).collect();
    let att = holder_verbs(&image, "fedcba9876543210", verbs::HATTACH);
    anyhow::ensure!(
        att.first().is_some_and(|a| a["created"] == false && a["inst"].as_str() == Some(inst.as_str())) && code != Some(verbs::ATTACH_ABSENT_RC),
        "pipe, holder there: attached to the same session ({code:?}, {att:?}, {err:?})"
    );
    let (code, out, err) = run_b(&bs::ssh_remote_command_held_as(rc.as_bytes(), &held, bs::HeldMode::AttachOnly), &credential)?;
    let att = holder_verbs(&out, "fedcba9876543210", verbs::HATTACH);
    anyhow::ensure!(
        att.first().is_some_and(|a| a["created"] == false && a["inst"].as_str() == Some(inst.as_str())) && code != Some(verbs::ATTACH_ABSENT_RC),
        "tty, holder there: attached to the same session ({code:?}, {att:?}, {err:?})"
    );
    anyhow::ensure!(listed()?.len() == 1, "nothing new was created: {:?}", listed()?);

    // 2. The holder gone: the distinct "absent" exit, no shell, nothing created.
    let (_, out, _) = rig_exec(&rig, &format!("{h} kill --id {sid} --inst {inst}"), b"")?;
    anyhow::ensure!(out.contains(&format!("ended {sid} {inst}")), "premise: the session was ended: {out:?}");
    let (code, out, err) = run_b(&bs::ssh_pipe_command_held_as(rc.as_bytes(), &held, bs::HeldMode::AttachOnly), &hello)?;
    let refused: Vec<serde_json::Value> = pipe_frames(&out).iter().filter(|(k, _)| *k == pf::REFUSED).filter_map(|(_, p)| serde_json::from_slice(p).ok()).collect();
    anyhow::ensure!(
        code == Some(verbs::ATTACH_ABSENT_RC) && refused.first().is_some_and(|r| r["absent"] == true),
        "pipe, holder gone: absent ({code:?}, {refused:?}, {err:?})"
    );
    let (code, out, err) = run_b(&bs::ssh_remote_command_held_as(rc.as_bytes(), &held, bs::HeldMode::AttachOnly), &credential)?;
    let notes = holder_verbs(&out, &held.htok, verbs::HNOTE);
    anyhow::ensure!(
        code == Some(verbs::ATTACH_ABSENT_RC) && notes.iter().any(|n| n["kind"] == verbs::NOTE_ABSENT),
        "tty, holder gone: absent, said in-band under the launch's nonce ({code:?}, {notes:?}, {err:?})"
    );
    anyhow::ensure!(!ran_rc(&out), "no shell ran the launch's rc");
    anyhow::ensure!(listed()?.is_empty(), "nothing was created: {:?}", listed()?);

    // 3. No usable holder binary: the attach-only body starts nothing (8);
    // control: the creating body falls through to today's plain shell.
    let nobin = bs::HeldSpawn { hashes: vec!["000000000000".into()], ..held.clone() };
    let (code, out, _) = run_b(&bs::ssh_remote_command_held_as(rc.as_bytes(), &nobin, bs::HeldMode::AttachOnly), b"")?;
    anyhow::ensure!(code == Some(bs::HELD_ATTACH_ONLY_NO_HOLDER_RC) && !ran_rc(&out), "no holder binary: attach-only ends {code:?} without a shell");
    let (_, out, _) = run_b(&bs::ssh_remote_command_held(rc.as_bytes(), &nobin), b"exit\n")?;
    anyhow::ensure!(ran_rc(&out), "control: the creating body's plain-shell fallback ran the rc: {:?}", String::from_utf8_lossy(&out));
    println!("[probe]   attach-only: attached to the known session; absent (rc {}) with no shell once it was gone", verbs::ATTACH_ABSENT_RC);
    Ok(())
}

/// The host-side gate of `nohook_held_case`: a per-run `stty` wrapper (its
/// own directory, first on root's PATH through a per-run sudoers drop-in —
/// R15, Astra 12: never an overwritten `/usr/local/bin/stty`) that, while
/// armed, marks the reader's `-echo` ("entered") and, at its `echo` (right
/// after its last read), records ITS OWN TERMINAL in "in-reads" and waits —
/// bounded (60 s) — for "open"; "released" says it went on.
///
/// R16 (A8, Astra 12): the wrapper and everything root writes live under a
/// ROOT-OWNED directory (`r`: `/var/lib/pulse-nohook-<tag>`, its ancestry
/// root's) — R15 put them in a `chmod 777` directory under `/tmp`, the parent
/// of a `secure_path` entry. The only directory another account may write is
/// the probe user's own signal directory (`u`): `armed` and `open`, which
/// the wrapper only tests for, never writes or follows.
fn nohook_gate_script(r: &str, u: &str) -> String {
    format!(
        "#!/bin/sh\nif [ -e {u}/armed ]; then\n  case \"$1\" in\n    -echo) : > {r}/state/entered;;\n    echo) tty > {r}/state/in-reads.tmp 2>&1; mv {r}/state/in-reads.tmp {r}/state/in-reads; n=0; while [ ! -e {u}/open ] && [ $n -lt 600 ]; do sleep 0.1; n=$((n+1)); done; : > {r}/state/released;;\n  esac\nfi\nexec /bin/stty \"$@\"\n"
    )
}

/// R16 (A8, Astra 12): the host-wide settings the nohook gate changes
/// (sudo's `secure_path`, root's login shell) are SERIALIZED across runs —
/// one run at a time holds this lock directory (made atomically by `mkdir`,
/// its owner tag inside) — and the lock's holder first rolls back whatever
/// an earlier, interrupted run left (its drop-in, root's shell from its
/// backup). A lock older than any run (30 min) is an interrupted run's.
const NOHOOK_HOST_LOCK: &str = "/var/lib/pulse-nohook.lock";

/// The rollback of run `tag` (root): its drop-in removed, root's login
/// shell restored from its backup, its state removed, and the host lock
/// released when it is this run's. Safe to run at ANY point — before the
/// install began, half-way, or after it.
fn nohook_rollback_script(tag: &str) -> String {
    let r = format!("/var/lib/pulse-nohook-{tag}");
    format!(
        "n=0; while [ -e {r}/state/in-reads ] && [ ! -e {r}/state/released ] && [ $n -lt 100 ]; do sleep 0.1; n=$((n+1)); done; \
         rm -f /etc/sudoers.d/zz-pulse-nohook-{tag}; \
         if [ -s {r}/root-shell ]; then s=$(cat {r}/root-shell); sed -i \"s#^\\(root:.*:\\)[^:]*\\$#\\1$s#\" /etc/passwd; fi; \
         rm -rf {r}; if [ \"$(cat {NOHOOK_HOST_LOCK}/owner 2>/dev/null)\" = {tag} ]; then rm -rf {NOHOOK_HOST_LOCK}; fi; echo ROLLED-BACK"
    )
}

/// R13/R14/R15 (A4, Astra 12): the held line is PROVEN held.
///  1. The gate (above) holds the nested shell's reader between its last
///     read and its note, and names the terminal it reads.
///  2. The line is typed through the controller (`SendRaw`): its `Done` is
///     the DAEMON'S receipt that the chunk went through the input path (and
///     was held, or written) — not an asynchronous send still in flight.
///  3. On THAT terminal (not a host-wide `pgrep` guess), `FIONREAD` is 0:
///     the daemon holds the line.
///  4. The gate opens; the note comes; the daemon reports exactly the
///     line's bytes delivered on that acknowledgement — and only then does
///     the shell's output show it.
///  5. Cleanup waits for the reader to have gone on ("released") before the
///     gate is removed.
fn nohook_held_case(shell: &str, name: &str, rid0: u64) -> anyhow::Result<()> {
    let Some(rig) = persist_rig() else {
        return Err(skip(format!("no TC_PERSIST_RIG (ssh args of a disposable key-auth host with sudo and {shell})")));
    };
    let probe = rig_run(&rig, &format!("command -v {shell}; sudo -n true && echo SUDO-OK; command -v visudo"), b"")?;
    anyhow::ensure!(probe.contains("SUDO-OK"), "premise: the rig has passwordless sudo: {probe:?}");
    // (Alpine installs dash as /usr/bin/dash — no /bin/dash.)
    let suffix = format!("/{shell}");
    let path = probe.lines().map(str::trim).find(|l| l.starts_with('/') && l.ends_with(&suffix)).map(str::to_string);
    let Some(path) = path else { anyhow::bail!("premise: the rig has {shell}: {probe:?}") };
    anyhow::ensure!(probe.contains("/visudo"), "premise: the rig has visudo (the gate's sudoers drop-in is checked before use): {probe:?}");
    // The gate: a per-run ROOT-OWNED directory `r` (its wrapper first on
    // root's PATH through sudo's secure_path, set by a per-run drop-in
    // checked by visudo first; root's signals; the backup of root's login
    // shell) and the probe user's own signal directory `u` (armed, open):
    // DISARMED. R16 (A8, Astra 12): the rollback is established BEFORE the
    // first change (the guard below exists before the install runs, and the
    // rollback is safe at any point of it); host-wide settings are
    // serialized across runs (`NOHOOK_HOST_LOCK`), and an interrupted run's
    // leftovers are rolled back first, under that lock.
    let run_tag = Uuid::new_v4().simple().to_string()[..8].to_string();
    let r = format!("/var/lib/pulse-nohook-{run_tag}");
    let u = format!("/tmp/pulse-nohook-{run_tag}-u");
    let drop_in = format!("/etc/sudoers.d/zz-pulse-nohook-{run_tag}");
    let ash_root = shell == "ash";
    struct Ungate<'a>(&'a [String], String, String);
    impl Drop for Ungate<'_> {
        fn drop(&mut self) {
            let (tag, u) = (&self.1, &self.2);
            // Open the gate (the probe user's own signal), then — as root —
            // wait (bounded) for a reader held in it to go on before
            // anything of it is removed; roll the host back.
            let _ = rig_run(self.0, &format!("touch {u}/open 2>/dev/null; true"), b"");
            let _ = rig_script(self.0, &nohook_rollback_script(tag), true);
            let _ = rig_run(self.0, &format!("rm -rf {u}"), b"");
        }
    }
    let _ungate = Ungate(&rig, run_tag.clone(), u.clone());
    rig_run(&rig, &format!("rm -rf {u}; mkdir -m 0755 {u}"), b"")?;
    let install = format!(
        "set -e; umask 022; n=0; \
         until mkdir {NOHOOK_HOST_LOCK} 2>/dev/null; do \
           if [ -n \"$(find {NOHOOK_HOST_LOCK} -maxdepth 0 -mmin +30 2>/dev/null)\" ]; then rm -rf {NOHOOK_HOST_LOCK}; continue; fi; \
           n=$((n+1)); if [ $n -ge 1200 ]; then echo GATE-HOST-BUSY; exit 1; fi; sleep 0.1; done; \
         echo {run_tag} > {NOHOOK_HOST_LOCK}/owner; \
         for d in /var/lib/pulse-nohook-*; do [ -d \"$d\" ] || continue; [ \"$d\" = {r} ] && continue; \
           if [ -s \"$d/root-shell\" ]; then s=$(cat \"$d/root-shell\"); sed -i \"s#^\\(root:.*:\\)[^:]*\\$#\\1$s#\" /etc/passwd; fi; rm -rf \"$d\"; done; \
         rm -f /etc/sudoers.d/zz-pulse-nohook-*; \
         mkdir -m 0755 {r} {r}/bin {r}/state; \
         printf %s {b64} | base64 -d > {r}/bin/stty; chmod 755 {r}/bin/stty; \
         printf 'Defaults secure_path=\"{r}/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"\\n' > {r}/sudoers; \
         visudo -cf {r}/sudoers >/dev/null{ash}; install -m 0440 {r}/sudoers {drop_in}{ash_switch}; echo GATE-INSTALLED",
        b64 = crate::daemon::bootstrap::base64_encode(nohook_gate_script(&r, &u).as_bytes()),
        // (ash: root's own login shell for this case — its backup written
        // BEFORE the switch; the rig's is restored after.)
        ash = if ash_root { format!("; (umask 077; grep '^root:' /etc/passwd | cut -d: -f7 > {r}/root-shell)") } else { String::new() },
        ash_switch = if ash_root { format!("; sed -i 's#^\\(root:.*:\\)[^:]*$#\\1{path}#' /etc/passwd") } else { String::new() },
    );
    let installed = rig_script(&rig, &install, true)?;
    anyhow::ensure!(installed.contains("GATE-INSTALLED"), "the gate could not be installed: {installed:?}");
    // The premises of the hygiene: root-owned, not group/other-writable,
    // up to `/`; the user's signal directory is the only writable one.
    let owners = rig_run(&rig, &format!("for p in {r}/bin/stty {r}/bin {r}/state {r} /var/lib /var; do stat -c '%U %a %n' $p; done"), b"")?;
    let root_only = |l: &str| {
        let mut w = l.split(' ');
        w.next() == Some("root") && w.next().and_then(|m| u32::from_str_radix(m, 8).ok()).is_some_and(|m| m & 0o022 == 0)
    };
    let owned: Vec<&str> = owners.lines().filter(|l| !l.trim().is_empty()).collect();
    anyhow::ensure!(owned.len() == 6 && owned.iter().all(|l| root_only(l)), "premise: the gate's wrapper and state are under root-owned, non-writable ancestry: {owners:?}");
    let opener = if ash_root { "sudo su".to_string() } else { format!("sudo su -s {path}") };
    let which = rig_run(&rig, &format!("{opener} -c 'command -v stty; echo SHELL-IS-$0'"), b"")?;
    anyhow::ensure!(which.lines().next().map(str::trim) == Some(format!("{r}/bin/stty").as_str()), "premise: the gate is the stty the nested {shell} runs: {which:?}");
    if ash_root {
        anyhow::ensure!(rig_run(&rig, "sudo grep '^root:' /etc/passwd", b"")?.trim().ends_with(&format!(":{path}")), "premise: root's own login shell is ash for this case");
    }
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let args: Vec<&str> = rig.iter().map(String::as_str).collect();
    let id = create_ssh_terminal(&mut c, name, &args)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master_token()?, None)?;
    let mut rid = rid0;
    await_hooked_prompt(&mut ctl, &mut rid, id, 120)?;
    rig_run(&rig, &format!("touch {u}/armed"), b"")?;
    c.send(&C2D::Input { id, bytes: format!("{opener}\r").into_bytes() })?;
    await_log(log0, 30, &format!("terminal {id}: nested hook injection armed (depth 1"))?;
    // Barrier: the reader entered its reads, read the payload, and is held
    // before its note (host-side; bounded).
    let gate_at = |what: &str| -> anyhow::Result<()> {
        let t0 = Instant::now();
        loop {
            if rig_run(&rig, &format!("test -e {r}/state/{what} && echo GATE-YES"), b"")?.contains("GATE-YES") {
                return Ok(());
            }
            anyhow::ensure!(t0.elapsed() < Duration::from_secs(40), "the nested {shell}'s reader never reached {what:?}");
        }
    };
    gate_at("entered")?;
    gate_at("in-reads")?;
    // The terminal the gate (the nested shell's reader) reads: ITS tty.
    let tty = rig_run(&rig, &format!("cat {r}/state/in-reads"), b"")?.trim().to_string();
    anyhow::ensure!(tty.starts_with("/dev/pts/"), "premise: the gate named its terminal: {tty:?}");
    anyhow::ensure!(log_since(log0).contains(&format!("terminal {id}: nested hook payload written")), "premise: the payload was written before the reader's last read");
    // (fish has no `$((…))`: its own arithmetic.)
    let line: &[u8] = if shell == "fish" { b"echo NOHOOK(math 40 + 2)\r" } else { b"echo NOHOOK$((6*7))\r" };
    // The daemon's receipt: `SendRaw` answers once the chunk went through
    // the input path (`write_user_input`: held here, or written).
    ctl_send(&mut ctl, &mut rid, id, line)?;
    // The line is not in the nested shell's tty while the note is withheld
    // (the daemon holds it). Read as root, on the gate's own terminal.
    let pending = rig_run(
        &rig,
        &format!(
            "sudo python3 -c 'import fcntl,termios,struct,os; f=os.open(\"{tty}\",os.O_RDONLY|os.O_NOCTTY|os.O_NONBLOCK); b=fcntl.ioctl(f,termios.FIONREAD,struct.pack(\"i\",0)); print(\"PENDING=%d\"%struct.unpack(\"i\",b)[0])'"
        ),
        b"",
    )?;
    anyhow::ensure!(pending.contains("PENDING=0"), "the line reached the nested {shell}'s tty ({tty}) before its acknowledgement (not held): {pending:?}");
    let screen = screen_lines(&mut ctl, &mut rid, id)?;
    anyhow::ensure!(!screen.iter().any(|x| x.trim_start().starts_with("NOHOOK42")), "it ran before the acknowledgement");
    // The acknowledgement may come now.
    rig_run(&rig, &format!("touch {u}/open"), b"")?;
    let acked = Instant::now();
    let noted = await_log(log0, 30, &format!("terminal {id}: the nested shell at depth 1 (opener {opener}) has no Pulse hooks"))?;
    let delivered = format!("terminal {id}: {} byte(s) of input held during the hook injection delivered — the injected shell acknowledged its payload", line.len());
    let log = await_log(log0, 15, &delivered)?;
    let (at_note, at_release) = (log.find("has no Pulse hooks").unwrap_or(usize::MAX), log.find(&delivered).unwrap_or(0));
    anyhow::ensure!(at_note < at_release, "released on the note, after it:\n{noted}");
    anyhow::ensure!(acked.elapsed() < Duration::from_secs(8), "the release came {:?} after the gate opened — not the note's doing", acked.elapsed());
    gate_at("released")?;
    await_screen(&mut ctl, &mut rid, id, 15, "NOHOOK42", |l| l.iter().any(|x| x.trim_start().starts_with("NOHOOK42")))?;
    let mine: String = log_since(log0).lines().filter(|l| l.contains(&id.to_string())).collect::<Vec<_>>().join("\n");
    for forbidden in ["were not delivered", "could not be delivered", "DISCARDED", "nested shell hooked (depth 1"] {
        anyhow::ensure!(!mine.contains(forbidden), "the no-hooks {shell}: the daemon logged {forbidden:?}:\n{mine}");
    }
    println!("[probe]   {shell}: the line was held through the reads (not in {tty}), released on the note, then ran");
    ensure_no_new_panics(log0)?;
    rig_run(&rig, &format!("rm -f {u}/armed"), b"")?;
    c.send(&C2D::Input { id, bytes: b"exit\r".to_vec() })?;
    delete_terminal(&mut c, id);
    Ok(())
}

// ───────────── review round 2 (side paths): A11 / A7 / A10 rig probes ─────────────

/// Run `cmd` on the persistence rig (`TC_PERSIST_RIG`) as its login user,
/// `stdin` fed in. Returns stdout + stderr.
fn rig_run(rig: &[String], cmd: &str, stdin: &[u8]) -> anyhow::Result<String> {
    use std::io::Write as _;
    let mut child = crate::hidden_command("ssh.exe")
        .args(["-o", "BatchMode=yes", "-T"])
        .args(rig)
        .arg(cmd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut i) = child.stdin.take() {
        let _ = i.write_all(stdin);
    }
    let out = child.wait_with_output()?;
    Ok(format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

/// `script` run by `sh` on the rig — as root when `root`.
fn rig_script(rig: &[String], script: &str, root: bool) -> anyhow::Result<String> {
    let b64 = crate::daemon::bootstrap::base64_encode(script.as_bytes());
    let sudo = if root { "sudo " } else { "" };
    rig_run(rig, &format!("printf %s {b64} | base64 -d > /tmp/.pr2s.sh && {sudo}sh /tmp/.pr2s.sh; rm -f /tmp/.pr2s.sh"), b"")
}

/// `cmd` run on the rig as the test user: (exit status, stdout, stderr).
fn rig_exec(rig: &[String], cmd: &str, stdin: &[u8]) -> anyhow::Result<(Option<i32>, String, String)> {
    use std::io::Write as _;
    let mut child = crate::hidden_command("ssh.exe")
        .args(["-o", "BatchMode=yes", "-T"])
        .args(rig)
        .arg(cmd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut i) = child.stdin.take() {
        let _ = i.write_all(stdin);
    }
    let out = child.wait_with_output()?;
    Ok((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned()))
}

/// ROUND 9 — N1/N9: EVERY generated shell script is EXECUTED here, in real
/// shells (busybox sh, bash, zsh) on the rig, against a fixture holder —
/// exit status and output checked, never the script's text.
/// - Side lane (`ssh … sh -c '<body>'`, as Pulse runs them): the listing,
///   the kill, the presence probe, the present-check and the upload.
/// - In-band (typed into the user's shell through the GENERATED reader): the
///   hook injection (bash, zsh; under `set -u`, under `set -a`; into a shell
///   that already has a token; without `cksum`; with the completeness line
///   cut), the typed promotion (its own shell; another shell), the kill
///   phase and the arch step.
///
/// (The held/plain ssh bootstrap bodies run in `persist_trust_hostile` and
/// every held probe; the in-band upload stream in `wsl_inband_upload`.)
fn case_generated_scripts() -> anyhow::Result<()> {
    generated_scripts(GsPart::All)
}

// CI runs `generated_scripts` as four parts, each on its own rig (its
// interactive legs are most of its time); together they are every check of
// `generated_scripts`, which still runs them all in one go.

/// `generated_scripts`, part 1: the side lane and the reader run as a
/// script, then the reader typed at interactive bash and zsh.
fn case_generated_scripts_reader() -> anyhow::Result<()> {
    generated_scripts(GsPart::Reader)
}

/// `generated_scripts`, part 2: the reader typed at interactive fish and
/// busybox ash.
fn case_generated_scripts_fish_ash() -> anyhow::Result<()> {
    generated_scripts(GsPart::FishAsh)
}

/// `generated_scripts`, part 3: a desync's stray payload lines at an
/// interactive prompt, and the promotion typed into an interactive bash.
fn case_generated_scripts_stray() -> anyhow::Result<()> {
    generated_scripts(GsPart::Stray)
}

/// `generated_scripts`, part 4: the inert secret line at an interactive
/// prompt, and a real holder that refuses.
fn case_generated_scripts_secret() -> anyhow::Result<()> {
    generated_scripts(GsPart::Secret)
}

/// Which checks of `generated_scripts` run. Every part runs the shared
/// set-up and premises; `All` runs every check once, in the original order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GsPart {
    All,
    Reader,
    FishAsh,
    Stray,
    Secret,
}

impl GsPart {
    /// Section `n` of `generated_scripts` (1 scripted, 2 the interactive
    /// reader in bash/zsh, 3 in fish/ash, 4 stray lines + typed promotion,
    /// 5 secret line + refusing holder).
    fn has(self, n: u8) -> bool {
        match self {
            GsPart::All => true,
            GsPart::Reader => n == 1 || n == 2,
            GsPart::FishAsh => n == 3,
            GsPart::Stray => n == 4,
            GsPart::Secret => n == 5,
        }
    }
}

fn generated_scripts(part: GsPart) -> anyhow::Result<()> {
    use crate::daemon::bootstrap as bs;
    use crate::daemon::persist as ps;
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (ssh args of a disposable key-auth host with passwordless sudo)".into()));
    };
    const H12: &str = "abc123def456";
    const TH: &str = "/srv/th/tester";
    let sid = Uuid::new_v4();
    // R10 (Neon 1 R9-6): `attach` runs what it was handed after `--` (the
    // promotion's `bash --rcfile <rc> -i`), as the holder's shell — or its
    // plain-shell fallback — would: the rc the promotion WRITES is executed.
    let fixture = format!(
        "#!/bin/sh\ncase \"$1\" in version) echo pulse-hold-fixture;; ls) echo '{{\"id\":\"{sid}\",\"attached\":false}}';; \
         kill) echo \"ended $3 ab12\"; echo \"killed $3\";; self-check) echo ok fixture;; publish) mv -f \"$0\" \"$2/pulse-hold\";; \
         attach) echo ATTACHED-OK ENVP=$(env | grep -c -e ^__p -e ^__P -e ^__h=); while [ $# -gt 0 ] && [ \"$1\" != -- ]; do shift; done; [ $# -gt 0 ] && shift; [ $# -gt 0 ] && exec \"$@\";; \
         *) exit 3;; esac\n"
    );
    let sha = pulse_hold::sha256_hex(fixture.as_bytes());
    let reset = format!(
        "mkdir -p {TH}; chown root:root /srv /srv/th; chmod 755 /srv /srv/th; chown tester:tester {TH}; chmod 755 {TH}; \
         rm -rf {TH}/.pulse /tmp/gs-*; mkdir -p {TH}/.pulse/rt/{H12}; \
         printf %s {} | base64 -d > {TH}/.pulse/rt/{H12}/pulse-hold; \
         chown -R tester:tester {TH}/.pulse; chmod 700 {TH}/.pulse {TH}/.pulse/rt {TH}/.pulse/rt/{H12} {TH}/.pulse/rt/{H12}/pulse-hold\n",
        bs::base64_encode(fixture.as_bytes())
    );
    rig_script(&rig, &reset, true)?;
    // (R10: the interactive `zsh -i` leg's own, empty, rc.)
    rig_exec(&rig, &format!("rm -f {TH}/.zshrc {TH}/.bash_history; : > {TH}/.zshrc"), b"")?;
    let mut bad: Vec<String> = Vec::new();
    let mut check = |ok: bool, what: String| {
        println!("[probe]   {} {what}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            bad.push(what);
        }
    };
    let side = |body: &str, stdin: &[u8]| rig_exec(&rig, &format!("env HOME={TH} {}", ps::sh_c(body)), stdin);
    let hashes = vec![H12.to_string()];

    // ── in-band, through the generated reader ──
    // `shell` runs `prelude`, then the READER, then `after`; the payload
    // lines arrive on stdin exactly as Pulse types them after the reader.
    let run_lines = |shell: &str, prelude: &str, reader: &str, lines: &[String], after: &str, path: Option<&str>| {
        let script = format!("{prelude}\n{reader}\n{after}\n");
        let b64 = bs::base64_encode(script.as_bytes());
        let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let run = match path {
            Some(p) => format!("env HOME={TH} PATH={p} $(command -v {shell}) /tmp/gs-r.sh"),
            None => format!("env HOME={TH} {shell} /tmp/gs-r.sh"),
        };
        rig_exec(&rig, &format!("printf %s {b64} | base64 -d > /tmp/gs-r.sh; {run}"), input.as_bytes())
    };
    let reader_run = |shell: &str, prelude: &str, inj: &bs::NestedInjection, after: &str| {
        run_lines(shell, prelude, &inj.reader, &inj.payload_lines(), after, None)
    };
    let tok = "c0ffee0011223344";
    let hooks = bs::nested_injection(tok);
    let inited = |out: &str| out.contains(&format!("7717;{tok};init;"));
    // R13 (A4, Opus A R12-1): "no hooks here". A shell that evaluates
    // nothing says so ONCE under the injection's token (`hnote`, kind
    // `nohook`): busybox ash / dash (no family), a bash or zsh without
    // `cksum` (nothing decoded). Never a shell that carries a token (the
    // parent back in front), never one that evaluated its body (its `init`
    // is the answer), never for lines that are not ours, never for a
    // payload without a note token (the promotion).
    let note = |why: &str| {
        let json = if why == "family" { bs::NOHOOK_NOTE_FAMILY_JSON } else { bs::NOHOOK_NOTE_DECODE_JSON };
        format!("\x1b]7717;{tok};hnote;{}\x07", pulse_hold::hex(json.as_bytes()))
    };
    let any_note = |out: &str| out.contains(";hnote;");
    // (The fish premise: both parts' fish legs depend on it.)
    let (_, have_fish, _) = rig_exec(&rig, "command -v fish || echo NO-FISH", b"")?;
    check(!have_fish.contains("NO-FISH"), "premise: the rig has fish".into());
    // The typed promotion, through the reader: in its own shell it execs
    // the holder; in another shell it runs nothing (a user's `pt` intact).
    let held = bs::HeldSpawn { id: Uuid::new_v4(), htok: "0123456789abcdef".into(), since: None, hashes: hashes.clone(), reap_days: 14 };
    let promo = bs::typed_promotion_script("1111222233334444", "5555666677778888", &held, &bs::TypedExtras::default());
    let promo_inj = bs::nested_injection_with(&promo);
    // The shell the promotion leaves (the holder's, or the fallback's) runs
    // the rc it wrote: hooked with the NEW incarnation's token, never the
    // login shell's (N7).
    let created_init = "7717;5555666677778888;init;";

    if part.has(1) {
        let t = std::time::Instant::now();
        // ── the side lane ──
        let (rc, out, err) = side(&ps::ls_body(&hashes).expect("body"), b"")?;
        let lines = ps::ls_lines(&out);
        check(rc == Some(0) && lines.as_ref().is_ok_and(|l| l.len() == 1 && l[0].contains(&sid.to_string())),
              format!("ls: rc {rc:?}, parsed {lines:?} (stderr {:?})", err.trim()));
        let (rc, out, _) = rig_exec(&rig, &format!("env HOME=/tmp {}", ps::sh_c(&ps::ls_body(&hashes).expect("body"))), b"")?;
        check(rc == Some(0) && ps::ls_lines(&out).is_err(), format!("ls with no holder: an error, never an empty list (rc {rc:?}, {:?})", out.trim()));
        let kid = Uuid::new_v4();
        let (rc, out, err) = side(&ps::kill_body(kid, &hashes).expect("body"), b"")?;
        check(rc == Some(0) && ps::kill_verdict(rc, &out, kid).is_ok(), format!("kill: rc {rc:?} {:?} {:?}", out.trim(), err.trim()));
        let (rc, out, err) = side(&ps::probe_body_for(&[(H12.to_string(), sha.clone())]), b"")?;
        check(rc == Some(0) && out.contains(&format!("HAVE {H12}")) && out.contains("SHATOOL"), format!("presence probe: rc {rc:?} {:?} {:?}", out.trim(), err.trim()));
        let (rc, out, err) = side(&ps::have_check_body(H12, &sha), b"")?;
        check(rc == Some(0) && out.contains("ok fixture"), format!("present-check: rc {rc:?} {:?} {:?}", out.trim(), err.trim()));
        let up = "0123456789ab";
        let (rc, out, err) = side(&ps::upload_body(up, &sha), fixture.as_bytes())?;
        check(rc == Some(0) && out.contains("ok fixture"), format!("upload: rc {rc:?} {:?} {:?}", out.trim(), err.trim()));
        // R16 (A8, Astra 12): the host inventory `typed_lane_off` reads. A path
        // under a directory the user cannot search is UNREADABLE — never ABSENT
        // (R15's `! -e && ! -L` held there); controls: a missing name in a
        // searchable directory, and under a missing parent, are ABSENT.
        rig_script(&rig, "rm -rf /tmp/gs-inv; mkdir -p /tmp/gs-inv/locked/.pulse/rt /tmp/gs-inv/open; chmod 755 /tmp/gs-inv /tmp/gs-inv/open; chmod 700 /tmp/gs-inv/locked\n", true)?;
        let (_, out, _) = rig_exec(&rig, &format!("{HOST_INVENTORY} inv /tmp/gs-inv/locked/.pulse/rt; inv /tmp/gs-inv/open/nothing; inv /tmp/gs-inv/none/deeper/x"), b"")?;
        check(
            out.contains("UNREADABLE /tmp/gs-inv/locked/.pulse/rt") && out.contains("ABSENT /tmp/gs-inv/open/nothing") && out.contains("ABSENT /tmp/gs-inv/none/deeper/x") && !out.contains("ABSENT /tmp/gs-inv/locked"),
            format!("host inventory: an unsearchable parent is unreadable, never absent ({:?})", out.trim()),
        );
        rig_script(&rig, "rm -rf /tmp/gs-inv\n", true)?;

        rig_exec(&rig, "mkdir -p /tmp/gs-bin; for b in base64 stty cat env; do ln -sf $(command -v $b) /tmp/gs-bin/$b; done", b"")?;
        // (R10: a `base64` that prints a command and then fails, beside the real
        // `cksum` and `stty`.)
        rig_exec(
            &rig,
            "mkdir -p /tmp/gs-b64bad; for b in cksum stty cat env; do ln -sf $(command -v $b) /tmp/gs-b64bad/$b; done; \
             printf '#!/bin/sh\\nprintf \"echo PARTIAL-RAN\\\\n\"\\nexit 1\\n' > /tmp/gs-b64bad/base64; chmod 755 /tmp/gs-b64bad/base64",
            b"",
        )?;
        for shell in ["bash", "zsh"] {
            let (_, out, err) = reader_run(shell, "", &hooks, "echo TOK=${__TC_TOK-none}")?;
            check(inited(&out) && out.contains(&format!("TOK={tok}")), format!("{shell}: the hooks install ({:?})", err.trim()));
            // R10 (Astra): and the shell then RUNS commands under set -u — the
            // hooks' own expansions (the DEBUG trap's `COMP_LINE`, `USER`, `PS1`)
            // never abort it: `DONE`, a zero exit, no unbound-variable error.
            let (rc, out, err) = reader_run(shell, "set -u", &hooks, "echo DONE")?;
            check(
                inited(&out) && out.contains("DONE") && rc == Some(0) && !err.contains("unbound") && !err.contains("parameter not set"),
                format!("{shell}: the hooks install under set -u, and commands run after (rc {rc:?}, {:?})", err.trim()),
            );
            let (_, out, _) = reader_run(shell, "__TC_TOK=OLD", &hooks, "echo TOK=$__TC_TOK")?;
            check(!inited(&out) && out.contains("TOK=OLD"), format!("{shell}: a shell with a token is never re-tokened"));
            // A body line cut short (its tag survives): never evaluated.
            let mut cut = hooks.payload_lines().to_vec();
            let i = if shell == "bash" { 1 } else { 2 };
            let keep = cut[i].len() - 20;
            cut[i].truncate(keep);
            let (_, out, _) = run_lines(shell, "", &hooks.reader, &cut, "echo END", None)?;
            check(!inited(&out) && out.contains("END"), format!("{shell}: a truncated body is never evaluated"));
            // The completeness line cut to its tag (no sums at all).
            let mut nosum = hooks.payload_lines().to_vec();
            nosum[3] = bs::NESTED_TAGS[3].to_string();
            let (_, out, _) = run_lines(shell, "", &hooks.reader, &nosum, "echo END", None)?;
            check(!inited(&out) && out.contains("END"), format!("{shell}: a completeness line without sums is never evaluated"));
            // No sums AND no cksum (R8: both sides empty compared equal).
            let (_, out, _) = run_lines(shell, "", &hooks.reader, &nosum, "echo END", Some("/tmp/gs-bin"))?;
            check(!inited(&out) && out.contains("END"), format!("{shell}: no sums and no cksum: never evaluated"));
            // A host without cksum: nothing is evaluated (fails closed).
            let (_, out, _) = run_lines(shell, "", &hooks.reader, &hooks.payload_lines(), "echo END", Some("/tmp/gs-bin"))?;
            check(!inited(&out) && out.contains("END"), format!("{shell}: without cksum nothing is evaluated"));
            // R10 (Astra): a decoder that prints something and then FAILS — its
            // partial output is never evaluated (the sums matched: real cksum).
            let (_, out, _) = run_lines(shell, "", &hooks.reader, &hooks.payload_lines(), "echo END", Some("/tmp/gs-b64bad"))?;
            check(
                !inited(&out) && !out.contains("PARTIAL-RAN") && out.contains("END"),
                format!("{shell}: a decoder that fails after partial output: nothing is evaluated ({:?})", out.trim()),
            );
        }
        let (_, have_dash, _) = rig_exec(&rig, "command -v dash || echo NO-DASH", b"")?;
        let mut posix = vec!["sh"];
        if have_dash.contains("NO-DASH") {
            println!("[probe]   (no dash on the rig: busybox sh only)");
        } else {
            posix.push("dash");
        }
        for shell in posix {
            let (_, out, err) = reader_run(shell, "", &hooks, "echo END")?;
            check(
                out.matches(&note("family")).count() == 1 && !inited(&out) && out.contains("END"),
                format!("{shell}: no hooks here — said once, and the shell runs on ({:?} {:?})", out.trim(), err.trim()),
            );
            let (_, out, _) = reader_run(shell, "__TC_TOK=OLD", &hooks, "echo END")?;
            check(!any_note(&out) && out.contains("END"), format!("{shell}: a shell with a token never says it ({:?})", out.trim()));
            let (_, out, _) = reader_run(shell, "", &bs::nested_injection_with("echo BODY-RAN"), "echo END")?;
            check(!any_note(&out) && out.contains("END"), format!("{shell}: a payload with no note token says nothing ({:?})", out.trim()));
            // The first line is the user's, not ours: the reads stop, nothing said.
            let mut stray = hooks.payload_lines().to_vec();
            stray.insert(0, "echo USERLINE".into());
            let (_, out, _) = run_lines(shell, "", &hooks.reader, &stray, "echo END", None)?;
            check(!any_note(&out), format!("{shell}: lines that are not ours: nothing said ({:?})", out.trim()));
        }
        // R14 (A4, Astra 15): FISH runs its own reader — the polyglot head of
        // the reader line — and says "no hooks here" (family) once, after taking
        // the four lines (never shown, never run); never in a fish carrying a
        // token, never for a payload with no note token, never for lines that
        // are not ours.
        if !have_fish.contains("NO-FISH") {
            let body = &hooks.bash_b64[..32];
            let (_, out, err) = reader_run("fish", "", &hooks, "echo END")?;
            check(
                out.matches(&note("family")).count() == 1 && !inited(&out) && out.contains("END") && !out.contains(body),
                format!("fish: no hooks here — said once, the payload taken unseen, and fish runs on ({:?} {:?})", out.trim(), err.trim()),
            );
            let (_, out, _) = reader_run("fish", "set -gx __TC_TOK OLD", &hooks, "echo END")?;
            check(!any_note(&out) && out.contains("END"), format!("fish: a shell with a token never says it ({:?})", out.trim()));
            let (_, out, _) = reader_run("fish", "", &bs::nested_injection_with("echo BODY-RAN"), "echo END")?;
            check(!any_note(&out) && !out.contains("BODY-RAN") && out.contains("END"), format!("fish: a payload with no note token says nothing, runs nothing ({:?})", out.trim()));
            let mut stray = hooks.payload_lines().to_vec();
            stray.insert(0, "echo USERLINE".into());
            let (_, out, _) = run_lines("fish", "", &hooks.reader, &stray, "echo END", None)?;
            check(!any_note(&out) && out.contains("END"), format!("fish: lines that are not ours: nothing said ({:?})", out.trim()));
        }
        // A body that is evaluated (and here sets no token and says no init):
        // the eval path never says it — whatever the body does.
        let quiet_body = bs::NestedInjection { ack_tok: Some(tok.to_string()), ..bs::nested_injection_with("echo BODY-RAN") };
        let (_, out, _) = reader_run("bash", "", &quiet_body, "echo END")?;
        check(out.contains("BODY-RAN") && !any_note(&out), format!("bash: an evaluated body never says it ({:?})", out.trim()));
        for shell in ["bash", "zsh"] {
            let (_, out, _) = reader_run(shell, "", &hooks, "echo END")?;
            check(inited(&out) && !any_note(&out), format!("{shell}: hooked — its init is the answer, no note"));
            let (_, out, _) = run_lines(shell, "", &hooks.reader, &hooks.payload_lines(), "echo END", Some("/tmp/gs-bin"))?;
            check(
                out.matches(&note("decode")).count() == 1 && !inited(&out) && out.contains("END"),
                format!("{shell}: nothing decoded (no cksum) — said once ({:?})", out.trim()),
            );
            let (_, out, _) = run_lines(shell, "__TC_TOK=OLD", &hooks.reader, &hooks.payload_lines(), "echo END", Some("/tmp/gs-bin"))?;
            check(!any_note(&out), format!("{shell}: nothing decoded in a shell with a token: nothing said"));
        }
        // set -a: nothing of the reader (its encoded body carries the token),
        // and not the token, reaches a child's environment.
        let (_, out, _) = reader_run("bash", "set -a", &hooks, "echo LEAK=$(env | grep -c -e '^__pulse_' -e '^__q[a-z]=' -e '^__TC_TOK=')")?;
        check(inited(&out) && out.contains("LEAK=0"), format!("bash set -a: nothing exported ({:?})", out.lines().last()));
        let (_, out, _) = reader_run("zsh", "setopt allexport", &hooks, "echo LEAK=$(env | grep -c -e '^__pulse_' -e '^__q[a-z]=' -e '^__TC_TOK=')")?;
        check(inited(&out) && out.contains("LEAK=0"), format!("zsh allexport: nothing exported ({:?})", out.lines().last()));
        // R10 (Astra): nor DURING the staging, in bash and zsh — not under
        // allexport, and not when the staging names arrive already EXPORTED
        // (`set +a` alone would leave their export attribute: the encoded body
        // reached every external the reader runs). Every external the reader
        // runs by name (`stty`, `cksum`, `base64`) logs what of ours its
        // environment holds.
        rig_exec(
            &rig,
            "rm -rf /tmp/gs-wrap; mkdir -p /tmp/gs-wrap; for b in stty cksum base64; do r=$(command -v $b); \
             printf '#!/bin/sh\\nenv | grep -c -e ^__pulse_ -e ^__q[a-z]= -e ^__TC_TOK= >> /tmp/gs-wrap.log\\nexec %s \"$@\"\\n' \"$r\" > /tmp/gs-wrap/$b; chmod 755 /tmp/gs-wrap/$b; done",
            b"",
        )?;
        for (shell, prelude) in [
            ("bash", "export __qb=OLD __qh=OLD __qk=OLD __qd=OLD"),
            ("zsh", "export __qb=OLD __qh=OLD __qk=OLD __qd=OLD"),
            ("bash", "set -a"),
            ("zsh", "setopt allexport"),
        ] {
            rig_exec(&rig, "rm -f /tmp/gs-wrap.log", b"")?;
            let (_, out, _) = run_lines(shell, prelude, &hooks.reader, &hooks.payload_lines(), "echo SEEN=$(sort -u /tmp/gs-wrap.log | tr '\\n' ,)", Some("/tmp/gs-wrap:/usr/local/bin:/usr/bin:/bin"))?;
            check(
                inited(&out) && out.contains("SEEN=0,"),
                format!("{shell} `{prelude}`: no external the reader runs sees its staging ({:?})", out.lines().last()),
            );
        }
        // ...nor to a child the BODY starts (the promotion execs the holder):
        // during the eval, none of the reader's staging is exported.
        let inner = bs::nested_payload_for("1111222233334444", "echo INNER=$(env | grep -c -e '^__pulse_' -e '^__q[a-z]=')").expect("payload");
        // (Payloads are bash bodies — zsh is given none to evaluate.)
        let (_, out, _) = reader_run("bash", "set -a; __TC_TOK=1111222233334444", &inner, "")?;
        check(out.contains("INNER=0"), format!("bash allexport: the body's children inherit none of the reader's staging ({:?})", out.trim()));
        let (_, out, err) = reader_run("bash", "__TC_TOK=1111222233334444", &promo_inj, "echo NOT-EXECED")?;
        check(
            out.contains("ATTACHED-OK") && !out.contains("NOT-EXECED") && out.contains(created_init) && !out.contains("7717;1111222233334444;init;"),
            format!("promotion in its own shell execs the holder, whose shell runs the rc hooked with the created token ({:?} {:?})", out.trim(), err.trim()),
        );
        let (_, out, _) = reader_run("bash", "set -u; __TC_TOK=1111222233334444", &promo_inj, "echo NOT-EXECED")?;
        check(out.contains("ATTACHED-OK") && out.contains(created_init), "promotion under set -u".into());
        // Another shell: nothing runs, nothing is defined or REPLACED (R10: the
        // history scrub is inside the guard — a `__tc_hscrub` of that shell's
        // own survives).
        let (_, out, _) = reader_run("bash", "set -u; pt() { echo user-pt; }; __tc_hscrub() { echo user-hs; }", &promo_inj, "echo AFTER=$(pt) HS=$(__tc_hscrub)")?;
        check(
            !out.contains("ATTACHED-OK") && out.contains("AFTER=user-pt") && out.contains("HS=user-hs"),
            format!("promotion in another shell runs nothing ({:?})", out.trim()),
        );
        // Under allexport, none of the promotion's own variables reaches the
        // holder's (so the held shell's) environment.
        let (_, out, _) = reader_run("bash", "set -a; __TC_TOK=1111222233334444", &promo_inj, "")?;
        check(out.contains("ATTACHED-OK ENVP=0") && out.contains(created_init), format!("promotion under set -a: none of its variables in the holder's environment ({:?})", out.trim()));
        // R11 (A2, Astra 10): nor when the promotion's OWN names arrive already
        // exported (by the user): `set +a` keeps an existing export attribute —
        // the promotion clears the names before it assigns them.
        let (_, out, _) = reader_run("bash", "export __pr=U1 __h=U2 __PH=U3 __pra=U4 __ph_=U5 __pa_=U6 __pn=U7; __TC_TOK=1111222233334444", &promo_inj, "")?;
        check(out.contains("ATTACHED-OK ENVP=0") && out.contains(created_init), format!("promotion with its own names pre-exported: none reaches the holder's environment ({:?})", out.trim()));
        // R12 (A4, Astra medium): a promotion that does NOT exec the attach
        // client says so, and why — ONE `{"kind":"promo"}` note stamped with
        // the spawn's nonce (`held.htok`) — so Pulse retires the runtime it
        // installed for it; the shell carries on. A decoder that fails (a
        // `gzip` that exits 1, as on a damaged pack), no usable holder, a shell
        // inside a held session. Controls: a promotion that execs, and one
        // typed into another shell, print none.
        let promo_note = |held: &bs::HeldSpawn, why: &str| {
            format!("7717;{};hnote;{}", held.htok, pulse_hold::hex(format!(r#"{{"kind":"promo","text":"{why}"}}"#).as_bytes()))
        };
        let any_note = format!("7717;{};hnote;", held.htok);
        rig_exec(&rig, "rm -rf /tmp/gs-gzbad; mkdir -p /tmp/gs-gzbad; printf '#!/bin/sh\\nexit 1\\n' > /tmp/gs-gzbad/gzip; chmod 755 /tmp/gs-gzbad/gzip", b"")?;
        let gzbad = Some("/tmp/gs-gzbad:/usr/local/bin:/usr/bin:/bin");
        let (_, out, _) = run_lines("bash", "__TC_TOK=1111222233334444", &promo_inj.reader, &promo_inj.payload_lines(), "echo NOT-EXECED", gzbad)?;
        check(
            out.contains(&promo_note(&held, "undecoded")) && out.matches(&any_note).count() == 1 && out.contains("NOT-EXECED") && !out.contains("ATTACHED-OK"),
            format!("promotion whose rc does not unpack: no exec, Pulse told why (undecoded) ({:?})", out.trim()),
        );
        let nobin = bs::HeldSpawn { hashes: vec!["0000000000aa".into()], ..held.clone() };
        let nobin_inj = bs::nested_injection_with(&bs::typed_promotion_script("1111222233334444", "5555666677778888", &nobin, &bs::TypedExtras::default()));
        let (_, out, _) = reader_run("bash", "__TC_TOK=1111222233334444", &nobin_inj, "echo NOT-EXECED")?;
        check(
            out.contains(&promo_note(&nobin, "no-holder")) && out.matches(&any_note).count() == 1 && out.contains("NOT-EXECED"),
            format!("promotion with no usable holder: Pulse told why (no-holder) ({:?})", out.trim()),
        );
        let (_, out, _) = reader_run("bash", "PULSE_HOLD_ID=x; __TC_TOK=1111222233334444", &promo_inj, "echo NOT-EXECED")?;
        check(
            out.contains(&promo_note(&held, "not-run")) && out.matches(&any_note).count() == 1 && out.contains("NOT-EXECED") && !out.contains("ATTACHED-OK"),
            format!("promotion inside a held session: Pulse told why (not-run) ({:?})", out.trim()),
        );
        let (_, out, _) = reader_run("bash", "__TC_TOK=1111222233334444", &promo_inj, "echo NOT-EXECED")?;
        check(out.contains("ATTACHED-OK") && !out.contains(&any_note), format!("control: a promotion that execs prints no note ({:?})", out.trim()));
        let (_, out, _) = run_lines("bash", "__TC_TOK=OTHERSHELL", &promo_inj.reader, &promo_inj.payload_lines(), "echo NOT-EXECED", gzbad)?;
        check(!out.contains(&any_note) && out.contains("NOT-EXECED"), format!("control: in another shell the promotion prints nothing ({:?})", out.trim()));
        // The kill phase and the arch step (token-guarded payloads).
        let ack = "a1a2a3a4a5a6a7a8";
        let ks = bs::typed_kill_script(&hashes, &[kid], ack, false);
        let kinj = bs::nested_payload_for("1111222233334444", &ks).expect("payload");
        let killed = pulse_hold::hex(format!(r#"{{"kind":"kill","text":"killed {kid}"}}"#).as_bytes());
        let (_, out, _) = reader_run("bash", "__TC_TOK=1111222233334444", &kinj, "")?;
        check(out.contains(&format!("7717;{ack};hnote;{killed}")), "kill phase: the kill acknowledged".into());
        let (_, out, _) = reader_run("bash", "__TC_TOK=WRONGTOKEN; __tc_hscrub() { echo user-hs; }", &kinj, "echo HS=$(__tc_hscrub)")?;
        check(
            !out.contains(&format!("7717;{ack};hnote;")) && out.contains("HS=user-hs"),
            format!("kill phase in another shell: nothing ({:?})", out.trim()),
        );
        let utok = "b1b2b3b4b5b6b7b8";
        let ainj = bs::nested_payload_for("1111222233334444", &bs::inband_arch_script(utok)).expect("payload");
        let (_, out, _) = reader_run("bash", "__TC_TOK=1111222233334444", &ainj, "")?;
        check(out.contains(&format!("7717;{utok};hnote;")), "arch step reports".into());
        println!("[probe]   (generated_scripts section 1: {:.1}s)", t.elapsed().as_secs_f64());
    }

    if part.has(2) {
        let t = std::time::Instant::now();
        // ── in-band, TYPED AT AN INTERACTIVE PROMPT (R10, Opus B R9-1) ──
        // Everything above runs the reader as a script: no line editor, no
        // history expansion — which is how an interactive zsh rejecting the
        // reader went unseen. Here a real interactive shell runs on a pty and
        // every line is typed into it exactly as Pulse types it.
        for (label, rc) in interactive_legs(TH) {
            let r = pty_session(&rig, &rc, &[], Some(&hooks.reader), &hooks.payload_lines(), &[])?;
            check(
                r.reader_ran && r.out.contains(&format!("7717;{tok};init;")) && r.out.contains(&format!("TOK=42{tok}")),
                format!("{label} (interactive): the hooks install (reader ran {}, {})", r.reader_ran, r.tail()),
            );
            // Under `set -u` the installed hooks run at every command and prompt
            // of an interactive shell (the DEBUG trap, precmd/preexec) without
            // an unbound-variable error (R10, Astra: bash's trap read
            // `$COMP_LINE`).
            let r = pty_session(&rig, &rc, &["set -u".to_string()], Some(&hooks.reader), &hooks.payload_lines(), &["echo AFTER$((1+1))".to_string()])?;
            check(
                r.reader_ran && r.out.contains(&format!("TOK=42{tok}")) && r.out.contains("AFTER2") && !r.out.contains("unbound") && !r.out.contains("parameter not set"),
                format!("{label} (interactive, set -u): the hooks install and every later command runs clean ({})", r.tail()),
            );
        }
        println!("[probe]   (generated_scripts section 2: {:.1}s)", t.elapsed().as_secs_f64());
    }

    if part.has(3) {
        let t = std::time::Instant::now();
        // R14 (A4, Astra 15): an interactive FISH accepts the typed reader line
        // (its line editor), takes the four lines in its reads, says "no hooks
        // here" once, and reads commands again; with a token it says nothing.
        if !have_fish.contains("NO-FISH") {
            let body = &hooks.bash_b64[..32];
            let r = pty_session(&rig, "fish -N -i", &[], Some(&hooks.reader), &hooks.payload_lines(), &["echo AFTER(math 1+1)".to_string()])?;
            check(
                r.reader_ran && r.answered && r.out.matches(&note("family")).count() == 1 && r.out.contains("AFTER2") && !r.out.contains(body),
                format!("fish (interactive): its reader takes the lines unseen and says no hooks here once (reader ran {}, {})", r.reader_ran, r.tail()),
            );
            let r = pty_session(&rig, "fish -N -i", &["set -gx __TC_TOK feedfeed".to_string()], Some(&hooks.reader), &hooks.payload_lines(), &[])?;
            // (The echoed reader line spells `hnote` itself: the note is the
            // OSC, under the injection's token.)
            check(r.reader_ran && r.answered && !r.out.contains(&format!("]7717;{tok};hnote;")), format!("fish (interactive): with a token, nothing said ({})", r.tail()));
        }
        // R15 (A9, Opus B R14-1, reproduced): an interactive BUSYBOX ASH —
        // Alpine's root shell, what `sudo su` opens there. Its line editor holds
        // about 2048 bytes: R14's 2583-byte reader was cut, the shell sat at the
        // `> ` continuation prompt, and the payload and the commands after it
        // were absorbed (never run). The reader (≤ `READER_LINE_MAX`) is
        // accepted, its reads take the four lines unseen, it says "no hooks
        // here" (family) once, and the shell runs the next command.
        let (_, have_ash, _) = rig_exec(&rig, "command -v ash || echo NO-ASH", b"")?;
        check(!have_ash.contains("NO-ASH"), "premise: the rig has busybox ash".into());
        if !have_ash.contains("NO-ASH") {
            let body = &hooks.bash_b64[..32];
            let r = pty_session(&rig, "ash -i", &[], Some(&hooks.reader), &hooks.payload_lines(), &["echo AFTER$((1+1))".to_string()])?;
            check(
                r.reader_ran && r.answered && r.out.matches(&note("family")).count() == 1 && r.out.contains("AFTER2") && !r.out.contains(body) && !r.out.contains("\n> "),
                format!("busybox ash (interactive): the reader line is accepted whole, its reads take the lines unseen, no hooks here once, and the shell runs on (reader ran {}, {})", r.reader_ran, r.tail()),
            );
        }
        println!("[probe]   (generated_scripts section 3: {:.1}s)", t.elapsed().as_secs_f64());
    }

    if part.has(4) {
        let t = std::time::Instant::now();
        // A desync's stray payload lines at an interactive prompt — R11 (A2,
        // Astra 10): each is the `:` no-op with one quoted argument. Typed at
        // interactive bash, zsh (no interactive comments) and zsh with
        // EXTENDED_GLOB (where an unquoted `#` is a bad pattern), each with an
        // OBSERVING command-not-found handler and history on: the handler is
        // never called (R10's ` #pb:<b64>` went to zsh's handler whole), no
        // error, nothing of Pulse's runs, and history still works. (The lines
        // themselves are recorded, as any line typed at a prompt is.)
        let cnf = "/tmp/gs-cnf.log";
        for (label, sh, setup) in [
            ("bash", "bash --norc --noprofile -i", format!("command_not_found_handle() {{ echo \"CNF:$*\" >> {cnf}; return 127; }}; HISTFILE={TH}/.bash_history; set -o history")),
            ("zsh -f", "zsh -f -i", format!("command_not_found_handler() {{ echo \"CNF:$*\" >> {cnf}; return 127; }}; HISTFILE={TH}/.zsh_history; HISTSIZE=100; SAVEHIST=100")),
            ("zsh -f extendedglob", "zsh -f -i", format!("command_not_found_handler() {{ echo \"CNF:$*\" >> {cnf}; return 127; }}; HISTFILE={TH}/.zsh_history; HISTSIZE=100; SAVEHIST=100; setopt extendedglob")),
        ] {
            rig_exec(&rig, &format!("rm -f {cnf} {TH}/.bash_history {TH}/.zsh_history"), b"")?;
            // Control first: the handler DOES observe an unknown command.
            let ctl = pty_session(&rig, sh, &[setup.clone(), "pulse-no-such-cmd-$((1+1))".to_string()], None, &[], &["echo CNFCTL=$(grep -c pulse-no-such-cmd-2 {cnf})".replace("{cnf}", cnf)])?;
            let saw = ctl.out.split("CNFCTL=").filter(|t| t.starts_with(|c: char| c.is_ascii_digit())).last().unwrap_or_default().starts_with('1');
            rig_exec(&rig, &format!("rm -f {cnf}"), b"")?;
            let mut lines = hooks.payload_lines().to_vec();
            lines[3] = {
                let mut h = hooks.clone();
                h.erase_row = Some(17);
                h.payload_lines()[3].clone()
            };
            let r = pty_session(
                &rig,
                sh,
                &[setup],
                None,
                &lines,
                &[format!("echo CNF=$(cat {cnf} 2>/dev/null | wc -l | tr -d ' ') HISTOK=$(fc -ln 1 | grep -c 'R[D]Y')")],
            )?;
            let cnf_n = r.out.split("CNF=").filter(|t| t.starts_with(|c: char| c.is_ascii_digit())).last().unwrap_or_default().to_string();
            check(
                saw && r.answered
                    && r.out.contains("TOK=42none")
                    && !r.out.contains("7717;")
                    && cnf_n.starts_with("0 HISTOK=")
                    && !cnf_n.starts_with("0 HISTOK=0")
                    && !r.out.contains("bad pattern")
                    && !r.out.contains("not found")
                    && !r.out.contains("no matches"),
                format!("{label} (interactive): stray payload lines are a no-op — no handler call, no error, history on (handler control {saw}, {cnf_n:?}) ({})", r.tail()),
            );
        }
        // The promotion, typed into an interactive bash that carries its token.
        let bash_i = interactive_legs(TH).into_iter().find(|(l, _)| *l == "bash").expect("leg").1;
        // ...and the shell it leaves runs the rc the promotion wrote: hooked
        // with the created token (N7), the rc deleted once read.
        let r = pty_session(
            &rig,
            &bash_i,
            &["__TC_TOK=1111222233334444".to_string()],
            Some(&promo_inj.reader),
            &promo_inj.payload_lines(),
            &["[ -e \"$TC_RC\" ] || echo RC$((1+1))GONE".to_string()],
        )?;
        check(
            r.reader_ran && r.out.contains("ATTACHED-OK") && r.out.contains(created_init) && r.out.contains("TOK=425555666677778888") && r.out.contains("RC2GONE"),
            format!("bash (interactive): the promotion execs the holder, whose shell is hooked with the created token ({})", r.tail()),
        );
        println!("[probe]   (generated_scripts section 4: {:.1}s)", t.elapsed().as_secs_f64());
    }

    if part.has(5) {
        let t = std::time::Instant::now();
        // R10 (R-A1, for Section B): the INERT auth line — the secret, then
        // `^U`, no CR — landing at an interactive prompt (the holder's read
        // ended, or the link died) runs nothing and records nothing, in bash
        // and zsh. Control: the same line with a CR (the legacy form) IS run
        // and IS recorded — the history check sees a recorded line.
        let secret_line = pulse_hold::verbs::secret_line(&[0x5a; 32], "0123456789abcdef");
        let bare = secret_line.trim_end_matches(['\r', '\n']).to_string();
        let hist = "echo HIST=$(fc -ln 1 | grep -c 'PULSE[-]SECRET'),$(fc -ln 1 | grep -c 'R[D]Y')".to_string();
        // R11 (A3, Opus B R10-1): the inert form Pulse types now ends with the
        // second, harmless kill (`^U x ^U`): a `^Y` (yank) right after it brings
        // back the `x`, never the secret — R10's single `^U` left the secret on
        // top of bash's and zsh's kill ring. The CR control must actually RUN
        // the line (the `ran` predicate below), not only be recorded.
        let inert = format!("{bare}{}", String::from_utf8_lossy(pulse_hold::verbs::SECRET_INERT_TRAILER));
        for (label, sh) in interactive_legs(TH) {
            for (form, raw, recorded) in [
                ("inert", inert.clone(), false),
                ("inert, then a yank", format!("{inert}\u{19}\r"), false),
                ("CR (control)", format!("{bare}\r"), true),
            ] {
                // (No history from an earlier leg: bash loads its history file at start.)
                rig_exec(&rig, &format!("rm -f {TH}/.bash_history {TH}/.zsh_history"), b"")?;
                let r = pty_session_raw(&rig, &sh, &[], &[raw], None, &[], std::slice::from_ref(&hist))?;
                // (The last `HIST=` followed by a digit: the answer, not the echo of the typed command.)
                let h = r.out.split("HIST=").filter(|t| t.starts_with(|c: char| c.is_ascii_digit())).last().and_then(|t| t.split(['\r', '\n']).next()).unwrap_or_default().to_string();
                let (n, rdy) = h.split_once(',').unwrap_or(("?", "0"));
                // (zsh: "command not found: PULSE-SECRET:…"; bash: "…:<token>:
                // command not found". A yanked `x` running is neither.)
                let ran = r.out.contains("not found: PULSE-SECRET") || r.out.contains("0123456789abcdef: command not found");
                let ok = rdy.parse::<u32>().unwrap_or(0) > 0
                    && if recorded { n != "0" && ran } else { n == "0" && !ran && r.answered && r.out.contains("TOK=42none") };
                check(ok, format!("{label} (interactive): the {form} secret line at a prompt is {} (history {h:?}) ({})", if recorded { "run and recorded" } else { "neither run nor recorded" }, r.tail()));
            }
        }
        // R10 (R-A2, for Section B): a REAL holder that refuses. The bundled
        // pulse-hold is installed as the build; its attach refuses (an unsafe
        // `~/.pulse/run`) and runs its plain-shell fallback — `bash --rcfile
        // <the promotion's rc> -i` — whose init carries the CREATION token,
        // never the login token.
        match crate::daemon::persist::bin_for_machine("x86_64") {
            None => check(false, "R-A2: this build bundles no x86_64 holder (scripts/build-holder.ps1)".into()),
            Some(hb) => {
                let h12 = hb.h12();
                rig_run(
                    &rig,
                    &format!(
                        "rm -rf {TH}/.pulse && mkdir -p {TH}/.pulse/rt/{h12} {TH}/.pulse/run && cat > {TH}/.pulse/rt/{h12}/pulse-hold && \
                         chmod 700 {TH}/.pulse {TH}/.pulse/rt {TH}/.pulse/rt/{h12} {TH}/.pulse/rt/{h12}/pulse-hold && chmod 777 {TH}/.pulse/run"
                    ),
                    hb.bytes,
                )?;
                let real = bs::HeldSpawn { id: Uuid::new_v4(), htok: "0123456789abcdef".into(), since: None, hashes: vec![h12.to_string()], reap_days: 14 };
                let inj = bs::nested_injection_with(&bs::typed_promotion_script("1111222233334444", "5555666677778888", &real, &bs::TypedExtras::default()));
                let (_, out, err) = reader_run("bash", "__TC_TOK=1111222233334444", &inj, "echo NOT-EXECED")?;
                check(
                    err.contains("continuing without persistence") && out.contains(created_init) && !out.contains("7717;1111222233334444;init;") && !out.contains("NOT-EXECED"),
                    format!("a real refused holder's fallback shell is hooked with the creation token ({:?} {:?})", err.trim(), out.chars().take(200).collect::<String>()),
                );
            }
        }
        println!("[probe]   (generated_scripts section 5: {:.1}s)", t.elapsed().as_secs_f64());
    }
    rig_script(&rig, &format!("rm -rf {TH}/.pulse /tmp/gs-*"), true)?;
    if bad.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{} generated script check(s) failed: {}", bad.len(), bad.join("; "))
    }
}

/// r2-08: the bash and zsh HOOK BODIES, executed in real interactive shells
/// on the rig's pty, inside the kind of rc users have — and the stream read
/// back through the real `BlockScanner`. Each check is a bug the hooks had:
/// - bash: a theme in PROMPT_COMMAND that reads `$?` and rebuilds PS1
///   (starship's shape) saw 0 after every failure, and its PS1 carried no
///   133;A/B (the wrap ran first and was overwritten);
/// - `(exit 3)` (no DEBUG trap fires for a subshell) had no block at all;
/// - under stock `HISTCONTROL=ignoreboth`, a REPEATED aliased command
///   (`ls`, aliased `ls --color=auto` on Ubuntu) had no block, nor did a
///   space-led one (` claude`);
/// - the user's own DEBUG trap was replaced (it must still run);
/// - under `shopt -s extdebug` every command was SKIPPED (the trap returned
///   non-zero);
/// - an exported PROMPT_COMMAND made child shells print
///   "__tc_pre: command not found" at every prompt;
/// - with `HISTSIZE=-1` a `bind -x` key (fzf's) opened a phantom block and
///   took the next command's;
/// - zsh: a precmd theme rebuilding PROMPT stripped 133;A/B.
fn case_hook_semantics() -> anyhow::Result<()> {
    use crate::daemon::blocks::{BlockScanner, HookVerb};
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (ssh args of a disposable key-auth host with passwordless sudo)".into()));
    };
    const TOK: &str = "0123456789abcdef";
    rig_script(&rig, "mkdir -p /srv/th/tester; chown tester:tester /srv/th/tester\n", true)?;
    let put = |path: &str, body: &str| rig_exec(&rig, &format!("printf %s {} | base64 -d > {path}", crate::daemon::bootstrap::base64_encode(body.as_bytes())), b"");
    let events = |out: &str| -> Vec<HookVerb> {
        let mut sc = BlockScanner::new();
        sc.feed(out.as_bytes()).into_iter().filter(|e| e.token.is_empty() || e.token == TOK).map(|e| e.verb).collect()
    };
    let execs = |ev: &[HookVerb], cmd: &str| ev.iter().filter(|v| matches!(v, HookVerb::Exec { cmd: c } if c == cmd)).count();
    let mut bad: Vec<String> = Vec::new();
    let mut check = |ok: bool, what: String| {
        println!("[probe]   {} {what}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            bad.push(what);
        }
    };
    // ── bash, inside a themed, aliased, trapped, extdebug rc ──
    let user_rc = "HISTCONTROL=ignoreboth\nHISTSIZE=-1\nalias ls='ls --color=auto'\n\
                   __st() { local st=$?; PS1=\"[st=$st]\\$ \"; }\nexport PROMPT_COMMAND=__st\n\
                   __u=0; trap '__u=$((__u+1))' DEBUG\nshopt -s extdebug\n";
    let hooks = crate::daemon::bootstrap::bash_hooks_body().replace("{TOKEN}", TOK);
    put("/tmp/gs-hk.rc", &format!("{user_rc}{hooks}"))?;
    let run = pty_session_raw(
        &rig,
        "bash --noprofile --rcfile /tmp/gs-hk.rc -i",
        &["bind -x '\"\\C-t\": echo BOUND'".to_string()],
        &["\x14".to_string()],
        None,
        &["echo AFTER-BIND".into(), "false".into(), "(exit 3)".into(), "ls /".into(), "ls /".into(), " echo SPACED-RAN".into(), "echo U=$__u".into(), "bash --norc -i".into(), "echo CHILD-ALIVE".into(), "exit".into()],
        &[],
    )?;
    let ev = events(&run.out);
    check(run.answered, format!("bash: the session ran to its end (tail {})", run.tail()));
    check(run.out.contains("[st=1]$"), "bash: a PROMPT_COMMAND theme sees the failed command's $?".into());
    check(run.out.contains("\x1b]133;A\x07[st="), "bash: a PS1 the theme rebuilt still carries 133;A".into());
    let sub = ev.iter().position(|v| matches!(v, HookVerb::Exec { cmd } if cmd == "(exit 3)"));
    check(
        sub.is_some_and(|i| matches!(ev.get(i + 1), Some(HookVerb::Pre { exit: Some(3), .. }))),
        "bash: a subshell line has its block, with its exit".into(),
    );
    // (The repeat is labelled with what bash runs — the alias expanded.)
    let ls = execs(&ev, "ls /") + execs(&ev, "ls --color=auto /");
    check(ls == 2, format!("bash: a repeated aliased command has a block each time ({ls})"));
    check(execs(&ev, "echo SPACED-RAN") == 1, "bash: a space-led command under ignoreboth has its block".into());
    // (The first `U=` is the typed line's echo; the answer is the one with digits.)
    let u = run.out.split("U=").skip(1).find_map(|t| t.split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse::<u32>().ok()));
    check(u.is_some_and(|n| n >= 2), format!("bash: the user's DEBUG trap still runs, and commands run under extdebug (U={u:?})"));
    check(!run.out.contains("__tc_pre: command not found") && !run.out.contains("__tc_arm: command not found"), "bash: a child shell of an exported PROMPT_COMMAND prints nothing of ours".into());
    check(run.out.contains("CHILD-ALIVE"), "bash: (the child shell answered)".into());
    check(run.out.contains("BOUND") && execs(&ev, "echo AFTER-BIND") == 1, "bash: a bind -x key under HISTSIZE=-1 takes no command's block".into());
    check(execs(&ev, "bind -x '\"\\C-t\": echo BOUND'") == 1, "bash: and opens no phantom one".into());
    // The history read, on bash's own expansions: entry number and text,
    // past the flag column — `  123* cmd` marks an entry edited in place
    // (the old `${c#*[0-9]  }` kept `123* ` in the label, or cut the text at
    // its own first `<digit><two spaces>`).
    let hist_fn = {
        let at = hooks.find("\n__tc_hist() {\n").expect("__tc_hist") + 1;
        let f = &hooks[at..];
        f[..f.find("\n}\n").expect("its end") + 2].replace("$(HISTTIMEFORMAT= builtin history 1 2>/dev/null)", "$__fx")
    };
    for (line, want) in [("  123* echo 1  hi", "123|echo 1  hi"), ("    7  ls -la", "7|ls -la"), (" 4242  a\nb", "4242|a\nb")] {
        let script = format!("{hist_fn}\n__fx='{line}'; __tc_hist; printf '%s|%s' \"$__tc_hk\" \"$__tc_hc\"\n");
        let b64 = crate::daemon::bootstrap::base64_encode(script.as_bytes());
        let (_, out, err) = rig_exec(&rig, &format!("printf %s {b64} | base64 -d | bash"), b"")?;
        check(out == want, format!("bash: history entry {line:?} reads as {want:?} (got {out:?} {:?})", err.trim()));
    }
    // ── zsh, inside a precmd theme ──
    let zrc = "__zt() { local st=$?; PROMPT=\"[zst=$st]%# \"; }\nprecmd_functions+=(__zt)\n";
    let zhooks = crate::daemon::bootstrap::zsh_hooks_body().replace("{TOKEN}", TOK);
    rig_exec(&rig, "mkdir -p /tmp/gs-hkz", b"")?;
    put("/tmp/gs-hkz/.zshrc", &format!("{zrc}{zhooks}"))?;
    let run = pty_session(&rig, "env ZDOTDIR=/tmp/gs-hkz zsh -i", &[], None, &["false".into(), "true".into()], &[])?;
    check(run.answered, format!("zsh: the session ran to its end (tail {})", run.tail()));
    check(run.out.contains("\x1b]133;A\x07[zst=1]"), format!("zsh: a PROMPT the theme rebuilt carries 133;A, and the theme saw $? (tail {})", run.tail()));
    rig_exec(&rig, "rm -rf /tmp/gs-hk.rc /tmp/gs-hkz", b"")?;
    if bad.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{} hook check(s) failed: {}", bad.len(), bad.join("; "))
    }
}

/// R10: the interactive shells `generated_scripts` types into: (label, the
/// command that starts one). `zsh -i` runs with the default options and an
/// (empty) rc of its own — no `zsh-newuser-install` menu eating the input.
fn interactive_legs(th: &str) -> Vec<(&'static str, String)> {
    vec![
        ("bash", "bash --norc --noprofile -i".to_string()),
        ("zsh -f", "zsh -f -i".to_string()),
        ("zsh", format!("env ZDOTDIR={th} zsh -i")),
    ]
}

/// R10: what one interactive session on the rig's pty showed.
struct PtyRun {
    /// The reader's `stty -echo` took effect (the tty cooked and silent):
    /// the shell ACCEPTED the typed reader line and is in its `read`s.
    reader_ran: bool,
    /// The shell answered the closing `echo` (it is alive and reading).
    answered: bool,
    /// Everything the terminal showed.
    out: String,
}

impl PtyRun {
    fn tail(&self) -> String {
        let t: Vec<char> = self.out.chars().collect();
        let s: String = t[t.len().saturating_sub(400)..].iter().collect();
        format!("{s:?}")
    }
}

/// The pty driver run on the rig: it starts an interactive shell on a pty
/// and types into it exactly as Pulse does — each line followed by CR.
/// Barriers only, never a fixed wait: the shell is reading commands (it
/// answered `echo RDY…`); the reader line was accepted and its
/// `stty -echo` ran (the tty is cooked AND silent — a line editor runs the
/// tty raw, a rejected line leaves it there); the closing `echo` answered;
/// the shell exited. A barrier that never comes is reported, and Pulse's own
/// deadline behaviour follows (the payload is typed anyway).
const PTY_DRIVER: &str = r#"import fcntl, json, os, pty, re, select, struct, sys, termios, time
spec = json.load(sys.stdin)
# The slave end is kept here too: its input queue (FIONREAD) says what the
# shell has not read yet.
fd, sfd = pty.openpty()
pid = os.fork()
if pid == 0:
    os.close(fd)
    os.setsid()
    fcntl.ioctl(sfd, termios.TIOCSCTTY, 0)
    for i in (0, 1, 2):
        os.dup2(sfd, i)
    if sfd > 2:
        os.close(sfd)
    env = dict(os.environ)
    env.update(spec["env"])
    os.execvpe("sh", ["sh", "-c", "exec " + spec["shell"]], env)
out = bytearray()
eof = [False]
# A pty master may take only PART of a write: every byte is written, in as
# many writes as it takes, the shell's output drained in between (its echo
# must never wait on us while we wait on it). Non-blocking, so neither side
# can park the other. `wstat` says how the writes went.
#
# WSL1's pty (kernel release "-Microsoft") also CORRUPTS input written while
# earlier input is still unread: lines arrive split or cut, every byte
# written (measured on the CI rig: 20 x 1000 bytes typed ahead gave 4 intact
# lines; waiting for the slave's queue to empty before each line, every line
# intact, 3800-byte ones too). There each write waits until the shell has
# read everything written before it AND has finished with it: a line editor
# (zsh's ZLE) reads a burst at once and works through it, echoing as it
# goes, so an empty queue alone is not "done" — its output must have gone
# quiet too (CI run 2: zsh's inert-secret leg typed `echo` while ZLE was
# still applying the `^U`s). A real Linux pty (the hosts Pulse types into)
# holds type-ahead (n_tty backpressure): there everything is typed ahead as
# before, nothing paced.
os.set_blocking(fd, False)
wstat = {"writes": 0, "partial": 0, "unwritten": 0, "paced": 0}
try:
    PACE = "-Microsoft" in open("/proc/sys/kernel/osrelease").read()
except OSError:
    PACE = False
def inq():
    try:
        return struct.unpack("i", fcntl.ioctl(sfd, termios.FIONREAD, b"\0\0\0\0"))[0]
    except OSError:
        return 0
def pump(t):
    if eof[0]:
        return
    r, _, _ = select.select([fd], [], [], t)
    if r:
        try:
            b = os.read(fd, 65536)
        except BlockingIOError:
            return
        except OSError:
            b = b""
        if not b:
            eof[0] = True
        out.extend(b)
def until(pred, secs):
    end = time.time() + secs
    while time.time() < end and not pred() and not eof[0]:
        pump(0.05)
    return pred()
def quiet(gap, secs):
    end = time.time() + secs
    while time.time() < end and not eof[0]:
        n = len(out)
        pump(gap)
        if len(out) == n:
            return True
    return False
def write_all(data):
    if PACE:
        wstat["paced"] += 1
        until(lambda: inq() == 0, 20)
        quiet(0.5, 8)
    end = time.time() + 30
    while data and not eof[0] and time.time() < end:
        _, w, _ = select.select([], [fd], [], 0.05)
        if w:
            try:
                n = os.write(fd, data)
            except (BlockingIOError, InterruptedError):
                n = 0
            wstat["writes"] += 1
            if 0 < n < len(data):
                wstat["partial"] += 1
            data = data[n:]
        pump(0)
    wstat["unwritten"] += len(data)
def typed(s):
    write_all(s.encode() + b"\r")
def cooked_silent():
    a = termios.tcgetattr(fd)
    return bool(a[3] & termios.ICANON) and not (a[3] & termios.ECHO)
res = {}
typed(spec.get("ready_cmd") or "echo RDY$((40+2))")
res["ready"] = until(lambda: b"RDY42" in out, 20)
if PACE and res["ready"]:
    # On WSL1 the next write must land AT the prompt (in the line editor),
    # never while the shell is still finishing the readiness command (the
    # tty still cooked: measured, a `^U` then reaches zsh literally): wait
    # for the prompt (PS1 is "$ " here; fish draws its own, bounded) after
    # the answer.
    at = out.rfind(b"RDY42")
    until(lambda: b"$ " in out[at:], 8)
for l in spec["pre"]:
    typed(l)
for r in spec["raw"]:
    write_all(r.encode())
res["reader_ran"] = False
if spec["reader"] is not None:
    typed(spec["reader"])
    res["reader_ran"] = until(cooked_silent, 15)
for l in spec["lines"]:
    typed(l)
for l in spec["post"]:
    typed(l)
typed(spec.get("tok_cmd") or "echo TOK=$((40+2))${__TC_TOK-none}")
res["answered"] = until(lambda: re.search(rb"TOK=42[0-9a-z]", out) is not None, 20)
if not eof[0]:
    typed("exit")
# (The shell's exit closes the pty only once this end of the slave is gone.)
os.close(sfd)
until(lambda: False, 15)
res["eof"] = eof[0]
res["wstat"] = wstat
res["out"] = out.decode("utf-8", "replace")
print(json.dumps(res))
"#;

/// R10: run `shell` interactively on the rig's pty (HOME = the test home),
/// type `pre`, then the reader (when given) and `lines` the way Pulse types
/// a nested injection, then `post`, then `echo TOK=42${__TC_TOK-none}`.
fn pty_session(rig: &[String], shell: &str, pre: &[String], reader: Option<&str>, lines: &[String], post: &[String]) -> anyhow::Result<PtyRun> {
    pty_session_raw(rig, shell, pre, &[], reader, lines, post)
}

/// `pty_session`, with `raw` written as-is (no CR) right after `pre`.
fn pty_session_raw(rig: &[String], shell: &str, pre: &[String], raw: &[String], reader: Option<&str>, lines: &[String], post: &[String]) -> anyhow::Result<PtyRun> {
    let b64 = crate::daemon::bootstrap::base64_encode(PTY_DRIVER.as_bytes());
    let spec = serde_json::json!({
        "shell": shell,
        "env": { "HOME": "/srv/th/tester", "TERM": "xterm-256color", "PS1": "$ " },
        "pre": pre,
        "raw": raw,
        "reader": reader,
        "lines": lines,
        "post": post,
        // R14: fish has no `$((…))` or `${…-…}`: its own spelling of the
        // same two answers.
        "ready_cmd": shell.contains("fish").then_some("echo RDY(math 40+2)"),
        "tok_cmd": shell.contains("fish").then_some("echo TOK=(math 40+2)(set -q __TC_TOK; and echo $__TC_TOK; or echo none)"),
    });
    let (rc, out, err) = rig_exec(rig, &format!("printf %s {b64} | base64 -d > /tmp/gs-pty.py && python3 /tmp/gs-pty.py"), spec.to_string().as_bytes())?;
    let v: serde_json::Value = serde_json::from_str(out.trim())
        .map_err(|e| anyhow::anyhow!("the pty driver gave no result (rc {rc:?}): {e}: {:?} {:?}", out.trim(), err.trim()))?;
    anyhow::ensure!(v["ready"].as_bool() == Some(true), "the interactive {shell} never answered (premise): {:?}", v["out"]);
    Ok(PtyRun {
        reader_ran: v["reader_ran"].as_bool().unwrap_or(false),
        answered: v["answered"].as_bool().unwrap_or(false),
        out: v["out"].as_str().unwrap_or_default().to_string(),
    })
}

/// REVIEW ROUND 2 — A11 (+ Opus-B L7): the holder trust predicate is the
/// REAL generated shell, run on the rig against hostile layouts. Every
/// exec/install path (held bootstrap, side-lane present-check, side-lane
/// upload, in-band upload) must refuse a home (or any ancestor, or the dir
/// holding a symlinked home) another account can write, must accept a
/// symlinked home whose chain is safe, and a holder that cannot run must
/// fall through to the plain shell instead of ending the login.
fn case_persist_trust_hostile() -> anyhow::Result<()> {
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (ssh args of a disposable key-auth host with passwordless sudo)".into()));
    };
    const H12: &str = "abc123def456";
    // A separate test home (never the login home: sshd's StrictModes would
    // refuse the login, and the rig must stay reachable).
    const TH: &str = "/srv/th/tester";
    // (R11, A1: an upload's binary publishes itself — `publish <dir>`.)
    let dummy = "#!/bin/sh\ncase \"$1\" in version) echo pulse-hold-dummy;; attach) echo ATTACHED-OK;; self-check) echo ok dummy;; publish) mv -f \"$0\" \"$2/pulse-hold\";; *) exit 3;; esac\n";
    let sha = pulse_hold::sha256_hex(dummy.as_bytes());
    let reset = format!(
        "mkdir -p {TH}; chown root:root /srv /srv/th; chmod 755 /srv /srv/th; chown tester:tester {TH}; chmod 755 {TH}; \
         rm -rf /srv/links /srv/glinks; mkdir -p /srv/links /srv/glinks; chmod 755 /srv/links; chown root:mallory /srv/glinks; chmod 775 /srv/glinks; \
         ln -s {TH} /srv/links/tlink; ln -s {TH} /srv/glinks/tlink; \
         rm -rf {TH}/.pulse; mkdir -p {TH}/.pulse/rt/{H12}; \
         printf %s {} | base64 -d > {TH}/.pulse/rt/{H12}/pulse-hold; \
         chown -R tester:tester {TH}/.pulse; chmod 700 {TH}/.pulse {TH}/.pulse/rt {TH}/.pulse/rt/{H12} {TH}/.pulse/rt/{H12}/pulse-hold\n",
        crate::daemon::bootstrap::base64_encode(dummy.as_bytes())
    );
    let held = crate::daemon::bootstrap::HeldSpawn {
        id: Uuid::new_v4(),
        htok: "feed0001".into(),
        since: None,
        hashes: vec![H12.into()],
        reap_days: 0,
    };
    let body = crate::daemon::bootstrap::ssh_remote_command_held(b"echo RC-LOADED\n", &held);
    // 755: tester can still read and run what is in it — only the
    // ownership check can refuse it (at 700 the case was vacuous).
    let chown_build = format!("chown mallory {TH}/.pulse/rt/{H12}; chmod 755 {TH}/.pulse/rt/{H12}");
    let link_rt = format!(
        "mkdir -p /srv/rtx; rm -rf /srv/rtx/rt; mv {TH}/.pulse/rt /srv/rtx/rt; ln -s /srv/rtx/rt {TH}/.pulse/rt; chown -h tester:tester {TH}/.pulse/rt; chown tester:tester /srv/rtx"
    );
    let garbage = format!("printf ELFgarbage > {TH}/.pulse/rt/{H12}/pulse-hold");
    let (gw_home, ww_home) = (format!("chmod 775 {TH}"), format!("chmod 777 {TH}"));
    // (label, root setup on top of the reset, HOME, expect the holder to run)
    let cases: [(&str, &str, &str, bool); 9] = [
        ("baseline", "", TH, true),
        ("group-writable home", &gw_home, TH, false),
        ("world-writable home", &ww_home, TH, false),
        // A GRANDPARENT (the home's own parent is also the dir holding its
        // entry): only the full walk to `/` sees it.
        ("group-writable ancestor", "chmod 775 /srv", TH, false),
        ("symlinked home, safe chain", "", "/srv/links/tlink", true),
        // Round 3 (D6): the logical path is never used after `__PH` is
        // resolved, so a re-pointable link on the way to a SAFE physical
        // home no longer matters (the swap cases below prove the exec
        // cannot be redirected through it).
        ("symlinked home in a group-writable dir", "", "/srv/glinks/tlink", true),
        ("build dir owned by another account", &chown_build, TH, false),
        ("symlinked ~/.pulse/rt", &link_rt, TH, false),
        ("a holder that cannot run (L7)", &garbage, TH, false),
    ];
    let mut bad = Vec::new();
    for (label, setup, home, want_attach) in cases {
        rig_script(&rig, &format!("{reset}{setup}\n"), true)?;
        let out = rig_run(&rig, &format!("env HOME={home} {body}"), b"echo PLAIN-SHELL\nexit\n")?;
        let attached = out.contains("ATTACHED-OK");
        let plain = out.contains("PLAIN-SHELL");
        if attached != want_attach || plain == want_attach {
            bad.push(format!(
                "held bootstrap, {label}: attached={attached} plain={plain}: {}",
                out.trim().chars().take(300).collect::<String>()
            ));
        }
    }
    // Round 3 (D6): a symlink in the LOGICAL home that its owner (another
    // account) re-points between the trust checks and the exec. The
    // holder's own `version` run (the last step before the exec) performs
    // the swap, so the interleaving is exact; the premise (the link really
    // was re-pointed) is asserted. The exec must still run the checked
    // binary — never the one behind the re-pointed link.
    let evil = "#!/bin/sh\ncase \"$1\" in version) echo v;; attach) echo EVIL-RAN;; *) exit 3;; esac\n";
    let swaps: [(&str, &str, &str); 2] = [
        (
            "intermediate symlink owned by another account",
            "/srv/aliases/current/tester",
            "/srv/aliases/current",
        ),
        ("home symlink of another account in a sticky dir", "/tmp/pr3-mlink", "/tmp/pr3-mlink"),
    ];
    for (label, home, link) in swaps {
        let target_now = if link.ends_with("current") { "/srv/th" } else { TH };
        let target_evil = if link.ends_with("current") { "/srv/evil" } else { "/srv/evil/tester" };
        let swapper = format!(
            "#!/bin/sh\ncase \"$1\" in version) sudo -n -u mallory ln -sfn {target_evil} {link}; echo v;; attach) echo ATTACHED-OK;; *) exit 3;; esac\n"
        );
        let setup = format!(
            "rm -rf /srv/aliases /srv/evil /tmp/pr3-mlink; mkdir -p /srv/aliases /srv/evil/tester/.pulse/rt/{H12}; \
             printf %s {} | base64 -d > /srv/evil/tester/.pulse/rt/{H12}/pulse-hold; \
             chown -R tester:tester /srv/evil/tester; chmod 700 /srv/evil/tester/.pulse /srv/evil/tester/.pulse/rt /srv/evil/tester/.pulse/rt/{H12} /srv/evil/tester/.pulse/rt/{H12}/pulse-hold; \
             printf %s {} | base64 -d > {TH}/.pulse/rt/{H12}/pulse-hold; chown tester:tester {TH}/.pulse/rt/{H12}/pulse-hold; chmod 700 {TH}/.pulse/rt/{H12}/pulse-hold; \
             chown mallory:mallory /srv/aliases; chmod 755 /srv/aliases; ln -s {target_now} {link}; chown -h mallory:mallory {link}\n",
            crate::daemon::bootstrap::base64_encode(evil.as_bytes()),
            crate::daemon::bootstrap::base64_encode(swapper.as_bytes()),
        );
        rig_script(&rig, &format!("{reset}{setup}"), true)?;
        let out = rig_run(&rig, &format!("env HOME={home} {body}"), b"echo PLAIN-SHELL\nexit\n")?;
        let swapped = rig_run(&rig, &format!("readlink {link}"), b"")?;
        if out.contains("EVIL-RAN") {
            bad.push(format!("{label}: the exec followed the re-pointed link: {}", out.trim().chars().take(300).collect::<String>()));
        } else if out.contains("PLAIN-SHELL") && !out.contains("ATTACHED-OK") && link.starts_with("/tmp/") {
            // The kernel refused to follow another account's link in a
            // sticky dir (fs.protected_symlinks): nothing of ours ran — safe.
        } else if !swapped.trim().ends_with(target_evil) {
            bad.push(format!("{label}: premise not met — the link was never re-pointed ({})", swapped.trim()));
        } else if out.contains("EVIL-RAN") || !out.contains("ATTACHED-OK") {
            bad.push(format!("{label}: the exec followed the re-pointed link: {}", out.trim().chars().take(300).collect::<String>()));
        }
    }
    rig_script(&rig, "rm -rf /srv/aliases /srv/evil /srv/rtx /tmp/pr3-mlink\n", true)?;
    // The side lane (present-check run, upload) and the in-band upload:
    // hostile home vs safe.
    for (label, setup, ok) in [("baseline", String::new(), true), ("group-writable home", gw_home.clone(), false)] {
        rig_script(&rig, &format!("{reset}{setup}\n"), true)?;
        let have = rig_run(&rig, &format!("env HOME={TH} sh -c '{}'", crate::daemon::persist::have_check_body(H12, &sha)), b"")?;
        if have.contains("ok dummy") != ok {
            bad.push(format!("side-lane present-check, {label}: {}", have.trim()));
        }
        let up = rig_run(
            &rig,
            &format!("env HOME={TH} sh -c '{}'", crate::daemon::persist::upload_body("fedcba987654", &sha)),
            dummy.as_bytes(),
        )?;
        if up.contains("ok dummy") != ok {
            bad.push(format!("side-lane upload, {label}: {}", up.trim()));
        }
        let lines = crate::daemon::persist::inband_lines(dummy.as_bytes()).join("\n").replace('\r', "");
        let script = crate::daemon::bootstrap::inband_upload_script("feed0002", "0a1b2c3d4e5f", &sha);
        let b64 = crate::daemon::bootstrap::base64_encode(script.as_bytes());
        let ib = rig_run(
            &rig,
            &format!("printf %s {b64} | base64 -d > /tmp/.pr2ib.sh; env HOME={TH} bash /tmp/.pr2ib.sh; rm -f /tmp/.pr2ib.sh"),
            format!("{lines}\n").as_bytes(),
        )?;
        let up_ok = pulse_hold::hex(br#"{"kind":"up","text":"ok"}"#);
        if ib.contains(&up_ok) != ok {
            bad.push(format!("in-band upload, {label}: {}", ib.trim().chars().take(300).collect::<String>()));
        }
    }
    rig_script(&rig, "rm -rf /srv/th /srv/links /srv/glinks\n", true)?;
    anyhow::ensure!(
        bad.is_empty(),
        "the trust predicate let a hostile layout through or refused a safe one:\n{}",
        bad.join("\n")
    );
    Ok(())
}

/// The rig's PASSWORD-auth account (`pwuser`, no key) as a typed opener:
/// the rig args minus the key and the destination.
fn rig_pw_opener(rig: &[String]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut it = rig.iter().take(rig.len().saturating_sub(1));
    while let Some(a) = it.next() {
        if a == "-i" {
            let _ = it.next();
            continue;
        }
        out.push(a.clone());
    }
    format!("ssh {} -o PubkeyAuthentication=no pwuser@127.0.0.1", out.join(" "))
}

/// Remainders of REAL streamed upload lines — what reaches the local shell
/// when ssh dies with a line half-read — cut mid-base64, at the last base64
/// character, and inside the tail. Each is typed into the local shell as
/// the dying ssh would leave it; `done` is typed after them so the caller
/// knows the shell has worked through every one.
fn type_stream_remainders(c: &mut Conn, ctl: &mut Conn, rid: &mut u64, id: Uuid, done: &[u8], expect: &str) -> anyhow::Result<usize> {
    let lines = crate::daemon::persist::inband_lines(&(0..6000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 9) as u8).collect::<Vec<_>>());
    let tail = crate::daemon::bootstrap::INBAND_TAIL.len() + 1;
    let line = &lines[0];
    let end = lines.last().expect("the end line");
    // Data line: mid-base64, at the last base64 character, and each cut
    // inside the tail (`) <`, ` <`, `<`); the end line: inside its word.
    let mut pieces: Vec<&[u8]> = [1, 17, line.len() / 2, line.len() - tail - 3, line.len() - tail - 1, line.len() - tail + 1, line.len() - tail + 2, line.len() - tail + 3]
        .into_iter()
        .map(|cut| &line.as_bytes()[cut..])
        .collect();
    pieces.extend([1, 7].into_iter().map(|cut| &end.as_bytes()[cut..]));
    for p in &pieces {
        c.send(&C2D::Input { id, bytes: p.to_vec() })?;
    }
    c.send(&C2D::Input { id, bytes: done.to_vec() })?;
    await_screen(ctl, rid, id, 60, expect, |l| l.iter().any(|x| x.contains(expect)))?;
    Ok(pieces.len())
}

/// The longest run of base64 characters on any line.
fn longest_b64_run(text: &str) -> usize {
    text.lines()
        .map(|l| {
            l.split(|c: char| !(c.is_ascii_alphanumeric() || c == '+' || c == '/'))
                .map(str::len)
                .max()
                .unwrap_or(0)
        })
        .max()
        .unwrap_or(0)
}

/// Log in to the rig's password account from the pwsh tab `id`.
fn pw_login(c: &mut Conn, ctl: &mut Conn, rid: &mut u64, id: Uuid, opener: &str) -> anyhow::Result<()> {
    c.send(&C2D::Input { id, bytes: format!("{opener}\r").into_bytes() })?;
    await_screen(ctl, rid, id, 30, "the password prompt", |l| last_nonblank(l).to_lowercase().contains("password"))?;
    // Let the hook injection see the credential row and stand down (the
    // unhooked-shell shape a password host gets).
    std::thread::sleep(Duration::from_millis(2500));
    c.send(&C2D::Input { id, bytes: b"rig-pass-7731\r".to_vec() })?;
    Ok(())
}

/// Round 5 (G5 field run): the WSL-FAMILY in-band upload. A WSL tab (the
/// disposable `pulse-probe-*` distro) types an ssh to the rig's PASSWORD
/// account — no ssh.exe exists for the daemon to capture, so the upload is
/// judged by the shell token alone. Persistence allowed: the holder is
/// streamed through the typed session, verified, installed and a held
/// session starts; the promoted prompt works; nothing streamed ran in a
/// shell (no "command not found").
fn case_wsl_inband_upload() -> anyhow::Result<()> {
    let Some(distro) = wsl_probe_distro() else {
        return Err(skip("no disposable WSL distro (TC_PROBE_WSL_DISTRO=pulse-probe-<name>, imported for the run)".into()));
    };
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (a disposable rig with the pwuser password account)".into()));
    };
    // The rig's sshd listens on the WSL VM's loopback: the probe distro
    // (WSL2, same VM) reaches it at 127.0.0.1. Port from the rig args.
    let port = rig.windows(2).find(|w| w[0] == "-p").map(|w| w[1].clone()).unwrap_or_else(|| "22".into());
    // A clean slate on the rig's password account: no holder installed yet,
    // so the upload must really run.
    rig_script(&rig, "pkill -KILL -u pwuser; rm -rf /home/pwuser/.pulse\n", true)?;
    let opener = format!(
        "ssh -p {port} -o PubkeyAuthentication=no -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
         -o ServerAliveCountMax=9 pwuser@127.0.0.1"
    );
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_wsl_terminal(&mut c, "__probe_wsl_inband__", &distro)?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 16100u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(500));
    // The local shell of this family is bash: a half-read line's remainder
    // reaching it is a syntax error, never a command.
    let typed = type_stream_remainders(&mut c, &mut ctl, &mut rid, id, b"echo REM$((3+4))DONE\r", "REM7DONE")?;
    let rem = {
        let mut r = Conn::open()?;
        let _ = r.first_snapshot()?;
        strip_ansi(&String::from_utf8_lossy(&r.replay(id)?))
    };
    anyhow::ensure!(!rem.contains("command not found"), "a remainder RAN in the local bash:\n{rem}");
    anyhow::ensure!(
        rem.matches("syntax error").count() >= typed,
        "the remainders were not all rejected as syntax errors:\n{rem}"
    );
    pw_login(&mut c, &mut ctl, &mut rid, id, &opener)?;
    await_screen(&mut ctl, &mut rid, id, 30, "the remote prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_secs(3));
    rid += 1;
    match ctl.ctl(rid, CtlRequest::PersistHost { id, allow: true, host: Some("pwuser@127.0.0.1".into()) }, 20)? {
        CtlBody::Done => {}
        other => anyhow::bail!("PersistHost returned {other:?}"),
    }
    await_log(log0, 150, "streaming the session holder through the ssh session")?;
    await_log(log0, 300, "the session holder was installed through the ssh session")?;
    // R12 (the lead's product decision: credentials fail closed). A WSL
    // tab's typed ssh is a process Pulse cannot observe (`Evidence::
    // Unknown`): the session credential is WITHHELD — the attach client's
    // read gets the refusal and falls back to a plain shell, and the
    // episode is not persistent (said on the tab). The upload itself still
    // ran and installed (above); no held session starts.
    await_log(log0, 120, "the session credential was WITHHELD")?;
    await_log(log0, 60, "the typed session holder did not attach")?;
    await_screen(&mut ctl, &mut rid, id, 30, "the fallback prompt", |l| last_nonblank(l).ends_with('$'))?;
    // R15 (B2-1, Astra 2a): the fallback shell gets Pulse's hook injection,
    // and in a WSL tab nothing proves which shell reads the tty (`Evidence::
    // Unknown`): what is typed before that injection is acknowledged (or
    // given up) is DISCARDED and said — never written raw into a reader
    // still parked in its reads (R14 wrote it). So: wait for the injection
    // into the fallback shell to resolve, then type.
    // R16 (A8, Astra 16b): THIS terminal's lines only, anchored on the
    // injection armed into the fallback shell (the first one armed after
    // the holder did not attach), and resolved by an ACKNOWLEDGEMENT of
    // that injection — the shell hooked, or its "no hooks here" stand-down
    // — the decisions after which typed input is routed to the shell. R15
    // waited on a global grep that another terminal could satisfy, and took
    // a "stopped" (no acknowledgement: the input may still be discarded)
    // for a safe stand-down.
    wait_injection_acked(log0, id, &format!("terminal {id}: the typed session holder did not attach"), 60)?;
    let typed_at = daemon_log_len();
    c.send(&C2D::Input { id, bytes: b"echo UP$((40+2))\r".to_vec() })?;
    await_screen(&mut ctl, &mut rid, id, 20, "UP42", |l| l.iter().any(|x| x.starts_with("UP42")))?;
    // The routing decision, witnessed: the line went to the shell, nothing
    // of it was held back or discarded.
    let routed = log_since(typed_at);
    anyhow::ensure!(
        !routed.lines().any(|l| l.contains(&format!("terminal {id}:")) && (l.contains("DISCARDED") || l.contains("held during the hook injection"))),
        "the typed line was not routed straight to the shell:\n{routed}"
    );
    anyhow::ensure!(!log_since(log0).contains("new held session"), "a held session started although the credential was withheld");
    let note = c.snapshot_until(10, |s| {
        s.terminal(id).and_then(|t| t.persist.as_ref()).is_some_and(|p| p.note.contains("not persistent this time"))
    });
    anyhow::ensure!(note.is_ok(), "the tab never said why this ssh is not persistent");
    // No holder runs on the host for the password account.
    let held = rig_script(&rig, "pgrep -u pwuser -f pulse-hold | head -3; true\n", true)?;
    anyhow::ensure!(held.trim().is_empty(), "a holder process runs for pwuser although the credential was withheld: {held}");
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let replay = strip_ansi(&String::from_utf8_lossy(&c2.replay(id)?));
    // (Syntax errors are the remainder leg's — rejected, never run.)
    for bad in ["command not found", "No such file or directory"] {
        anyhow::ensure!(!replay.contains(bad), "a streamed line RAN in a shell ({bad})");
    }
    let log = log_since(log0);
    println!(
        "[probe]   WSL-family upload: {} log line(s) about the stream; installed, credential withheld (not persistent, said)",
        log.lines().filter(|l| l.contains("holder stream") || l.contains("streaming the session holder")).count()
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    let _ = rig_script(&rig, "pkill -KILL -u pwuser\n", true);
    Ok(())
}

/// REVIEW ROUND 2 — A7: an in-band holder upload belongs to the spawn it
/// started in. Restarting the tab while the base64 stream is being typed
/// must leave the NEW local shell untouched: no base64 line, no end line,
/// no held input lands in it, and what the user types there is not held.
fn case_inband_restart_isolated() -> anyhow::Result<()> {
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (a disposable rig with the pwuser password account)".into()));
    };
    // Its OWN host identity (one more option = another host key): an
    // earlier case in the same daemon may already have installed the holder
    // for the plain opener, and then no upload would ever start here.
    let opener = rig_pw_opener(&rig).replacen(" pwuser@", " -o ServerAliveCountMax=7 pwuser@", 1);
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_inband_restart__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 9700u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(500));
    pw_login(&mut c, &mut ctl, &mut rid, id, &opener)?;
    await_screen(&mut ctl, &mut rid, id, 30, "the remote prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_secs(3));
    // Freeze the upload in its streaming phase (as a slow link would): the
    // remote `sed` reading the stream is stopped the moment it starts, so
    // the host never answers `up` and the upload stays registered.
    rig_script(
        &rig,
        "nohup sh -c 'i=0; while [ $i -lt 4000 ]; do p=$(pgrep -u pwuser -f pulse-up-end); \
         if [ -n \"$p\" ]; then kill -STOP $p; exit 0; fi; i=$((i+1)); sleep 0.02; done' >/dev/null 2>&1 &\n",
        true,
    )?;
    rid += 1;
    match ctl.ctl(rid, CtlRequest::PersistHost { id, allow: true, host: Some("pwuser@127.0.0.1".into()) }, 20)? {
        CtlBody::Done => {}
        other => anyhow::bail!("PersistHost returned {other:?}"),
    }
    await_log(log0, 150, "streaming the session holder through the ssh session")?;
    std::thread::sleep(Duration::from_secs(3));
    anyhow::ensure!(
        !log_since(log0).contains("installed through the ssh session"),
        "the upload finished before the tab could be restarted (the remote sed was not frozen)"
    );
    c.send(&C2D::KillTerminal { id })?;
    c.snapshot_until(15, |s| s.terminal(id).is_some_and(|t| t.status == TermStatus::Dead))?;
    let log1 = daemon_log_len();
    c.send(&C2D::RestartTerminal { id })?;
    c.snapshot_until(15, |s| s.terminal(id).is_some_and(|t| t.status == TermStatus::Running))?;
    // The user types into the new shell RIGHT AWAY (before its first
    // prompt: a stale upload would hold these keys and drop them at that
    // prompt). The keys also stop the relaunch's chain re-establish.
    ctl_send(&mut ctl, &mut rid, id, b"Write-Output ('NEW' + 'SHELL=' + (6*7))\r")?;
    await_screen(&mut ctl, &mut rid, id, 30, "NEWSHELL=42 in the restarted tab", |l| l.iter().any(|x| x.contains("NEWSHELL=42")))?;
    // A stream worker still writing would have typed many more batches by now.
    std::thread::sleep(Duration::from_secs(8));
    let screen = screen_lines(&mut ctl, &mut rid, id)?.join("\n");
    let mut c2 = Conn::open()?;
    let _ = c2.first_snapshot()?;
    let replay = strip_ansi(&String::from_utf8_lossy(&c2.replay(id)?));
    let after = log_since(log1);
    // What the NEW spawn printed after the check line.
    let new_part = replay.rsplit("NEWSHELL=42").next().unwrap_or("");
    let _ = rig_script(&rig, "pkill -KILL -u pwuser\n", true);
    anyhow::ensure!(
        longest_b64_run(&screen) < 100 && !screen.contains(crate::daemon::bootstrap::INBAND_END),
        "the old upload wrote into the restarted tab's new shell:\n{screen}"
    );
    anyhow::ensure!(
        !new_part.contains(crate::daemon::bootstrap::INBAND_END) && !after.contains("the holder stream is written"),
        "the upload kept writing after its spawn ended:\n{after}"
    );
    anyhow::ensure!(
        !after.contains("typed during the holder install delivered"),
        "held input of the old upload was delivered into the new shell:\n{after}"
    );
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

/// REVIEW ROUND 2 — A10: consent is bound to the host its question named
/// and to the episode in front, and nothing is ever typed into a shell
/// Pulse did not identify:
/// - a late answer to host A's question while host B is in front is
///   rejected (no consent recorded for either, nothing armed);
/// - a valid "Allow" for an UNHOOKED shell after a line was submitted
///   there records the consent only (nothing typed now), and the
///   credential re-arm window does not reopen on later lines;
/// - consent withdrawn after a payload was armed stops it under the writer
///   lock (the guard re-checks consent, not just depth/token).
fn case_typed_consent_binding() -> anyhow::Result<()> {
    let Some(rig) = persist_rig() else {
        return Err(skip("no TC_PERSIST_RIG (a disposable rig with tester key auth and the pwuser password account)".into()));
    };
    // Their own host identities (an extra harmless option): no consent
    // another case recorded applies to them.
    let key_opener = format!("ssh -o ConnectTimeout=22 {}", rig.join(" "));
    let pw_opener = rig_pw_opener(&rig).replacen("ssh ", "ssh -o ConnectTimeout=21 ", 1);
    let master = master_token()?;
    let log0 = daemon_log_len();
    let mut c = Conn::open()?;
    let _ = c.first_snapshot()?;
    let id = create_probe_terminal(&mut c, "__probe_typed_consent__")?;
    c.send(&C2D::Attach { id, cols: 120, rows: 30 })?;
    let mut ctl = Conn::open_ctl(&master, None)?;
    let mut rid = 9800u64;
    await_hooked_prompt(&mut ctl, &mut rid, id, 90)?;
    std::thread::sleep(Duration::from_millis(500));
    // Host A (key auth, hooked): its question is asked.
    c.send(&C2D::Input { id, bytes: format!("{key_opener}\r").into_bytes() })?;
    await_log(log0, 60, "asking once")?;
    await_screen(&mut ctl, &mut rid, id, 20, "host A's prompt", |l| last_nonblank(l).ends_with('$'))?;
    ctl_send(&mut ctl, &mut rid, id, b"exit\r")?;
    await_screen(&mut ctl, &mut rid, id, 20, "the local prompt", |l| last_nonblank(l).trim_end().ends_with('>'))?;
    std::thread::sleep(Duration::from_secs(1));
    // Host B (password, unhooked) in front.
    pw_login(&mut c, &mut ctl, &mut rid, id, &pw_opener)?;
    await_screen(&mut ctl, &mut rid, id, 30, "host B's prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_secs(2));
    let log1 = daemon_log_len();
    let consent_path = crate::state::data_dir().join("holder-consent.json");
    let consent_before = std::fs::read_to_string(&consent_path).unwrap_or_default();
    rid += 1;
    let stale = ctl.ctl(rid, CtlRequest::PersistHost { id, allow: true, host: Some("tester@127.0.0.1".into()) }, 20)?;
    anyhow::ensure!(!matches!(stale, CtlBody::Done), "a late answer about host A was applied while host B is in front");
    std::thread::sleep(Duration::from_secs(4));
    let consent_after = std::fs::read_to_string(&consent_path).unwrap_or_default();
    anyhow::ensure!(consent_before == consent_after, "the stale answer changed the consent store: {consent_before} -> {consent_after}");
    let quiet = log_since(log1);
    for forbidden in ["hooking the typed ssh first", "nested payload armed", "injecting Pulse hooks", "re-arming the hook injection"] {
        anyhow::ensure!(!quiet.contains(forbidden), "after a rejected stale answer the daemon logged {forbidden:?}:\n{quiet}");
    }
    // A line submitted in B, then a VALID late "Allow" for B: recorded only.
    ctl_send(&mut ctl, &mut rid, id, b"echo SUBMITTED=$((2+3))\r")?;
    await_screen(&mut ctl, &mut rid, id, 15, "SUBMITTED=5", |l| l.iter().any(|x| x.starts_with("SUBMITTED=5")))?;
    let log2 = daemon_log_len();
    rid += 1;
    match ctl.ctl(rid, CtlRequest::PersistHost { id, allow: true, host: Some("pwuser@127.0.0.1".into()) }, 20)? {
        CtlBody::Done => {}
        other => anyhow::bail!("a valid answer for the host in front was refused: {other:?}"),
    }
    std::thread::sleep(Duration::from_secs(5));
    ctl_send(&mut ctl, &mut rid, id, b"echo AFTER=$((1+1))\r")?;
    await_screen(&mut ctl, &mut rid, id, 15, "AFTER=2", |l| l.iter().any(|x| x.starts_with("AFTER=2")))?;
    std::thread::sleep(Duration::from_secs(5));
    let late = log_since(log2);
    anyhow::ensure!(late.contains("takes effect on the next typed ssh"), "the late Allow was not recorded-only:\n{late}");
    for forbidden in ["hooking the typed ssh first", "nested payload armed", "injecting Pulse hooks", "re-arming the hook injection"] {
        anyhow::ensure!(!late.contains(forbidden), "a late Allow typed into an unidentified shell ({forbidden:?}):\n{late}");
    }
    // Consent withdrawn right after a payload was armed: the guard stops it.
    ctl_send(&mut ctl, &mut rid, id, b"exit\r")?;
    await_screen(&mut ctl, &mut rid, id, 20, "the local prompt", |l| last_nonblank(l).trim_end().ends_with('>'))?;
    std::thread::sleep(Duration::from_secs(1));
    let log3 = daemon_log_len();
    pw_login(&mut c, &mut ctl, &mut rid, id, &pw_opener)?;
    // The password answer re-arms the injection (consent is allowed now) …
    await_log(log3, 20, "re-arming the hook injection")?;
    // … and the user withdraws it before the pump got to type anything.
    rid += 1;
    let _ = ctl.ctl(rid, CtlRequest::PersistHost { id, allow: false, host: Some("pwuser@127.0.0.1".into()) }, 20)?;
    await_screen(&mut ctl, &mut rid, id, 30, "host B's prompt", |l| last_nonblank(l).ends_with('$'))?;
    std::thread::sleep(Duration::from_secs(6));
    let withdrawn = log_since(log3);
    anyhow::ensure!(
        !withdrawn.contains("injecting Pulse hooks"),
        "a payload armed before consent was withdrawn was still typed:\n{withdrawn}"
    );
    let screen = screen_lines(&mut ctl, &mut rid, id)?.join("\n");
    anyhow::ensure!(!screen.contains(" #pb:") && !screen.contains("__pulse_b"), "Pulse's payload reached the screen:\n{screen}");
    ctl_send(&mut ctl, &mut rid, id, b"exit\r")?;
    std::thread::sleep(Duration::from_secs(1));
    ensure_no_new_panics(log0)?;
    delete_terminal(&mut c, id);
    Ok(())
}

#[cfg(test)]
mod wsl_isolation_tests {
    /// H1: no distro but an explicitly named disposable one is ever used.
    #[test]
    fn wsl_probes_never_use_a_users_distro() {
        for bad in ["", "Ubuntu", "Ubuntu-24.04", "docker-desktop", "pulse-probe-", "my-pulse-probe-x"] {
            assert!(!super::wsl_probe_distro_ok(bad), "{bad:?} must be refused");
        }
        assert!(super::wsl_probe_distro_ok("pulse-probe-wsl1"));
    }

    /// J15 (H1 at the caller): the selection the probe runner makes — with
    /// the user's distros INSTALLED (a fake list: nothing runs) — never
    /// picks one of them, named or not; only the named disposable one.
    #[test]
    fn the_wsl_probe_runner_never_picks_a_users_distro() {
        let installed: Vec<String> = ["Ubuntu", "Ubuntu-24.04", "docker-desktop", "pulse-probe-wsl"].iter().map(|s| s.to_string()).collect();
        for bad in ["Ubuntu", "Ubuntu-24.04", "docker-desktop", "pulse-probe-"] {
            assert_eq!(super::wsl_probe_pick(Some(bad), &installed), None, "{bad:?} must never be picked");
        }
        assert_eq!(super::wsl_probe_pick(None, &installed), None, "nothing named: no distro (never the default)");
        assert_eq!(super::wsl_probe_pick(Some("pulse-probe-gone"), &installed), None, "not installed: none");
        assert_eq!(super::wsl_probe_pick(Some("pulse-probe-wsl"), &installed).as_deref(), Some("pulse-probe-wsl"));
    }
}
