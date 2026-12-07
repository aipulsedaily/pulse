//! Per-spawn PowerShell bootstrap file for the block hooks.
//!
//! Dot-sourced as a FILE (`-Command . '<path>'`), never typed into the PTY
//! (pwsh drops PTY-written chars during startup) and never inlined into
//! `-Command` itself (quoting limits). Regenerated on every spawn — the hook
//! token rotates — at `%LOCALAPPDATA%\Pulse\bootstrap\<id>.ps1`,
//! which inherits the user-private ACL of the data dir. Deleted with the
//! terminal.
//!
//! What the script does (PowerShell 5.1-compatible):
//!   - wraps `prompt` to emit the `pre` hook (prev command's exit code, a
//!     prompt counter, and the live cwd), the OSC 9;9 cwd report the tracker
//!     reads (moved here from the old PS_PROMPT_WRAPPER), and OSC 133;A
//!     before the rendered prompt string (the MS shell-integration pattern —
//!     coexists with PSReadLine);
//!   - wraps `PSConsoleHostReadLine` to emit OSC 133;B (prompt end — after a
//!     15ms frame drain so it lands AFTER the prompt text in the stream; the
//!     GUI composer captures the cursor cell there) before PSReadLine takes
//!     over, and the `exec` hook when a non-blank line is accepted
//!     (shell-side truncation to 2000 chars);
//!   - emits `init` once at dot-source time;
//!   - reproduces the version-faithful startup banner (PS_BANNER, #31) FIRST,
//!     on the terminal's FIRST-EVER spawn only, suppressed by `-NoLogo`-style
//!     args. Respawns/restores replay the journaled scrollback — which already
//!     contains the first launch's banner — so printing it again under the
//!     seam would break the "continuous terminal" illusion (field bug: every
//!     daemon restart stamped a fresh banner at the bottom of every restored
//!     pwsh tab).
//!
//! The exit code is best-effort for cmdlet-only pipelines: PowerShell only
//! sets $LASTEXITCODE for native commands, so pure-cmdlet lines fold $? into
//! 0/1. The wrapped `prompt` trusts $LASTEXITCODE only when the just-run
//! pipeline actually CHANGED it (tracked in `$script:TCLastLEC`); otherwise it
//! folds $? — without this a cmdlet run after a failing native command would
//! inherit that command's stale exit code and be mis-flagged failed.

use std::path::PathBuf;
use uuid::Uuid;

use crate::state::data_dir;

/// Startup-banner reproduction (banner-visibility fix, pwsh half): spawning
/// with `-Command . '<bootstrap>'` makes PowerShell suppress its logo (any
/// `-Command`/`-File` implies `-NoLogo`), so hooked pwsh tabs opened to a
/// blank screen while a real terminal shows the banner. The bootstrap prints
/// it back — FIRST, before anything else, on the FIRST-EVER spawn only
/// (`pwsh_banner_for_spawn`): a respawn/restore replays the journal, whose
/// scrollback already carries the first launch's banner, so reproducing it
/// again would stamp a duplicate under the restore seam (the respawn-banner
/// field bug — same product rule as `WslMotd::Restore`). cmd differs: its
/// banner is printed natively by cmd.exe on every spawn (we can't suppress
/// it without filtering real PTY bytes — mirror purity forbids that), so the
/// seam-adjacent banner dedupe in serialize.rs collapses cmd's prior copies
/// at restore seams instead.
/// Version-faithful: Windows PowerShell 5.1 prints the 2-line logo + the
/// "Install the latest PowerShell" hint (byte-verified against a real
/// interactive powershell.exe on this machine); PowerShell 7+ prints its
/// one-line `PowerShell <version>`. English-only — the real 5.1 banner is a
/// localized resource string, which is out of reach from a script; accepted.
/// Suppressed when the terminal's own args carry `-NoLogo` (see
/// `pwsh_wants_banner`) — probe terminals rely on that.
const PS_BANNER: &str = r#"if ($PSVersionTable.PSVersion.Major -ge 6) {
  [Console]::Write("PowerShell $($PSVersionTable.PSVersion)`r`n")
} else {
  [Console]::Write("Windows PowerShell`r`nCopyright (C) Microsoft Corporation. All rights reserved.`r`n`r`nInstall the latest PowerShell for new features and improvements! https://aka.ms/PSWindows`r`n`r`n")
}
"#;

/// True when a pwsh spawn should reproduce the startup banner: the user's
/// own args must not ask for `-NoLogo` (PowerShell accepts any unambiguous
/// prefix of it — `-nol`, `-nolo`, … — and `/` flags equally).
pub fn pwsh_wants_banner(args: &[String]) -> bool {
    !args.iter().any(|a| {
        let t = a.trim().to_ascii_lowercase();
        let t = match t.strip_prefix('/') {
            Some(rest) => format!("-{rest}"),
            None => t,
        };
        t.len() >= 4 && "-nologo".starts_with(t.as_str())
    })
}

/// THE banner rule for a pwsh spawn (respawn-banner fix): the bootstrap
/// reproduces the startup logo iff this is the terminal's FIRST-EVER spawn
/// (the screen would otherwise be blank) AND the user's own args don't ask
/// for `-NoLogo`. Every other spawn — daemon-restart auto-restore, manual
/// relaunch of a dead terminal, wake — replays the journaled scrollback,
/// which already contains the first launch's banner, so printing another
/// under the seam would break continuity. Callers pass
/// `first_spawn = !meta.launched_once` (the same flag that gates the seam +
/// journal replay in launch(), so "replay happens" and "banner suppressed"
/// can never disagree).
pub fn pwsh_banner_for_spawn(first_spawn: bool, args: &[String]) -> bool {
    first_spawn && pwsh_wants_banner(args)
}

/// `{TOKEN}` and `{BANNER}` are substituted at generation time.
const TEMPLATE: &str = r#"# generated by Pulse; token rotates every spawn
{BANNER}$script:TCTok = '{TOKEN}'
$script:TCN = [uint32]0
$script:TCLastLEC = $null
$script:TCPromptRan = $false
function script:TCEmit([string]$verb, $obj) {
  $json = $obj | ConvertTo-Json -Compress
  # (One call, not a pipeline step per byte: a 2000-char command line cost
  # tens of ms here.)
  $hex  = [BitConverter]::ToString([Text.Encoding]::UTF8.GetBytes($json)).Replace('-', '').ToLowerInvariant()
  [Console]::Write([char]27 + ']7717;' + $script:TCTok + ';' + $verb + ';' + $hex + [char]7)
}
# The cwd Pulse may use: a FileSystem location's real path (a PSDrive's
# `proj:\x` or a UNC location's `Microsoft.PowerShell.Core\FileSystem::\\h\s`
# name no directory outside PowerShell), and nothing at all in another
# provider (HKCU:\, Env:\): the last real one stands.
function script:TCCwd {
  $l = $ExecutionContext.SessionState.Path.CurrentLocation
  if ($l.Provider.Name -eq 'FileSystem') { $l.ProviderPath } else { '' }
}
$script:TCPrevPrompt = $function:prompt
$script:TCPrompt = {
  $q = $?; $lec = $global:LASTEXITCODE; $script:TCPromptRan = $true
  # $LASTEXITCODE is set ONLY by native commands and then persists unchanged
  # across every later cmdlet, so trusting it whenever non-null makes each
  # cmdlet inherit the previous native command's code (ls after a failed ping
  # would report ping's exit and draw its own failure chrome). Trust $lec only
  # when the user's pipeline actually CHANGED it — measured against its value
  # when the last prompt FINISHED, since a prompt theme may run git itself;
  # otherwise fold $? to 0/1. Residual: a native command repeating the
  # previous native code reads as "unchanged" and folds to $? (still
  # correctly FAILED, only the exact code differs).
  if ($null -ne $lec -and $lec -ne $script:TCLastLEC) {
    $e = $lec
  } else {
    $e = if ($q) { 0 } else { 1 }
  }
  $p = TCCwd
  # The user's prompt (starship, oh-my-posh, posh-git, a hand-written one)
  # reads $? to draw its failure mark: hand it the user's, not ours. It runs
  # BEFORE the pre: a theme that spawns git or an exe takes 50-200 ms, and a
  # pre sent ahead of it let the daemon's 40 ms quiescence fallback close the
  # block at the pre — before output that was still in flight.
  if (-not $q) { Write-Error 'failure' -ErrorAction Ignore }
  $base = if ($script:TCPrevPrompt) { & $script:TCPrevPrompt } else { 'PS ' + $ExecutionContext.SessionState.Path.CurrentLocation + '> ' }
  $script:TCLastLEC = $global:LASTEXITCODE
  $script:TCN++
  # ConPTY frame-flush race: conhost renders TEXT on an async frame but
  # passes OSC/CSI writes through the pipe immediately, so the pre hook
  # emitted right after a command's output can arrive BEFORE that output in
  # the stream (probe blocks_text caught real output loss). This hook used
  # to absorb that with `Start-Sleep -Milliseconds 15` — ~16ms of VISIBLE
  # prompt-return latency on every command (perf-wave-3 D*). The daemon now
  # closes the block at the NEXT 133;A instead of at this pre's byte
  # position: 133;A rides prompt()'s RETURN string, i.e. the async text
  # frame AFTER the command output, so it is a deterministic output/prompt
  # boundary with no sleep (blocks.rs PendingClose; the ingest quiescence
  # fallback restores the old pre-position close if 133;A is ever lost).
  # The exec hook stays sleep-free as ever.
  # x: the RAW $LASTEXITCODE beside the folded e. The daemon reads it for
  # one judgement only — how a nested ssh ended — where the command that
  # just finished IS that native ssh, so it cannot be stale; folded, a second
  # identical link loss (-1 again) read as a deliberate exit 1.
  TCEmit 'pre' @{ e = $e; n = $script:TCN; d = $p; x = $lec }
  if ($p) { [Console]::Write([char]27 + ']9;9;' + $p + [char]7) }
  $m = [char]27; $b = [char]7
  "$m]133;A$b" + $base
}
Set-Item -Path function:global:prompt -Value $script:TCPrompt
$script:TCPrevRL = $function:PSConsoleHostReadLine
# Without PSReadLine (a screen reader active, Server Core, a profile that
# removes it) the host reads lines itself: no wrapper then — one calling a
# type that is not loaded failed on every line.
if ($script:TCPrevRL -or ('Microsoft.PowerShell.PSConsoleReadLine' -as [type])) {
function global:PSConsoleHostReadLine {
  # A prompt that ran without our wrapper was redefined (`. $PROFILE`, a
  # theme's init typed at the prompt): wrap the new one, and send the pre it
  # skipped — without one the last command's block never closes and the
  # terminal reads as busy for good. (Its exit is unknown: $? is the host's
  # by now.)
  if (-not $script:TCPromptRan -and "$function:prompt" -ne "$script:TCPrompt") {
    $script:TCPrevPrompt = $function:prompt
    Set-Item -Path function:global:prompt -Value $script:TCPrompt
    $p = TCCwd
    $script:TCN++
    TCEmit 'pre' @{ e = $null; n = $script:TCN; d = $p; x = $null }
    if ($p) { [Console]::Write([char]27 + ']9;9;' + $p + [char]7) }
  }
  $script:TCPromptRan = $false
  # 133;B (prompt end) is emitted HERE — after the host has written the
  # prompt string, just before PSReadLine takes over — NOT inline at the end
  # of prompt()'s return value: conhost passes OSCs through the ConPTY pipe
  # immediately but renders text on an async frame (the same reorder the pre
  # hook's sleep works around), so an inline 133;B would reach the stream
  # BEFORE the prompt text it terminates and the GUI would capture the
  # prompt-end cursor at the wrong cell. The sleep drains the pending text
  # frame; it delays only PSReadLine taking over — queued keystrokes sit in
  # the console input buffer meanwhile, nothing is lost.
  Start-Sleep -Milliseconds 15
  [Console]::Write([char]27 + ']133;B' + [char]7)
  $line = if ($script:TCPrevRL) { & $script:TCPrevRL }
          else { [Microsoft.PowerShell.PSConsoleReadLine]::ReadLine($host.Runspace, $ExecutionContext) }
  if ($line -and $line.Trim()) {
    $c = if ($line.Length -gt 2000) { $line.Substring(0,2000) } else { $line }
    TCEmit 'exec' @{ c = $c }
  }
  $line
}
}
TCEmit 'init' @{ v = 1; pid = $PID }
"#;

/// The bash rcfile template (P6a §3.1.2) — same OSC 7717 hex-JSON hook
/// grammar as the ps1, delivered via `wsl.exe --exec /bin/sh -c '<guard>'`
/// with `bash --rcfile <this file over /mnt>`. Load-bearing details:
///   - LOGIN-SHELL EMULATION comes FIRST: the shell this rc replaces is a
///     LOGIN shell (`wsl.exe <distro>` starts one; an interactive ssh does
///     too), but `bash -l` IGNORES --rcfile, so the rc reproduces bash's own
///     login sequence — `/etc/profile`, then the first existing of
///     ~/.bash_profile / ~/.bash_login / ~/.profile. This is what prints the
///     distro banner + MOTD (Ubuntu: /etc/profile.d/update-motd.sh) and runs
///     the user's own greeting (neofetch et al.) exactly like a raw terminal
///     — without it the WSL/ssh tab opened NEAR-EMPTY (field bug). Fallback
///     to ~/.bashrc only when NO profile file exists (a login shell would
///     source nothing, but losing the user's interactive setup helps nobody;
///     Ubuntu's stock ~/.profile sources ~/.bashrc itself, so no double
///     sourcing on the common path);
///   - `{MOTD_PRELUDE}` is empty for WSL (the distro's own profile.d prints
///     the banner) and a pam_motd emulation for ssh (`write_bashrc_remote`):
///     sshd only runs pam_motd for interactive NO-COMMAND sessions, and the
///     bootstrap rides a remote command — so the rc best-effort cats
///     /run/motd.dynamic + /etc/motd (exactly pam_motd's sources), honoring
///     ~/.hushlogin and MOTD_SHOWN, and exports MOTD_SHOWN so a profile.d
///     motd script never double-prints;
///   - `e=$?` is captured before anything else in the pre hook — any command
///     in the hook would clobber it — and `__tc_pre` goes FIRST in
///     PROMPT_COMMAND for the same reason. r2-08: it ends `return $e`, handing
///     the user's status on to the elements after it (starship's
///     `starship_precmd`, any theme drawing a failure mark from `$?` saw our
///     0 after every failure);
///   - the 15ms pre-hook sleep is the ConPTY frame-drain the ps1 used to
///     carry: conhost passes OSCs through the pipe immediately but renders
///     text async, so a sleep-free pre can beat the command's last output
///     rows into the stream and clip end_off. The ps1 dropped its sleep for
///     the daemon-side 133;A close anchor (perf-wave-3 D*) — bash KEEPS the
///     sleep because here 133;A rides PS1, which a PROMPT_COMMAND element
///     appended at runtime after `__tc_arm` can still rebuild: pre and 133;A
///     are separable in bash, so the anchor is not guaranteed to arrive and
///     the quiescence fallback would close at a sleep-free pre position —
///     the exact clip the drain prevents. The exec hook stays sleep-free;
///   - 133;A/B are wrapped into PS1 IDEMPOTENTLY EVERY PROMPT because themes
///     rebuild PS1 inside their own PROMPT_COMMAND each render. r2-08: the
///     wrap is in `__tc_arm`, the LAST element — from `__tc_pre`, the first,
///     starship's and git-prompt's rebuilt PS1 carried no 133;A/B at all and
///     the composer never armed. 133;B rides the end of PS1 (bash has no
///     between-prompt-paint-and-readline hook), so the ~15ms wrong-cell race
///     exists here like on pwsh — `cursor_clean` is the load-bearing guard;
///   - the exec hook is a clean-room minimal bash-preexec: a DEBUG trap with
///     a one-shot latch, so exactly the FIRST simple command after a prompt
///     emits exec (pipelines fire DEBUG per stage). The latch choreography is
///     load-bearing (probe-proven on real bash): the DEBUG trap fires for the
///     `__tc_pre` CALL itself when PROMPT_COMMAND re-runs after a ^C/empty
///     Enter at an armed prompt (no user command consumed the latch), which
///     used to emit a spurious exec labeled with stale `history 1` — so the
///     handler name-guards `__tc_*` plumbing, `__tc_pre` DISARMS at its top,
///     and arming happens in `__tc_arm`, appended LAST in PROMPT_COMMAND
///     (after any user hooks, whose own commands must not fire exec either),
///     as its last act. r2-08: the handler returns 0 ALWAYS — under
///     `shopt -s extdebug` a non-zero DEBUG return SKIPS the command, and its
///     bare `return`s skipped every command the user typed, `exit` included —
///     and, since extdebug/functrace also fire it inside functions and
///     subshells, it ignores commands inside our own functions and in any
///     subshell (PS1's `$(…)`). A line no DEBUG fires for at all —
///     `(cd x && make)`, a function definition, a comment — is announced by
///     the next `__tc_pre` (latch still armed, new history entry), late but
///     with its exit;
///   - PROMPT_COMMAND is installed ARRAY-AWARE (v0.1.1): systemd ≥ 257 ships
///     /etc/profile.d/80-systemd-osc-context.sh which turns PROMPT_COMMAND
///     into a bash ARRAY and appends its own element (Arch/Fedora today,
///     every distro at systemd ≥ 257 tomorrow; bash-preexec/ble.sh/Atuin do
///     the same). A string assignment only replaces element [0] — the
///     surviving foreign elements then run AFTER `__tc_arm` and fire the
///     armed DEBUG trap at EVERY prompt: a spurious exec labeled with stale
///     `history 1` (the field "phantom `exit` block" that busy-gated the
///     composer and `tc run` on stock Arch). The array branch splices ours
///     around the existing elements (ours-first for `$?`, arm strictly
///     LAST). It is VERSION-GATED on `BASH_VERSINFO >= 5.1` (M1): only bash
///     5.1+ executes every element of an array PROMPT_COMMAND — on ≤ 5.0 an
///     array runs element [0] ONLY, so the array install would drop
///     `__tc_arm` and the latch would never arm (no exec, ever). Old bash
///     never ran elements [1..] anyway, so the string branch's
///     `$PROMPT_COMMAND` (= element [0] there) is the honest flatten. The
///     string branch splices with a NEWLINE before `__tc_arm` (L4): a
///     trailing `;`, a trailing `# comment`, or a trailing newline in a user
///     value can no longer syntax-error the render or comment out the arm —
///     `__tc_arm` always begins its own line (r2-08: and after `__tc_pre`, so
///     a value starting `;` cannot either). r2-08: the string's two elements
///     run only where `__TC_TOK` is set: an EXPORTED PROMPT_COMMAND reaches
///     child shells (tmux, a typed `bash`), which printed
///     "__tc_pre: command not found" at every prompt; a value that already
///     carries them (inherited, then hooked) is left as it is;
///   - `__tc_debug` additionally requires a NEW-HISTORY WITNESS (v0.1.1):
///     foreign precmd elements appended at runtime (starship/direnv-style
///     lazy installs), `bind -x` handlers (fzf), and future systemd
///     surprises all share one property — they add no history entry. The
///     entry number is recorded at arm; exec emits only when it changed OR
///     `history 1` still textually starts with `$BASH_COMMAND`. The witness
///     PARTICIPATES only when history is usable (`__tc_arm` sets `__tc_wit`:
///     history option on AND a numeric non-zero HISTSIZE — M2). When it
///     stands down, `__tc_debug` always emits with the `$BASH_COMMAND`
///     fallback label and ALWAYS consumes the latch, so `HISTSIZE=0` /
///     `set +o history` never suppress all blocks nor leave the latch armed
///     into a running command (the `tc run` stdin-injection hazard). Honest
///     trades when the witness IS active: an `ignorespace`/`HISTIGNORE`
///     command loses its block (adds no entry), AND a REPEATED COMPOUND line
///     under `HISTCONTROL=ignoredups`/`ignoreboth` (stock Ubuntu) is lost —
///     `if …; then make; fi` / `time make` / `(cd x && make)` fire DEBUG
///     with the INNER command (`true`/`make`/`cd x`), which is not a prefix
///     of the recorded line, so the ignoredups escape misses the repeat (M3;
///     a repeated SIMPLE command IS caught by the prefix escape). This is a
///     recorded-block loss for those exact repeat shapes, not a phantom: the
///     n==hn-emit alternative that would catch them REINTRODUCES the phantom
///     exec class item 1 fixed (a runtime foreign element fires with n==hn
///     and a non-empty prior line), so the trade is taken deliberately.
///     Better degraded than phantom. The witness also retires the
///     stale-`history 1` mislabel permanently. r2-08: those losses were most
///     of a stock Ubuntu session (` claude`, a repeated `ls` — aliased, so
///     `$BASH_COMMAND` is its expansion — a repeated `time make`), so a miss
///     now gets a second chance where no foreign command CAN be running:
///     no `bind -x` (`READLINE_LINE` unset) and PROMPT_COMMAND still begins
///     with our pre and ends with our arm (labelled `$BASH_COMMAND`). A
///     runtime-appended element breaks that proof and the loss stands.
///     `HISTSIZE=-1` (unlimited) is usable history too;
///   - the JSON escaper also folds \n/\r/\t to their escapes — serde_json is
///     NOT lenient about raw control chars in strings, and a bracketed-paste
///     multi-line command puts a literal newline into `history 1`;
///   - r2-08: a pre-existing user DEBUG trap (starship's command timer) is
///     CHAINED — it runs first, as before, then ours; it used to be replaced
///     (bash allows one). With none, ours is exactly `__tc_debug`: one line,
///     which bash-preexec (installing after us) re-reads with `sed`.
///   - the per-prompt / per-command external utilities the hooks depend on
///     (`od`, `tr` in the hex emitter; `sleep` in the pre-hook drain) are
///     invoked via `command -p` (Warp-tier1): that resolves against the
///     POSIX default PATH, so a user's rc that clobbers or shadows `$PATH`
///     (or drops a `tr`/`sleep` earlier on it) can neither silently break our
///     block hooks nor spoof them with arbitrary code every prompt. `command`
///     is a POSIX shell builtin and this template is only ever run by bash
///     (WSL + ssh both `exec bash`), so `-p` is always available; the utilities
///     are POSIX-standard and thus always found on the default PATH. Pure shell
///     builtins (`printf`, `history`, parameter expansion) need no guard.
///
/// `{TOKEN}` and `{RESTORE_TRAILING}` are substituted at generation time.
const BASH_PRELUDE: &str = r#"# generated by Pulse; token rotates every spawn
{MOTD_PRELUDE}if [ -f /etc/profile ]; then . /etc/profile; fi
if [ -f ~/.bash_profile ]; then . ~/.bash_profile
elif [ -f ~/.bash_login ]; then . ~/.bash_login
elif [ -f ~/.profile ]; then . ~/.profile
elif [ -f ~/.bashrc ]; then . ~/.bashrc
fi
"#;

