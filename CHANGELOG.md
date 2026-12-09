# Changelog

All notable changes to Pulse are listed here, newest first. Versions follow the
tags on GitHub; each release is built and published by GitHub Actions from its tag.

## [0.1.27] — 2026-12-09

### Fixed
- Claude sessions resting at their prompt show a grey idle dot in the sidebar instead of a steady blue "running" one. A claude tab pulses blue only while it is working, and turns amber when a turn finishes or it asks you something. Plain long-running commands (bots, servers) keep the steady blue.

## [0.1.26] — 2026-12-09

### Fixed
- The composer no longer flickers over a claude session after Pulse reattaches to it: claude's input box (`❯` under a horizontal rule) is never mistaken for a shell prompt.
- The sidebar's red "failed" dot no longer sticks to a terminal because of a command from before Pulse or the PC restarted, or a program Windows ended at shutdown.

## [0.1.25] — 2026-12-09

### Fixed
- A claude session that was already running when Pulse restarted or updated (over ssh, after `sudo su`, in nested shells) now gets your keystrokes again. The composer no longer queued them as the next shell command.
- After a restart or update, idle terminals no longer pulse blue in the sidebar: restored screens and resize redraws are not counted as activity or as unread output, and a claude timer ticking at its input box shows a steady dot instead of a pulse.

## [0.1.24] — 2026-12-09

### Added
- **Up-arrow history inside ssh.** In an ssh tab (also after `sudo su` or a nested shell), the composer's Up arrow now walks that remote shell's own history. Nothing is typed into the shell and no file on the server is changed. Lines that look like passwords, tokens or keys are never stored or offered.
- **Answer y/N questions with buttons.** When a program asks a `[y/N]` question, the composer shows Yes and No. The sidebar, dashboard and title bar show the terminal as waiting.

### Changed
- **The composer knows when to step aside.** Full-screen programs, REPLs (python, node, mysql…) and agent CLIs such as claude get your keys directly. Detection of shell prompts, REPLs and claude is more reliable, and is now checked against a corpus of recorded terminal output.
- **While a command runs** the composer shows what is running and for how long; what you type is queued for after it, visibly, and Ctrl+C stops the command.
- **Multi-line commands** grow the editor upward and lift the output above it, so nothing is hidden.
- **Passwords stay private.** Text typed after `sudo`, `ssh`, `su` and similar commands, before they ask, is not run as a command. Secrets in commands are masked in the sidebar, Blocks panel, History and the running-command line.
- **UI polish across the app:** one consistent set of status dots and words (running, waiting, failed, asleep, exited), consistent buttons, Ctrl-R and History share one look, no half-cut rows, hover-only controls, paths that fit the title bar.
- Terminals stopped by a Pulse restart say so, and exited terminals stay exited.

### Fixed
- Resizing the window while output streams no longer garbles rows or moves the prompt.
- zsh on a server whose name ends in a digit (`web01`) was never recognised as a shell, so Pulse features did not work there.
- Keys typed while reconnecting to an already-busy terminal no longer go to the running program.

## [0.1.23] — 2026-12-02

### Added
- **Remote sessions that survive.** Pulse ssh terminals now keep running on the server when your PC sleeps, reboots, loses the network, or when Pulse restarts or updates.
  - A small holder process on the server keeps the shell alive. The tab reconnects to the same session and restores its screen, including output printed while you were away.
  - `sudo su`, nested shells and long-running programs (bots, claude) keep going while you're disconnected.
- **Ending remote sessions.** End or Kill a remote session from its tab, or from "Sessions on this host". Pulse ends exactly the session you picked, never a newer one under the same name.
- **Startup banner.** A clear banner while the Pulse service is starting. If it stops responding, the banner names the stuck process so you can end it.
- **Experimental:** persistence for ssh typed inside a PowerShell, cmd or WSL tab. It is off by default; enable it with `PULSE_TYPED_LANE=1`.

### Changed
- Updating Pulse no longer interrupts remote sessions. The update window now says your sessions reconnect.
- Keystrokes typed while a nested shell (`sudo su`, a second ssh hop) is being set up are delivered once that shell is ready. If Pulse can't be sure where they would land, they are discarded and a notice says so. A shell that never confirms can still be typed into after a short timeout.
- Install and update checks verify the installed files by content, and an update is only complete once both `pulse.exe` and `pulse-ctl.exe` are in place.

### Fixed
- A console window briefly flashed when Pulse looked up your WSL home folder.
- Nested-hook setup in busybox `ash` (Alpine) and fish shells.
- Many reconnect, restore and history edge cases found in review.