/// The bash HOOK BODY: token, emitters, the PROMPT_COMMAND/DEBUG-trap
/// wiring, and the `init` announce — everything that turns a bash into a
/// Pulse-integrated shell, with none of the login-chain/motd prelude above
/// it. Split out of the rcfile template (nested-shell-hooks) so the SAME
/// bytes serve BOTH deliveries: the login rcfile (outer shell) and the
/// nested-shell injection (`nested_injection`) — one body, zero drift
/// between the shell Pulse spawned and a shell it witnessed being spawned
/// inside it.
/// remote-completion: the directory LISTER, spliced verbatim into BOTH hook
/// bodies (one body, zero drift — the same discipline `BASH_HOOKS` itself
/// follows across the login rcfile and the nested injection).
///
/// It answers ONE question — "what is in this directory?" — as a single
/// `comp` payload on the hook channel the daemon already reads, which is the
/// only honest way to enumerate a directory that lives on another machine:
/// ask the shell that is sitting on it. A local `read_dir` cannot see a
/// remote host's filesystem at all, and that is exactly why Tab did nothing
/// inside a typed `ssh host` (`gui::complete::plan_win` needs a
/// drive-lettered cwd; the tracked cwd there is a POSIX path on the far side
/// of the link).
///
/// Every piece is load-bearing:
///   - `~`/relative requests are resolved BY THE SHELL, against its own
///     `$PWD` and `$HOME`. The GUI never guesses a remote home (the v1
///     `plan_wsl` `~` no-op existed for exactly that reason);
///   - `ls -A` includes dotfiles (the GUI applies the posix hidden rule
///     itself, so the shell must not pre-filter), `-p` marks DIRECTORIES
///     with a trailing `/` (the dirs-first ordering and the completed
///     trailing separator both need the split) and `-L` resolves symlinks so
///     a link to a directory is marked like the local completer's
///     follow-the-link `file_type` branch;
///   - `head -c` is the ONLY bound: it caps the payload by BYTES, which caps
///     the OSC body (`blocks::BODY_CAP`). Truncation is detected EXACTLY by
///     reading one byte past the cap and counting BYTES (`wc -c`): over cap
///     ⇒ the listing is dropped and `t:1` is reported, so the GUI degrades to
///     no-candidates instead of computing a common prefix over a subset —
///     the over-completion hazard `MATCH_BOUND` guards locally. The earlier
///     `${#l} -ge CAP` test missed two cuts: `$(…)` strips trailing newlines,
///     so a cut landing on a line boundary measured one short, and `${#l}`
///     counts CHARACTERS, so multibyte names undercounted and a cut fragment
///     arrived marked complete. The `x` sentinel keeps `$(…)` from stripping.
///     `ls` still reads and sorts a 50k-entry directory before `head` can
///     close the pipe: that is ~100ms ONCE, bounded, and never a wedge;
///   - `command -p` on both utilities, like every other utility these hooks
///     use, so a clobbered `$PATH` can neither break nor spoof the answer;
///   - stderr is discarded on both legs: an unreadable directory and a
///     `head` without `-c` both yield an empty listing — no candidates, no
///     noise, exactly today's behavior.
const COMP_FN: &str = r#"__tc_comp() {
  local d l n
  d=$1
  [ -n "$d" ] || d=$PWD
  case $d in
    /*) ;;
    '~') d=${HOME-} ;;
    '~/'*) d=${HOME-}/${d#'~/'} ;;
    *) d=${PWD%/}/$d ;;
  esac
  l=$(command -p ls -A -p -L -- "$d" 2>/dev/null | command -p head -c {CBYTES1} 2>/dev/null; echo x)
  l=${l%x}
  n=$(printf %s "$l" | command -p wc -c 2>/dev/null)
  if [ "$((n+0))" -gt {CBYTES} ]; then
    __tc_emit comp "{\"d\":\"$(__tc_json_str "$d")\",\"t\":1,\"l\":\"\"}"
  else
    __tc_emit comp "{\"d\":\"$(__tc_json_str "$d")\",\"t\":0,\"l\":\"$(__tc_json_str "$l")\"}"
  fi
}
"#;

/// remote-completion: the prompt-hook PREFETCH, spliced into both `__tc_pre`
/// bodies right after the cwd report.
///
/// It fires only when `$PWD` CHANGED since the last emission, which is the
/// whole cost argument: a `cd` pays one `ls` and one payload, and every other
/// prompt pays one string compare. Prefetching on EVERY prompt was rejected —
/// it would add a filesystem operation to the user's prompt forever (a dead
/// NFS mount would then hang every prompt, and a 50k-entry cwd would add
/// ~100ms to each one) to buy freshness the on-demand lane already provides.
/// Prefetching the cwd specifically is what makes the FIRST `cd <Tab>` in a
/// remote shell instant — the field-reported gesture — with no typing into
/// the user's shell at all: no echo, no erase, no history entry, nothing to
/// gate, because nothing is injected.
const COMP_PREFETCH: &str = r#"  if [ "$PWD" != "$__TC_CD" ]; then __TC_CD=$PWD; __tc_comp ""; fi
"#;

/// remote-completion: the on-demand QUERY reader — bash only (see
/// `comp_query_supported`).
///
/// The daemon types ` __tc_cq` (eight bytes, one row at any width) and then
/// writes two INVISIBLE payload lines: the base64 request path and the
/// base64 erase blob. The shape is `NESTED_READER`'s, proven in the field,
/// for the same reason: a tty echoes bytes when they ARRIVE, so the only line
/// that can ever be seen is the one that turns echo off, and the daemon aims
/// a mirror-verified erase at exactly that line.
///
/// What is NEW here, and what makes a per-Tab query acceptable where a
/// per-Tab hook injection would not be:
///   - `$?` is captured FIRST and returned LAST, so the prompt the shell
///     repaints shows the status of the USER's last command, not ours — a
///     `$?`-colored prompt must not turn green because someone pressed Tab.
///     The variable is `__tc_`-prefixed and assigned WITHOUT `local` on
///     purpose: `__tc_debug`'s name guard matches on `$BASH_COMMAND`, and
///     `local __tc_rc=$?` would read as `local …` and slip the guard while the
///     exec latch is still armed;
///   - `__tc_at_prompt=0` comes next, before anything else. The shell is already
///     hooked, so without it the DEBUG trap would open a block for our own
///     plumbing and the query would land in the sidebar, the block history
///     and the Ctrl-R corpus. The assignment itself is `__tc_`-prefixed, so
///     `__tc_debug`'s existing name guard filters it and it consumes nothing;
///     every command after it is suppressed by the disarmed latch;
///   - the history scrub is the `BASH_HIST_SCRUB` gate, re-stated for this
///     line: `history -d` runs ONLY when the last entry is actually ours
///     (`__tc_cq` appears nowhere else), so under the stock
///     `HISTCONTROL=ignoreboth` — where the leading space already kept the
///     line out of history — it can never delete the user's own command;
///   - the erase runs BEFORE the answer is emitted and before the function
///     returns, so the shell repaints its prompt over a clean seam. An empty
///     row (the mirror declined) erases nothing and the line honestly stays
///     visible — the daemon then stands the lane down for that terminal
///     rather than ever risk a second artifact;
///   - NOTHING read here is ever executed. The erase is a row NUMBER the
///     shell checks is all digits and formats itself, and the request path
///     only ever reaches `ls` as a quoted argument. Each payload line is
///     tagged (`COMP_Q_TAG`, `COMP_E_TAG`), and the reader stops at the first
///     line that is not ours: if anything else ever reaches these `read`s
///     first — a line the user submitted that slipped past the daemon's
///     flush — it is handed back to the user's history (Up recalls it) and
///     nothing is listed, erased or run. The tags are ` #`-led, so a payload
///     line that ever lands at a live prompt instead is an inert comment —
///     in bash, the only shell this lane is ever armed for (zsh has no
///     interactive comments by default; see `NESTED_READER`).
///     Before this, the second line went through `eval`: a desync ran the
///     request path as a command and left the real erase line to run at the
///     prompt.
const COMP_QUERY_FN: &str = r#"__tc_cq() {
  __tc_rc=$?
  __tc_at_prompt=0
  local q e h n
  stty -echo 2>/dev/null
  IFS= read -r q
  case $q in ' #tcq:'*) IFS= read -r e ;; esac
  stty echo 2>/dev/null
  h=$(HISTTIMEFORMAT= builtin history 1 2>/dev/null)
  case $h in *__tc_cq*) h=${h#"${h%%[! ]*}"}; n=${h%%[!0-9]*}; [ -n "$n" ] && builtin history -d "$n" 2>/dev/null ;; esac
  case ${e-} in
    ' #tce:'*) ;;
    *) [ -n "$q" ] && builtin history -s -- "$q" 2>/dev/null; return $__tc_rc ;;
  esac
  e=${e#' #tce:'}
  case $e in ''|*[!0-9]*) ;; *) printf '\033[%s;1H\033[J' "$e" ;; esac
  __tc_comp "$(printf %s "${q#' #tcq:'}" | command -p base64 -d 2>/dev/null)"
  return $__tc_rc
}
"#;

/// The tags that lead each `__tc_cq` payload line. See `COMP_QUERY_FN`: the
/// reader acts only on lines that carry them, and the leading ` #` makes a
/// stray one an inert comment at a bash prompt (the lane is bash-only).
pub const COMP_Q_TAG: &str = " #tcq:";
pub const COMP_E_TAG: &str = " #tce:";

/// Hard byte cap on ONE `comp` listing, as the shell measures it.
///
/// It bounds the whole channel: hex-encoding doubles it, and
/// `7717;<16-hex token>;comp;<hex>` plus the `{"d":…,"t":…,"l":"…"}` envelope
/// must still fit `blocks::BODY_CAP` (16 KiB) or the scanner would drop the
/// body — pinned by `comp_payload_fits_the_osc_body_cap`. 6000 bytes of
/// `ls -p` output is ~400 names at a realistic average length, well past the
/// point where an inline cycle is useful.
pub const COMP_MAX_BYTES: usize = 6000;

/// remote-completion: the typed trigger line. Eight bytes — it cannot wrap at
/// any terminal width, so its echo is always exactly one row and the
/// mirror's erase gate has the easiest possible match to make.
pub const COMP_READER: &str = " __tc_cq";

/// The two INVISIBLE payload lines `__tc_cq` reads, in order, each tagged:
/// base64 of the requested directory (resolved by the shell against its own
/// `$PWD`/`$HOME`), and the 1-based screen row to erase from (empty when the
/// mirror declined — nothing is erased). Data only: the reader never
/// executes either line.
pub fn comp_query_payload(dir: &str, erase_row: Option<usize>) -> [String; 2] {
    [
        format!("{COMP_Q_TAG}{}", base64_encode(dir.as_bytes())),
        format!(
            "{COMP_E_TAG}{}",
            erase_row.map(|r| r.to_string()).unwrap_or_default()
        ),
    ]
}

/// Which shells the on-demand query lane may be armed for: bash ONLY, and
/// only on the shell's OWN `init` report of what it is — never a guess.
///
/// zsh is deliberately excluded. Everything the lane needs exists there
/// (`__tc_comp` is in `ZSH_HOOKS` too, so zsh prefetches exactly like bash),
/// except a way to keep the typed line out of history: zsh ships
/// `histignorespace` OFF, it has no `history -d`, and turning the option on
/// would silently change how the USER's own space-prefixed commands are
/// recorded — shell tampering by any honest reading. So a zsh shell gets the
/// prefetch lane and nothing is typed into it, ever.
pub fn comp_query_supported(shell: &str) -> bool {
    shell == "bash"
}

const BASH_HOOKS: &str = r#"__TC_TOK='{TOKEN}'; export -n __TC_TOK 2>/dev/null; __TC_N=0; __tc_at_prompt=0; __TC_CD=
__tc_emit() {
  local hex; hex=$(printf %s "$2" | command -p od -v -An -tx1 | command -p tr -d ' \n')
  printf '\033]7717;%s;%s;%s\007' "$__TC_TOK" "$1" "$hex"
}
__tc_json_str() {
  local s=${1//\\/\\\\}; s=${s//\"/\\\"}
  s=${s//$'\n'/\\n}; s=${s//$'\r'/\\r}; s=${s//$'\t'/\\t}
  printf %s "$s"
}
__tc_pre() {
  local e=$?
  [ "$__tc_at_prompt" = 1 ] && [ "$__tc_wit" = 1 ] && __tc_exec $'\001'
  __tc_at_prompt=0
  command -p sleep 0.015
  __TC_N=$((__TC_N+1))
  __tc_emit pre "{\"e\":$e,\"n\":$__TC_N,\"d\":\"$(__tc_json_str "$PWD")\"}"
  printf '\033]9;9;%s\007' "$PWD"
{COMP_PREFETCH}{HIST_PRE}  return $e
}
{COMP_FN}{HIST_FN}{COMP_QUERY_FN}
__tc_hist() {
  local h; h=$(HISTTIMEFORMAT= builtin history 1 2>/dev/null); h=${h#"${h%%[! ]*}"}
  __tc_hk=${h%%[!0-9]*}; h=${h#"$__tc_hk"}; h=${h#?}; __tc_hc=${h# }
}
__tc_arm() {
  case ${PS1-} in
    '\[\033]133;A\007\]'*) ;;
    *) PS1="\[\033]133;A\007\]${PS1-}\[\033]133;B\007\]" ;;
  esac
  if [[ -o history ]] && [[ ${HISTSIZE:-500} =~ ^-?[0-9]+$ ]] && (( ${HISTSIZE:-500} != 0 )); then
    __tc_wit=1; __tc_hist; __tc_hn=$__tc_hk
  else
    __tc_wit=0
  fi
  __tc_at_prompt=1
}
__tc_exec() {
  __tc_hist; local c=$__tc_hc
  if [ "$__tc_wit" = 1 ] && [ "$__tc_hk" = "$__tc_hn" ]; then
    case $c in "$1"*) ;; *) [ "${2-}" ] && [ -z "${READLINE_LINE+x}" ] && case ${PROMPT_COMMAND[*]-} in __tc_pre*__tc_arm|'${__TC_TOK:+__tc_pre}'*'${__TC_TOK:+__tc_arm}') c=$1 ;; *) false ;; esac || return ;; esac
  fi
  __tc_at_prompt=0
  [ -n "$c" ] || c=$1
  __tc_emit exec "{\"c\":\"$(__tc_json_str "${c:0:2000}")\"}"
}
__tc_debug() {
  case ${FUNCNAME[1]-}:$BASH_COMMAND in __tc_*|:__tc_*|:'${__TC_TOK:+__tc_'*) ;; *)
    (( ! BASH_SUBSHELL )) && [ -z "${COMP_LINE-}" ] && [ "$__tc_at_prompt" = 1 ] && __tc_exec "$BASH_COMMAND" 1 ;;
  esac
  return 0
}
if (( BASH_VERSINFO[0]*100+BASH_VERSINFO[1] >= 501 )) && [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == 'declare -a'* ]]; then
  PROMPT_COMMAND=(__tc_pre "${PROMPT_COMMAND[@]}" __tc_arm)
else
  case ${PROMPT_COMMAND-} in *'${__TC_TOK:+__tc_pre}'*) ;; *)
    PROMPT_COMMAND='${__TC_TOK:+__tc_pre}'${PROMPT_COMMAND:+$'\n'$PROMPT_COMMAND}$'\n''${__TC_TOK:+__tc_arm}' ;;
  esac
fi
__tc_t() { trap -- "${3:+$3
}__tc_debug" DEBUG; }; eval "__tc_t $(trap -p DEBUG)"; unset -f __tc_t
__tc_emit init "{\"v\":1,\"pid\":$$,\"shell\":\"bash\",\"home\":\"$(__tc_json_str "${HOME-}")\",\"user\":\"$(__tc_json_str "${USER-}")\"}"
"#;

/// r2-04 (remote history): the shell's OWN history tail, reported ONCE per
/// hook install on the hook channel, so the composer's Up arrow inside an
/// ssh / `sudo su` / WSL shell offers what that shell's Up arrow would.
///
/// READ-ONLY, and nothing is typed: it is called from the prompt hook
/// (`HIST_PRE`), exactly like the completion prefetch — no echo, no erase,
/// no history entry, no file written or read by Pulse. The shell's own
/// history builtin answers (bash `history`, zsh `fc -l`), so whatever the
/// user's shell keeps out of its history (`ignorespace`, `HISTIGNORE`,
/// `HISTSIZE=0`, `history -c`) stays out here too.
///
/// Every piece is load-bearing:
///   - it runs at the FIRST prompt after the hook body installs
///     (`__TC_N` = 1), never inside the rcfile: bash loads `$HISTFILE` only
///     AFTER its startup files ran, so a history read in the rcfile is empty
///     in every Pulse ssh/WSL spawn. A nested (injected) shell reports at the
///     prompt right after its injection, the reader line already scrubbed;
///   - `HISTTIMEFORMAT=` (a prefix assignment, never exported or kept)
///     keeps timestamps out of the listing; the numbers stay — the daemon
///     uses them to tell an entry from a multi-line entry's continuation;
///   - `tail -c` keeps the NEWEST bytes. One byte past the cap is read so a
///     cut is detected exactly (`wc -c` counts bytes); a cut listing drops
///     its first, partial line here (so it never starts mid-character).
///     `HIST_MAX_BYTES` keeps the hex-encoded OSC body under
///     `blocks::BODY_CAP` with room for JSON escapes;
///   - the user is `id -un` (an `su` keeps `$USER` from before it; `$USER`
///     is only the fallback), and the host is the shell's own `$HOSTNAME` /
///     `$HOST`: together the "world" the history belongs to;
///   - `command -p` on every utility, like the rest of the hooks; the
///     listing lines mirror `COMP_FN`'s own (the same `wc -c` cut test) —
///     the bash body also rides the typed promotion's gzip-packed rc, whose
///     tty line budget (`r11_a_tests`) the repetition keeps intact;
///   - every expansion has a default (`${USER-}`, `${HOSTNAME-}`): `set -u`
///     safe, like the rest of the hooks.
const HIST_FN: &str = r#"__tc_hrep() {
  local l n
  l=$({HCMD} 2>/dev/null | command -p tail -c {HBYTES1} 2>/dev/null; echo x)
  l=${l%x}
  n=$(printf %s "$l" | command -p wc -c 2>/dev/null)
  [ "$((n+0))" -gt {HBYTES} ] && l=${l#*$'\n'}
  __tc_emit hist "{\"s\":\"{HSH}\",\"u\":\"$(__tc_json_str "$(command -p id -un 2>/dev/null || printf %s "${USER-}")")\",\"h\":\"$(__tc_json_str "${{HHOST}-}")\",\"l\":\"$(__tc_json_str "$l")\"}"
}
"#;

/// r2-04: the one-shot call, spliced into both prompt hooks after the
/// completion prefetch (`__TC_N` was just incremented: 1 = the first prompt
/// since this hook body installed).
const HIST_PRE: &str = "  if [ \"$__TC_N\" = 1 ]; then __tc_hrep; fi\n";

/// r2-04: the byte cap on one `hist` listing (see `HIST_FN`). Hex doubles
/// the JSON, and the JSON escapes `\n` (one per entry), `"` and `\`: 5000
/// raw bytes leave ~3000 bytes of escapes under `blocks::BODY_CAP` — pinned
/// by `hist_payload_fits_the_osc_body_cap`.
pub const HIST_MAX_BYTES: usize = 5000;

/// r2-04: how many entries the shell is asked for before the byte cap cuts
/// (the newest win).
pub const HIST_COUNT: usize = 1000;

fn hist_fn(shell: &str) -> String {
    let (cmd, host) = if shell == "zsh" {
        (format!("fc -l -{HIST_COUNT}"), "HOST")
    } else {
        (format!("HISTTIMEFORMAT= builtin history {HIST_COUNT}"), "HOSTNAME")
    };
    HIST_FN
        .replace("{HCMD}", &cmd)
        .replace("{HBYTES1}", &(HIST_MAX_BYTES + 1).to_string())
        .replace("{HBYTES}", &HIST_MAX_BYTES.to_string())
        .replace("{HSH}", shell)
        .replace("{HHOST}", host)
}

/// Resolve the remote-completion placeholders in a hook body. `query` adds
/// the on-demand reader (`COMP_QUERY_FN`) — bash only; zsh gets the lister
/// and the prefetch and is never typed into (`comp_query_supported`).
/// r2-04: the remote-history pieces (`HIST_FN`, `HIST_PRE`) are resolved
/// here too, for the shell the body is written in.
fn splice_comp(body: &str, query: bool) -> String {
    let shell = if query { "bash" } else { "zsh" };
    body.replace("{HIST_PRE}", HIST_PRE)
        .replace("{HIST_FN}", &hist_fn(shell))
        .replace("{COMP_PREFETCH}", COMP_PREFETCH)
        .replace(
            "{COMP_FN}",
            &COMP_FN
                .replace("{CBYTES1}", &(COMP_MAX_BYTES + 1).to_string())
                .replace("{CBYTES}", &COMP_MAX_BYTES.to_string()),
        )
        .replace("{COMP_QUERY_FN}", if query { COMP_QUERY_FN } else { "" })
}

/// The bash hook body as SHIPPED — `BASH_HOOKS` with the remote-completion
/// pieces spliced in. `{TOKEN}` is deliberately left for the caller (the
/// login rcfile and the nested injection each substitute their own).
pub(crate) fn bash_hooks_body() -> String {
    splice_comp(BASH_HOOKS, true)
}

/// The zsh hook body as SHIPPED (nested injection only — Pulse's own spawns
/// exec bash).
pub(crate) fn zsh_hooks_body() -> String {
    splice_comp(ZSH_HOOKS, false)
}

/// The login rcfile template, composed from the prelude + the shared hook
/// body. Byte-identical to the pre-split constant (goldens pin it).
fn bash_template() -> String {
    format!("{BASH_PRELUDE}{}{{RESTORE_TRAILING}}", bash_hooks_body())
}


/// The cmd.exe hook delivery (P6b §3.3.1): a `PROMPT` environment variable
/// value, macro-expanded by cmd at EVERY prompt render — the only per-prompt
/// code execution cmd has (no readline wrapper exists; doskey can't wrap
/// arbitrary commands; AutoRun is machine-global and therefore forbidden,
/// DO-NOT #1). `$E` = ESC, `$E\` = ST, `$P` = the live path (render-time
/// macro). Stream order per prompt: 9;9 cwd → token-bearing `pre` → 133;A →
/// prompt text → 133;B — byte-order-compatible with what the BlockScanner,
/// prompt latch, and composer already consume from pwsh/bash.
///
/// Hard limits, stated honestly (D7): PROMPT macros cannot hex-encode `$P`
/// and cannot expand `%ERRORLEVEL%` at render time (env vars in the PROMPT
/// string expand ONCE, when set), so the pre payload is a CONSTANT
/// `{"e":null,"n":0}` — the token proves liveness and closes blocks; cwd
/// rides the adjacent tokenless 9;9 (substituted daemon-side from
/// Session.osc_cwd); exit codes are permanently unavailable and no exec hook
/// exists (block records come from the SubmitCommand ledger, §5.2).
/// `user_prompt` — a pre-existing customized PROMPT — is wrapped, not
/// replaced (same courtesy as the pwsh prompt wrapper); default `$P$G`.
///
/// r2-08: a `PROMPT` that is ALREADY Pulse's (the daemon started from inside
/// a Pulse cmd tab inherits that tab's environment) is unwrapped to the
/// user's own prompt first. Wrapped again, every prompt carried a second,
/// dead-token `pre` (logged as a spoof each time) and doubled 133;A/B marks.
pub fn cmd_prompt_value(token: &str, user_prompt: Option<&str>) -> String {
    let base = user_prompt
        .map(str::trim)
        .map(unwrap_pulse_prompt)
        .filter(|p| !p.is_empty())
        .unwrap_or("$P$G");
    // hex of the constant pre payload {"e":null,"n":0}
    let hex = crate::strip::hex_lower(br#"{"e":null,"n":0}"#);
    format!("$E]9;9;$P$E\\$E]7717;{token};pre;{hex}$E\\$E]133;A$E\\{base}$E]133;B$E\\")
}

/// The user's own prompt inside a `PROMPT` value Pulse generated (see
/// `cmd_prompt_value`) — what sits between its 133;A and its LAST 133;B —
/// or the value itself when it is not one of Pulse's.
fn unwrap_pulse_prompt(p: &str) -> &str {
    const A: &str = "$E]133;A$E\\";
    const B: &str = "$E]133;B$E\\";
    if !p.contains("$E]7717;") {
        return p;
    }
    match (p.find(A), p.rfind(B)) {
        (Some(a), Some(b)) if a + A.len() <= b => unwrap_pulse_prompt(&p[a + A.len()..b]),
        _ => "",
    }
}

pub(crate) fn bootstrap_dir() -> PathBuf {
    data_dir().join("bootstrap")
}

/// Deterministic per-terminal script path — referable before the file is
/// (re)generated for a spawn.
pub fn script_path(id: Uuid) -> PathBuf {
    bootstrap_dir().join(format!("{id}.ps1"))
}

/// The bash rcfile for WSL spawns (P6a): sibling of the ps1, per-family
/// extension.
pub fn script_path_bash(id: Uuid) -> PathBuf {
    bootstrap_dir().join(format!("{id}.bashrc"))
}

/// The cmd PROMPT-value file (P6b): sibling of the ps1, per-family
/// extension. Holds the generated `PROMPT` env VALUE (one line, no trailing
/// newline) — spawn() reads it and injects it via CommandBuilder.env; a
/// missing/unreadable file degrades the spawn to hookless (no PROMPT env,
/// plain working cmd). Same rotate-per-spawn / user-private-ACL /
/// delete-with-terminal lifecycle as the ps1.
pub fn script_path_cmd(id: Uuid) -> PathBuf {
    bootstrap_dir().join(format!("{id}.cmdprompt"))
}

/// Drive-letter translation of a Windows path into WSL's automount
/// namespace. Lives in `state.rs` since v0.1.1 (the shared `display_cwd`
/// rule needs it and state.rs also compiles into pulse-ctl); re-exported
/// here so every daemon-side call site keeps its historical path.
pub use crate::state::wsl_mnt_path;

/// POSIX single-quote a string for embedding in the bash rcfile:
/// `'` → `'\''`, everything else literal.
pub fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Escape a string into a JSON string literal body (quotes NOT included).
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Restore trailing for a WSL rcfile when a confidently-tracked inner CLI must
/// resume (P6a §7.4): cd into the POSIX cwd, then announce the resume through
/// a REAL exec hook before running it. The manual `__tc_emit exec` is what
/// gives the resumed CLI a block — no prompt has rendered yet, so the DEBUG
/// trap is unarmed — which is also what lets the daemon's hook-based tracker
/// clear `inner_cli` when that block closes (the CLI exited back to a
/// prompt). On exit the user lands at a hooked prompt (pwsh -NoExit parity).
/// Returns None only when the resume command itself can't be single-quoted
/// (never true for registry adapters) — the caller then degrades to a plain
/// cd-only trailing.
///
/// SECURITY (r3-S1): `resume` is a COMMAND and is spliced UNQUOTED — the
/// `'`-refusal below protects only the exec-hook JSON quoting, it is NOT the
/// injection defense. That defense is `tracker::safe_resume_token`, which
/// charset-validates the only attacker-influenced part (the token) at
/// capture and again in `restore_trailing`; the rest of `resume` is a
/// template constant. Do not weaken either side.
pub fn bash_restore_trailing(posix_cwd: &str, resume: &str) -> Option<String> {
    if resume.contains('\'') {
        return None;
    }
    let cd = sh_single_quote(posix_cwd);
    let json = format!("{{\"c\":\"{}\"}}", json_escape(resume));
    Some(format!(
        "cd {cd} && {{ __tc_emit exec '{json}'; {resume}; }}"
    ))
}

/// Restore trailing for the ssh one-shot rc (P6c §3.4.1/§7.4): unlike the
/// WSL form, the cd is best-effort (`2>/dev/null`, then proceed) — the remote
/// dir may have vanished between sessions and a restore must still land at a
/// working hooked prompt, with cd's failure honest in the $PWD the hooks then
/// report. The optional resume command is announced through a REAL exec hook
/// exactly like `bash_restore_trailing` (block + inner-CLI clear-on-close).
pub fn ssh_cd_trailing(posix_cwd: &str) -> String {
    format!("cd {} 2>/dev/null", sh_single_quote(posix_cwd))
}

/// cd + resume for a confidently-tracked inner CLI inside ssh. None when the
/// resume command can't be single-quoted (never true for registry adapters).
/// SECURITY: see `bash_restore_trailing` — the injection defense for the
/// unquoted `resume` is `tracker::safe_resume_token`, not the `'`-refusal.
pub fn ssh_restore_trailing(posix_cwd: &str, resume: &str) -> Option<String> {
    if resume.contains('\'') {
        return None;
    }
    let json = format!("{{\"c\":\"{}\"}}", json_escape(resume));
    Some(format!(
        "{}; {{ __tc_emit exec '{json}'; {resume}; }}",
        ssh_cd_trailing(posix_cwd)
    ))
}

/// The remote rc's self-delete (P6c §3.4.1): the bootstrap body exports
/// `TC_RC=<mktemp path>` before exec'ing bash, and the rc removes that file
/// the moment its hooks are installed — the token rests on the remote /tmp
/// only for the bootstrap window (inv. 8). `TC_RC` itself stays exported (a
/// stale path to a deleted file): harmless, and it lets the probe assert the
/// self-delete end-to-end (`[ -e "$TC_RC" ]` is false in a healthy session).
/// Placed BEFORE the restore trailing: a resumed CLI (claude) runs
/// synchronously inside the rc and would otherwise hold the token on disk for
/// the CLI's whole lifetime.
const SSH_SELF_DELETE: &str = "[ -n \"$TC_RC\" ] && rm -f -- \"$TC_RC\"\n";

/// pam_motd emulation for the ssh delivery (P6c + banner-visibility fix):
/// sshd skips the whole post-auth banner chain (`check_quietlogin` returns
/// early) when a remote command rides the session, so the rc prints what
/// pam_motd would have — /run/motd.dynamic (update-motd's cache) then
/// /etc/motd — before the login chain runs, all inside the same
/// `~/.hushlogin` gate sshd itself applies.
///
/// v0.1.1 hardening (field: Ubuntu 22.04 showed NO motd in the Pulse lane):
///   - an inherited `MOTD_SHOWN=pam` is UNSET first — pam 1.4.0's pam_motd
///     (Ubuntu 20.04/22.04, Debian ≥ bullseye) exports it from the PAM
///     session even though sshd DISCARDED the display for a remote-command
///     session; in this lane a remote command ALWAYS rode the session, so an
///     inherited `pam` value is always a discarded display, never a real
///     one. Any OTHER inherited value (e.g. a distro's own `update-motd`)
///     is still honored — only `pam` is known-unreliable here.
///   - a faithful `Last login: <ctime> from <host>` line is appended from
///     wtmp (`last -2 -F`, entry 2 = the PREVIOUS login; entry 1 is this
///     session, already recorded by sshd before the rc runs). The awk `%2s`
///     keeps ctime's day padding ("Jul  7"); `NR==2 && NF>=9` keeps
///     rotated/absent wtmp silent; the `$4 ~ /^(Mon|…|Sun)$/` day-of-week
///     guard (M4) keeps an EMPTY-HOST previous entry (local console/tty
///     logins leave `last`'s host column blank, shifting every field left)
///     silent instead of printing a garbled `… - from Tue`. Printed AFTER
///     the motd — real sshd order.
///   - exports MOTD_SHOWN=tc only when something was actually printed so a
///     distro profile.d motd script (Ubuntu WSL-style) still prints on hosts
///     where the caches don't exist.
///
/// Rides INSIDE the base64-delivered rc, so the outer-shell charset contract
/// does not apply to it (single quotes in the awk program are fine).
const SSH_MOTD_PRELUDE: &str = "if [ ! -f ~/.hushlogin ]; then\n  [ \"$MOTD_SHOWN\" = pam ] && unset MOTD_SHOWN\n  if [ -z \"$MOTD_SHOWN\" ] && { [ -s /run/motd.dynamic ] || [ -s /etc/motd ]; }; then\n    cat /run/motd.dynamic /etc/motd 2>/dev/null\n    export MOTD_SHOWN=tc\n  fi\n  last -2 -F -- \"$USER\" 2>/dev/null | awk 'NR==2 && NF>=9 && $4 ~ /^(Mon|Tue|Wed|Thu|Fri|Sat|Sun)$/ {\n    printf \"Last login: %s %s %2s %s %s\", $4,$5,$6,$7,$8\n    if ($3 != \"\" && $3 != \"-\") printf \" from %s\", $3\n    print \"\" }'\nfi\n";

/// v0.1.2 WSL welcome banner: which motd prelude a WSL rcfile gets.
///
/// Field context: Ubuntu's `/etc/profile.d/update-motd.sh` prints the motd
/// once a day, gated on the `~/.motd_shown` stamp, and Pulse's boot
/// auto-restore replays the login chain — so whichever restored shell ran
/// first each morning silently CONSUMED the daily banner, and a terminal the
/// user actually created was almost always born to a black screen (banner
/// gone + prompt row covered by the composer). Product decision: fresh
/// terminals print the motd EVERY time (default ON, Settings → Terminal),
/// via a pam_motd-style emulation that never touches the distro's stamp;
/// restores never show NOR consume it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WslMotd {
    /// Fresh create with the welcome banner ON: print the distro motd
    /// (update-motd / run-parts / cached files — exactly what the stock
    /// once-a-day path shows), honoring `~/.hushlogin` and any inherited
    /// `MOTD_SHOWN`, then export `MOTD_SHOWN` so the distro's own profile.d
    /// script neither double-prints nor touches `~/.motd_shown`.
    Banner,
    /// Fresh create with the banner OFF: stock distro behavior, unmodified
    /// (the distro's own once-a-day logic runs — and, with restores no
    /// longer consuming the stamp, its "first tab of the day" semantics
    /// actually work under Pulse).
    Stock,
    /// Restore/relaunch: pre-set `MOTD_SHOWN` before `/etc/profile` runs so
    /// update-motd.sh skips WITHOUT touching the once-a-day stamp — a boot
    /// restore must never eat the banner a fresh terminal would show.
    Restore,
}

/// The `Banner` prelude. Order of preference mirrors what Ubuntu's own
/// update-motd.sh runs: `update-motd --show-only` (regenerates + prints,
/// works unprivileged — verified on Ubuntu 24.04 WSL), then a raw
/// `run-parts /etc/update-motd.d`, then the pam_motd cache files. Exports
/// `MOTD_SHOWN=pulse` ONLY when a source existed, so distros with none keep
/// their stock profile.d behavior. NEVER touches `~/.motd_shown`.
const WSL_MOTD_PRELUDE: &str = "if [ ! -f ~/.hushlogin ] && [ -z \"$MOTD_SHOWN\" ]; then\n  if command -v update-motd >/dev/null 2>&1; then\n    update-motd --show-only 2>/dev/null\n    export MOTD_SHOWN=pulse\n  elif [ -d /etc/update-motd.d ] && command -v run-parts >/dev/null 2>&1; then\n    run-parts /etc/update-motd.d 2>/dev/null\n    export MOTD_SHOWN=pulse\n  elif [ -s /run/motd.dynamic ] || [ -s /etc/motd ]; then\n    cat /run/motd.dynamic /etc/motd 2>/dev/null\n    export MOTD_SHOWN=pulse\n  fi\nfi\n";

/// The `Restore` prelude: suppress-without-consuming. Only fills in when
/// nothing else set it — an inherited real value keeps its meaning.
const WSL_RESTORE_PRELUDE: &str = "export MOTD_SHOWN=\"${MOTD_SHOWN:-pulse-restore}\"\n";

impl WslMotd {
    fn prelude(self) -> &'static str {
        match self {
            WslMotd::Banner => WSL_MOTD_PRELUDE,
            WslMotd::Stock => "",
            WslMotd::Restore => WSL_RESTORE_PRELUDE,
        }
    }
}

/// (Re)write the bash rcfile for an ssh spawn: the SAME template as WSL (one
/// template, two deliveries — `[ -f ~/.bashrc ]` sources the REMOTE user's
/// bashrc by construction) plus the /tmp self-delete, and the cd trailing is
/// the caller's best-effort ssh form. spawn() reads these bytes back and
/// base64-embeds them into the remote command (`ssh_remote_command`).
pub fn write_bashrc_remote(id: Uuid, token: &str, trailing: Option<&str>) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(bootstrap_dir())?;
    let path = script_path_bash(id);
    let tail = format!("{SSH_SELF_DELETE}{}", trailing.unwrap_or(""));
    let body = bash_template()
        .replace("{MOTD_PRELUDE}", SSH_MOTD_PRELUDE)
        .replace("{TOKEN}", token)
        .replace("{RESTORE_TRAILING}", &tail);
    std::fs::write(&path, body)?;
    Ok(path)
}

/// Standard base64 (RFC 4648, with padding). Hand-rolled: the only consumer
/// is the ssh bootstrap and the alphabet choice is load-bearing (every char
/// must be shell-inert inside single quotes for POSIX sh, fish, AND csh —
/// A–Z a–z 0–9 + / = all are). Round-trip pinned in tests; the probe decodes
/// through the real coreutils `base64 -d`.
pub fn base64_encode(data: &[u8]) -> String {
    const AL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(AL[(n >> 18) as usize & 63] as char);
        out.push(AL[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { AL[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { AL[n as usize & 63] as char } else { '=' });
    }
    out
}

/// The POSIX body the remote `sh -c '<body>'` runs (P6c §3.4.1, D9): mktemp +
/// base64-decode the rc + exec `bash --rcfile` — with every failure degrading
/// to a WORKING shell, never a broken login:
///   - decode failed / empty (`! [ -s "$f" ]`, e.g. no base64 binary) but
///     bash exists ⇒ plain `bash -i` (hookless, user's ~/.bashrc loads
///     normally via bash's own rc path);
///   - no bash at all ⇒ `sh -i` (hookless);
///   - success ⇒ `TC_RC` exported for the rc's self-delete, then
///     `exec bash --rcfile` (rcfile sources ~/.bashrc first, template line 1).
///
/// MUST stay free of single quotes, backslashes, and `!` — the outer command
/// is single-quoted once and parsed by an UNKNOWN remote login shell (POSIX
/// sh quoting; fish treats only \' and \\ specially; csh expands `!` even
/// inside single quotes). The golden test pins these properties.
pub fn ssh_bootstrap_body(rc: &[u8]) -> String {
    let b64 = base64_encode(rc);
    format!(
        "f=$(mktemp); printf %s {b64} | base64 -d > \"$f\" 2>/dev/null; \
         if command -v bash >/dev/null 2>&1; then \
         if [ -s \"$f\" ]; then export TC_RC=\"$f\"; exec bash --rcfile \"$f\" -i; fi; \
         rm -f -- \"$f\"; exec bash -i; fi; \
         rm -f -- \"$f\"; exec sh -i"
    )
}

/// remote-persistence: what the held variant of the bootstrap needs to know.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldSpawn {
    /// The Pulse terminal id — the remote session id.
    pub id: Uuid,
    /// This connection's holder token (stamped on the holder's verbs).
    pub htok: String,
    /// `<inst>:<mark>` of the last durable holder mark, if any.
    pub since: Option<String>,
    /// Content addresses (sha256[..12]) of holder binaries that may be on
    /// the host, preferred first: the current build, then the build the
    /// live holder itself runs (a Pulse update must still REATTACH to the
    /// session an older holder is keeping).
    pub hashes: Vec<String>,
    /// Idle-at-a-bare-prompt reap policy in days (0 = never).
    pub reap_days: u32,
}

/// The trust check every exec (and every install) of a holder binary passes
/// first, in the SAME shell command as the exec, in plain POSIX sh with none
/// of ' ! \ (the remote-body charset). No other account may be able to
/// rename or replace any path component between the check and the exec:
/// - `__ppt P`: P is ours, not a symlink, and not group/other-writable (the
///   holder's own tree: ~/.pulse, ~/.pulse/rt, the build dir, the binary);
/// - `__pdok D`: D is owned by root or by us, and not group/other-writable
///   unless sticky (where only an entry's owner may rename it);
/// - `__panc D`: `__pdok` holds for D and every ancestor up to `/`;
/// - `__phome`: resolves `$HOME` (absolute only) ONCE to its physical path
///   `__PH` and requires `__panc` of it. Every path used afterwards — each
///   check, the install, the exec — is built on `__PH`, never on `$HOME`:
///   a symlink anywhere in the logical home (an intermediate component, a
///   symlinked home in a sticky or writable dir) can be re-pointed by its
///   owner at any time, but nothing after the resolution goes through it.
///   SH_TRUST runs it once on definition (`__PH` empty = untrusted);
/// - `__phok BIN` = BIN lies under `__PH` and the holder tree there passes
///   `__ppt`. A group-writable home without the sticky bit is refused like a
///   world-writable one.
pub const SH_TRUST: &str = "__ppt() { [ -L \"$1\" ] && return 1; [ -n \"$(find \"$1\" -prune -user \"$(id -u)\" 2>/dev/null)\" ] || return 1; \
[ -n \"$(find \"$1\" -prune -perm -020 2>/dev/null)$(find \"$1\" -prune -perm -002 2>/dev/null)\" ] && return 1; return 0; }; \
__pdok() { [ -n \"$(find \"$1\" -prune -user 0 2>/dev/null)$(find \"$1\" -prune -user \"$(id -u)\" 2>/dev/null)\" ] || return 1; \
[ -n \"$(find \"$1\" -prune -perm -1000 2>/dev/null)\" ] && return 0; \
[ -n \"$(find \"$1\" -prune -perm -020 2>/dev/null)$(find \"$1\" -prune -perm -002 2>/dev/null)\" ] && return 1; return 0; }; \
__panc() { __pa_=\"$1\"; while :; do __pdok \"$__pa_\" || return 1; [ \"$__pa_\" = / ] && return 0; \
__pa_=\"${__pa_%/*}\"; [ -n \"$__pa_\" ] || __pa_=/; done; }; \
__phome() { __PH=; case \"$HOME\" in /*) ;; *) return 1;; esac; __ph_=$(cd \"$HOME/\" 2>/dev/null && pwd -P) || return 1; \
case \"$__ph_\" in /*) ;; *) return 1;; esac; __panc \"$__ph_\" || return 1; __PH=\"$__ph_\"; export PULSE_HOME=\"$__PH\"; }; \
__phok() { [ -n \"$__PH\" ] || return 1; case \"$1\" in \"$__PH\"/*) ;; *) return 1;; esac; \
__ppt \"$__PH/.pulse\" && __ppt \"$__PH/.pulse/rt\" && __ppt \"${1%/*}\" && __ppt \"$1\"; }; __phome; ";

/// The holder runs at all (noexec home, wrong arch, a corrupt file): proven
/// by a harmless run right before the `exec`, in the same command — a
/// failed `exec` would end the login `sh` instead of falling through to
/// the plain shell (no POSIX sh survives a failed exec).
fn runs_check(h: &str) -> String {
    format!("\"{h}\" version >/dev/null 2>&1")
}

/// sha256 of file `$1` with whatever the host has (coreutils, perl's
/// shasum, openssl), first field only; empty when none exists.
/// M5: what a script typed into the user's own INTERACTIVE shell leaves
/// behind: nothing — its trust helpers and their variables go at its end.
pub const SH_TRUST_END: &str = "unset -f __ppt __pdok __panc __phome __phok 2>/dev/null; unset __PH __ph_ __pa_ PULSE_HOME";

pub const SH_SHA256: &str = "__psha() { ( sha256sum \"$1\" || shasum -a 256 \"$1\" || openssl dgst -sha256 -r \"$1\" ) 2>/dev/null | cut -c1-64; }; ";


/// remote-persistence: the held bootstrap body. Same contract and charset as
/// `ssh_bootstrap_body` (no single quotes, backslashes or `!`), with ONE
/// branch in front: when the rc decoded and a holder binary is present,
/// exec the holder's attach client — which reattaches the session if it
/// exists, or creates it running exactly the shell today's body would have
/// run (`bash --rcfile "$f" -i`). Anything missing falls straight through to
/// today's body: a host without the holder behaves exactly as before.
/// (R16: production builds the command through `ssh_remote_command_held_as`;
/// the creating body itself is what the tests read.)
#[cfg(test)]
pub fn ssh_bootstrap_body_held(rc: &[u8], held: &HeldSpawn) -> String {
    ssh_bootstrap_body_held_as(rc, held, HeldMode::Create)
}

/// R16 (A10; the contract for r16-b's Astra 4 item): what a Pulse-lane held
/// launch may do on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldMode {
    /// Reattach the session, or CREATE it when none runs (`--create`):
    /// a first launch, or a creation Pulse authorized separately.
    Create,
    /// ATTACH ONLY — a session id Pulse already knows (its checkpoint is
    /// settled, an instance recorded): the attach line carries no
    /// `--create`, and nothing on the host can start a shell with this
    /// launch's rc — not the attach client (an absent session ends it
    /// `verbs::ATTACH_ABSENT_RC` with an `hnote` {"kind":"absent"} stamped
    /// with this launch's nonce; anything unproven ends it 8), and not the
    /// body's own fallback (no usable holder binary: the rc is removed and
    /// the body exits 8 — never today's plain shell). The pipe lane says
    /// "absent" in its REFUSED frame (`"absent":true`, exit
    /// `ATTACH_ABSENT_RC`) and otherwise falls back to the tty lane as ever.
    AttachOnly,
}

/// R16 (A10): the exit status of an attach-only held body that found no
/// usable holder binary on the host: nothing started, absence unproven (the
/// attach client's own "uncertain" status, `NO_SHELL_RC`).
pub const HELD_ATTACH_ONLY_NO_HOLDER_RC: i32 = 8;

/// `ssh_bootstrap_body_held` in `mode` (see `HeldMode`).
pub fn ssh_bootstrap_body_held_as(rc: &[u8], held: &HeldSpawn, mode: HeldMode) -> String {
    let b64 = base64_encode(rc);
    let safe = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b':' || b == b'-');
    let hashes: Vec<String> = held
        .hashes
        .iter()
        .filter(|h| !h.is_empty() && safe(h))
        .map(|h| format!("\"$__PH/.pulse/rt/{h}/pulse-hold\""))
        .collect();
    let since = held
        .since
        .as_deref()
        .filter(|s| safe(s))
        .map(|s| format!(" --since {s}"))
        .unwrap_or_default();
    let htok = if safe(&held.htok) { held.htok.as_str() } else { "" };
    let runs = runs_check("$h");
    let create = if mode == HeldMode::Create { " --create" } else { "" };
    let held_branch = if hashes.is_empty() || htok.is_empty() {
        String::new()
    } else {
        format!(
            "if [ -s \"$f\" ] && command -v bash >/dev/null 2>&1; then {SH_TRUST}\
             for h in {}; do if [ -x \"$h\" ] && __phok \"$h\" && {runs}; then export TC_RC=\"$f\" PULSE_HTOK={htok}; \
             exec \"$h\" attach --id {}{create} --reap-days {}{since} -- bash --rcfile \"$f\" -i; fi; done; fi; \
             unset PULSE_HTOK PULSE_HOME; ",
            hashes.join(" "),
            held.id,
            held.reap_days
        )
    };
    // R16 (A10): an attach-only launch never falls through to a shell (its
    // rc carries the session's hook token): with no usable holder binary it
    // removes the rc and ends — nothing started, absence unproven.
    let tail = match mode {
        HeldMode::Create => "if command -v bash >/dev/null 2>&1; then \
             if [ -s \"$f\" ]; then export TC_RC=\"$f\"; exec bash --rcfile \"$f\" -i; fi; \
             rm -f -- \"$f\"; exec bash -i; fi; \
             rm -f -- \"$f\"; exec sh -i"
            .to_string(),
        HeldMode::AttachOnly => format!("rm -f -- \"$f\"; exit {HELD_ATTACH_ONLY_NO_HOLDER_RC}"),
    };
    format!(
        "f=$(mktemp); printf %s {b64} | base64 -d > \"$f\" 2>/dev/null; \
         {held_branch}\
         {tail}"
    )
}

/// Phase 5, the pipe lane's remote command (`ssh -T`, no tty): the same
/// rc and holder search as [`ssh_bootstrap_body_held`], with the attach
/// client speaking pipe frames. With no usable holder it prints a line that
/// is not a frame and exits — pulse.exe then falls back to the tty lane
/// (there is no tty here for a plain shell). Empty when nothing is usable.
pub fn ssh_pipe_command_held(rc: &[u8], held: &HeldSpawn) -> String {
    ssh_pipe_command_held_as(rc, held, HeldMode::Create)
}

/// `ssh_pipe_command_held` in `mode` (see `HeldMode`).
pub fn ssh_pipe_command_held_as(rc: &[u8], held: &HeldSpawn, mode: HeldMode) -> String {
    let b64 = base64_encode(rc);
    let safe = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b':' || b == b'-');
    let hashes: Vec<String> = held
        .hashes
        .iter()
        .filter(|h| safe(h))
        .map(|h| format!("\"$__PH/.pulse/rt/{h}/pulse-hold\""))
        .collect();
    let since = held
        .since
        .as_deref()
        .filter(|s| safe(s))
        .map(|s| format!(" --since {s}"))
        .unwrap_or_default();
    if hashes.is_empty() || !safe(&held.htok) {
        return String::new();
    }
    let runs = runs_check("$h");
    let create = if mode == HeldMode::Create { " --create" } else { "" };
    let body = format!(
        "f=$(mktemp); printf %s {b64} | base64 -d > \"$f\" 2>/dev/null; \
         if [ -s \"$f\" ] && command -v bash >/dev/null 2>&1; then {SH_TRUST}\
         for h in {}; do if [ -x \"$h\" ] && __phok \"$h\" && {runs}; then export TC_RC=\"$f\" PULSE_HTOK={}; \
         exec \"$h\" attach --pipe --id {}{create} --reap-days {}{since} -- bash --rcfile \"$f\" -i; fi; done; fi; \
         rm -f -- \"$f\"; echo PULSE-NO-PIPE; exit 5",
        hashes.join(" "),
        held.htok,
        held.id,
        held.reap_days
    );
    debug_assert!(
        !body.contains('\'') && !body.contains('!') && !body.contains('\\'),
        "remote body must survive any login shell's single-quoting"
    );
    format!("sh -c '{body}'")
}

/// `ssh_remote_command` for a held session.
pub fn ssh_remote_command_held(rc: &[u8], held: &HeldSpawn) -> String {
    ssh_remote_command_held_as(rc, held, HeldMode::Create)
}

/// `ssh_remote_command_held` in `mode` (see `HeldMode`).
pub fn ssh_remote_command_held_as(rc: &[u8], held: &HeldSpawn, mode: HeldMode) -> String {
    let body = ssh_bootstrap_body_held_as(rc, held, mode);
    debug_assert!(
        !body.contains('\'') && !body.contains('!') && !body.contains('\\'),
        "remote body must survive any login shell's single-quoting"
    );
    format!("sh -c '{body}'")
}

/// remote-persistence Phase 2 (typed `ssh host` in a pwsh/cmd tab): the
/// PROMOTION, delivered through the nested-injection reader exactly like
/// the hook body (`nested_injection_with`) into the remote login shell
/// Pulse has just hooked. If a holder binary is present it writes a
/// self-deleting rc (the user's ~/.bashrc, then the SAME hook body under the
/// SAME nested token) and execs the holder's attach client — which
/// reattaches the session if it is alive, or starts it running that rc.
/// Without a holder it does nothing: the shell stays exactly as hooked.
/// What a typed promotion must also know: the login user the ssh named
/// (`root` only when the user asked for root — a promotion never turns a
/// shell that BECAME root into a root-run holder), and sessions of this host
/// whose kill could not get through the side lane (a password-only host):
/// they are ended in-band first.
#[derive(Debug, Clone, Default)]
pub struct TypedExtras {
    pub login_root: bool,
    /// R11 (for B1-2, Astra 2): reattach ONLY — the attach line carries no
    /// `--create`, so the client can never start a NEW shell (whose
    /// creation token no checkpoint holds): with no live session it ends
    /// (exit 3), never creates.
    pub attach_only: bool,
}

/// `token`: the login shell's (the guard — only that shell runs this);
/// `created`: the token a NEWLY created held shell is hooked with (N7: its
/// own incarnation — never the login shell's token, whose counter its
/// records would then share).
pub fn typed_promotion_script(token: &str, created: &str, held: &HeldSpawn, extras: &TypedExtras) -> String {
    let safe = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b':' || b == b'-');
    let hashes: Vec<String> = held
        .hashes
        .iter()
        .filter(|h| !h.is_empty() && safe(h))
        .map(|h| format!("\"$__PH/.pulse/rt/{h}/pulse-hold\""))
        .collect();
    let since = held
        .since
        .as_deref()
        .filter(|s| safe(s))
        .map(|s| format!(" --since {s}"))
        .unwrap_or_default();
    let htok = if safe(&held.htok) { held.htok.as_str() } else { "" };
    // K5/M5: the promotion is self-authenticating — EVERYTHING it does
    // (the trust helpers' definitions included, and its final `unset`) runs
    // inside one `if` whose condition is "this shell carries `token`"
    // (`__TC_TOK`, which only Pulse's hooks set, and un-export right after
    // setting it — so `set -a` does not hand it to a child shell; a user's
    // own later `export __TC_TOK` would). In any other shell in front when
    // it lands, nothing runs and nothing is defined; `${__TC_TOK-}` keeps
    // it silent under `set -u`. The temp file is the LAST condition, so a
    // refused promotion never leaves one behind. R10: the history scrub
    // runs inside the guard too (first: the promotion may end in `exec`),
    // and under `set -a` none of its own variables (`__PH`, `__pr`, `__h`…)
    // is exported into the holder's — and so the held shell's —
    // environment: allexport is off for the promotion and restored when it
    // does not exec (Neon 1 R9-6).
    let tok_ok = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric());
    if hashes.is_empty() || htok.is_empty() || !tok_ok(token) || !tok_ok(created) || created == token {
        return String::new();
    }
    // The rc: the user's ~/.bashrc, then the hook body under `created`, then
    // its own removal. R11 (A5, Opus B R10-2): its head — everything up to
    // and including the token line — is plain text; the token-independent
    // rest travels gzip-compressed (base64) and is unpacked on the host
    // (`base64 -d | gzip -dc`, the in-band upload's own tools; gzip checks
    // the stream's CRC and length, so a damaged or partial body fails and
    // the promotion does NOT exec — the shell stays as hooked). R10's plain
    // rc left 105 bytes of a payload line's budget.
    let hooks = bash_hooks_body().replace("{TOKEN}", created);
    let (tok_line, rest) = hooks.split_once('\n').unwrap_or((hooks.as_str(), ""));
    let rc_head = format!("[ -f ~/.bashrc ] && . ~/.bashrc\n{tok_line}\n");
    let packed = gzip_b64(format!("{rest}[ -n \"$TC_RC\" ] && rm -f -- \"$TC_RC\"\n").as_bytes());
    // Never inside a held session already: a holder's shell attaching to
    // its own id would kick its own link (the session would be lost). Never
    // in a shell that BECAME root (sudo -i / su in front of the prompt): the
    // holder runs as the login user only.
    let root_ok = if extras.login_root { "1" } else { "" };
    let create = if extras.attach_only { "" } else { " --create" };
    let runs = runs_check("$__h");
    // R11 (A2, Astra 10): the promotion's own names lose any export
    // attribute they arrived with BEFORE it assigns them (as the reader
    // does): `set +a` alone keeps a name the user exported exported, and
    // the holder — so the held shell — inherited it.
    //
    // R12 (A4, Astra medium): a promotion that does NOT exec the attach
    // client says so, and why (`__pn`, the hex of one of
    // `PROMO_NOT_EXECED`): one `hnote` {"kind":"promo","text":<why>}
    // stamped with this spawn's nonce (`held.htok` — Pulse's `rt.nonce`),
    // so Pulse retires exactly the runtime it installed for it instead of
    // leaving it waiting for an attach that never comes. `undecoded`: the
    // packed rc failed to unpack (gzip's CRC/length check, a missing gzip);
    // `no-holder`: no holder binary passed its checks (or none could be
    // exec'd); `not-run`: inside a held session, a shell that became root,
    // no temp file. A shell without the episode's token prints nothing.
    let [not_run, undecoded, no_holder] = PROMO_NOT_EXECED.map(|w| pulse_hold::hex(w.as_bytes()));
    let note_pre = pulse_hold::hex(format!(r#"{{"kind":"{PROMO_NOTE_KIND}","text":""#).as_bytes());
    let note_end = pulse_hold::hex(br#""}"#);
    format!(
        "if [ \"${{__TC_TOK-}}\" = {token} ]; then {BASH_HIST_SCRUB}unset {PROMO_NAMES}; case $- in *a*)set +a;__pra=1;;*)__pra=;;esac; {SH_TRUST}__pn={not_run}; if [ -z \"${{PULSE_HOLD_ID-}}\" ] && {{ [ \"$(id -u)\" != 0 ] || [ -n \"{root_ok}\" ]; }} && __pr=$(mktemp 2>/dev/null); then\n\
         cat > \"$__pr\" <<'__PULSE_RC_EOF__'\n{rc_head}__PULSE_RC_EOF__\n\
         __pn={undecoded}; printf %s {packed} | base64 -d 2>/dev/null | gzip -dc >> \"$__pr\" 2>/dev/null && __pn={no_holder} && \
         for __h in {}; do if [ -x \"$__h\" ] && __phok \"$__h\" && {runs}; then export TC_RC=\"$__pr\" PULSE_HTOK={htok}; \
         exec \"$__h\" attach --id {}{create} --reap-days {}{since} -- bash --rcfile \"$__pr\" -i; fi; done\n\
         rm -f -- \"$__pr\"\nfi\nprintf '\\033]7717;{htok};hnote;{note_pre}%s{note_end}\\007' \"$__pn\"\n\
         [ -n \"$__pra\" ]&&set -a; unset __pra __pn; unset __pr __h; {SH_TRUST_END}\nfi\n",
        hashes.join(" "),
        held.id,
        held.reap_days
    )
}

/// R12 (A4): why a promotion did not exec the attach client — the `text`
/// of its `{"kind":"promo"}` note, in this order: `not-run`, `undecoded`,
/// `no-holder` (see `typed_promotion_script`). Agreed with B1, which
/// retires the unconfirmed runtime on any of them.
pub const PROMO_NOT_EXECED: [&str; 3] = ["not-run", "undecoded", "no-holder"];

/// R12 (A4): the `kind` of the note a promotion that did not exec prints.
pub const PROMO_NOTE_KIND: &str = "promo";

/// R11 (A2): every scratch name the promotion (and the `SH_TRUST` helpers
/// it defines) assigns — cleared, export attribute and all, first.
const PROMO_NAMES: &str = "__pra __pr __h __PH __ph_ __pa_ __pn";

/// R11 (A5): gzip (best, no name, mtime 0: deterministic) then base64.
fn gzip_b64(data: &[u8]) -> String {
    use std::io::Write as _;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    // (Writing into a Vec cannot fail.)
    let _ = gz.write_all(data);
    base64_encode(&gz.finish().unwrap_or_default())
}

/// Phase 2: the kills of a host's sessions that the side lane could not
/// end (no key auth), carried out by an interactive connection BEFORE its
/// promotion — a payload of its own (the promotion alone already fills the
/// reader's line budget). Each kill is acknowledged under the one-shot
/// `ack` token ("killed <id>" / "absent <id>" — nothing else retires a
/// queued kill), and the payload ends with "done": the cue to promote.
/// Empty when nothing is usable.
pub fn typed_kill_script(hashes: &[String], kills: &[Uuid], ack: &str, login_root: bool) -> String {
    let safe = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b':' || b == b'-');
    let bins: Vec<String> = hashes
        .iter()
        .filter(|h| safe(h))
        .map(|h| format!("\"$__PH/.pulse/rt/{h}/pulse-hold\""))
        .collect();
    if bins.is_empty() || kills.is_empty() || !safe(ack) {
        return String::new();
    }
    let each: String = kills
        .iter()
        .map(|k| {
            format!(
                "__r=$(\"$__h\" kill --id {k} 2>/dev/null); case \"$__r\" in *\"killed {k}\"*) {};; *\"absent {k}\"*) {};; esac; ",
                inband_note(ack, "kill", &format!("killed {k}")),
                inband_note(ack, "kill", &format!("absent {k}"))
            )
        })
        .collect();
    let root_ok = if login_root { "1" } else { "" };
    let runs = runs_check("$__h");
    format!(
        "{SH_TRUST}if [ -z \"${{PULSE_HOLD_ID-}}\" ] && {{ [ \"$(id -u)\" != 0 ] || [ -n \"{root_ok}\" ]; }}; then\n\
         for __h in {}; do if [ -x \"$__h\" ] && __phok \"$__h\" && {runs}; then {each}break; fi; done\nfi\n{}\nunset __h __r; {SH_TRUST_END}\n",
        bins.join(" "),
        inband_note(ack, "kill", "done")
    )
}

/// The end line of an in-band upload's base64 stream.
pub const INBAND_END: &str = "#pulse-up-end";

/// The tail of EVERY streamed line (the end line included). Should the ssh
/// die with a line half-read, the rest of that line reaches the LOCAL shell
/// — no longer behind its `#`. With this tail no remainder runs anything in
/// any shell it can reach: a remainder holding a word, or the `)`, is a
/// syntax error in pwsh, Windows PowerShell, cmd, bash, sh and zsh (the line
/// is rejected before anything in it runs); the two shortest remainders, ` <`
/// and `<`, are a syntax error in the POSIX shells and cmd and, in Windows
/// PowerShell, a lookup of a command named `<` — which cannot exist as a
/// file on Windows (only the user's own profile could define one). The
/// host's reader strips the tail.
pub const INBAND_TAIL: &str = " ) <";

/// `printf` of one holder `hnote` under the upload token `utok`, its JSON
/// hex-encoded here (a fixed note needs no `od` on the host).
fn inband_note(utok: &str, kind: &str, text: &str) -> String {
    let json = format!(r#"{{"kind":"{kind}","text":"{text}"}}"#);
    format!("printf '\\033]7717;{utok};hnote;{}\\007'", pulse_hold::hex(json.as_bytes()))
}

/// Phase 2, in-band upload step 1 (a host without key auth, reached by a
/// typed `ssh`): report the platform and whether `base64`+`gzip` exist,
/// as one `hnote` under the upload token. Empty when the token is unsafe.
pub fn inband_arch_script(utok: &str) -> String {
    if utok.is_empty() || !utok.bytes().all(|b| b.is_ascii_hexdigit()) {
        return String::new();
    }
    format!(
        "__pa=\"$(uname -sm 2>/dev/null)|\"; command -v base64 >/dev/null 2>&1 && command -v gzip >/dev/null 2>&1 && command -v awk >/dev/null 2>&1 && awk 'BEGIN {{ fflush(\"/dev/null\") }}' >/dev/null 2>&1 && __pa=\"${{__pa}}tools\"\n\
         __pa=\"${{__pa}}|uid$(id -u 2>/dev/null)\"\n\
         printf '\\033]7717;{utok};hnote;%s\\007' \"$(printf '{{\"kind\":\"arch\",\"text\":\"%s\"}}' \"$__pa\" | command -p od -v -An -tx1 | command -p tr -d ' \\n')\"\n\
         unset __pa\n"
    )
}

/// Phase 2, in-band upload step 2: with echo off, read base64 lines up to
/// [`INBAND_END`] from the tty, gunzip into a private temp file, self-check
/// it against the expected sha and only then rename it into place — R11
/// (A1, Astra 9): by the binary itself (`pulse-hold publish`), under the
/// holder's publish lock, so no build collection interleaves. Reports
/// `ready` (echo is off — the stream may start) and then `up` ok|fail.
/// Input typed by the user meanwhile is held by Pulse, never read here.
pub fn inband_upload_script(utok: &str, h12: &str, sha: &str) -> String {
    let hexish = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    if !hexish(utok) || !hexish(h12) || !hexish(sha) {
        return String::new();
    }
    format!(
        "{SH_TRUST}{SH_SHA256}umask 077; __pd=; __pt=; __pr=0\n\
         if [ -n \"$__PH\" ] && __pd=\"$__PH/.pulse/rt/{h12}\" && mkdir -p \"$__pd\" 2>/dev/null && __ppt \"$__PH/.pulse\" && __ppt \"$__PH/.pulse/rt\" && __ppt \"$__pd\" && __pt=$(mktemp \"$__pd/.up.XXXXXX\" 2>/dev/null); then\n\
         stty -echo 2>/dev/null; {ready}\n\
         awk -v t={utok} -v h={ackhex} '/^{end}/ {{ exit }} {{ sub(/^#/, \"\"); sub(/ [)] <$/, \"\"); print; if (NR % {every} == 0) {{ printf \"\\033]7717;%s;hnote;%s\\007\", t, h > \"/dev/tty\"; fflush(\"/dev/tty\") }} }}' | base64 -d 2>/dev/null | gzip -dc > \"$__pt\" 2>/dev/null\n\
         stty echo 2>/dev/null\n\
         [ \"$(__psha \"$__pt\")\" = \"{sha}\" ] && chmod 700 \"$__pt\" 2>/dev/null && \"$__pt\" self-check {sha} >/dev/null 2>&1 && \"$__pt\" publish \"$__pd\" >/dev/null 2>&1 && __pr=1\n\
         rm -f \"$__pt\"\nfi\n\
         if [ \"$__pr\" = 1 ]; then {ok}; else {fail}; fi\n\
         unset __pd __pt __pr; unset -f __psha 2>/dev/null; {SH_TRUST_END}\n",
        ready = inband_note(utok, "ready", ""),
        end = INBAND_END,
        ackhex = pulse_hold::hex(br#"{"kind":"ack","text":""}"#),
        every = crate::daemon::persist::INBAND_ACK_EVERY,
        ok = inband_note(utok, "up", "ok"),
        fail = inband_note(utok, "up", "fail"),
    )
}

/// A nested-injection payload carrying an arbitrary bash `body` (the
/// promotion) instead of the hook body; zsh gets nothing to evaluate.
/// K5: an EXECUTABLE payload for the hooked shell carrying `token` — it
/// runs only in that shell (`__TC_TOK`, which Pulse's hooks set in it). In
/// any other shell in front by the time it lands (the local shell after the
/// link died — on WSL with no process evidence to have noticed — or a
/// nested shell above it) the body is skipped: a shell's identity, not
/// timing or process evidence, decides. An unsafe token yields no payload.
pub fn nested_payload_for(token: &str, body: &str) -> Option<NestedInjection> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    // The reader line is scrubbed from the history FIRST (a body may end in
    // `exec`) — and, R10 (Astra, Neon 1/2), only INSIDE the guard: in any
    // other shell the payload defines, runs and deletes nothing (R9 ran the
    // scrub before the guard: a wrong bash shell had a `__tc_hscrub` of its
    // own replaced and unset, and a history entry deleted).
    Some(nested_injection_with(&format!("if [ \"${{__TC_TOK-}}\" = '{token}' ]; then\n{BASH_HIST_SCRUB}{body}\nfi\n")))
}

/// The injection framing (the reader, the tagged lines) for a bash `body`
/// that guards itself: `nested_payload_for`'s guarded body, or the
/// self-guarded promotion — each runs `BASH_HIST_SCRUB` inside its guard.
/// zsh is given nothing to evaluate.
pub fn nested_injection_with(body: &str) -> NestedInjection {
    NestedInjection {
        reader: NESTED_READER.to_string(),
        bash_b64: base64_encode(body.as_bytes()),
        zsh_b64: String::new(),
        erase_row: None,
        ack_tok: None,
    }
}

/// The ONE argv element appended after the ssh destination: `sh -c '<body>'`.
/// The remote login shell — whatever it is — sees a single simple command
/// (valid in every shell family); everything interesting is POSIX inside sh.
pub fn ssh_remote_command(rc: &[u8]) -> String {
    let body = ssh_bootstrap_body(rc);
    debug_assert!(
        !body.contains('\'') && !body.contains('!') && !body.contains('\\'),
        "remote body must survive any login shell's single-quoting"
    );
    format!("sh -c '{body}'")
}

// ───────────────── nested-shell hook injection (nested-shell-hooks) ─────────

/// The zsh HOOK BODY — the zsh translation of `BASH_HOOKS`, emitting the
/// IDENTICAL OSC 7717 grammar (same token, same `init`/`exec`/`pre` verbs,
/// same 9;9 cwd report, same OSC 133;A/B prompt markers), so the daemon's
/// scanner, block store, and composer cannot tell the two apart.
///
/// zsh's own hook points replace the bash machinery one-for-one:
///   - `precmd_functions` (runs before every prompt) ⇒ `__tc_pre`;
///   - `preexec_functions` (runs with the accepted command line in `$1`) ⇒
///     `__tc_preexec` — strictly better than bash's DEBUG trap: no history
///     correlation and no `__tc_*` self-filtering needed;
///   - `%{…%}` wraps the 133 markers as zero-width so zsh's prompt width
///     arithmetic stays correct. r2-08: the wrap is its own precmd function,
///     `__tc_ps1`, placed LAST — from `__tc_pre`, the first, a theme that
///     rebuilds PROMPT in its precmd overwrote the markers every prompt.
///
/// Only ever delivered by the nested injection: Pulse's own spawns exec bash.
const ZSH_HOOKS: &str = r#"__TC_TOK='{TOKEN}'; typeset +x __TC_TOK 2>/dev/null; __TC_N=0; __TC_CD=
__tc_emit() {
  local hex; hex=$(printf %s "$2" | command -p od -v -An -tx1 | command -p tr -d ' \n')
  printf '\033]7717;%s;%s;%s\007' "$__TC_TOK" "$1" "$hex"
}
__tc_json_str() {
  local s=${1//\\/\\\\}; s=${s//\"/\\\"}
  s=${s//$'\n'/\\n}; s=${s//$'\r'/\\r}; s=${s//$'\t'/\\t}
  printf %s "$s"
}
__tc_pre() {
  local e=$?
  command -p sleep 0.015
  __TC_N=$((__TC_N+1))
  __tc_emit pre "{\"e\":$e,\"n\":$__TC_N,\"d\":\"$(__tc_json_str "$PWD")\"}"
  printf '\033]9;9;%s\007' "$PWD"
{COMP_PREFETCH}{HIST_PRE}}
__tc_ps1() {
  [[ $PROMPT == *$'\033]133;A'* ]] || PROMPT=$'%{\033]133;A\a%}'"$PROMPT"$'%{\033]133;B\a%}'
}
{COMP_FN}{HIST_FN}__tc_preexec() {
  case ${1## } in __tc_*) return ;; esac
  local c=${1:0:2000}
  __tc_emit exec "{\"c\":\"$(__tc_json_str "$c")\"}"
}
typeset -ga precmd_functions preexec_functions
precmd_functions=(__tc_pre ${${precmd_functions:#__tc_pre}:#__tc_ps1} __tc_ps1)
preexec_functions=(${preexec_functions:#__tc_preexec} __tc_preexec)
__tc_emit init "{\"v\":1,\"pid\":$$,\"shell\":\"zsh\",\"home\":\"$(__tc_json_str "${HOME-}")\",\"user\":\"$(__tc_json_str "${USER-}")\"}"
"#;

/// The bash tail appended to `BASH_HOOKS` for an INJECTED (nested) shell:
/// scrub the injection line out of the interactive history so the user's
/// `history` / Up-arrow never shows Pulse's plumbing.
///
/// Gated on the last entry actually being ours (`__pulse_b`, a name that
/// exists nowhere else — R15: the reader line's own fish-head list; R14 keyed
/// on `__pulse_z`, which the shortened POSIX reader no longer spells): with
/// `HISTCONTROL=ignorespace` — Ubuntu's stock
/// `ignoreboth` includes it — our leading-space line was never recorded at
/// all and entry 1 is then the USER'S last command, which must obviously
/// never be deleted. Belt (leading space) and braces (this scrub), because
/// neither alone covers every distro default.
const BASH_HIST_SCRUB: &str = r#"__tc_hscrub() {
  local h n
  h=$(HISTTIMEFORMAT= builtin history 1 2>/dev/null)
  case $h in *__pulse_b*) ;; *) return 0 ;; esac
  h=${h#"${h%%[! ]*}"}; n=${h%%[!0-9]*}
  [ -n "$n" ] && builtin history -d "$n" 2>/dev/null
  return 0
}
__tc_hscrub; unset -f __tc_hscrub
"#;

/// Hard cap on ONE injected line's bytes. While our `read` builtin runs, the
/// remote tty is back in CANONICAL mode (readline hands the terminal back
/// between commands) and Linux's line discipline SILENTLY DROPS what a
/// canonical line holds beyond `N_TTY_BUF_SIZE` (4096). Every line stays
/// under it with ≥ 290 bytes to spare, tag and newline included; pinned by
/// unit tests, including the longest payload there is — the REATTACH
/// promotion with two builds listed and the longest `--since` (3625 bytes
/// as of round 8; it exceeded the earlier 3500 in round 7).
///
/// SUPPORTED PLATFORMS, precisely (M9): this is a LINUX budget.
///   - Linux remote shells (any distro, bash or zsh): every Pulse line fits.
///   - The persistence payloads (the typed promotion, the kill phase, the
///     in-band upload steps) only ever go to holder hosts, and the holder is
///     Linux-only (musl x86_64/aarch64 builds): Linux is the whole target.
///   - macOS and the BSDs cap a canonical line at `MAX_CANON` (1024). The
///     nested HOOK injection lines (2383 bytes today) were already above it
///     on main (its zsh line ≥ 1429 bytes — measured in review R7-9), so
///     nested hooks into a non-Linux remote shell were never supported; that
///     is pre-existing and stays so. What changed (M9): a line the tty
///     truncates no longer reaches `eval` — the reader checks each body's
///     `cksum` first, so such a host gets NO hooks, never a fragment run.
///
/// Bounded multi-line framing under 1024 bytes per line was weighed and not
/// done: it changes the reader's fixed four-line arity that every lane and
/// the desync guards rely on, and buys a platform the holder does not run.
pub const NESTED_LINE_MAX: usize = 3800;

/// The reader line — the only line of the injection a terminal ever echoes,
/// and the one the erase row below wipes back off the screen.
///
/// Deliberately readable rather than golfed (`__pulse_*` names: if the erase
/// ever declines, a user who sees the line can tell whose plumbing it is),
/// and every piece is load-bearing:
///   - a LEADING SPACE so `HISTCONTROL=ignorespace`/`ignoreboth` shells never
///     record it (the payload's `BASH_HIST_SCRUB` covers the rest);
///   - `stty -echo` so the four payload lines that follow are typed
///     INVISIBLY. They are written only once this line's echo has come back
///     to the daemon (see `nesthook`'s two-phase send): the echo is the proof
///     the shell accepted the line, so `stty -echo` runs before the payload
///     can even arrive;
///   - a THREE-way family switch evaluated by the shell itself, never guessed
///     daemon-side: bash gets the bash body, zsh the zsh body, and anything
///     else (dash/sh/fish/busybox) evaluates nothing — the graceful skip;
///   - the erase is a ROW NUMBER, not code: the shell checks it is all digits
///     and formats the cursor move itself, for every family, before the body
///     runs. An empty row (the daemon's mirror declined) erases nothing and
///     the line honestly stays visible.
///
/// NOTHING READ HERE IS EVALUATED UNLESS IT IS PROVABLY OURS. The body is
/// still `eval`ed — running Pulse's hook body in the CURRENT shell is the
/// whole feature, and every alternative is either the same thing spelled
/// differently (`. <(…)`, which dash cannot even parse) or writes a file to
/// the remote host, which this injection never does. What changed is what can
/// reach it (`NESTED_TAGS`):
///   - every payload line carries its own tag, and the decoded body is
///     non-empty only when all FOUR `read`s returned their own tag. The
///     reader reads the other three only after the first proved to be ours —
///     the daemon writes the four lines contiguously, under the terminal's
///     input lock, so the first being ours means the rest are too — and a
///     first line that is not ours stops the reads cold: nothing is listed,
///     erased or evaluated, and no more of the user's lines are swallowed;
///   - R11 (A2, Astra 10): every payload line is the `:` no-op with ONE
///     quoted argument — ` : ' #pb:'<base64>` (and `pc`, `pz`), and
///     ` : ' #pe:<row>|<CRC> <LEN>|<CRC> <LEN>'` — so if the payload ever
///     lands at a live prompt instead (that desync), it does NOTHING, the
///     same in bash, dash, busybox sh and zsh: no command is looked up (no
///     command-not-found handler ever receives the payload), no pipeline
///     runs, and no glob is expanded (the quote holds the `#`, which is an
///     extended-glob operator in zsh; only base64 follows it). R10's
///     ` #`-led lines were comments in bash but COMMAND WORDS in an
///     interactive zsh (no `INTERACTIVE_COMMENTS` by default): `#pb:<base64>`
///     went whole to a zsh command-not-found handler, and the erase line was
///     a pipeline. What stays: an interactive shell RECORDS a line typed at
///     its prompt (zsh's `HIST_IGNORE_SPACE` and bash's `HISTCONTROL` are
///     off by default) — a stray payload line is history text, never a
///     command. The `generated_scripts` probe types the four lines at
///     interactive bash and zsh prompts (zsh also with `EXTENDED_GLOB`)
///     with an observing command-not-found handler and history on. A stray
///     line only arises from a desync (the first `read` took a line of the
///     user's): the reader itself is accepted by an interactive zsh (below).
///
/// Before this, the reader `eval`ed whatever four lines came next: a line the
/// user submitted between the reader and the payload became `__pulse_b`, the
/// payload shifted by one, the zsh body was evaluated by bash, the user's
/// bytes were base64-decoded into the evaluated string, and the erase line
/// was left to run at the prompt.
///
/// N9: the proof is checked, not assumed: the expected sum must be a
/// well-formed `CRC LENGTH` pair, `cksum` must SUCCEED (R8 compared its
/// output — empty when it is missing — with an expected sum that could be
/// empty too), and `base64 -d` must succeed with a non-empty body; only
/// then is it evaluated. `${BASH_VERSION-}`/`${ZSH_VERSION-}` keep the line
/// working under `set -u`. Under `set -a` the reader turns allexport off
/// for its own staging variables (the encoded body carries the token — R8
/// exported it to every child) and restores it for the body; none of its
/// variables is ever exported, so an `exec` in the body (the promotion)
/// hands none of them on.
///
/// M9: NOTHING IS EVALUATED UNLESS IT ARRIVED WHOLE. The erase line also
/// carries the POSIX `cksum` (CRC and length) of the bash body's base64 and
/// of the zsh body's (`#pe:<row>|<bash sum>|<zsh sum>`); the reader
/// evaluates its family's body only when `cksum` of what it read equals the
/// sum it was sent. A line the tty truncated (its tag survives a cut TAIL),
/// a lost or merged line, or a host without `cksum` evaluates nothing — it
/// fails closed (no hooks), it never runs a fragment of the body.
///
/// R10 (Opus B R9-1): NO `!` ANYWHERE IN THE LINE. The reader is TYPED at an
/// interactive prompt, where history expansion runs before the shell parses
/// anything: zsh (`BANG_HIST`, on by default) took R9's `*[!0-9]*` for the
/// history reference `!0`, printed "event not found" and DISCARDED the whole
/// line — so `stty -echo` and the `read`s never ran, nested hooks never
/// installed in an interactive zsh (since v0.1.22), and the four payload
/// lines landed at the zsh prompt. (bash happened to spare it: it does not
/// expand `!` right after `[`.) The negation is spelled `[^0-9]`, which
/// bash, zsh, dash and busybox sh all accept. A `^` is history syntax only
/// at the very start of a line (quick substitution); the line starts with a
/// space. Pinned by `typed_lines_survive_an_interactive_shell` and executed
/// at a real interactive bash and zsh prompt through a pty by the
/// `generated_scripts` probe.
///
/// Pure POSIX: it has to parse in whatever shell the nested world turned out
/// to be, before that shell has told us what it is.
///   - the BASH body arrives in TWO lines (`__pulse_b` + `__pulse_c`),
///     rejoined before decoding. base64 is ASCII and splitting the ENCODED
///     text anywhere rejoins byte-exact, so this is pure framing — and it is
///     load-bearing: `NESTED_LINE_MAX` is a hard tty limit, the bash body is
///     the one that grows (remote-completion's lister and query reader pushed
///     it past the cap as a single line), and a payload line that the line
///     discipline silently truncates would eval to garbage. The arity is
///     FIXED at four lines in every branch — an empty continuation is still a
///     line `read` consumes — so an unknown shell can never fall out of step.
///
/// R13 (A4, Opus A R12-1): "NO HOOKS HERE". A shell that evaluates nothing
/// (ash, dash, busybox or a container's sh — no bash or zsh body for its
/// family — or a bash/zsh without `cksum`/`base64`, or damaged lines) never
/// sends the `init` Pulse holds typed-ahead input for; R12 froze that input
/// for `INIT_TIMEOUT` and then dropped it. The reader now SAYS so, once,
/// after `stty echo`: `ESC]7717;<tok>;hnote;<hex>BEL` with the hex of
/// `NOHOOK_NOTE_FAMILY_JSON` (no family) or `NOHOOK_NOTE_DECODE_JSON`
/// (nothing decoded), where `<tok>` is the injection's own hook token
/// (`NestedInjection::ack_tok`, the erase line's last field, taken into
/// `__pulse_t`). Only when all four tags matched (`__pulse_t` is assigned
/// only inside their gate: the lines are ours, whole), nothing was
/// evaluated (the eval path unsets `__pulse_t` before its eval: its own
/// `init` is its answer), the token is lowercase hex, and — like the hook
/// body — only in a shell that
/// carries NO Pulse token (`[ -z "${__TC_TOK-}" ]`): a parent shell that
/// is back in front (the nested one already exited) can never send it.
///
/// R14 (A4, Astra 15): FISH. fish cannot parse POSIX, so R13's reader never
/// answered there (the daemon held typed input for its 10 s backstop, and
/// the four payload lines landed at fish's prompt). The line now opens with
/// a POLYGLOT head the two families split differently:
/// ` true '\' ; : ';<FISH>;#'; <POSIX reader>`. POSIX has no escape inside
/// single quotes, so `'\'` is a backslash and `<FISH>` is the quoted
/// argument of `:` (inert); fish reads `\'` as an escaped quote, so its
/// string runs on to the `'` before `;<FISH>`, it runs `<FISH>`, and the
/// `#` makes the POSIX reader a comment. `<FISH>` holds no `'` (it would end
/// POSIX's quote) and no `!`. It is fish's READER: it takes the same four
/// lines (`head -n 4` in a `sh` with echo off — the payload stays
/// invisible), checks their tags, erases the echoed reader by the same row,
/// and says "no hooks here" (`why: family`) under the injection's token —
/// evaluating nothing (there is no fish body), and never in a shell that
/// carries a Pulse token. Run in real fish, dash, busybox sh, bash and zsh
/// by `generated_scripts`.
///
/// R15 (A9, Opus B R14-1, reproduced): THE LINE IS TYPED AT A LINE EDITOR,
/// and busybox ash's holds about 2048 bytes (Alpine): R14's fish head grew
/// the line to 2583 bytes, ash cut it, and `sudo su` into ash sat at the
/// `> ` continuation prompt with the payload and the user's next commands
/// absorbed into an unterminated command line (it worked in R13). The line
/// is now capped at `READER_LINE_MAX` (pinned), separately from
/// `NESTED_LINE_MAX` (the payload lines are read by `read`, not the line
/// editor). To get there, with the same logic: the POSIX staging variables
/// are `__q<x>` (R14: `__pulse_<x>`; a prefix no Pulse body uses — the
/// bodies the reader evaluates use `__p<x>` names of their own — every one
/// cleared first and last); the fish head keeps the readable `__pulse_b`
/// (its own, block-local list of the four lines — the line still says whose
/// plumbing it is), checks the four tags in ONE anchored match over their
/// first nine bytes (a regex: fish 4's globs have no `?`), and its locals
/// are short; the two "no hooks here" notes share
/// their hex head and tail (`printf` joins them around the family word —
/// the bytes sent are the same). Typed at an interactive busybox ash on a
/// pty by `generated_scripts`, and at root's ash after `sudo su` by the
/// `nohook_ash` probe.
const NESTED_READER_TEMPLATE: &str = " true '\\' ; : ';begin;set -l __pulse_b (sh -c \"stty -echo;head -n 4;stty echo\" 2>/dev/null);if string match -qr -- \"^ : . #pb: : . #pc: : . #pz: : . #pe:\\$\" (string join \"\" (string sub -l 9 -- $__pulse_b \"\"));set -l r (string match -r -- \"#pe:([0-9]+)[|]\" $__pulse_b[4]);set -q r[2];and printf \"\\e[%s;1H\\e[J\" $r[2];set -l t (string match -r -- \"[|]([0-9a-f]+).\\$\" $__pulse_b[4]);if not set -q __TC_TOK;and set -q t[2];printf \"\\e]7717;%s;hnote;%s\\a\" $t[2] {NOHOOK_FAMILY_HEX};end;end;end;#'; unset __qa __qb __qc __qz __qe __qh __qr __qk __qs __qd __qt __qx;stty -echo 2>/dev/null;case $- in *a*)set +a;__qa=1;;*)__qa=;;esac;__qh=;IFS= read -r __qb;case $__qb in \" : ' #pb:'\"*)IFS= read -r __qc;IFS= read -r __qz;IFS= read -r __qe;;esac;stty echo 2>/dev/null;__qk=;case $__qb in \" : ' #pb:'\"*)case $__qc in \" : ' #pc:'\"*)case $__qz in \" : ' #pz:'\"*)case $__qe in \" : ' #pe:\"*)__qe=${__qe#\" : ' #pe:\"};__qe=${__qe%\"'\"};__qr=${__qe%%|*};__qe=${__qe#*|};case $__qr in ''|*[^0-9]*);;*)printf '\\033[%s;1H\\033[J' \"$__qr\";;esac;__qt=${__qe##*|};__qe=${__qe%|*};[ -n \"${BASH_VERSION-}\" ]&&__qh=${__qb#\" : ' #pb:'\"}${__qc#\" : ' #pc:'\"}&&__qk=${__qe%%|*};[ -n \"${ZSH_VERSION-}\" ]&&__qh=${__qz#\" : ' #pz:'\"}&&__qk=${__qe#*|};;esac;;esac;;esac;;esac;case $__qk in [0-9]*' '[0-9]*)__qs=$(printf %s \"$__qh\"|cksum 2>/dev/null)&&[ \"$__qs\" = \"$__qk\" ]&&__qd=$(printf %s \"$__qh\"|base64 -d 2>/dev/null)&&[ -n \"$__qd\" ]&&{ unset __qb __qc __qz __qe __qh __qr __qk __qs __qt;[ -n \"$__qa\" ]&&set -a;eval \"$__qd\";};;esac;[ -z \"${__TC_TOK-}\" ]&&case ${__qt-} in ''|*[^0-9a-f]*);;*)__qx={NOHOOK_DECODE_WORD};case $__qk in '')__qx={NOHOOK_FAMILY_WORD};;esac;printf '\\033]7717;%s;hnote;{NOHOOK_HEX_HEAD}%s{NOHOOK_HEX_TAIL}\\007' \"$__qt\" \"$__qx\";;esac;unset __qb __qc __qz __qe __qh __qr __qk __qs __qd __qt __qx;[ -n \"${__qa-}\" ]&&set -a;unset __qa";
/// R14: round 14's reader (the fish head, 2583 bytes: too long for
/// busybox ash's line editor) — still Pulse's own noise in a journal
/// recorded before the upgrade.
const R14_READER_TEMPLATE: &str = " true '\\' ; : ';begin; set -l __pulse_l (sh -c \"stty -echo 2>/dev/null; head -n 4; stty echo 2>/dev/null\"); if test (count $__pulse_l) -eq 4; and string match -q -- \" : *#pb:*\" $__pulse_l[1]; and string match -q -- \" : *#pc:*\" $__pulse_l[2]; and string match -q -- \" : *#pz:*\" $__pulse_l[3]; and string match -q -- \" : *#pe:*\" $__pulse_l[4]; set -l __pulse_r (string match -r -- \"^ : . #pe:([0-9]+)[|]\" $__pulse_l[4]); set -q __pulse_r[2]; and printf \"\\e[%s;1H\\e[J\" $__pulse_r[2]; set -l __pulse_t (string match -r -- \"[|]([0-9a-f]+).\\$\" $__pulse_l[4]); if not set -q __TC_TOK; and set -q __pulse_t[2]; printf \"\\e]7717;%s;hnote;%s\\a\" $__pulse_t[2] {NOHOOK_FAMILY_HEX}; end; end; end;#'; unset __pulse_a __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_d __pulse_t __pulse_x;stty -echo 2>/dev/null;case $- in *a*)set +a;__pulse_a=1;;*)__pulse_a=;;esac;__pulse_h=;IFS= read -r __pulse_b;case $__pulse_b in \" : ' #pb:'\"*)IFS= read -r __pulse_c;IFS= read -r __pulse_z;IFS= read -r __pulse_e;;esac;stty echo 2>/dev/null;__pulse_k=;case $__pulse_b in \" : ' #pb:'\"*)case $__pulse_c in \" : ' #pc:'\"*)case $__pulse_z in \" : ' #pz:'\"*)case $__pulse_e in \" : ' #pe:\"*)__pulse_e=${__pulse_e#\" : ' #pe:\"};__pulse_e=${__pulse_e%\"'\"};__pulse_r=${__pulse_e%%|*};__pulse_e=${__pulse_e#*|};case $__pulse_r in ''|*[^0-9]*);;*)printf '\\033[%s;1H\\033[J' \"$__pulse_r\";;esac;__pulse_t=${__pulse_e##*|};__pulse_e=${__pulse_e%|*};[ -n \"${BASH_VERSION-}\" ]&&__pulse_h=${__pulse_b#\" : ' #pb:'\"}${__pulse_c#\" : ' #pc:'\"}&&__pulse_k=${__pulse_e%%|*};[ -n \"${ZSH_VERSION-}\" ]&&__pulse_h=${__pulse_z#\" : ' #pz:'\"}&&__pulse_k=${__pulse_e#*|};;esac;;esac;;esac;;esac;case $__pulse_k in [0-9]*' '[0-9]*)__pulse_s=$(printf %s \"$__pulse_h\"|cksum 2>/dev/null)&&[ \"$__pulse_s\" = \"$__pulse_k\" ]&&__pulse_d=$(printf %s \"$__pulse_h\"|base64 -d 2>/dev/null)&&[ -n \"$__pulse_d\" ]&&{ unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_t;[ -n \"$__pulse_a\" ]&&set -a;eval \"$__pulse_d\";};;esac;[ -z \"${__TC_TOK-}\" ]&&case ${__pulse_t-} in ''|*[^0-9a-f]*);;*)case $__pulse_k in '')__pulse_x={NOHOOK_FAMILY_HEX};;*)__pulse_x={NOHOOK_DECODE_HEX};;esac;printf '\\033]7717;%s;hnote;%s\\007' \"$__pulse_t\" \"$__pulse_x\";;esac;unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_d __pulse_t __pulse_x;[ -n \"${__pulse_a-}\" ]&&set -a;unset __pulse_a";
const R13_READER_TEMPLATE: &str = " unset __pulse_a __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_d __pulse_t __pulse_x;stty -echo 2>/dev/null;case $- in *a*)set +a;__pulse_a=1;;*)__pulse_a=;;esac;__pulse_h=;IFS= read -r __pulse_b;case $__pulse_b in \" : ' #pb:'\"*)IFS= read -r __pulse_c;IFS= read -r __pulse_z;IFS= read -r __pulse_e;;esac;stty echo 2>/dev/null;__pulse_k=;case $__pulse_b in \" : ' #pb:'\"*)case $__pulse_c in \" : ' #pc:'\"*)case $__pulse_z in \" : ' #pz:'\"*)case $__pulse_e in \" : ' #pe:\"*)__pulse_e=${__pulse_e#\" : ' #pe:\"};__pulse_e=${__pulse_e%\"'\"};__pulse_r=${__pulse_e%%|*};__pulse_e=${__pulse_e#*|};case $__pulse_r in ''|*[^0-9]*);;*)printf '\\033[%s;1H\\033[J' \"$__pulse_r\";;esac;__pulse_t=${__pulse_e##*|};__pulse_e=${__pulse_e%|*};[ -n \"${BASH_VERSION-}\" ]&&__pulse_h=${__pulse_b#\" : ' #pb:'\"}${__pulse_c#\" : ' #pc:'\"}&&__pulse_k=${__pulse_e%%|*};[ -n \"${ZSH_VERSION-}\" ]&&__pulse_h=${__pulse_z#\" : ' #pz:'\"}&&__pulse_k=${__pulse_e#*|};;esac;;esac;;esac;;esac;case $__pulse_k in [0-9]*' '[0-9]*)__pulse_s=$(printf %s \"$__pulse_h\"|cksum 2>/dev/null)&&[ \"$__pulse_s\" = \"$__pulse_k\" ]&&__pulse_d=$(printf %s \"$__pulse_h\"|base64 -d 2>/dev/null)&&[ -n \"$__pulse_d\" ]&&{ unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_t;[ -n \"$__pulse_a\" ]&&set -a;eval \"$__pulse_d\";};;esac;[ -z \"${__TC_TOK-}\" ]&&case ${__pulse_t-} in ''|*[^0-9a-f]*);;*)case $__pulse_k in '')__pulse_x={NOHOOK_FAMILY_HEX};;*)__pulse_x={NOHOOK_DECODE_HEX};;esac;printf '\\033]7717;%s;hnote;%s\\007' \"$__pulse_t\" \"$__pulse_x\";;esac;unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_d __pulse_t __pulse_x;[ -n \"${__pulse_a-}\" ]&&set -a;unset __pulse_a";
/// The reader line itself: `NESTED_READER_TEMPLATE` with the hex of the two
/// "no hooks here" notes (`NOHOOK_NOTE_FAMILY_JSON`, `NOHOOK_NOTE_DECODE_JSON`).
static NESTED_READER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| reader_from(NESTED_READER_TEMPLATE));
/// R15: round 14's reader — still Pulse's own noise in an older journal.
static R14_READER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| reader_from(R14_READER_TEMPLATE));

/// R15 (A9, Opus B R14-1): the most bytes the READER line may have. It is
/// typed at the nested shell's prompt, into its line editor: busybox ash's
/// (Alpine) cuts a line at about 2048 bytes (measured: 2000 runs, 2100 is
/// cut) and leaves the shell in a quote continuation. Separate from
/// `NESTED_LINE_MAX`, which bounds the payload lines (`read` takes those,
/// in canonical mode).
pub const READER_LINE_MAX: usize = 2000;
/// R14: round 13's reader (no fish head) — still Pulse's own noise in a
/// journal recorded before the upgrade.
static R13_READER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| reader_from(R13_READER_TEMPLATE));

/// A reader template with the hex of the two "no hooks here" notes — whole
/// (`{NOHOOK_FAMILY_HEX}`, `{NOHOOK_DECODE_HEX}`), or (R15) as their common
/// head and tail around the word that tells them apart
/// (`{NOHOOK_HEX_HEAD}`, `{NOHOOK_FAMILY_WORD}`/`{NOHOOK_DECODE_WORD}`,
/// `{NOHOOK_HEX_TAIL}`): the reader prints head, word, tail — the same bytes.
fn reader_from(template: &str) -> String {
    let kind = format!("\"kind\":\"{NOHOOK_KIND}\"");
    debug_assert!(NOHOOK_NOTE_FAMILY_JSON.contains(&kind) && NOHOOK_NOTE_DECODE_JSON.contains(&kind));
    let (fam, dec) = (NOHOOK_NOTE_FAMILY_JSON.as_bytes(), NOHOOK_NOTE_DECODE_JSON.as_bytes());
    let head = fam.iter().zip(dec).take_while(|(a, b)| a == b).count();
    let tail = fam.iter().rev().zip(dec.iter().rev()).take_while(|(a, b)| a == b).count();
    template
        .replace("{NOHOOK_FAMILY_HEX}", &pulse_hold::hex(fam))
        .replace("{NOHOOK_DECODE_HEX}", &pulse_hold::hex(dec))
        .replace("{NOHOOK_HEX_HEAD}", &pulse_hold::hex(&fam[..head]))
        .replace("{NOHOOK_HEX_TAIL}", &pulse_hold::hex(&fam[fam.len() - tail..]))
        .replace("{NOHOOK_FAMILY_WORD}", &pulse_hold::hex(&fam[head..fam.len() - tail]))
        .replace("{NOHOOK_DECODE_WORD}", &pulse_hold::hex(&dec[head..dec.len() - tail]))
}

/// N9: the reader lines earlier Pulse builds typed, still recognized as
/// Pulse's own noise in a journal recorded before an upgrade (a typed
/// splice must not be refused over one): v0.1.22 (= round 7), round 8,
/// round 9 (the last with the `[!0-9]` an interactive zsh rejected),
/// round 10, rounds 11–12 (`R12_READER`: before the "no hooks here" note).
const PAST_NESTED_READERS: [&str; 5] = [R7_READER, R8_READER, R9_READER, R10_READER, R12_READER];
const R7_READER: &str = " stty -echo 2>/dev/null;__pulse_h=;IFS= read -r __pulse_b;case $__pulse_b in ' #pb:'*)IFS= read -r __pulse_c;IFS= read -r __pulse_z;IFS= read -r __pulse_e;;esac;stty echo 2>/dev/null;case $__pulse_b in ' #pb:'*)case $__pulse_c in ' #pc:'*)case $__pulse_z in ' #pz:'*)case $__pulse_e in ' #pe:'*)__pulse_e=${__pulse_e#' #pe:'};case $__pulse_e in ''|*[!0-9]*);;*)printf '\\033[%s;1H\\033[J' \"$__pulse_e\";;esac;[ -n \"$BASH_VERSION\" ]&&__pulse_h=${__pulse_b#' #pb:'}${__pulse_c#' #pc:'};[ -n \"$ZSH_VERSION\" ]&&__pulse_h=${__pulse_z#' #pz:'};;esac;;esac;;esac;;esac;[ -n \"$__pulse_h\" ]&&eval \"$(printf %s \"$__pulse_h\"|base64 -d 2>/dev/null)\";unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h";
const R8_READER: &str = " stty -echo 2>/dev/null;__pulse_h=;IFS= read -r __pulse_b;case $__pulse_b in ' #pb:'*)IFS= read -r __pulse_c;IFS= read -r __pulse_z;IFS= read -r __pulse_e;;esac;stty echo 2>/dev/null;__pulse_k=;case $__pulse_b in ' #pb:'*)case $__pulse_c in ' #pc:'*)case $__pulse_z in ' #pz:'*)case $__pulse_e in ' #pe:'*)__pulse_e=${__pulse_e#' #pe:'};__pulse_r=${__pulse_e%%|*};__pulse_e=${__pulse_e#*|};case $__pulse_r in ''|*[!0-9]*);;*)printf '\\033[%s;1H\\033[J' \"$__pulse_r\";;esac;[ -n \"$BASH_VERSION\" ]&&__pulse_h=${__pulse_b#' #pb:'}${__pulse_c#' #pc:'}&&__pulse_k=${__pulse_e%%|*};[ -n \"$ZSH_VERSION\" ]&&__pulse_h=${__pulse_z#' #pz:'}&&__pulse_k=${__pulse_e#*|};;esac;;esac;;esac;;esac;[ -n \"$__pulse_h\" ]&&[ \"$(printf %s \"$__pulse_h\"|cksum 2>/dev/null)\" = \"$__pulse_k\" ]&&eval \"$(printf %s \"$__pulse_h\"|base64 -d 2>/dev/null)\";unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k";
const R9_READER: &str = " stty -echo 2>/dev/null;case $- in *a*)set +a;__pulse_a=1;;*)__pulse_a=;;esac;__pulse_h=;IFS= read -r __pulse_b;case $__pulse_b in ' #pb:'*)IFS= read -r __pulse_c;IFS= read -r __pulse_z;IFS= read -r __pulse_e;;esac;stty echo 2>/dev/null;__pulse_k=;case $__pulse_b in ' #pb:'*)case $__pulse_c in ' #pc:'*)case $__pulse_z in ' #pz:'*)case $__pulse_e in ' #pe:'*)__pulse_e=${__pulse_e#' #pe:'};__pulse_r=${__pulse_e%%|*};__pulse_e=${__pulse_e#*|};case $__pulse_r in ''|*[!0-9]*);;*)printf '\\033[%s;1H\\033[J' \"$__pulse_r\";;esac;[ -n \"${BASH_VERSION-}\" ]&&__pulse_h=${__pulse_b#' #pb:'}${__pulse_c#' #pc:'}&&__pulse_k=${__pulse_e%%|*};[ -n \"${ZSH_VERSION-}\" ]&&__pulse_h=${__pulse_z#' #pz:'}&&__pulse_k=${__pulse_e#*|};;esac;;esac;;esac;;esac;case $__pulse_k in [0-9]*' '[0-9]*)__pulse_s=$(printf %s \"$__pulse_h\"|cksum 2>/dev/null)&&[ \"$__pulse_s\" = \"$__pulse_k\" ]&&__pulse_d=$(printf %s \"$__pulse_h\"|base64 -d 2>/dev/null)&&[ -n \"$__pulse_d\" ]&&{ unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s;[ -n \"$__pulse_a\" ]&&set -a;eval \"$__pulse_d\";};;esac;unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_d;[ -n \"${__pulse_a-}\" ]&&set -a;unset __pulse_a";
const R10_READER: &str = " unset __pulse_a __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_d;stty -echo 2>/dev/null;case $- in *a*)set +a;__pulse_a=1;;*)__pulse_a=;;esac;__pulse_h=;IFS= read -r __pulse_b;case $__pulse_b in ' #pb:'*)IFS= read -r __pulse_c;IFS= read -r __pulse_z;IFS= read -r __pulse_e;;esac;stty echo 2>/dev/null;__pulse_k=;case $__pulse_b in ' #pb:'*)case $__pulse_c in ' #pc:'*)case $__pulse_z in ' #pz:'*)case $__pulse_e in ' #pe:'*)__pulse_e=${__pulse_e#' #pe:'};__pulse_r=${__pulse_e%%|*};__pulse_e=${__pulse_e#*|};case $__pulse_r in ''|*[^0-9]*);;*)printf '\\033[%s;1H\\033[J' \"$__pulse_r\";;esac;[ -n \"${BASH_VERSION-}\" ]&&__pulse_h=${__pulse_b#' #pb:'}${__pulse_c#' #pc:'}&&__pulse_k=${__pulse_e%%|*};[ -n \"${ZSH_VERSION-}\" ]&&__pulse_h=${__pulse_z#' #pz:'}&&__pulse_k=${__pulse_e#*|};;esac;;esac;;esac;;esac;case $__pulse_k in [0-9]*' '[0-9]*)__pulse_s=$(printf %s \"$__pulse_h\"|cksum 2>/dev/null)&&[ \"$__pulse_s\" = \"$__pulse_k\" ]&&__pulse_d=$(printf %s \"$__pulse_h\"|base64 -d 2>/dev/null)&&[ -n \"$__pulse_d\" ]&&{ unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s;[ -n \"$__pulse_a\" ]&&set -a;eval \"$__pulse_d\";};;esac;unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_d;[ -n \"${__pulse_a-}\" ]&&set -a;unset __pulse_a";
const R12_READER: &str = " unset __pulse_a __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_d;stty -echo 2>/dev/null;case $- in *a*)set +a;__pulse_a=1;;*)__pulse_a=;;esac;__pulse_h=;IFS= read -r __pulse_b;case $__pulse_b in \" : ' #pb:'\"*)IFS= read -r __pulse_c;IFS= read -r __pulse_z;IFS= read -r __pulse_e;;esac;stty echo 2>/dev/null;__pulse_k=;case $__pulse_b in \" : ' #pb:'\"*)case $__pulse_c in \" : ' #pc:'\"*)case $__pulse_z in \" : ' #pz:'\"*)case $__pulse_e in \" : ' #pe:\"*)__pulse_e=${__pulse_e#\" : ' #pe:\"};__pulse_e=${__pulse_e%\"'\"};__pulse_r=${__pulse_e%%|*};__pulse_e=${__pulse_e#*|};case $__pulse_r in ''|*[^0-9]*);;*)printf '\\033[%s;1H\\033[J' \"$__pulse_r\";;esac;[ -n \"${BASH_VERSION-}\" ]&&__pulse_h=${__pulse_b#\" : ' #pb:'\"}${__pulse_c#\" : ' #pc:'\"}&&__pulse_k=${__pulse_e%%|*};[ -n \"${ZSH_VERSION-}\" ]&&__pulse_h=${__pulse_z#\" : ' #pz:'\"}&&__pulse_k=${__pulse_e#*|};;esac;;esac;;esac;;esac;case $__pulse_k in [0-9]*' '[0-9]*)__pulse_s=$(printf %s \"$__pulse_h\"|cksum 2>/dev/null)&&[ \"$__pulse_s\" = \"$__pulse_k\" ]&&__pulse_d=$(printf %s \"$__pulse_h\"|base64 -d 2>/dev/null)&&[ -n \"$__pulse_d\" ]&&{ unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s;[ -n \"$__pulse_a\" ]&&set -a;eval \"$__pulse_d\";};;esac;unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_d;[ -n \"${__pulse_a-}\" ]&&set -a;unset __pulse_a";

/// Is `cmd` the reader line Pulse itself typed to inject hooks (as a block
/// records it — possibly shell-truncated)? Pulse's own noise, never a
/// command the user ran.
pub(crate) fn is_nested_reader(cmd: &str) -> bool {
    let c = cmd.trim();
    c.len() >= 24
        && [NESTED_READER.as_str(), R14_READER.as_str(), R13_READER.as_str()].into_iter().chain(PAST_NESTED_READERS).any(|r| {
            let r = r.trim();
            r.starts_with(c) || c.starts_with(r)
        })
}

/// The four payload tags, in the order `NESTED_READER` reads the lines: bash
/// body (first half), bash body (second half), zsh body, erase row. Each is
/// spelled out literally in the reader, and the goldens pin that they agree.
/// R11: each line is ` : '<tag>'…` — the `:` no-op with one quoted argument
/// at any POSIX-family prompt it strays to, zsh included (see
/// `NESTED_READER`); the erase line's quote closes at its end.
pub const NESTED_TAGS: [&str; 4] = [" : ' #pb:'", " : ' #pc:'", " : ' #pz:'", " : ' #pe:"];

/// One nested-shell hook injection, as the lines the daemon types.
#[derive(Debug, Clone)]
pub struct NestedInjection {
    /// Phase 1: the reader line (see `NESTED_READER`).
    pub reader: String,
    /// Phase 2, lines 1-2: base64 of the bash body (hooks + history scrub).
    pub bash_b64: String,
    /// Phase 2, line 3: base64 of the zsh body.
    pub zsh_b64: String,
    /// Phase 2, line 4: the 1-based screen row the echoed reader line starts
    /// on, or None (the mirror declined: nothing is erased). Filled in at
    /// SEND time, never at arm time — the row can only be read off the
    /// mirror once the echo has actually landed.
    ///
    /// Erasing rather than filtering the render is deliberate, and the
    /// reason is evidence, not preference: the echo is NOT byte-contiguous
    /// in the stream. readline splices `\033[?2004l` (bracketed-paste off) in
    /// at an arbitrary character boundary the moment Enter is accepted, and a
    /// line wrap inserts `\r\n\033[<row>;<col>H` mid-line — so a byte-exact
    /// match against the journal is not achievable. This way the journal
    /// keeps the literal truth (the erase included) and every renderer —
    /// daemon mirror, live client, replay reconstruction — reproduces the
    /// same clean screen from the same bytes.
    pub erase_row: Option<usize>,
    /// R13 (A4): the token the reader's "no hooks here" note is stamped
    /// with (see `NESTED_READER`) — the hook token of a hook injection
    /// (`nested_injection`); None for a payload a hooked shell runs
    /// (`nested_injection_with`): no note. Rides the erase line's last
    /// field (empty when None).
    pub ack_tok: Option<String>,
}

/// R13 (A4): the `hnote` kind of the reader's "no hooks here" note.
pub const NOHOOK_KIND: &str = "nohook";
/// R13 (A4): the note's JSON when the shell is neither bash nor zsh.
pub const NOHOOK_NOTE_FAMILY_JSON: &str = r#"{"v":1,"kind":"nohook","why":"family"}"#;
/// R13 (A4): the note's JSON when a bash or zsh decoded nothing.
pub const NOHOOK_NOTE_DECODE_JSON: &str = r#"{"v":1,"kind":"nohook","why":"decode"}"#;

/// Build the injection for `token` — the hook token the daemon registered
/// for THIS nested shell (its own, alongside the outer shell's; see
/// `blocks::BlockStore::push_nested_token`).
/// M5: the head of a hook injection's body — it installs only into a shell
/// that carries no Pulse token yet.
const HOOK_GUARD: &str = "if [ -z \"${__TC_TOK-}\" ]; then\n";
pub fn nested_injection(token: &str) -> NestedInjection {
    // M5 (HookFirst hardening): a hook injection installs into a shell that
    // carries NO Pulse token yet — a shell that already has one (the local
    // shell left in front after a link died) is not the one it was meant
    // for, and must never be handed this episode's token.
    // N9: the history scrub too — a mis-landed injection runs NOTHING in
    // a shell that already has a token (R8 ran the scrub after `fi`).
    let bash = format!(
        "{HOOK_GUARD}{}{}fi\n",
        bash_hooks_body().replace("{TOKEN}", token),
        BASH_HIST_SCRUB
    );
    let zsh = format!("{HOOK_GUARD}{}fi\n", zsh_hooks_body().replace("{TOKEN}", token));
    NestedInjection {
        reader: NESTED_READER.to_string(),
        bash_b64: base64_encode(bash.as_bytes()),
        zsh_b64: base64_encode(zsh.as_bytes()),
        erase_row: None,
        ack_tok: Some(token.to_string()),
    }
}

impl NestedInjection {
    /// The four payload lines, tagged, in the order `NESTED_READER` reads
    /// them: the bash body split in half, the zsh body, the erase row.
    ///
    /// The split point is arbitrary BY DESIGN — base64 is ASCII, so any byte
    /// index is a char boundary and the reader's rejoin is byte-exact.
    /// Halving keeps both lines far under `NESTED_LINE_MAX` with room for the
    /// hook body to keep growing.
    pub fn payload_lines(&self) -> [String; 4] {
        let (a, b) = self.bash_b64.split_at(self.bash_b64.len() / 2);
        let row = self.erase_row.map(|r| r.to_string()).unwrap_or_default();
        let [tb, tc, tz, te] = NESTED_TAGS;
        // M9: each body's completeness proof rides the last line.
        let (bs, zs) = (posix_cksum(self.bash_b64.as_bytes()), posix_cksum(self.zsh_b64.as_bytes()));
        [
            format!("{tb}{a}"),
            format!("{tc}{b}"),
            format!("{tz}{}", self.zsh_b64),
            format!("{te}{row}|{bs}|{zs}|{}'", self.ack_tok.as_deref().unwrap_or_default()),
        ]
    }
    /// Every line fits its limit: the reader the line editor's
    /// (`READER_LINE_MAX`, R15), the payload lines the canonical-mode one.
    pub fn within_line_limit(&self) -> bool {
        self.reader.len() <= READER_LINE_MAX
            && self.payload_lines().iter().all(|l| l.len() <= NESTED_LINE_MAX)
    }
}

/// M9: the POSIX `cksum` of `data`, as the utility prints it for stdin:
/// "<CRC> <length>". The CRC is CRC-32 (polynomial 0x04C11DB7, most
/// significant bit first, no reflection) over the bytes and then over the
/// length (least significant byte first, only its significant bytes),
/// complemented.
pub fn posix_cksum(data: &[u8]) -> String {
    fn step(mut c: u32, b: u8) -> u32 {
        c ^= (b as u32) << 24;
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
        }
        c
    }
    let mut crc = data.iter().fold(0u32, |c, &b| step(c, b));
    let mut n = data.len();
    while n > 0 {
        crc = step(crc, (n & 0xff) as u8);
        n >>= 8;
    }
    format!("{} {}", !crc, data.len())
}

// Mint a fresh 16-lowercase-hex-char session token (random u64).
pub fn mint_token() -> String {
    let b = Uuid::new_v4();
    let v = u64::from_le_bytes(b.as_bytes()[..8].try_into().unwrap());
    format!("{v:016x}")
}

/// Test seam: the generated ps1 body (no banner), for tests outside this
/// module that run it in a real PowerShell (`session::dot_source`).
#[cfg(test)]
pub(crate) fn tests_render_script(token: &str) -> String {
    render_script(token, false)
}

/// The generated ps1 body for a spawn (testable core of `write_script`).
fn render_script(token: &str, banner: bool) -> String {
    TEMPLATE
        .replace("{BANNER}", if banner { PS_BANNER } else { "" })
        .replace("{TOKEN}", token)
}

/// (Re)write the bootstrap script for a spawn, embedding `token`. `banner`
/// reproduces the suppressed startup logo at the top of the dot-source (see
/// `PS_BANNER`); callers pass `pwsh_banner_for_spawn(!meta.launched_once,
/// &meta.args)` — first-ever spawns only, restores replay the journaled copy.
pub fn write_script(id: Uuid, token: &str, banner: bool) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(bootstrap_dir())?;
    let path = script_path(id);
    std::fs::write(&path, render_script(token, banner))?;
    Ok(path)
}

/// (Re)write the bash rcfile for a WSL spawn, embedding `token`, an
/// optional restore trailing (see `bash_restore_trailing`), and the v0.1.2
/// motd prelude for this spawn's lane (see `WslMotd`). LF line endings —
/// bash rejects CRLF constructs. Same rotate-per-spawn / user-private-ACL /
/// delete-with-terminal lifecycle as the ps1.
pub fn write_bashrc(
    id: Uuid,
    token: &str,
    trailing: Option<&str>,
    motd: WslMotd,
) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(bootstrap_dir())?;
    let path = script_path_bash(id);
    let body = bash_template()
        .replace("{MOTD_PRELUDE}", motd.prelude())
        .replace("{TOKEN}", token)
        .replace("{RESTORE_TRAILING}", trailing.unwrap_or(""));
    std::fs::write(&path, body)?;
    Ok(path)
}

/// (Re)write the cmd PROMPT-value file for a spawn, embedding `token`. The
/// daemon's own `PROMPT` env (if the user customized it machine-wide) is
/// wrapped rather than replaced.
pub fn write_cmd_prompt(id: Uuid, token: &str) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(bootstrap_dir())?;
    let path = script_path_cmd(id);
    let user = std::env::var("PROMPT").ok();
    std::fs::write(&path, cmd_prompt_value(token, user.as_deref()))?;
    Ok(path)
}

pub fn delete_script(id: Uuid) {
    let _ = std::fs::remove_file(script_path(id));
    let _ = std::fs::remove_file(script_path_bash(id));
    let _ = std::fs::remove_file(script_path_cmd(id));
}

#[cfg(test)]
pub(crate) fn test_b64_decode(s: &str) -> Vec<u8> {
    tests::b64_decode(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pwsh pre sends the RAW `$LASTEXITCODE` beside the folded `e` (see
    /// `blocks::tests::a_pwsh_pre_carries_its_raw_native_exit`).
    #[test]
    fn pwsh_pre_sends_the_raw_native_exit() {
        assert!(TEMPLATE.contains("TCEmit 'pre' @{ e = $e; n = $script:TCN; d = $p; x = $lec }"));
    }
    use std::path::Path;

    /// U2: the automount translation — lowercase drive, slashes flipped,
    /// spaces preserved; UNC and relative paths are untranslatable.
    #[test]
    fn wsl_mnt_path_translation() {
        assert_eq!(
            wsl_mnt_path(Path::new("C:\\A B\\c.bashrc")).as_deref(),
            Some("/mnt/c/A B/c.bashrc")
        );
        assert_eq!(
            wsl_mnt_path(Path::new("d:\\x\\y")).as_deref(),
            Some("/mnt/d/x/y")
        );
        assert_eq!(wsl_mnt_path(Path::new("\\\\server\\share\\f")), None);
        assert_eq!(wsl_mnt_path(Path::new("relative\\f")), None);
        assert_eq!(wsl_mnt_path(Path::new("C:")), None);
    }

    /// v0.1.2 WSL banner gating: the three lanes render the right prelude,
    /// none of them can ever touch the distro's once-a-day stamp, and the
    /// prelude runs BEFORE /etc/profile (that ordering is what lets the
    /// exported MOTD_SHOWN suppress update-motd.sh without consuming it).
    #[test]
    fn wsl_motd_prelude_gating() {
        // Banner: hushlogin + inherited-MOTD_SHOWN gates, the stock source
        // chain (update-motd --show-only, run-parts, cache files), and the
        // export that stops the distro script from double-printing.
        let banner = WslMotd::Banner.prelude();
        assert!(banner.starts_with("if [ ! -f ~/.hushlogin ] && [ -z \"$MOTD_SHOWN\" ]; then"));
        assert!(banner.contains("update-motd --show-only"));
        assert!(banner.contains("run-parts /etc/update-motd.d"));
        assert!(banner.contains("cat /run/motd.dynamic /etc/motd"));
        assert!(banner.contains("export MOTD_SHOWN=pulse"));
        // Restore: suppress-without-consuming, nothing printed, inherited
        // values honored (:- default only fills an empty slot).
        let restore = WslMotd::Restore.prelude();
        assert_eq!(restore, "export MOTD_SHOWN=\"${MOTD_SHOWN:-pulse-restore}\"\n");
        // Stock: byte-identical to the pre-v0.1.2 template.
        assert_eq!(WslMotd::Stock.prelude(), "");
        // The hard invariant: NO lane writes the once-a-day stamp (that is
        // the distro script's move, which every non-Stock lane suppresses).
        for p in [banner, restore] {
            assert!(!p.contains(".motd_shown"), "prelude must never touch the stamp");
            assert!(!p.contains("touch "), "prelude must never touch anything");
        }
        // Prelude lands before the /etc/profile sourcing for every lane.
        for motd in [WslMotd::Banner, WslMotd::Restore] {
            let body = bash_template()
                .replace("{MOTD_PRELUDE}", motd.prelude())
                .replace("{TOKEN}", "t")
                .replace("{RESTORE_TRAILING}", "");
            let prelude_at = body.find("MOTD_SHOWN").unwrap();
            let profile_at = body
                .find("if [ -f /etc/profile ]; then . /etc/profile; fi")
                .unwrap();
            assert!(
                prelude_at < profile_at,
                "{motd:?} prelude must precede /etc/profile"
            );
            assert!(!body.contains('\r'), "bash rejects CRLF");
        }
    }

    /// r2-04 — the shell-side contract of the remote-history report: in
    /// BOTH hook bodies and BOTH deliveries; called ONCE, from the prompt
    /// hook, right after the prompt counter moved (the first prompt is the
    /// first moment bash has loaded `$HISTFILE` — never the rcfile); and
    /// read-only: it asks the shell's own history builtin and writes,
    /// deletes, exports and types nothing.
    #[test]
    fn hist_snippet_goldens() {
        let bash = bash_hooks_body();
        let zsh = zsh_hooks_body();
        let rc = bash_template();
        let inj = nested_injection("cafebabe12345678");
        for (name, body) in [("bash", &bash), ("zsh", &zsh), ("rcfile", &rc)] {
            assert_eq!(body.matches("__tc_hrep() {").count(), 1, "{name}: one reporter");
            assert_eq!(body.matches(HIST_PRE).count(), 1, "{name}: one call");
            assert_eq!(body.matches("__tc_hrep;").count(), 1, "{name}: called from nowhere else");
            let pre_at = body.find("__tc_pre() {").expect("prompt hook");
            let pre_end = pre_at + body[pre_at..].find("\n}\n").expect("hook end");
            let inc_at = body.find("__TC_N=$((__TC_N+1))").expect("counter");
            let call_at = body.find(HIST_PRE).unwrap();
            assert!(
                pre_at < inc_at && inc_at < call_at && call_at < pre_end,
                "{name}: called inside the prompt hook, after the counter"
            );
            assert!(body.contains("__tc_emit hist "), "{name}: the verb");
            // Read-only, and nothing kept: no history edit, no file, no
            // option, no export.
            let f = &body[body.find("__tc_hrep() {").unwrap()..];
            let f = &f[..f.find("\n}\n").unwrap()];
            let redirect_out = [" ", ">", " "].concat();
            let append_out = [">", ">"].concat();
            for bad in [
                "history -", "fc -W", "fc -A", "fc -R", "fc -p", "HISTFILE", "export", "setopt", "shopt", "stty",
                redirect_out.as_str(), append_out.as_str(),
            ] {
                assert!(!f.contains(bad), "{name}: the reporter must not contain {bad:?}");
            }
            assert!(f.contains(&format!("tail -c {}", HIST_MAX_BYTES + 1)), "{name}: newest bytes, one past the cap");
            assert!(f.contains("command -p id -un"), "{name}: the real user, not a stale $USER");
        }
        assert!(bash.contains(&format!("HISTTIMEFORMAT= builtin history {HIST_COUNT} ")), "bash: numbered, no timestamps");
        assert!(bash.contains(r#"\"h\":\"$(__tc_json_str "${HOSTNAME-}")"#), "bash: its host");
        assert!(zsh.contains(&format!("fc -l -{HIST_COUNT} ")), "zsh: fc, not the 16-entry `history`");
        assert!(zsh.contains(r#"\"h\":\"$(__tc_json_str "${HOST-}")"#), "zsh: its host");
        assert!(!zsh.contains("builtin history"));
        // The injection that carries both still fits the tty's line budget.
        assert!(inj.within_line_limit(), "the nested injection outgrew the canonical-mode cap");
    }

    /// remote-completion — the shell-side contract: the lister is in BOTH
    /// hook bodies and in BOTH deliveries, it is bounded, and the query lane
    /// is quiet, bash-only, and invisible to every record Pulse keeps.
    #[test]
    fn comp_snippet_goldens() {
        let bash = bash_hooks_body();
        let zsh = zsh_hooks_body();
        let rc = bash_template();

        // ONE lister, in every POSIX body and in both deliveries — the login
        // rcfile (the shell Pulse spawned) and the nested injection (a shell
        // it watched being opened). A second copy would drift.
        for (name, body) in [("bash", &bash), ("zsh", &zsh), ("rcfile", &rc)] {
            assert!(body.contains("__tc_comp() {"), "{name}: no lister");
            // Truncation is judged in BYTES, one byte past the cap, with the
            // trailing newline kept: a cut on a line boundary or through a
            // multibyte name must still read as over-cap, never as complete.
            assert!(
                body.contains(&format!("head -c {} 2>/dev/null; echo x)", COMP_MAX_BYTES + 1))
                    && body.contains("command -p wc -c")
                    && body.contains(&format!("-gt {COMP_MAX_BYTES} ]"))
                    && !body.contains("${#l}"),
                "{name}: the listing cap must be checked exactly, in bytes"
            );
            assert!(
                body.contains("command -p ls -A -p -L --"),
                "{name}: the listing must include dotfiles (-A), mark dirs (-p) \
                 and resolve symlinks (-L), via command -p"
            );
            assert!(
                body.contains(&format!("head -c {}", COMP_MAX_BYTES + 1)),
                "{name}: the payload byte cap (read one past, to see a cut) is the only bound on the channel"
            );
            assert!(body.contains("__tc_emit comp "), "{name}: no comp verb");
            // The SHELL resolves `~` and relative requests: the GUI must
            // never guess a remote $HOME.
            assert!(body.contains("d=${HOME-}"), "{name}: ~ must resolve shell-side");
            assert!(body.contains("d=${PWD%/}/$d"), "{name}: relative must anchor at $PWD");
            // Prefetch: on a cwd CHANGE only — never a filesystem operation
            // at every prompt (a dead mount would then hang every prompt).
            assert!(
                body.contains(r#"if [ "$PWD" != "$__TC_CD" ]; then __TC_CD=$PWD; __tc_comp ""; fi"#),
                "{name}: the prefetch must be cwd-change gated"
            );
            assert!(body.contains("__TC_CD="), "{name}: the prefetch latch is uninitialized");
            // Exactly one `ls` per emission, and exactly one emission per
            // call: the listing is never built by a per-entry fork.
            assert_eq!(body.matches("command -p ls").count(), 1, "{name}: one ls");
            assert_eq!(body.matches("__tc_emit comp ").count(), 2, "{name}: trunc + full");
            // The lister is invoked from the prefetch, plus the query reader
            // where one exists (bash) — nowhere else.
            let want = if name == "zsh" { 1 } else { 2 };
            assert_eq!(
                body.matches("__tc_comp ").count(),
                want,
                "{name}: unexpected lister call sites"
            );
        }

        // The QUERY lane is bash-only: zsh ships `histignorespace` off and
        // has no `history -d`, and turning the option on would change how the
        // USER's own commands are recorded.
        assert!(bash.contains("__tc_cq() {"), "bash has no query reader");
        assert!(!zsh.contains("__tc_cq"), "zsh must never be typed into");
        assert!(comp_query_supported("bash") && !comp_query_supported("zsh"));

        // QUIET, by the same three mechanisms `nesthook` uses.
        assert!(COMP_READER.starts_with(' '), "leading space (ignorespace) missing");
        assert!(COMP_READER.len() <= 16, "the trigger must not be able to wrap");
        assert!(COMP_READER.trim() == "__tc_cq");
        assert!(bash.contains("stty -echo"), "the request would be echoed");
        assert!(bash.contains("builtin history -d"), "history scrub missing");
        assert!(
            bash.contains("case $h in *__tc_cq*)"),
            "the scrub must only ever delete OUR line"
        );
        // ...and the latch is disarmed FIRST, or the DEBUG trap would open a
        // block for Pulse's own plumbing: the query would land in the
        // sidebar, the block history and the Ctrl-R corpus.
        let body_at = bash.find("__tc_cq() {").unwrap();
        let rc = bash[body_at..].find("__tc_rc=$?").unwrap();
        let disarm = bash[body_at..].find("__tc_at_prompt=0").unwrap();
        let stty = bash[body_at..].find("stty -echo").unwrap();
        assert!(rc < disarm, "`$?` must be captured before anything clobbers it");
        assert!(disarm < stty, "the exec latch must be disarmed before anything else");
        // ...and handed back, so a `$?`-colored prompt does not turn green
        // because someone pressed Tab. Both names are `__tc_`-prefixed so
        // `__tc_debug`'s guard filters them while the latch is still armed.
        assert!(bash[body_at..].contains("return $__tc_rc"));
        for stmt in ["local __tc_rc", "rc=$?"] {
            assert!(
                !bash[body_at..].contains(&format!("local {stmt}")),
                "a `local` assignment would slip the exec-latch name guard"
            );
        }
        // zsh's preexec filters our plumbing by name for the same reason.
        assert!(zsh.contains("case ${1## } in __tc_*) return ;; esac"));

        // The request + erase ride the invisible payload lines as tagged DATA:
        // a base64 path and a bare row number (empty ⇒ nothing is erased ⇒
        // the line honestly stays visible). Neither is ever executed.
        let [req, erase] = comp_query_payload("/root/src", Some(7));
        let b64 = req.strip_prefix(COMP_Q_TAG).expect("the request line is tagged");
        assert_eq!(String::from_utf8(b64_decode(b64)).unwrap(), "/root/src");
        assert_eq!(erase, format!("{COMP_E_TAG}7"));
        assert_eq!(comp_query_payload("/root", None)[1], COMP_E_TAG);
        // The tags are what keep a stray payload line inert at a prompt
        // (a comment) and what the reader keys on to stop at a foreign line.
        assert!(COMP_Q_TAG.starts_with(" #") && COMP_E_TAG.starts_with(" #"));
        let body = &bash[bash.find("__tc_cq() {").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(!body.contains("eval"), "the query reader must never eval what it reads");
        assert!(body.contains(&format!("' {}'*)", COMP_Q_TAG.trim_start())));
        assert!(body.contains(&format!("' {}'*)", COMP_E_TAG.trim_start())));
        for l in comp_query_payload(&"/x".repeat(512), Some(1)) {
            assert!(l.len() <= NESTED_LINE_MAX, "a payload line blew the tty cap");
            assert!(!l.contains('\n') && !l.contains('\r'), "a typed line must be ONE line");
        }
    }

    /// nested-shell-hooks — the injection payload contract. Everything a
    /// nested shell needs is in the SAME hook body the login rcfile uses
    /// (one body, zero drift), the family switch is decided by the shell
    /// itself, and every line fits the canonical-mode cap.
    #[test]
    fn nested_injection_goldens() {
        let inj = nested_injection("cafebabe12345678");

        // Line-length: the reader line runs at a readline prompt (raw mode),
        // but the payload lines are read by the `read` builtin with the tty
        // back in CANONICAL mode, where the line discipline SILENTLY drops
        // anything past N_TTY_BUF_SIZE (4096). Everything stays under
        // NESTED_LINE_MAX with room to spare.
        assert!(inj.within_line_limit(), "a line exceeded the canonical-mode cap");
        for l in std::iter::once(inj.reader.clone()).chain(inj.payload_lines()) {
            assert!(l.len() <= NESTED_LINE_MAX, "line too long: {}", l.len());
            assert!(!l.contains('\n') && !l.contains('\r'), "a typed line must be ONE line");
        }
        // The erase row is filled in at SEND time (the row is only knowable
        // once the echo has landed); an un-sent injection carries none, and
        // an empty one still occupies its payload line so the reader's fourth
        // `read` always has something to consume.
        assert_eq!(inj.erase_row, None, "the erase must be composed at send time");
        assert_eq!(inj.payload_lines().len(), 4);
        // The bash body is FRAMED across two lines and rejoins byte-exact —
        // the reader concatenates before decoding, so the split point is
        // arbitrary and the ARITY is what has to be fixed.
        let lines = inj.payload_lines();
        let untag = |l: &str, t: &str| l.strip_prefix(t).expect("tagged").to_string();
        assert_eq!(
            untag(&lines[0], NESTED_TAGS[0]) + &untag(&lines[1], NESTED_TAGS[1]),
            inj.bash_b64
        );
        assert_eq!(untag(&lines[2], NESTED_TAGS[2]), inj.zsh_b64);
        assert_eq!(
            lines[3],
            format!("{}|{}|{}|cafebabe12345678'", NESTED_TAGS[3], posix_cksum(inj.bash_b64.as_bytes()), posix_cksum(inj.zsh_b64.as_bytes())),
            "no row ⇒ an empty row ⇒ nothing is erased; then each body's cksum, then (R13) the note's token (R11: inside the line's closing quote)"
        );
        assert!(inj.reader.contains("${BASH_VERSION-}") && inj.reader.contains("${ZSH_VERSION-}"), "family tests safe under set -u");
        assert_eq!(
            inj.reader.matches("read -r").count(),
            inj.payload_lines().len(),
            "every payload line must be consumed in every shell branch"
        );
        let with_erase = NestedInjection {
            erase_row: Some(12),
            ..inj.clone()
        };
        assert!(with_erase.within_line_limit());
        assert!(with_erase.payload_lines()[3].starts_with(&format!("{}12|", NESTED_TAGS[3])));
        // The erase is a ROW the shell formats itself — digits only — not a
        // blob it evaluates.
        assert!(
            inj.reader.contains(r#"__qr=${__qe%%|*};__qe=${__qe#*|};case $__qr in ''|*[^0-9]*);;*)printf '\033[%s;1H\033[J' "$__qr";;esac"#),
            "the erase must be a digits-only row the shell formats"
        );

        // NOTHING UNTAGGED IS EVER EVALUATED (the H2-shaped desync). Exactly
        // one eval, and the only string it can see is `__qh`, which is
        // reset first and assigned ONLY inside the four nested tag cases.
        assert_eq!(inj.reader.matches("eval").count(), 1, "one eval, of the body only");
        assert!(inj.reader.contains(r#"[ "$__qs" = "$__qk" ]&&__qd=$(printf %s "$__qh"|base64 -d 2>/dev/null)&&[ -n "$__qd" ]&&{ "#));
        let reset = inj.reader.find("__qh=;").expect("the body string is reset first");
        let first_read = inj.reader.find("read -r").unwrap();
        assert!(reset < first_read, "a stale __qh must never survive into the eval");
        let [tb, tc, tz, te] = NESTED_TAGS;
        let gate = format!(
            "case $__qb in \"{tb}\"*)case $__qc in \"{tc}\"*)case $__qz in \"{tz}\"*)case $__qe in \"{te}\"*)"
        );
        let gate_at = inj.reader.find(&gate).expect("all four tags gate the body");
        let gate_end = inj.reader[gate_at..].find(";;esac;;esac;;esac;;esac;").unwrap() + gate_at;
        for (i, _) in inj.reader.match_indices("__qh=$").chain(inj.reader.match_indices("__qh=${")) {
            assert!(
                gate_at < i && i < gate_end,
                "__qh may only be assigned inside the tag gate (offset {i})"
            );
        }
        // ...and the first line decides whether the other three are read at
        // all: a line that is not ours stops the reader without swallowing
        // any more of the user's input.
        assert!(
            inj.reader.contains(&format!(
                "IFS= read -r __qb;case $__qb in \"{tb}\"*)IFS= read -r __qc;IFS= read -r __qz;IFS= read -r __qe;;esac"
            )),
            "lines 2-4 must only be read after line 1 proved to be ours"
        );
        // R11 (A2, Astra 10): every payload line that lands at a live prompt
        // is the `:` no-op with ONE quoted argument — in bash and in zsh
        // (whose interactive shells take `#` as a word, not a comment: R10's
        // ` #pb:<b64>` went to zsh's command-not-found handler whole, and an
        // unquoted `#` is a bad pattern under EXTENDED_GLOB; the erase
        // line's `|` was a pipeline). The body lines close their quote right
        // after the tag: what follows is base64, no shell metacharacter or
        // (extended) glob character among it; the erase line is quoted to its
        // end. Never base64 run as a command, never a handler's argument.
        for t in &NESTED_TAGS[..3] {
            assert!(t.starts_with(" : ' #p") && t.ends_with(":'"), "{t:?}");
        }
        assert!(NESTED_TAGS[3] == " : ' #pe:" && lines[3].ends_with('\''), "the erase line is quoted to its end");
        let b64ish = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b));
        assert!(b64ish(&untag(&lines[0], NESTED_TAGS[0])) && b64ish(&untag(&lines[1], NESTED_TAGS[1])) && b64ish(&untag(&lines[2], NESTED_TAGS[2])));
        assert!(!lines[3][NESTED_TAGS[3].len()..lines[3].len() - 1].contains('\''), "one quoted word");

        // Quiet by construction: leading space (HISTCONTROL=ignorespace) and
        // echo suppressed around the payload read.
        assert!(inj.reader.starts_with(' '), "leading space (ignorespace) missing");
        assert!(inj.reader.contains("stty -echo"), "payload would be echoed");
        assert!(inj.reader.contains("stty echo"), "echo must be restored");
        let off = inj.reader.find("stty -echo").unwrap();
        let on = inj.reader.rfind("stty echo").unwrap();
        let evl = inj.reader.find("eval").unwrap();
        assert!(off < on && on < evl, "echo must be restored BEFORE the eval runs");

        // The erase runs BEFORE the body and for EVERY family — a shell we
        // cannot hook still gets its screen cleaned up.
        let erase_at = inj.reader.find("printf '\\033[%s;1H").unwrap();
        let fam_at = inj.reader.find("${BASH_VERSION-}").unwrap();
        assert!(erase_at < fam_at && erase_at < evl, "the erase must run before the hook body");
        // ...and the reader line itself is POSIX: no [[ ]], no (( )), no
        // arrays — it has to PARSE in dash/busybox sh before that shell can
        // tell us it is not bash.
        for bashism in ["[[", "((", "=~", "$'", "<("] {
            assert!(!inj.reader.contains(bashism), "reader line is not POSIX: {bashism}");
        }

        // Both bodies carry THIS injection's own token and the full hook
        // grammar the scanner pins.
        let bash = String::from_utf8(b64_decode(&inj.bash_b64)).unwrap();
        let zsh = String::from_utf8(b64_decode(&inj.zsh_b64)).unwrap();
        for body in [&bash, &zsh] {
            assert!(body.contains("__TC_TOK='cafebabe12345678'"), "token missing");
            assert!(body.contains(r"'\033]7717;%s;%s;%s\007'"), "hook grammar missing");
            assert!(body.contains(r"'\033]9;9;%s\007'"), "cwd report missing");
            assert!(body.contains("133;A") && body.contains("133;B"), "prompt markers missing");
            assert!(body.contains("__tc_emit init "), "init announce missing");
            assert!(body.contains("__tc_emit exec "), "exec hook missing");
            assert!(body.contains("__tc_emit pre "), "pre hook missing");
            assert!(!body.contains("{TOKEN}"), "unsubstituted placeholder");
        }
        // The bash body is the SHIPPED hook body verbatim (no second copy to
        // drift), then the history scrub, both inside the M5/N9 "no token
        // yet" guard.
        assert!(
            bash == format!("{HOOK_GUARD}{}{BASH_HIST_SCRUB}fi\n", bash_hooks_body().replace("{TOKEN}", "cafebabe12345678")),
            "the injected bash body must be the SHIPPED bash hook body verbatim"
        );
        assert!(bash.contains("builtin history -d"), "history scrub missing");
        assert!(
            bash.contains("case $h in *__pulse_b*)"),
            "the scrub must only ever delete OUR line"
        );
        // ...and NOT the login-chain/motd prelude: a nested shell already ran
        // its own profile, and re-printing a motd under `sudo su` would be a
        // visible lie.
        assert!(!bash.contains("/etc/profile"), "nested payload must not re-source the profile");
        assert!(!bash.contains("MOTD_SHOWN"), "nested payload must not print a motd");
        assert!(!zsh.contains("/etc/profile"));
        // zsh rides its own hook arrays, never bash's PROMPT_COMMAND/DEBUG.
        assert!(zsh.contains("precmd_functions") && zsh.contains("preexec_functions"));
        assert!(!zsh.contains("PROMPT_COMMAND") && !zsh.contains("__tc_debug"));
        assert!(bash.contains("PROMPT_COMMAND") && bash.contains("__tc_debug\" DEBUG"));

        // A fresh injection mints nothing by itself — the token is the
        // caller's, and two tokens give two different payloads (no reuse of a
        // dead shell's token).
        let other = nested_injection("0123456789abcdef");
        assert_ne!(other.bash_b64, inj.bash_b64);
        assert_eq!(other.reader, inj.reader, "the reader line is token-free");
    }

    /// Round-trip helper: decode our own base64 so the goldens above assert
    /// on the bytes the remote shell will actually eval.
    pub(crate) fn b64_decode(s: &str) -> Vec<u8> {
        const AL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        let mut acc = 0u32;
        let mut bits = 0u32;
        for c in s.bytes() {
            if c == b'=' {
                break;
            }
            let v = AL.iter().position(|a| *a == c).expect("base64 alphabet") as u32;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
            }
        }
        out
    }

    /// N9: the reader lines earlier builds typed are still Pulse's own
    /// noise — the ACTUAL v0.1.22/round-7 and round-8 lines, whole or cut
    /// by the shell's record (an upgraded journal's typed splice is not
    /// refused over them). A user command is not.
    #[test]
    fn past_reader_lines_are_still_recognized() {
        for r in PAST_NESTED_READERS.iter().copied().chain([NESTED_READER.as_str()]) {
            assert!(is_nested_reader(r), "whole: {}", &r[..40]);
            assert!(is_nested_reader(&r[..r.len() * 2 / 3]), "cut: {}", &r[..40]);
        }
        assert!(R7_READER.contains("eval \"$(printf %s \"$__pulse_h\"|base64 -d"), "premise: the actual R7 line");
        assert!(R8_READER.contains("cksum 2>/dev/null)\" = \"$__pulse_k\" ]&&eval"), "premise: the actual R8 line");
        assert!(R9_READER.contains("*[!0-9]*") && R9_READER.contains("case $- in *a*)set +a"), "premise: the actual R9 line");
        assert!(!is_nested_reader("stty -echo; read -r x; echo $x"));
    }

    /// N9: under `set -a` the reader's staging (the encoded body carries the
    /// token) is never exported: allexport is off while it stages and is
    /// restored for the body only.
    #[test]
    fn the_reader_never_exports_its_staging() {
        let r = NESTED_READER.as_str();
        let off = r.find("case $- in *a*)set +a;__qa=1;;*)__qa=;;esac;").expect("allexport off first");
        assert!(off < r.find("read -r").unwrap(), "before anything is read");
        let unset = r.find("{ unset __qb __qc __qz __qe __qh __qr __qk __qs __qt;").expect("staging gone before the body");
        let restore = r.find("[ -n \"$__qa\" ]&&set -a;eval").expect("restored for the body only");
        assert!(unset < restore);
        assert!(r.ends_with("[ -n \"${__qa-}\" ]&&set -a;unset __qa"), "restored on every path");
    }

    /// M9: `posix_cksum` is the utility's — vectors printed by the cksum of
    /// the disposable test distro (busybox), the multi-byte length included.
    #[test]
    fn posix_cksum_is_the_utilitys() {
        assert_eq!(posix_cksum(b""), "4294967295 0");
        assert_eq!(posix_cksum(b"abc"), "1219131554 3");
        assert_eq!(posix_cksum(b"hello world"), "1135714720 11");
        assert_eq!(posix_cksum(&[0u8; 300]), "351385237 300");
        assert_eq!(posix_cksum(&[7u8; 70000]), "638236592 70000");
    }

    /// M9: each family's body is evaluated only when it arrived WHOLE. The
    /// completeness line carries the row, then the bash body's cksum, then
    /// the zsh body's; bash compares what it read against the FIRST, zsh
    /// against the second, and the one eval needs that equality. A body
    /// with its tail cut (the tag survives) no longer has its sum. (The
    /// reader's real behaviour — complete, truncated, no sums, no cksum, in
    /// bash and zsh — is checked live in the disposable distro: r8-M9.)
    #[test]
    fn a_body_is_evaluated_only_when_it_arrived_whole() {
        let mut inj = nested_injection("cafebabe12345678");
        inj.erase_row = Some(9);
        let e = inj.payload_lines()[3].clone();
        let sums = e.strip_prefix(NESTED_TAGS[3]).and_then(|s| s.strip_suffix('\'')).expect("tagged, quoted to its end");
        let (row, rest) = sums.split_once('|').expect("row|bash|zsh|tok");
        let (b, rest) = rest.split_once('|').expect("bash|zsh|tok");
        let (z, tok) = rest.split_once('|').expect("zsh|tok");
        assert_eq!(tok, "cafebabe12345678", "R13: the note's token last");
        assert_eq!(row, "9");
        assert_eq!(b, posix_cksum(inj.bash_b64.as_bytes()), "the bash body's sum first");
        assert_eq!(z, posix_cksum(inj.zsh_b64.as_bytes()), "the zsh body's second");
        assert!(
            inj.reader.contains(r#"[ -n "${BASH_VERSION-}" ]&&__qh=${__qb#" : ' #pb:'"}${__qc#" : ' #pc:'"}&&__qk=${__qe%%|*}"#),
            "bash checks against the first sum"
        );
        assert!(
            inj.reader.contains(r#"[ -n "${ZSH_VERSION-}" ]&&__qh=${__qz#" : ' #pz:'"}&&__qk=${__qe#*|}"#),
            "zsh against the second"
        );
        assert!(
            inj.reader.contains(r#"__qe=${__qe#" : ' #pe:"};__qe=${__qe%"'"};__qr=${__qe%%|*}"#),
            "R11: the erase line's tag and closing quote are stripped before the row and sums are split"
        );
        // N9: a well-formed expected sum, a SUCCESSFUL cksum equal to it, a
        // successful non-empty decode — only then the one eval.
        let proof = r#"case $__qk in [0-9]*' '[0-9]*)__qs=$(printf %s "$__qh"|cksum 2>/dev/null)&&[ "$__qs" = "$__qk" ]&&__qd=$(printf %s "$__qh"|base64 -d 2>/dev/null)&&[ -n "$__qd" ]&&{ "#;
        let guard = inj.reader.find(proof).expect("the eval needs the proof");
        let evl = inj.reader.find("eval").expect("eval");
        assert!(guard < evl && inj.reader[guard..evl].matches(";;").count() == 0, "the only eval is inside the proven branch");
        assert_eq!(inj.reader.matches("eval").count(), 1);
        let cut = &inj.bash_b64[..inj.bash_b64.len() - 40];
        assert_ne!(posix_cksum(cut.as_bytes()), b, "a truncated body does not have its sum");
    }

    /// M5: a hook injection installs only into a shell that has NO Pulse
    /// token yet — it can never hand this episode's token to a shell that
    /// already carries one (the local shell left in front). And the token
    /// Pulse's hooks set is never exported: a child shell (`set -a`, or any
    /// later `export`) does not inherit it, so it never passes a guard.
    #[test]
    fn hooks_never_retoken_a_shell_and_never_export_the_token() {
        let inj = nested_injection("cafebabe12345678");
        for (sh, b64) in [("bash", &inj.bash_b64), ("zsh", &inj.zsh_b64)] {
            let body = String::from_utf8(b64_decode(b64)).unwrap();
            assert!(body.starts_with("if [ -z \"${__TC_TOK-}\" ]; then\n"), "{sh}: the body starts with the no-token guard");
            let assign = body.find("__TC_TOK='cafebabe12345678'").unwrap();
            let fi = body.find("\nfi\n").unwrap();
            assert!(assign < fi, "{sh}: the token is set only inside the guard");
            // N9: NOTHING after the guard — the bash history scrub included.
            assert!(body.ends_with("fi\n") && body.rfind("\nfi\n") == Some(body.len() - 4), "{sh}: nothing runs outside the guard");
        }
        let bash = String::from_utf8(b64_decode(&inj.bash_b64)).unwrap();
        assert!(bash.find("__tc_hscrub").unwrap() < bash.len() - 4, "the scrub runs inside the guard");
        assert!(BASH_HOOKS.starts_with("__TC_TOK='{TOKEN}'; export -n __TC_TOK 2>/dev/null;"), "bash: un-exported right after it is set");
        assert!(ZSH_HOOKS.starts_with("__TC_TOK='{TOKEN}'; typeset +x __TC_TOK 2>/dev/null;"), "zsh: un-exported right after it is set");
    }

    /// U4: template/quoting goldens — token substitution, hook grammar bytes,
    /// restore trailing with an embedded single quote in the cwd.
    #[test]
    fn bash_template_goldens() {
        let body = bash_template()
            .replace("{MOTD_PRELUDE}", "")
            .replace("{TOKEN}", "0123456789abcdef");
        assert!(body.contains("__TC_TOK='0123456789abcdef'"));
        // Login-shell emulation (banner-visibility fix): /etc/profile first,
        // then bash's own login order — first existing of bash_profile /
        // bash_login / profile — with ~/.bashrc strictly a no-profile
        // fallback. The rc replaces a LOGIN shell; --rcfile can't be
        // combined with -l, so the chain lives here.
        let profile_at = body.find("if [ -f /etc/profile ]; then . /etc/profile; fi").unwrap();
        let chain_at = body
            .find("if [ -f ~/.bash_profile ]; then . ~/.bash_profile\nelif [ -f ~/.bash_login ]; then . ~/.bash_login\nelif [ -f ~/.profile ]; then . ~/.profile\nelif [ -f ~/.bashrc ]; then . ~/.bashrc\nfi")
            .unwrap();
        let tok_at = body.find("__TC_TOK=").unwrap();
        assert!(profile_at < chain_at && chain_at < tok_at,
            "login chain precedes hook installation");
        // The hook grammar bytes the scanner pins.
        assert!(body.contains(r"'\033]7717;%s;%s;%s\007'"));
        assert!(body.contains(r"'\033]9;9;%s\007'"));
        // PATH-shadow hardening (Warp-tier1): every per-prompt/per-command
        // external the hooks depend on is called via `command -p` so a
        // clobbered/shadowed $PATH cannot break or spoof our block hooks. The
        // hex emitter's `od`/`tr` and the pre-hook drain's `sleep` are the only
        // externals; everything else is a shell builtin. Guard against a
        // regression that reintroduces a bare call.
        assert!(body.contains("command -p od -v -An -tx1 | command -p tr -d ' \\n'"));
        assert!(body.contains("command -p sleep 0.015"));
        assert!(!body.contains(" od -v -An -tx1 | tr "), "bare od|tr regressed");
        // Idempotent per-prompt PS1 wrap: 133;A prefix, 133;B suffix.
        assert!(body.contains(r#"PS1="\[\033]133;A\007\]${PS1-}\[\033]133;B\007\]""#));
        // r2-08: the wrap rides `__tc_arm` — the LAST element — so a theme
        // that rebuilds PS1 in its own PROMPT_COMMAND (starship) is wrapped
        // too; from `__tc_pre`, the first, it was overwritten every prompt.
        let arm = &body[body.find("__tc_arm() {").unwrap()..];
        assert!(arm[..arm.find("\n}").unwrap()].contains(r"'\[\033]133;A\007\]'*"));
        assert!(body.contains(r"'\[\033]133;A\007\]'*"));
        // ARRAY-AWARE install (v0.1.1, the systemd-257 osc-context clobber):
        // an array PROMPT_COMMAND keeps every foreign element, spliced
        // ours-first (exit-code capture) / arm-LAST (foreign elements must
        // never run after the latch arms). VERSION-GATED on BASH_VERSINFO
        // >= 5.1 (M1: only 5.1+ executes every array element — on ≤ 5.0 the
        // array install would drop __tc_arm; the string branch's element-[0]
        // flatten is the honest fallback there).
        assert!(body.contains(
            "if (( BASH_VERSINFO[0]*100+BASH_VERSINFO[1] >= 501 )) && [[ \"$(declare -p PROMPT_COMMAND 2>/dev/null)\" == 'declare -a'* ]]; then"
        ));
        assert!(body.contains(
            "PROMPT_COMMAND=(__tc_pre \"${PROMPT_COMMAND[@]}\" __tc_arm)"
        ));
        // String branch splices __tc_arm after a NEWLINE (L4): a trailing
        // `;`, `# comment`, or newline in a user value can no longer
        // syntax-error the render nor comment out the arm. r2-08: each of
        // our elements runs only where `__TC_TOK` is set — an EXPORTED
        // PROMPT_COMMAND reaches child shells (tmux, a typed `bash`), which
        // printed "__tc_pre: command not found" at every prompt — and a
        // value that already carries them (inherited) is left as it is.
        assert!(body.contains(
            "PROMPT_COMMAND='${__TC_TOK:+__tc_pre}'${PROMPT_COMMAND:+$'\\n'$PROMPT_COMMAND}$'\\n''${__TC_TOK:+__tc_arm}'"
        ));
        assert!(body.contains("case ${PROMPT_COMMAND-} in *'${__TC_TOK:+__tc_pre}'*) ;; *)"));
        // One-shot DEBUG-trap latch + the own-plumbing name guard (the ^C
        // spurious-exec fix — probe wsl_composer_semantics pins it live).
        // r2-08: a DEBUG trap the user's rc set (starship's) is CHAINED —
        // it runs first, as before, then ours — never replaced. With none,
        // ours is exactly `__tc_debug`, one line: bash-preexec, installing
        // after us, re-reads `trap -p DEBUG` LINE BY LINE (a leading newline
        // there made it re-arm our trap over its own).
        assert!(body.contains("__tc_t() { trap -- \"${3:+$3\n}__tc_debug\" DEBUG; }; eval \"__tc_t $(trap -p DEBUG)\""));
        assert!(body.contains("case ${FUNCNAME[1]-}:$BASH_COMMAND in __tc_*|:__tc_*|:'${__TC_TOK:+__tc_'*) ;; *)"));
        // New-history witness (v0.1.1): __tc_arm decides PARTICIPATION
        // (__tc_wit) — history usable AND numeric non-zero HISTSIZE (M2), so
        // HISTSIZE=0 / history-off never suppress all exec (the fallback
        // path always emits AND consumes the latch). When active, a
        // no-new-entry DEBUG fire (foreign precmd, bind -x) emits nothing,
        // with the ignoredups escape (history 1 still starts with
        // $BASH_COMMAND ⇒ a real repeated SIMPLE command).
        assert!(body.contains(
            "if [[ -o history ]] && [[ ${HISTSIZE:-500} =~ ^-?[0-9]+$ ]] && (( ${HISTSIZE:-500} != 0 )); then"
        ));
        assert!(body.contains("__tc_wit=1; __tc_hist; __tc_hn=$__tc_hk"));
        assert!(body.contains(
            "if [ \"$__tc_wit\" = 1 ] && [ \"$__tc_hk\" = \"$__tc_hn\" ]; then"
        ));
        // r2-08: one `history 1` read gives both the entry number and its
        // text, past the number's flag column (`  123* cmd` for an edited
        // entry — the old `${c#*[0-9]  }` kept the `123* ` in the label).
        assert!(body.contains("__tc_hk=${h%%[!0-9]*}; h=${h#\"$__tc_hk\"}; h=${h#?}; __tc_hc=${h# }"));
        // r2-08: no new history entry and no prefix match is NOT proof of
        // a foreign command — see `STRUCTURAL`.
        assert!(body.contains("case $c in \"$1\"*) ;; *) STRUCTURAL ;; esac".replace("STRUCTURAL", STRUCTURAL).as_str()));
        // The witness-off / miss paths ALWAYS reach the emit (latch consumed
        // first — never left armed into a running command; the tc-run
        // injection hazard). The $BASH_COMMAND fallback label survives.
        assert!(body.contains("[ -n \"$c\" ] || c=$1"));
        // No CRLF (bash chokes on \r in constructs).
        assert!(!body.contains('\r'));
    }

    /// r2-08: the history witness's second chance. Under the stock
    /// `HISTCONTROL=ignoreboth` a space-led command (` claude`, ` sudo su`)
    /// adds no entry, a REPEATED one adds none either, and a repeated
    /// aliased one (Ubuntu aliases `ls`) or compound one (`time make`) has a
    /// `$BASH_COMMAND` that is no prefix of the entry — the witness dropped
    /// them all: no block, the composer armed over a running command. What
    /// the witness guards against is a FOREIGN command firing the armed
    /// trap: a PROMPT_COMMAND element that runs after `__tc_arm` (or before
    /// `__tc_pre`), or a `bind -x` key. So, for the DEBUG path only (`$2`),
    /// the command is the user's when no `bind -x` is running
    /// (`READLINE_LINE` is set only there) and PROMPT_COMMAND still begins
    /// with our pre and ends with our arm — nothing foreign can run while
    /// armed — and it is labelled with `$BASH_COMMAND`. Anything else is
    /// still dropped (never a phantom): a runtime-appended element, or
    /// bash-preexec's own wrapping (which keeps space-led lines in history).
    const STRUCTURAL: &str = r#"[ "${2-}" ] && [ -z "${READLINE_LINE+x}" ] && case ${PROMPT_COMMAND[*]-} in __tc_pre*__tc_arm|'${__TC_TOK:+__tc_pre}'*'${__TC_TOK:+__tc_arm}') c=$1 ;; *) false ;; esac || return"#;

    /// The body of shell function `name` in a hook body.
    fn func<'a>(body: &'a str, name: &str) -> &'a str {
        let at = body.find(&format!("\n{name}() {{\n")).unwrap_or_else(|| panic!("no {name}"));
        let f = &body[at + 1..];
        &f[..f.find("\n}\n").unwrap() + 2]
    }

    /// r2-08, the bash hooks against the shell around them (executed in real
    /// bash by the `hook_semantics` probe; pinned here):
    ///   - `__tc_pre` runs FIRST in PROMPT_COMMAND and hands the user's `$?`
    ///     back (`return $e`): the elements after it — starship's
    ///     `starship_precmd`, any theme reading `$?` — saw `__tc_pre`'s own 0
    ///     and drew success after every failure;
    ///   - `__tc_arm` arms LAST, after the PS1 wrap and the witness, so no
    ///     command of its own can meet an armed latch;
    ///   - a line no DEBUG trap fires for — `(cd x && make)`, a function
    ///     definition, a comment — still gets its block: a prompt that finds
    ///     the latch still armed and a NEW history entry announces it then
    ///     (late, with its exit right after), through the same history label;
    ///   - the DEBUG handler returns 0, always: under `shopt -s extdebug` a
    ///     non-zero return SKIPS the user's command, and its bare `return`s
    ///     returned the failed test's 1 — every command, `exit` included,
    ///     silently did nothing. Under extdebug (and functrace) the trap also
    ///     fires inside functions and subshells: commands inside our own
    ///     functions and in any subshell (PS1's `$(…)`) are never a command line.
    #[test]
    fn bash_hooks_leave_the_shell_around_them_as_it_was() {
        let body = bash_hooks_body().replace("{TOKEN}", "t");
        let pre = func(&body, "__tc_pre");
        assert!(pre.starts_with("__tc_pre() {\n  local e=$?\n"), "$? is captured first");
        assert!(pre.ends_with("  return $e\n}"), "and handed back last: {pre}");
        let arm = func(&body, "__tc_arm");
        assert!(arm.ends_with("  __tc_at_prompt=1\n}"), "the latch arms last: {arm}");
        let late = pre.find("[ \"$__tc_at_prompt\" = 1 ] && [ \"$__tc_wit\" = 1 ] && __tc_exec $'\\001'").expect("the late announce");
        assert!(late < pre.find("__tc_at_prompt=0").unwrap(), "read before the latch is cleared");
        let dbg = func(&body, "__tc_debug");
        assert!(dbg.ends_with("  return 0\n}"), "{dbg}");
        assert!(!dbg.contains("return ;") && !dbg.contains("|| return") && !dbg.contains("&& return"), "no status-bearing return: {dbg}");
        assert!(dbg.contains("(( ! BASH_SUBSHELL ))"), "never from a subshell");
        assert!(dbg.contains("${FUNCNAME[1]-}:$BASH_COMMAND in __tc_*"), "never inside our own functions");
    }

    /// r2-08: zsh wraps PROMPT in a precmd function of its own placed LAST
    /// (`__tc_ps1`), so a theme that rebuilds PROMPT in its precmd (pure,
    /// hand-written ones) is wrapped too — from `__tc_pre`, the first, the
    /// markers were overwritten every prompt and no 133;A/B ever reached
    /// Pulse. Executed in real zsh by the `hook_semantics` probe.
    #[test]
    fn zsh_wraps_the_prompt_after_every_other_precmd() {
        let body = zsh_hooks_body().replace("{TOKEN}", "t");
        assert!(body.contains("precmd_functions=(__tc_pre ${${precmd_functions:#__tc_pre}:#__tc_ps1} __tc_ps1)"));
        assert!(!func(&body, "__tc_pre").contains("PROMPT="), "the wrap is not in the first hook");
        assert!(func(&body, "__tc_ps1").contains("PROMPT=$'%{\\033]133;A\\a%}'\"$PROMPT\"$'%{\\033]133;B\\a%}'"));
    }

    /// v0.1.1 M3 pin: the compound-repeat block loss under ignoredups is a
    /// DELIBERATE trade. The tempting "fix" — emit unconditionally when the
    /// history number is unchanged and `$BASH_COMMAND` is non-empty — would
    /// REINTRODUCE the phantom-exec class item 1 fixed (a runtime-appended
    /// foreign PROMPT_COMMAND element fires DEBUG with n==hn and a non-empty
    /// prior line). This pins the witness to the prefix-escape form so a
    /// future edit toward the n==hn-emit route trips a test, not a user.
    /// (r2-08: the loss is now taken only where a foreign element COULD be
    /// running — see `STRUCTURAL`.)
    #[test]
    fn history_witness_stays_prefix_escape_not_n_eq_hn_emit() {
        let body = bash_template()
            .replace("{MOTD_PRELUDE}", "")
            .replace("{TOKEN}", "t");
        // The n==hn branch RETURNS on a prefix miss (drops the block)
        // unless the r2-08 structural proof holds (nothing foreign can be
        // running while armed); it never emits unconditionally.
        assert!(body.contains(
            &"if [ \"$__tc_wit\" = 1 ] && [ \"$__tc_hk\" = \"$__tc_hn\" ]; then\n    case $c in \"$1\"*) ;; *) STRUCTURAL ;; esac\n  fi".replace("STRUCTURAL", STRUCTURAL)
        ));
        // The witness-active same-number path must not carry an unconditional
        // exec emit (the phantom-reintroducing shape).
        assert!(
            !body.contains("__tc_hn\" ]; then\n    __tc_emit exec"),
            "n==hn must not emit unconditionally (phantom-exec reintroduction)"
        );
    }

    /// U4 (cmd half): the PROMPT value golden — token substitution, the
    /// constant hex pre payload, verb stream order (9;9 → pre → 133;A →
    /// base → 133;B), ST terminators throughout (PROMPT has no BEL macro),
    /// and user-PROMPT wrapping (never replacement).
    #[test]
    fn cmd_prompt_value_goldens() {
        let v = cmd_prompt_value("0123456789abcdef", None);
        assert_eq!(
            v,
            "$E]9;9;$P$E\\$E]7717;0123456789abcdef;pre;7b2265223a6e756c6c2c226e223a307d$E\\$E]133;A$E\\$P$G$E]133;B$E\\"
        );
        // The hex payload decodes to the exact lenient-schema constant.
        let hex = "7b2265223a6e756c6c2c226e223a307d";
        let json: Vec<u8> = hex
            .as_bytes()
            .chunks(2)
            .map(|p| {
                u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap()
            })
            .collect();
        assert_eq!(json, br#"{"e":null,"n":0}"#);
        // A customized user PROMPT is wrapped in place of $P$G.
        let v = cmd_prompt_value("t", Some("$D $P$G"));
        assert!(v.contains("$E]133;A$E\\$D $P$G$E]133;B$E\\"));
        assert!(!v.contains("$P$G$E]133;B$E\\$D"), "user prompt replaced, not wrapped");
        // Blank/whitespace user PROMPT falls back to the default.
        assert_eq!(cmd_prompt_value("t", Some("  ")), cmd_prompt_value("t", None));
        // r2-08: an inherited Pulse PROMPT (the daemon started from a Pulse
        // cmd tab) is unwrapped to the user's prompt — once, never a second
        // dead-token pre and doubled marks — however deep the nesting.
        let inherited = cmd_prompt_value("0ldt0ken0ldt0ken", Some("$D $P$G"));
        let twice = cmd_prompt_value("1ldt0ken0ldt0ken", Some(&inherited));
        assert_eq!(cmd_prompt_value("t", Some(&inherited)), cmd_prompt_value("t", Some("$D $P$G")));
        assert_eq!(cmd_prompt_value("t", Some(&twice)), cmd_prompt_value("t", Some("$D $P$G")));
        assert_eq!(cmd_prompt_value("t", Some(&cmd_prompt_value("x", None))), cmd_prompt_value("t", None));
        // A mangled Pulse value falls back to the default, never a fragment.
        assert_eq!(cmd_prompt_value("t", Some("$E]7717;x;pre;00$E\\")), cmd_prompt_value("t", None));
        // No literal ESC/BEL bytes — everything rides $E macros.
        assert!(!v.contains('\x1b') && !v.contains('\x07'));
    }

    /// What conhost renders from that PROMPT (macros expanded) parses into
    /// exactly the hook events the daemon consumes: a tokenful `pre` with
    /// e=None/n=0/empty cwd (the osc_cwd substitution's trigger) and the
    /// tokenless 133;B prompt-end — and NO exec, ever.
    #[test]
    fn cmd_prompt_rendered_stream_parses() {
        use crate::daemon::blocks::{BlockScanner, HookVerb};
        let v = cmd_prompt_value("0123456789abcdef", None);
        // Macro expansion as cmd performs it: $E → ESC, $P → path, $G → '>',
        // $E\ therefore → ESC \ (ST).
        let rendered = v
            .replace("$E", "\x1b")
            .replace("$P", "C:\\Users\\alice")
            .replace("$G", ">");
        let mut sc = BlockScanner::new();
        let evs = sc.feed(rendered.as_bytes());
        let verbs: Vec<&HookVerb> = evs.iter().map(|e| &e.verb).collect();
        assert_eq!(verbs.len(), 3, "pre + PromptStart + PromptEnd only: {verbs:?}");
        assert_eq!(
            *verbs[0],
            HookVerb::Pre { exit: None, n: 0, cwd: String::new(), native: None }
        );
        assert_eq!(evs[0].token, "0123456789abcdef");
        // D*: 133;A parses (the deferred-close anchor) and, in cmd's PROMPT
        // grammar, immediately follows the pre — so cmd's end_off moves by
        // exactly the 133;A OSC's own bytes, nothing visible.
        assert_eq!(*verbs[1], HookVerb::PromptStart);
        assert_eq!(*verbs[2], HookVerb::PromptEnd);
        // The 9;9 stays a foreign OSC to the block scanner (the session's
        // OscScanner owns it).
    }

    /// U4 (ssh half): base64 vectors (RFC 4648 — the remote coreutils
    /// `base64 -d` must accept our bytes verbatim; the probe proves it live).
    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        // The alphabet is shell-inert inside single quotes everywhere.
        let all = base64_encode(&(0u8..=255).collect::<Vec<u8>>());
        assert!(all.chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '='));
    }

    /// U4 (ssh half): the remote command string — exact synthesis golden,
    /// single-argv `sh -c '<body>'` shape, and the fish/csh-safe outer
    /// contract (no single quotes, backslashes, or `!` inside the body).
    #[test]
    fn ssh_remote_command_golden() {
        let rc = b"echo rc";
        let cmd = ssh_remote_command(rc);
        assert_eq!(
            cmd,
            "sh -c 'f=$(mktemp); printf %s ZWNobyByYw== | base64 -d > \"$f\" 2>/dev/null; \
             if command -v bash >/dev/null 2>&1; then \
             if [ -s \"$f\" ]; then export TC_RC=\"$f\"; exec bash --rcfile \"$f\" -i; fi; \
             rm -f -- \"$f\"; exec bash -i; fi; \
             rm -f -- \"$f\"; exec sh -i'"
        );
        // Outer-shell safety: exactly the two wrapping single quotes, and no
        // csh-hot or escape-hot bytes anywhere in the body.
        let body = cmd.strip_prefix("sh -c '").unwrap().strip_suffix('\'').unwrap();
        assert!(!body.contains('\'') && !body.contains('!') && !body.contains('\\'));
        // A REAL generated rc keeps those properties too (b64 + template are
        // both inert; the trailing rides INSIDE the b64, never the body).
        let full = bash_template()
            .replace("{MOTD_PRELUDE}", SSH_MOTD_PRELUDE)
            .replace("{TOKEN}", "0123456789abcdef")
            .replace("{RESTORE_TRAILING}", "cd '/a b' 2>/dev/null");
        let cmd = ssh_remote_command(full.as_bytes());
        let body = cmd.strip_prefix("sh -c '").unwrap().strip_suffix('\'').unwrap();
        assert!(!body.contains('\'') && !body.contains('!') && !body.contains('\\'));
    }

    /// U4 (ssh half): the remote rc — self-delete lands between the init emit
    /// and the restore trailing (token leaves /tmp before any resumed CLI
    /// starts), and the ssh trailing forms (best-effort cd; cd+exec-emit+
    /// resume) hit their goldens.
    #[test]
    fn ssh_rcfile_and_trailing_goldens() {
        assert_eq!(ssh_cd_trailing("/home/z"), "cd '/home/z' 2>/dev/null");
        assert_eq!(
            ssh_cd_trailing("/home/o'brien"),
            "cd '/home/o'\\''brien' 2>/dev/null"
        );
        let t = ssh_restore_trailing("/srv/proj", "claude --resume abc-123").unwrap();
        assert_eq!(
            t,
            "cd '/srv/proj' 2>/dev/null; { __tc_emit exec '{\"c\":\"claude --resume abc-123\"}'; claude --resume abc-123; }"
        );
        assert!(ssh_restore_trailing("/x", "weird 'quoted' resume").is_none());
        // Assembled rc body ordering: motd prelude → login chain → … init
        // emit → self-delete → trailing.
        let tail = format!("{SSH_SELF_DELETE}{t}");
        let body = bash_template()
            .replace("{MOTD_PRELUDE}", SSH_MOTD_PRELUDE)
            .replace("{TOKEN}", "t")
            .replace("{RESTORE_TRAILING}", &tail);
        let motd_at = body.find("cat /run/motd.dynamic /etc/motd").unwrap();
        let profile_at = body.find(". /etc/profile").unwrap();
        let init_at = body.find("__tc_emit init").unwrap();
        let del_at = body.find("rm -f -- \"$TC_RC\"").unwrap();
        let trail_at = body.find("cd '/srv/proj'").unwrap();
        assert!(motd_at < profile_at && profile_at < init_at);
        assert!(init_at < del_at && del_at < trail_at);
        assert!(!body.contains('\r'));
        // pam_motd emulation is gated on hushlogin + MOTD_SHOWN, and marks
        // MOTD_SHOWN so profile.d motd scripts never double-print.
        assert!(body.contains("[ ! -f ~/.hushlogin ]"));
        assert!(body.contains("export MOTD_SHOWN=tc"));
        // v0.1.1: ONLY an inherited `pam` value is discarded (sshd dropped
        // the display in this remote-command lane — pam 1.4.0 lies on
        // Ubuntu 20.04/22.04/Debian); any other value (update-motd, tc)
        // still suppresses. The unset must sit INSIDE the hushlogin gate and
        // BEFORE the MOTD_SHOWN check.
        let hush_at = body.find("if [ ! -f ~/.hushlogin ]; then").unwrap();
        let unset_at = body
            .find("[ \"$MOTD_SHOWN\" = pam ] && unset MOTD_SHOWN")
            .unwrap();
        let shown_gate_at = body.find("[ -z \"$MOTD_SHOWN\" ]").unwrap();
        assert!(hush_at < unset_at && unset_at < shown_gate_at);
        assert!(
            !body.contains("[ \"$MOTD_SHOWN\" = update-motd ]"),
            "only the pam value is second-guessed"
        );
        // v0.1.1: authentic "Last login" from wtmp — previous entry
        // (`last -2`, NR==2), ctime day padding (%2s), printed AFTER the
        // motd cat (real sshd order) and still inside the hushlogin gate.
        let last_at = body.find("last -2 -F -- \"$USER\" 2>/dev/null").unwrap();
        assert!(body.contains("printf \"Last login: %s %s %2s %s %s\", $4,$5,$6,$7,$8"));
        // M4: the day-of-week guard keeps an empty-host previous entry
        // (console/tty logins shift `last`'s fields left) silent instead of
        // printing a garbled `… - from Tue`.
        assert!(body.contains(
            "NR==2 && NF>=9 && $4 ~ /^(Mon|Tue|Wed|Thu|Fri|Sat|Sun)$/"
        ));
        assert!(motd_at < last_at && last_at < profile_at);
        // The whole prelude (unset → cat → last) sits inside ONE hushlogin
        // gate: its closing `fi` comes after the awk block.
        let fi_at = body[last_at..].find("\nfi\n").map(|i| last_at + i).unwrap();
        assert!(fi_at < profile_at);
    }

    /// Banner-visibility fix (pwsh half): the banner block substitutes at the
    /// TOP of the template — before the token, hooks, and init emit — prints
    /// the byte-verified 5.1 text on the Desktop branch, and disappears
    /// entirely when the spawn opts out.
    #[test]
    fn ps_template_banner_goldens() {
        let with = TEMPLATE
            .replace("{BANNER}", PS_BANNER)
            .replace("{TOKEN}", "0123456789abcdef");
        let banner_at = with.find("Windows PowerShell`r`n").unwrap();
        let tok_at = with.find("$script:TCTok").unwrap();
        let init_at = with.find("TCEmit 'init'").unwrap();
        assert!(banner_at < tok_at && tok_at < init_at, "banner precedes hooks");
        // The exact 5.1 text a real interactive powershell.exe prints
        // (captured on this machine): logo, copyright, blank, hint, blank.
        assert!(with.contains(
            "Windows PowerShell`r`nCopyright (C) Microsoft Corporation. All rights reserved.`r`n`r`nInstall the latest PowerShell for new features and improvements! https://aka.ms/PSWindows`r`n`r`n"
        ));
        // Core prints its one-line version banner instead.
        assert!(with.contains("PowerShell $($PSVersionTable.PSVersion)`r`n"));
        // Opt-out leaves no banner residue.
        let without = TEMPLATE
            .replace("{BANNER}", "")
            .replace("{TOKEN}", "0123456789abcdef");
        assert!(!without.contains("Windows PowerShell"));
        assert!(without.starts_with("# generated by Pulse"));
    }

    /// Fix B pin (cmdlet exit-code inheritance): the wrapped `prompt` trusts
    /// $LASTEXITCODE only when this pipeline CHANGED it (vs `$script:TCLastLEC`,
    /// seeded null), else folds $? to 0/1 — so a cmdlet after a failing native
    /// command no longer inherits the stale native exit code. A future revert
    /// to the unconditional `if ($null -ne $lec) { $lec }` trips this.
    #[test]
    fn ps_prompt_exit_attribution_delta() {
        let body = TEMPLATE
            .replace("{BANNER}", "")
            .replace("{TOKEN}", "0123456789abcdef");
        // The delta guard and the $?-fold are both present.
        assert!(body.contains("$script:TCLastLEC = $null"));
        assert!(body.contains(
            "if ($null -ne $lec -and $lec -ne $script:TCLastLEC) {"
        ));
        // r2-08: the baseline is taken when the prompt FINISHES (a theme may
        // run git itself) — `pwsh_hooks_run_in_a_real_powershell` runs it.
        assert!(body.contains("$script:TCLastLEC = $global:LASTEXITCODE"));
        assert!(body.contains("$e = if ($q) { 0 } else { 1 }"));
        // The old unconditional-trust form is gone (that was the bug).
        assert!(
            !body.contains("$e = if ($null -ne $lec) { $lec } elseif ($q)"),
            "unconditional $LASTEXITCODE trust reintroduces the inheritance bug"
        );
        // Seeding precedes the prompt that reads it.
        let seed_at = body.find("$script:TCLastLEC = $null").unwrap();
        let use_at = body.find("$lec -ne $script:TCLastLEC").unwrap();
        assert!(seed_at < use_at, "TCLastLEC seeded before first prompt use");
    }

    /// r2-08: the pwsh hooks, EXECUTED in a real Windows PowerShell, driven
    /// the way the console host drives them (the prompt function, then
    /// `PSConsoleHostReadLine`) with a stub line reader, and read back
    /// through the real `BlockScanner`. A theme prompt is installed first,
    /// as a profile would: it reads `$?` (starship, oh-my-posh) and sets
    /// `$LASTEXITCODE` itself (a hand-written git prompt).
    ///   1. the theme sees the USER's `$?` — with ours it drew success after
    ///      every failed cmdlet;
    ///   2. a failed cmdlet after that theme's prompt is a failure (e=1) —
    ///      it read as the theme's native 0;
    ///   3. a registry location reports no cwd at all (it reported
    ///      `HKCU:\Software` as the cwd), and a PSDrive its real directory
    ///      (it reported `tcr208:\`, which names nothing outside pwsh);
    ///   4. a prompt the user REDEFINES (`. $PROFILE`) is wrapped again at the
    ///      next line read, which sends the pre that prompt skipped — the
    ///      redefinition used to end every pre, so the last block stayed
    ///      open and the terminal read busy for good.
    #[test]
    fn pwsh_hooks_run_in_a_real_powershell() {
        const DRIVER: &str = r#"$global:RLQueue = [System.Collections.Queue]::new()
function global:PSConsoleHostReadLine { $global:RLQueue.Dequeue() }
function global:prompt { $s = $?; $global:LASTEXITCODE = 0; [Console]::Write("~"); "THEME(q=$s)> " }
$sw = [IO.StringWriter]::new(); $orig = [Console]::Out; [Console]::SetOut($sw)
. $args[0]
function RL([string]$l) { $global:RLQueue.Enqueue($l); $null = PSConsoleHostReadLine }
$p = prompt; [Console]::Write("<" + $p + ">")
RL 'Get-Item'
Get-Item -LiteralPath 'C:\pulse-r2-08-absent' -ErrorAction SilentlyContinue
$p = prompt; [Console]::Write("<" + $p + ">")
RL 'cd HKCU:\Software'
Set-Location HKCU:\Software
$p = prompt; [Console]::Write("<" + $p + ">")
RL 'cd tcr208:\'
New-PSDrive -Name tcr208 -PSProvider FileSystem -Root $args[1] | Out-Null
Set-Location tcr208:\
$p = prompt; [Console]::Write("<" + $p + ">")
RL '. $PROFILE'
function global:prompt { "NEW> " }
$p = prompt; [Console]::Write("<" + $p + ">")
RL 'echo after'
$p = prompt; [Console]::Write("<" + $p + ">")
[Console]::SetOut($orig)
[BitConverter]::ToString([Text.Encoding]::UTF8.GetBytes($sw.ToString())).Replace('-', '')
"#;
        let dir = std::env::temp_dir().join(format!("pulse-r2-08-{}", Uuid::new_v4()));
        let drive = dir.join("drive-root");
        std::fs::create_dir_all(&drive).unwrap();
        let (hooks, driver) = (dir.join("hooks.ps1"), dir.join("driver.ps1"));
        std::fs::write(&hooks, render_script("0123456789abcdef", false)).unwrap();
        std::fs::write(&driver, DRIVER).unwrap();
        let out = crate::hidden_command("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&driver)
            .arg(&hooks)
            .arg(&drive)
            .output()
            .expect("powershell.exe runs");
        let _ = std::fs::remove_dir_all(&dir);
        let tail = drive.file_name().unwrap().to_string_lossy().to_string();
        let hex = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let raw = crate::daemon::blocks::tests_hex_decode(&hex)
            .unwrap_or_else(|| panic!("no stream: {hex:?} {:?}", String::from_utf8_lossy(&out.stderr)));
        let text = String::from_utf8_lossy(&raw).to_string();
        let mut sc = crate::daemon::blocks::BlockScanner::new();
        let pres: Vec<(Option<i64>, String)> = sc
            .feed(&raw)
            .into_iter()
            .filter_map(|e| match e.verb {
                crate::daemon::blocks::HookVerb::Pre { exit, cwd, .. } => Some((exit, cwd)),
                _ => None,
            })
            .collect();
        assert_eq!(pres.len(), 6, "one pre per prompt, plus the one the redefined prompt skipped: {text:?}");
        // 1 + 2.
        assert!(text.contains("THEME(q=False)"), "the theme must see the failed cmdlet's $?: {text:?}");
        assert_eq!(pres[1].0, Some(1), "a failed cmdlet after a git-running theme is a failure");
        // The theme runs BEFORE the pre (a slow one must not leave the pre
        // ahead of the output still in flight): its mark, then the pre.
        assert_eq!(text.matches("~\x1b]7717;0123456789abcdef;pre;").count(), 4, "{text:?}");
        // 3.
        assert_eq!(pres[2].1, "", "a registry location is no cwd");
        assert!(!text.contains("9;9;HKCU"), "nor reported as one: {text:?}");
        assert!(
            pres[3].1.trim_end_matches('\\').ends_with(&tail) && !pres[3].1.starts_with("tcr208:"),
            "a PSDrive reports the directory it maps: {:?}",
            pres[3].1
        );
        // 4: the redefined prompt's skipped pre (exit unknown), then a
        // wrapped prompt again — its pre, and 133;A before its text.
        assert_eq!(pres[4].0, None, "the skipped prompt's exit is unknown");
        assert_eq!(pres[5].0, Some(0));
        assert!(text.ends_with("<\x1b]133;A\x07NEW> >"), "the new prompt is wrapped: {text:?}");
    }

    /// `-NoLogo` honor: any unambiguous prefix (PowerShell's own flag
    /// matching), either flag sigil, case-insensitive; unrelated flags and
    /// the ambiguous `-no` don't suppress.
    #[test]
    fn pwsh_wants_banner_nologo_forms() {
        let f = |args: &[&str]| pwsh_wants_banner(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(f(&[]));
        assert!(f(&["-NoProfile"]));
        assert!(f(&["-no"])); // ambiguous prefix — pwsh itself rejects it
        assert!(!f(&["-NoLogo"]));
        assert!(!f(&["-nologo"]));
        assert!(!f(&["-nol"]));
        assert!(!f(&["/nologo"]));
        assert!(f(&["-NoExit", "-Command", ". 'x.ps1'"]));
    }

    /// Respawn-banner fix: the banner rides the generated bootstrap iff the
    /// spawn is the terminal's FIRST-EVER launch AND the args don't opt out.
    /// A respawn/restore (first_spawn=false) replays the journal — its
    /// scrollback already holds the first launch's banner — so the generated
    /// script must carry NO banner text; `-NoLogo` suppresses regardless.
    #[test]
    fn banner_first_spawn_only() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // The rule itself.
        assert!(pwsh_banner_for_spawn(true, &args(&[])));
        assert!(!pwsh_banner_for_spawn(false, &args(&[])));
        assert!(!pwsh_banner_for_spawn(true, &args(&["-NoLogo"])));
        assert!(!pwsh_banner_for_spawn(false, &args(&["-NoLogo"])));
        // And the generation it drives: first spawn ⇒ banner text at the top
        // of the script; respawn ⇒ none, byte-identical to the -NoLogo form.
        let first = render_script("t", pwsh_banner_for_spawn(true, &args(&[])));
        assert!(first.contains("Windows PowerShell"));
        assert!(first.contains("Install the latest PowerShell"));
        let respawn = render_script("t", pwsh_banner_for_spawn(false, &args(&[])));
        assert!(!respawn.contains("Windows PowerShell"));
        assert!(!respawn.contains("Install the latest PowerShell"));
        assert!(respawn.starts_with("# generated by Pulse"));
        let nologo = render_script("t", pwsh_banner_for_spawn(true, &args(&["-nol"])));
        assert_eq!(respawn, nologo, "respawn and -NoLogo yield the same script");
    }

    #[test]
    fn sh_single_quote_escapes() {
        assert_eq!(sh_single_quote("/home/z"), "'/home/z'");
        assert_eq!(sh_single_quote("/a'b"), "'/a'\\''b'");
        assert_eq!(sh_single_quote(""), "''");
    }

    #[test]
    fn restore_trailing_golden() {
        let t = bash_restore_trailing("/home/o'brien/proj", "claude --resume abc-123").unwrap();
        assert_eq!(
            t,
            "cd '/home/o'\\''brien/proj' && { __tc_emit exec '{\"c\":\"claude --resume abc-123\"}'; claude --resume abc-123; }"
        );
        // A resume command with a single quote can't be embedded — degrade.
        assert!(bash_restore_trailing("/x", "weird 'quoted' resume").is_none());
        // The trailing lands verbatim in the generated file.
        let body = bash_template()
            .replace("{MOTD_PRELUDE}", "")
            .replace("{TOKEN}", "t")
            .replace("{RESTORE_TRAILING}", &t);
        assert!(body.ends_with(&t));
    }
}