## [0.1.22] — 2026-10-02
### Fixed
- Nested-hook injection on slow links: the injected lines no longer print on screen when the round trip is long.
- Typed input can no longer be captured or executed by Pulse's own injected setup lines. Input typed during setup is held and delivered afterwards.
- Re-establishing a nested chain can no longer type into a half-typed line or into an ssh password prompt.

## [0.1.21] — 2026-10-02
### Fixed
- Tab completion inside remote shells now actually fires (v0.1.20's never ran).
- Pressing Enter during a completion query can no longer run leftover text.
- Reconnect replays a nested chain only after the far shell was proven established, and stops at authentication or host-key failures. Windows ssh exit codes are now read correctly.
- Tab right after Enter, `~` quoting in completion, the auto-reconnect retrying a rejected key, and adaptive timing based on link latency.

### Changed
- Hover-peek sidebar rail, and general UI polish (folder spacing, collapse animation, launcher icons).

## [0.1.20] — 2026-10-02
### Added
- Tab completion inside remote shells: typed ssh, `sudo su`, ssh terminals and WSL paths.

## [0.1.19] — 2026-10-02
### Fixed
- A crash when opening New terminal → ssh with an accessibility client running.
- The font size setting was not always saved.
- Nested shells typed in cmd tabs are now tracked; ssh commands with quoted paths are recognised.
- A dropped nested link is re-established, and the auto-reconnect no longer gives up after a few tries.
- `wsl -u root` and `wsl --cd` tabs are now tracked as nested shells.

## [0.1.18] — 2026-09-08
### Fixed
- Commands launched with environment prefixes (`IS_SANDBOX=1 claude …`) are recognised.
- Reconnect replays the exact launch line, flags included.

## [0.1.17] — 2026-09-08
### Fixed
- A claude session running inside a nested shell hides the composer strip, as a native claude tab does.

## [0.1.16] — 2026-09-08
### Fixed
- Keys sometimes vanished while a CLI owned the terminal (a false prompt latch).
- A way back to the editor during a running command, timeouts that could be skipped, and safer reconnect handling.

## [0.1.15] — 2026-09-07
### Added
- `ssh`, `wsl`, `docker`, `podman`, `kubectl`, `distrobox` and `toolbox` typed in a tab are tracked as nested shells.
- An inner CLI owns the keyboard.

## [0.1.14] — 2026-09-07
### Added
- Nested-shell hook injection: `sudo su` and other nested shells get blocks, cwd tracking, the composer and CLI attribution.

## [0.1.13] — 2026-07-22
### Added
- Full hands-free reconnect: after the chain is re-established, the claude session resumes automatically.

### Fixed
- Nested CLI tracking after a re-establish.

## [0.1.12] — 2026-07-18
### Added
- ssh lifecycle:
  - relaunch a dead terminal with Enter or a click;
  - a persistent Retry;
  - automatic re-establish of a nested chain (`sudo su`) after a reconnect;
  - the `retry` command.

## [0.1.11] — 2026-07-11
### Added
- Ctrl-R fuzzy history search in the composer.

### Fixed
- cwd-aware history suggestions, and seamless restores after a respawn.

## [0.1.10] — 2026-07-11
### Added
- Syntax highlighting in the composer, and history ghost text (Right arrow accepts).

## [0.1.9] — 2026-07-11
### Added
- System font fallback for Nerd Font, CJK and emoji glyphs.

### Changed
- Hardened bash hooks, and test-run timeouts in CI.

## [0.1.8] — 2026-07-10
### Changed
- About 16 ms faster prompt return in PowerShell (a deterministic prompt anchor replaces a sleep).

## [0.1.7] — 2026-07-10
### Changed
- Performance: fewer focus requests (this also fixes CJK input), a faster sidebar, and a smaller PTY buffer.

### Fixed
- An exit-code colour bleeding into the gutter, and chip clipping.

## [0.1.6] — 2026-07-10
### Changed
- Lower GPU memory use (about 340 MB → 126 MB), and other performance work.

### Added
- Claude start-directory support in the launcher.

## [0.1.5] — 2026-07-10
### Added
- Unread dots, a nested-shell claude breadcrumb, a collapsed rail header, and a DPI-consistent icon.

## [0.1.4] — 2026-07-09
### Added
- Zero-delay composer, width-correct restores, sidebar drag-and-drop, paste normalisation, and hiding the bar under full-screen apps.

## [0.1.3] — 2026-07-09
### Added
- Sleep freeze-frames, launcher folder controls, and mouse-wheel routing for full-screen apps.

## [0.1.2] — 2026-07-07
### Changed
- Silent update apply, uninstall cleanup, WSL cwd fixes, and a welcome banner on fresh WSL terminals.

## [0.1.1] — 2026-07-07
### Fixed
- systemd prompt arrays, ssh MOTD handling, the WSL home start directory, and prompt-capture races.

## [0.1.0] — 2026-07-07
- First public release.
