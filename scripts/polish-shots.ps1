# polish-shots.ps1 - the Pulse UI polish screenshot rig.
#
#   .\scripts\polish-shots.ps1 -Exe <pulse.exe> -Out <dir> [-Scale 1.0,1.5]
#
# One command: builds a fresh ISOLATED sandbox (its own TC_DATA_DIR and its
# own daemon, started from a private copy of the exe), seeds realistic
# content through pulse-ctl, then launches the GUI once per state and
# captures that sandbox window ONLY, with PrintWindow. Writes
# <Out>\index.html, a labelled contact sheet of every shot.
#
# Safety (OPUS-RULES):
#   - never touches %LOCALAPPDATA%\Pulse or the live daemon: TC_DATA_DIR is a
#     fresh folder under %TEMP%, and the script refuses to run otherwise;
#   - every process is started with Start-NoWindow (no console window);
#   - the window is parked off every monitor and never activated (staged
#     builds open it there; older builds are moved there at once);
#   - no desktop input: nothing is clicked, typed or moved. States a click
#     or a chord reaches are staged in-app (PULSE_SHOT_STAGE, see
#     src/gui/shot_stage.rs) or through the existing TC_DIAG_* knobs;
#   - every sandbox process is ended by exact pid (the sandbox's own exe
#     copies, plus the descendants of its daemons), then the sandbox folder
#     is deleted.
#
# A build without the staging hook (any build before it, e.g. origin/main)
# is detected; only the states it can reach are captured, the rest are
# listed as skipped on the contact sheet. -Scale other than 1 needs the hook
# (it forces egui's zoom factor).
#
# This file is pure ASCII on purpose (Windows PowerShell 5.1 reads BOM-less
# non-ASCII scripts as ANSI).

param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$Out,
    # (r3: also accepts one comma-joined string - `powershell -File` passes
    # `-Scale 1.0,1.5` as a single argument.)
    [string[]]$Scale = @('1.0'),
    # pulse-ctl.exe; default: next to -Exe.
    [string]$Ctl,
    # Logical window size (points; Pulse's own default window). Physical
    # size = size x scale.
    [int]$Width = 1440,
    [int]$Height = 900,
    [int]$NarrowWidth = 900,
    # Where the window is parked: off every monitor (virtual-desktop pixels).
    [int]$ParkX = -6000,
    [int]$ParkY = -4000,
    # Capture only these shot ids (default: all).
    [string[]]$Only,
    # Label for the contact sheet.
    [string]$Label = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Off  # shot tables are sparse hashtables

$nowin = Join-Path $PSScriptRoot 'persist-rig\nowin.ps1'
. $nowin
if (-not ('PulseNoWin.Spawn' -as [type])) { throw 'nowin helper not loaded' }

if (-not ('PulseShots.W' -as [type])) {
Add-Type -Namespace PulseShots -Name W -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool PrintWindow(System.IntPtr h, System.IntPtr hdc, uint flags);
[DllImport("user32.dll")] public static extern bool GetWindowRect(System.IntPtr h, out RECT r);
[DllImport("user32.dll")] public static extern bool SetWindowPos(System.IntPtr h, System.IntPtr after, int x, int y, int cx, int cy, uint flags);
[DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, System.IntPtr l);
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(System.IntPtr h, out uint pid);
[DllImport("user32.dll")] public static extern bool IsWindowVisible(System.IntPtr h);
[DllImport("user32.dll")] public static extern System.IntPtr SetThreadDpiAwarenessContext(System.IntPtr c);
[DllImport("user32.dll")] public static extern uint GetDpiForSystem();
public delegate bool EnumProc(System.IntPtr h, System.IntPtr l);
[StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
public static System.IntPtr Find(uint pid) {
    System.IntPtr found = System.IntPtr.Zero; long best = 0;
    EnumWindows((h, l) => { uint p; GetWindowThreadProcessId(h, out p);
        if (p == pid && IsWindowVisible(h)) { RECT r; GetWindowRect(h, out r); long a = (long)(r.R - r.L) * (r.B - r.T); if (a > best) { best = a; found = h; } }
        return true; }, System.IntPtr.Zero);
    return found;
}
'@
}
Add-Type -AssemblyName System.Drawing
# Per-monitor-v2 DPI awareness: physical window rects (else captures crop).
[PulseShots.W]::SetThreadDpiAwarenessContext([IntPtr](-4)) | Out-Null
# The scale Windows creates the window at (its logical size is converted
# with it); the staging hook sizes the window from it at birth.
$native = [double]([PulseShots.W]::GetDpiForSystem()) / 96.0

# ---------------------------------------------------------------- inputs ---
$Exe = (Resolve-Path -LiteralPath $Exe).Path
if (-not $Ctl) { $Ctl = Join-Path (Split-Path -Parent $Exe) 'pulse-ctl.exe' }
$Ctl = (Resolve-Path -LiteralPath $Ctl).Path
New-Item -ItemType Directory -Force $Out | Out-Null
$Out = (Resolve-Path -LiteralPath $Out).Path

# Does this build carry the staging hook? (its env var name is in the exe)
$exeText = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($Exe))
$hooks = $exeText.Contains('PULSE_SHOT_STAGE')
$exeText = $null
[GC]::Collect()

# r3: `powershell -File` hands array parameters over as ONE string
# ("main-rest,composer-draft"), which matched no shot id. Split every value
# on commas (an in-process call's real arrays pass through unchanged).
$inv0 = [Globalization.CultureInfo]::InvariantCulture
$Scale = @($Scale | ForEach-Object { "$_" -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
$scales = @($Scale | ForEach-Object { [double]::Parse($_, $inv0) } | Select-Object -Unique)
if ($Only) { $Only = @($Only | ForEach-Object { "$_" -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ }) }
if (-not $hooks) {
    $dropped = @($scales | Where-Object { $_ -ne 1.0 })
    if ($dropped.Count -gt 0) { Write-Host "No staging hook in this build: scale $($dropped -join ', ') needs it; capturing 1.0 only." }
    $scales = @(1.0)
}

# ---------------------------------------------------------------- sandbox --
$rigStart = Get-Date
$root = Join-Path $env:TEMP ('pulse-shots-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
$bin = Join-Path $root 'bin'
$data = Join-Path $root 'data'
# The seeded shells' working folder shows in every prompt and composer
# lane: a short, generic path keeps prompts short and private
# (C:\pulse-shots-<pid>, deleted afterwards). r3: it is PER RUN - parallel
# rigs used to share C:\pulse-shots, and the second one fell back to its long
# sandbox path or had its seed scripts deleted under it ("not recognized").
$work = Join-Path $env:SystemDrive ('pulse-shots-' + $PID)
$ownWork = $true
# A folder this rig made carries a marker; one left behind by an aborted run
# with the same pid is reclaimed (and deleted again at the end). Anything
# else is not ours: take a fresh suffix.
$workMark = Join-Path $work '.pulse-shots-rig'
if ((Test-Path -LiteralPath $work) -and -not (Test-Path -LiteralPath $workMark)) {
    $work = Join-Path $env:SystemDrive ('pulse-shots-' + $PID + '-' + [guid]::NewGuid().ToString('N').Substring(0, 4))
    $workMark = Join-Path $work '.pulse-shots-rig'
}
$live = [IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA 'Pulse')).TrimEnd('\')
if ([IO.Path]::GetFullPath($data).TrimEnd('\') -ieq $live) { throw "Refusing: sandbox data dir is the live Pulse folder." }
New-Item -ItemType Directory -Force $bin, $data, $work | Out-Null
if ($ownWork) { [IO.File]::WriteAllText($workMark, 'polish-shots work folder; safe to delete') }
Copy-Item -LiteralPath $Exe (Join-Path $bin 'pulse.exe')
Copy-Item -LiteralPath $Ctl (Join-Path $bin 'pulse-ctl.exe')
$sbExe = Join-Path $bin 'pulse.exe'
$sbCtl = Join-Path $bin 'pulse-ctl.exe'
$log = Join-Path $Out 'rig.log'
Set-Content -LiteralPath $log -Value "polish-shots $(Get-Date -Format s)  exe=$Exe  hooks=$hooks  scales=$($scales -join ',')" -Encoding ASCII
# Never throws: a reader holding rig.log (e.g. a `tail -f` without write
# sharing) must not abort the run half-way, before its clean-up.
function Log([string]$m) {
    Write-Host $m
    for ($i = 0; $i -lt 5; $i++) {
        try { [IO.File]::AppendAllText($log, $m + "`r`n", [Text.Encoding]::ASCII); return } catch { Start-Sleep -Milliseconds 100 }
    }
}

# Everything this script starts inherits ONLY sandbox-pointing variables.
$stageVars = @('PULSE_SHOT_STAGE', 'TC_DIAG_START_VIEW', 'TC_DIAG_OPEN_LAUNCHER_MS', 'TC_DIAG_LAUNCHER_QUERY', 'TC_DIAG_RAIL_PEEK', 'TC_DIAG_ASSUME_FOCUS')
$savedEnv = @{}
foreach ($v in @('TC_DATA_DIR') + $stageVars) { $savedEnv[$v] = [Environment]::GetEnvironmentVariable($v, 'Process') }
foreach ($v in $stageVars) { [Environment]::SetEnvironmentVariable($v, $null, 'Process') }
$env:TC_DATA_DIR = $data

$daemonPids = New-Object System.Collections.Generic.List[int]
$guiPids = New-Object System.Collections.Generic.List[int]
$results = New-Object System.Collections.Generic.List[object]

function Write-Ascii([string]$path, [string]$text) {
    [IO.File]::WriteAllText($path, $text, (New-Object Text.UTF8Encoding($false)))
}

function Invoke-Ctl([string]$argline, [int]$timeoutMs = 90000, [switch]$Quiet) {
    $outFile = Join-Path $root ('ctl-' + [guid]::NewGuid().ToString('N').Substring(0, 6) + '.txt')
    $p = Start-NoWindow ("`"$sbCtl`" " + $argline) -Out $outFile -Cwd $root
    if (-not $p.WaitForExit($timeoutMs)) { Log "  ctl timeout: $argline" }
    $txt = ''
    if (Test-Path $outFile) { $txt = (Get-Content -LiteralPath $outFile -Raw) }
    if ($txt) { $txt = $txt.Trim() }
    $code = $p.ExitCode
    if ($code -ne 0 -and -not $Quiet) {
        $err = ''
        if (Test-Path "$outFile.err") { $err = (Get-Content -LiteralPath "$outFile.err" -Raw) }
        Log "  ctl [$code] $argline :: $txt $err"
    }
    return $txt
}

function Start-Daemon {
    Remove-Item -LiteralPath (Join-Path $data 'daemon.json') -ErrorAction SilentlyContinue
    $p = Start-NoWindow "`"$sbExe`" --daemon" -Cwd $data
    $daemonPids.Add($p.Id)
    for ($i = 0; $i -lt 60; $i++) {
        Start-Sleep -Milliseconds 250
        if (Test-Path (Join-Path $data 'daemon.json')) {
            $info = Invoke-Ctl 'info' 10000
            if ($info -match '"ok":\s*true') { Log "daemon up (pid $($p.Id))"; return $p.Id }
        }
    }
    throw 'sandbox daemon did not come up'
}

function Get-DaemonPidFromInfo {
    $f = Join-Path $data 'daemon.json'
    if (-not (Test-Path $f)) { return $null }
    try { return [int]((Get-Content -LiteralPath $f -Raw | ConvertFrom-Json).pid) } catch { return $null }
}

# Exact-pid process ownership: processes running THIS sandbox's exe copies,
# and the descendants of its daemons started after the rig began.
function Get-SandboxPids {
    $all = @(Get-CimInstance Win32_Process)
    $binFull = [IO.Path]::GetFullPath($bin).TrimEnd('\') + '\'
    $own = @($all | Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith($binFull, [StringComparison]::OrdinalIgnoreCase) } | ForEach-Object { [int]$_.ProcessId })
    $seed = @($own) + @($daemonPids) + @($guiPids)
    $d = Get-DaemonPidFromInfo
    if ($d) {
        $dp = $all | Where-Object { $_.ProcessId -eq $d }
        if ($dp -and $dp.ExecutablePath -and $dp.ExecutablePath.StartsWith($binFull, [StringComparison]::OrdinalIgnoreCase)) { $seed += $d }
    }
    $pids = @($seed | Select-Object -Unique)
    $frontier = @($pids)
    while ($frontier.Count -gt 0) {
        $kids = @($all | Where-Object { ($frontier -contains [int]$_.ParentProcessId) -and ($pids -notcontains [int]$_.ProcessId) -and $_.CreationDate -and ($_.CreationDate -ge $rigStart) } | ForEach-Object { [int]$_.ProcessId })
        $pids += $kids
        $frontier = $kids
    }
    # Children first, then the sandbox's own processes.
    $ordered = @($pids | Where-Object { $seed -notcontains $_ }) + @($pids | Where-Object { $seed -contains $_ })
    return @($ordered | Where-Object { $_ -ne $PID } | Select-Object -Unique)
}

function Stop-Pid([int]$id) {
    try { Stop-Process -Id $id -Force -ErrorAction Stop } catch { }
}

# ---------------------------------------------------------------- capture --
function Save-Window($hwnd, [string]$path) {
    $r = New-Object PulseShots.W+RECT
    [PulseShots.W]::GetWindowRect($hwnd, [ref]$r) | Out-Null
    $w = $r.R - $r.L; $h = $r.B - $r.T
    $bmp = New-Object System.Drawing.Bitmap $w, $h
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    [PulseShots.W]::PrintWindow($hwnd, $hdc, 2) | Out-Null  # PW_RENDERFULLCONTENT
    $g.ReleaseHdc($hdc); $g.Dispose()
    $n = Get-Colours $bmp
    $script:lastSize = "$w x $h"
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    return $n
}

# Blank check: a capture of a window that has not painted is one colour.
function Get-Colours($bmp) {
    $colors = @{}
    for ($i = 1; $i -lt 48; $i++) { for ($j = 1; $j -lt 48; $j++) {
        $c = $bmp.GetPixel([int]($bmp.Width * $i / 48), [int]($bmp.Height * $j / 48)).ToArgb(); $colors[$c] = 1 } }
    return $colors.Count
}

# Staged builds photograph themselves: the hook renders egui's own
# screenshot of the frame (the window's exact framebuffer) into the data
# dir on request. PrintWindow sees only black for a window parked off every
# monitor, because DWM never composes it.
function Save-Self([string]$stem, [string]$path) {
    $bmpPath = Join-Path $data "$stem.bmp"
    Remove-Item -LiteralPath $bmpPath -ErrorAction SilentlyContinue
    Write-Ascii (Join-Path $data 'shot-request.txt') $stem
    $t0 = Get-Date
    while (-not (Test-Path $bmpPath) -and ((Get-Date) - $t0).TotalSeconds -lt 15) { Start-Sleep -Milliseconds 100 }
    if (-not (Test-Path $bmpPath)) { Log "  no self-capture for $stem"; return 0 }
    $img = [System.Drawing.Bitmap]::FromFile($bmpPath)
    try {
        $script:lastSize = "$($img.Width)x$($img.Height)"
        $n = Get-Colours $img
        $img.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    } finally { $img.Dispose() }
    Remove-Item -LiteralPath $bmpPath -ErrorAction SilentlyContinue
    return $n
}

function Save-Shot($hwnd, [string]$stem, [string]$path) {
    if ($hooks) { return (Save-Self $stem $path) }
    return (Save-Window $hwnd $path)
}

function Save-Crop([string]$src, [string]$dst, [double]$x, [double]$y, [double]$w, [double]$h, [double]$s) {
    $img = [System.Drawing.Bitmap]::FromFile($src)
    try {
        $px = [int][Math]::Max(0, $x * $s); $py = [int][Math]::Max(0, $y * $s)
        if ($x -lt 0) { $px = [int][Math]::Max(0, $img.Width + $x * $s) }
        if ($y -lt 0) { $py = [int][Math]::Max(0, $img.Height + $y * $s) }
        $pw = [int][Math]::Min($img.Width - $px, $w * $s); $ph = [int][Math]::Min($img.Height - $py, $h * $s)
        if ($pw -le 0 -or $ph -le 0) { return }
        $rect = New-Object System.Drawing.Rectangle $px, $py, $pw, $ph
        $c = $img.Clone($rect, $img.PixelFormat)
        $c.Save($dst, [System.Drawing.Imaging.ImageFormat]::Png); $c.Dispose()
    } finally { $img.Dispose() }
}

# One GUI launch = one state. Returns the window handle while the GUI runs;
# the caller captures, then Stop-Gui.
$script:gui = $null
$script:lastSize = ''
function Start-Gui([hashtable]$shot, [double]$s, [int]$logicalW) {
    $ready = Join-Path $data 'shot-ready.txt'
    Remove-Item -LiteralPath $ready -ErrorAction SilentlyContinue
    foreach ($v in $stageVars) { [Environment]::SetEnvironmentVariable($v, $null, 'Process') }
    # Focus stand-in for the PTY-resize gate (exists on every build).
    $env:TC_DIAG_ASSUME_FOCUS = '1'
    if ($shot.ContainsKey('env')) { foreach ($k in $shot.env.Keys) { [Environment]::SetEnvironmentVariable($k, [string]$shot.env[$k], 'Process') } }
    if ($hooks) {
        $spec = $shot.stage
        if ($shot.select) { $spec += ',select=' + $shot.select }
        # r3 (r3-10's knob): a LIVE re-scale of the warmed-up window, as
        # multiples of the shot scale - the grid changes under existing
        # output, exactly like a window resize or a DPI change.
        if ($shot.ContainsKey('rezoomBy')) {
            $spec += ',rezoom=' + (($shot.rezoomBy | ForEach-Object { ($s * $_).ToString([Globalization.CultureInfo]::InvariantCulture) }) -join ':')
        }
        $inv = [Globalization.CultureInfo]::InvariantCulture
        $spec += ',ppp=' + $s.ToString($inv) + ",size=${logicalW}x$Height" + ',native=' + $native.ToString($inv)
        $spec += ",park=${ParkX}:${ParkY}"
        $env:PULSE_SHOT_STAGE = $spec
    }
    try {
        $p = Start-NoWindow "`"$sbExe`"" -Cwd $data
    } finally {
        foreach ($v in $stageVars) { [Environment]::SetEnvironmentVariable($v, $null, 'Process') }
    }
    $guiPids.Add($p.Id)
    $script:gui = $p
    $pw = [int]($logicalW * $s); $ph = [int]($Height * $s)
    $hwnd = [IntPtr]::Zero
    for ($i = 0; $i -lt 300 -and $hwnd -eq [IntPtr]::Zero; $i++) {
        Start-Sleep -Milliseconds 50
        $hwnd = [PulseShots.W]::Find([uint32]$p.Id)
    }
    if ($hwnd -eq [IntPtr]::Zero) { throw "no window for gui pid $($p.Id)" }
    # Hook builds are born parked at the shot size. Older builds: park off
    # every monitor at the shot size; never activate (0x10), keep z-order (0x4).
    if (-not $hooks) { [PulseShots.W]::SetWindowPos($hwnd, [IntPtr]::Zero, $ParkX, $ParkY, $pw, $ph, 0x0014) | Out-Null }
    if ($hooks) {
        $t0 = Get-Date
        while (-not (Test-Path $ready) -and ((Get-Date) - $t0).TotalSeconds -lt 30) { Start-Sleep -Milliseconds 100 }
        if (Test-Path $ready) {
            $verdict = (Get-Content -LiteralPath $ready -Raw).Trim()
            if ($verdict -notmatch ' ok$') { Log "  stage verdict: $verdict" }
        } else { Log '  stage never reported ready' }
        Start-Sleep -Milliseconds 700
    } else {
        Start-Sleep -Seconds 8
    }
    if ($shot.ContainsKey('settle')) { Start-Sleep -Milliseconds ([int]$shot.settle) }
    if (-not $hooks) {
        # Re-assert the size (a late DPI/first-frame resize must not win).
        [PulseShots.W]::SetWindowPos($hwnd, [IntPtr]::Zero, $ParkX, $ParkY, $pw, $ph, 0x0014) | Out-Null
        Start-Sleep -Milliseconds 300
    }
    return $hwnd
}

function Stop-Gui {
    if ($script:gui) {
        Stop-Pid $script:gui.Id
        $script:gui.WaitForExit(10000) | Out-Null
        $script:gui = $null
        if ($script:seeded) {
            # Diagnostics: the selected terminal's PTY size after this launch.
            $l = Invoke-Ctl 'list' 20000 -Quiet
            try {
                $bb = @((ConvertFrom-Json $l).terminals | Where-Object { $_.name -eq 'build-box' })[0]
                Log "  build-box pty $($bb.cols)x$($bb.rows)"
            } catch { Log "  (list unreadable)" }
        }
    }
}
$script:seeded = $false

function Capture([hashtable]$shot, [double]$s, $hwnd, [string]$suffix = '') {
    $tag = if ($s -eq 1.0) { '1x' } else { $s.ToString([Globalization.CultureInfo]::InvariantCulture) + 'x' }
    $name = "$($shot.id)$suffix@$tag.png"
    $path = Join-Path $Out $name
    $stem = [IO.Path]::GetFileNameWithoutExtension($name)
    $n = Save-Shot $hwnd $stem $path
    if ($n -le 1) {
        Log "  $name looked blank ($n colours); retrying"
        Start-Sleep -Seconds 2
        $n = Save-Shot $hwnd $stem $path
    }
    $crops = @()
    if ($shot.ContainsKey('crops')) {
        foreach ($c in $shot.crops) {
            $cname = "$($shot.id)$suffix-$($c.name)@$tag.png"
            Save-Crop $path (Join-Path $Out $cname) $c.x $c.y $c.w $c.h $s
            $crops += $cname
        }
    }
    $results.Add([pscustomobject]@{ id = "$($shot.id)$suffix"; title = $shot.title + $(if ($suffix) { " ($($suffix.TrimStart('-')))" } else { '' }); group = $shot.group; how = $shot.how; scale = $tag; file = $name; crops = $crops; blank = ($n -le 1) })
    Log "  saved $name ($n colours, $script:lastSize)"
}

# ---------------------------------------------------------------- seed -----
$scriptsDir = Join-Path $work 'api-server\scripts'
foreach ($d in @('api-server\deploy', 'api-server\scripts', 'api-server\src', 'api-server\tests', 'api-server\logs')) {
    New-Item -ItemType Directory -Force (Join-Path $work $d) | Out-Null
}
Write-Ascii (Join-Path $work 'api-server\README.md') "# api-server`r`n"
Write-Ascii (Join-Path $work 'api-server\docker-compose.yml') "services:`r`n  api:`r`n    build: .`r`n"
Write-Ascii (Join-Path $work 'api-server\src\main.rs') "fn main() {}`r`n"

Write-Ascii (Join-Path $scriptsDir 'build.ps1') @'
param([switch]$Release)
$e = [char]27; $g = "$e[1;32m"; $r = "$e[0m"
$crates = 'serde','tokio','hyper','tower','tracing','regex','rustls','sqlx','axum','clap','anyhow','bytes','futures','mio','parking_lot','smallvec','uuid','chrono','prost','tonic'
$n = 0
foreach ($round in 1..11) {
  foreach ($c in $crates) {
    $n++
    '{0}   Compiling{1} {2}-{3} v{4}.{5}.{6}' -f $g, $r, $c, $round, ($n % 3), ($n % 17), ($n % 9)
  }
}
"$g   Compiling$r api-server v2.14.0"
"$g    Finished$r ``release`` profile [optimized] target(s) in 1m 12s"
'@

Write-Ascii (Join-Path $scriptsDir 'test.ps1') @'
$e = [char]27; $g = "$e[32m"; $rd = "$e[31m"; $b = "$e[1m"; $r = "$e[0m"
$tests = 'api::auth::refresh_token_rotates','api::auth::expired_token_is_rejected','api::health::reports_queue_depth',
  'db::migrations::apply_in_order','db::pool::reconnects_after_drop','queue::worker::acks_after_commit',
  'queue::worker::retries_with_backoff','upload::chunked_resume','upload::retry_flaky_upload','upload::rejects_folders',
  'deploy::plan::diff_is_stable','deploy::plan::secrets_are_masked','config::env_overrides_file'
"running $($tests.Count) tests"
foreach ($t in $tests) {
  if ($t -eq 'upload::retry_flaky_upload' -or $t -eq 'db::pool::reconnects_after_drop') { "test $t ... ${rd}FAILED${r}" }
  else { "test $t ... ${g}ok${r}" }
}
''
'failures:'
''
'---- upload::retry_flaky_upload stdout ----'
"thread 'upload::retry_flaky_upload' panicked at src/upload.rs:214:9:"
'assertion `left == right` failed: retries exhausted before the upload finished'
'  left: 3'
' right: 5'
''
'---- db::pool::reconnects_after_drop stdout ----'
"thread 'db::pool::reconnects_after_drop' panicked at src/db/pool.rs:88:5:"
'connection refused (os error 10061)'
''
"test result: ${rd}FAILED${r}. 11 passed; 2 failed; 0 ignored; finished in 4.82s"
''
"${rd}${b}error${r}: test failed, to rerun pass ``--lib``"
exit 101
'@

Write-Ascii (Join-Path $scriptsDir 'watch-health.ps1') @'
param([int]$Interval = 1)
$e = [char]27; $g = "$e[32m"; $y = "$e[33m"; $r = "$e[0m"
'watching prod-bot-1 (worker-queue, api-gateway, scheduler)'
while ($true) {
  $q = Get-Random -Maximum 40
  $state = if ($q -gt 34) { "${y}busy${r}   " } else { "${g}healthy${r}" }
  '{0}  worker-queue   {1}  p95={2}ms  queue={3}' -f (Get-Date -Format HH:mm:ss), $state, (30 + (Get-Random -Maximum 25)), $q
  Start-Sleep -Seconds $Interval
}
'@

Write-Ascii (Join-Path $scriptsDir 'deploy.ps1') @'
param([switch]$Plan)
'Release 2.14.0  ->  prod-bot-1, prod-bot-2'
'  + image   registry.local/api-server:2.14.0'
'  ~ config  worker.concurrency 8 -> 12'
'  - flag    legacy-upload-path'
if ($Plan) { 'Plan: 1 to add, 1 to change, 1 to destroy.'; return }
$a = Read-Host 'Do you want to deploy release 2.14.0 to prod-bot-1? [y/N]'
'@

$api = Join-Path $work 'api-server'
$longFolder = 'Production servers and the staging fleet'
$longTerm = 'prod-bot-2-eu-west-staging-replica-with-a-long-name'
$folders = @(
    @{ name = 'Build'; order = 0 },
    @{ name = $longFolder; order = 1 }
)

function Seed-State {
    $fj = @()
    foreach ($f in $folders) {
        $fj += ('{{"id":"{0}","name":"{1}","collapsed":false,"order":{2},"color_tag":null}}' -f [guid]::NewGuid().ToString(), $f.name, $f.order)
    }
    Write-Ascii (Join-Path $data 'state.json') ('{"folders":[' + ($fj -join ',') + '],"terminals":[],"next_order":10}')
}

function New-Term([string]$name, [string]$folder, [string]$cwd) {
    $a = "create --name $name --cwd `"$cwd`""
    if ($folder) { $a += " --folder `"$folder`"" }
    Invoke-Ctl $a | Out-Null
    # The shell's bootstrap reports in a few seconds after the prompt (a
    # profile can make it slow): until then ctl refuses with hooks_unverified.
    $t0 = Get-Date
    while (((Get-Date) - $t0).TotalSeconds -lt 120) {
        $r = Invoke-Ctl "wait $name --for prompt --timeout 30" 45000 -Quiet
        if ($r -match '"ok":\s*true') { return }
        Start-Sleep -Milliseconds 700
    }
    Log "  $name never reached a verified prompt"
}
function Run-In([string]$name, [string]$cmd, [switch]$NoWait) {
    if ($NoWait) { Invoke-Ctl "run $name --no-wait -- $cmd" | Out-Null }
    else { Invoke-Ctl "run $name --timeout 60 -- $cmd" 90000 | Out-Null }
    # Let the shell settle on its fresh prompt before the next submission
    # (a submission racing the prompt paint leaves a 'dirty' prompt: no
    # history covers, no exit chips, no composer arm on the next attach).
    Start-Sleep -Milliseconds 2000
}

function Seed-Content([double]$s) {
    Log 'seeding terminals'
    New-Term 'build-box' 'Build' $api
    New-Term 'build-box-nightly' 'Build' $api
    New-Term 'prod-bot-1' $longFolder $api
    New-Term $longTerm $longFolder $api
    New-Term 'deploy' $longFolder $api
    New-Term 'dev' '' $api
    New-Term 'scratch' '' $api
    # One GUI at the standard shot size first: showing build-box sizes its
    # PTY to that grid, so its output is produced at the size it is shot at.
    # (A PTY resized after the output makes ConPTY repaint the screen: rows
    # duplicate in the scrollback and block anchors - covers, exit chips -
    # are lost. Pulse resizes only the SHOWN terminal, so the shots that
    # change the grid - rail, narrow - show 'dev' instead.)
    # The same for every other terminal shot at the standard size (the
    # round-2 question lane on 'deploy', the busy editor on 'prod-bot-1').
    foreach ($wt in @('build-box', 'prod-bot-1', 'deploy')) {
        $warm = @{ id = 'warm-up'; stage = 'rest'; select = $wt }
        $null = Start-Gui $warm $s $Width
        Start-Sleep -Seconds 1
        Stop-Gui
    }
    $script:seeded = $true
    Run-In 'build-box' 'Get-ChildItem'
    Run-In 'build-box' '.\scripts\build.ps1 -Release'
    Run-In 'build-box' '.\scripts\deploy.ps1 -Plan'
    Run-In 'build-box' '.\scripts\test.ps1'
    Run-In 'build-box-nightly' '.\scripts\build.ps1 -Release'
    Run-In 'prod-bot-1' '.\scripts\watch-health.ps1 -Interval 1' -NoWait
    Run-In $longTerm '.\scripts\deploy.ps1 -Plan'
    Run-In 'deploy' '.\scripts\deploy.ps1' -NoWait
    Run-In 'dev' 'git --version'
    Run-In 'dev' 'Get-ChildItem src'
    Run-In 'scratch' 'exit' -NoWait
    Start-Sleep -Seconds 3
    Invoke-Ctl 'sleep build-box-nightly --force' | Out-Null
    Start-Sleep -Seconds 2
    $list = Invoke-Ctl 'list'
    $names = @([regex]::Matches($list, '"name":\s*"([^"]*)"') | ForEach-Object { $_.Groups[1].Value })
    Log "seeded: $($names -join ', ')"
}
# ---------------------------------------------------------------- shots ----
# stage = PULSE_SHOT_STAGE stage (hook builds); env = TC_DIAG_* knobs (every
# build); hook = needs the staging hook; crops are logical-point rects
# (negative x/y = from the right/bottom edge).
$stripCrop = @{ name = 'strip'; x = 0; y = -230; w = 4000; h = 230 }
$Shots = @(
    @{ id = 'main-rest'; group = 'Main'; title = 'Main view at rest'; stage = 'rest'; select = 'build-box'; how = 'cold start, build-box selected'; crops = @($stripCrop, @{ name = 'sidebar'; x = 0; y = 0; w = 300; h = $Height }, @{ name = 'failure'; x = 240; y = -460; w = ($Width - 240); h = 460 }) },
    @{ id = 'composer-draft'; group = 'Composer'; title = 'Composer: draft with syntax colours'; stage = 'draft'; select = 'build-box'; hook = $true; how = 'hook: draft inserted at the caret'; crops = @($stripCrop) },
    @{ id = 'composer-long'; group = 'Composer'; title = 'Composer: long line (upward editor)'; stage = 'long'; select = 'build-box'; hook = $true; how = 'hook: long one-line draft'; crops = @($stripCrop) },
    @{ id = 'composer-multiline'; group = 'Composer'; title = 'Composer: multi-line draft'; stage = 'multiline'; select = 'build-box'; hook = $true; how = 'hook: 4-line draft'; crops = @($stripCrop) },
    @{ id = 'composer-search'; group = 'Composer'; title = 'Composer: Ctrl-R search open'; stage = 'search'; select = 'build-box'; hook = $true; how = 'hook: search_begin + query'; crops = @(@{ name = 'strip'; x = 0; y = -420; w = 4000; h = 420 }) },
    @{ id = 'composer-ghost'; group = 'Composer'; title = 'Composer: history ghost suggestion'; stage = 'ghost'; select = 'build-box'; hook = $true; how = 'hook: a third of a past command typed'; crops = @($stripCrop) },
    @{ id = 'composer-complete'; group = 'Composer'; title = 'Composer: Tab completion applied'; stage = 'complete'; select = 'build-box'; hook = $true; how = 'hook: cd + 2 letters, then one real Tab'; crops = @($stripCrop) },
    @{ id = 'question-lane'; group = 'Composer'; title = 'Interactive prompt: a [y/N] question'; stage = 'rest'; select = 'deploy'; how = 'deploy waits at Read-Host [y/N] (round-2 prompt detection)'; crops = @($stripCrop) },
    @{ id = 'busy-editor'; group = 'Composer'; title = 'Composer while a command runs'; stage = 'rest'; select = 'prod-bot-1'; how = 'prod-bot-1 runs a health-watch loop (round-2 busy editor)'; crops = @($stripCrop) },
    @{ id = 'history-popup'; group = 'Composer'; title = 'History popup'; stage = 'history'; select = 'build-box'; hook = $true; how = 'hook: popup opened'; crops = @(@{ name = 'popup'; x = 240; y = -560; w = ($Width - 240); h = 560 }) },
    @{ id = 'find-bar'; group = 'Terminal'; title = 'Scrollback search (find bar) with matches'; stage = 'find'; select = 'build-box'; hook = $true; how = 'hook: open_search + query "error"' },
    @{ id = 'blocks-panel'; group = 'Terminal'; title = 'Blocks panel'; stage = 'blocks'; select = 'build-box'; hook = $true; how = 'hook: panel opened' },
    @{ id = 'dashboard'; group = 'Dashboard'; title = 'Dashboard (all terminals)'; stage = 'rest'; env = @{ TC_DIAG_START_VIEW = 'dashboard' }; how = 'TC_DIAG_START_VIEW=dashboard' },
    @{ id = 'launcher'; group = 'Launcher'; title = 'Launcher overlay'; stage = 'rest'; select = 'build-box'; env = @{ TC_DIAG_OPEN_LAUNCHER_MS = '1500' }; settle = 1200; how = 'TC_DIAG_OPEN_LAUNCHER_MS=1500' },
    @{ id = 'launcher-query'; group = 'Launcher'; title = 'Launcher overlay with a query'; stage = 'rest'; select = 'build-box'; env = @{ TC_DIAG_OPEN_LAUNCHER_MS = '1500'; TC_DIAG_LAUNCHER_QUERY = 'pow' }; settle = 1200; how = 'TC_DIAG_OPEN_LAUNCHER_MS + TC_DIAG_LAUNCHER_QUERY=pow' },
    @{ id = 'settings'; group = 'Dialogs'; title = 'Settings'; stage = 'settings'; select = 'build-box'; hook = $true; how = 'hook: open_settings()' },
    @{ id = 'confirm-delete'; group = 'Dialogs'; title = 'Confirm dialog: delete terminal'; stage = 'confirm'; select = 'build-box'; hook = $true; how = 'hook: Modal::ConfirmDeleteTerminal' },
    @{ id = 'confirm-sleep-folder'; group = 'Dialogs'; title = 'Confirm dialog: sleep a folder'; stage = 'confirm-folder'; select = 'build-box'; hook = $true; how = 'hook: Modal::ConfirmSleepFolder (largest folder)' },
    @{ id = 'toasts'; group = 'Dialogs'; title = 'Toasts (progress, error, info)'; stage = 'toasts'; select = 'build-box'; hook = $true; how = 'hook: three sticky toasts pushed' },
    @{ id = 'welcome'; group = 'Dialogs'; title = 'First-run welcome card'; stage = 'welcome'; select = 'build-box'; hook = $true; how = 'hook: welcome_card = true' },
    @{ id = 'rail'; group = 'Sidebar'; title = 'Sidebar collapsed to the rail'; stage = 'rest'; select = 'dev'; prefs = 'rail'; how = 'gui.json sidebar_collapsed=true (dev shown: the wider grid resizes only it)' },
    @{ id = 'rail-peek'; group = 'Sidebar'; title = 'Rail hover peek (flyout)'; stage = 'rest'; select = 'dev'; prefs = 'rail'; env = @{ TC_DIAG_RAIL_PEEK = 'open' }; how = 'gui.json collapsed + TC_DIAG_RAIL_PEEK=open' },
    @{ id = 'narrow-main'; group = 'Narrow'; title = "Narrow window ($NarrowWidth pt): main view"; stage = 'rest'; select = 'dev'; narrow = $true; how = "window $NarrowWidth pt wide (dev shown)"; crops = @($stripCrop) },
    @{ id = 'narrow-composer'; group = 'Narrow'; title = "Narrow window ($NarrowWidth pt): composer draft"; stage = 'draft'; select = 'dev'; narrow = $true; hook = $true; how = "hook draft, window $NarrowWidth pt wide (dev shown)"; crops = @($stripCrop) },
    # r3: the resize bug, kept visible. Last before the banner: the live
    # re-scale resizes build-box's PTY (125% and back), so every other
    # build-box shot is taken before it. The re-attach shot is a fresh GUI
    # after it - covers and chips must come back from the journal.
    @{ id = 'live-resize'; group = 'Resize'; title = 'Live resize: 125% and back on a warmed-up window'; stage = 'rest'; select = 'build-box'; hook = $true; rezoomBy = @(1.25, 1.0); settle = 600; how = 'hook: rezoom to 1.25x the shot scale and back under existing output'; crops = @(@{ name = 'failure'; x = 240; y = -460; w = ($Width - 240); h = 460 }) },
    @{ id = 'live-resize-reattach'; group = 'Resize'; title = 'Fresh window after the live resize'; stage = 'rest'; select = 'build-box'; hook = $true; how = 'a new GUI attaches after the live resize (journal re-parse)'; crops = @(@{ name = 'failure'; x = 240; y = -460; w = ($Width - 240); h = 460 }) },
    @{ id = 'banner'; group = 'Banners'; title = 'Daemon unreachable / reconnect banner'; stage = 'rest'; select = 'build-box'; banner = $true; how = 'the sandbox daemon is ended by pid while the GUI runs' }
)
$emptyShot = @{ id = 'launcher-empty'; group = 'Launcher'; title = 'Empty state (no terminals): embedded launcher'; stage = 'rest'; how = 'fresh sandbox, zero terminals' }

$skipped = New-Object System.Collections.Generic.List[object]
function Want([hashtable]$shot) {
    # (`banner-down` / `banner-back` name the banner shot's two captures.)
    if ($Only -and ($Only -notcontains $shot.id) -and -not ($shot.id -eq 'banner' -and ($Only | Where-Object { $_ -like 'banner-*' }))) { return $false }
    if ($shot.ContainsKey('hook') -and $shot.hook -and -not $hooks) {
        if (-not ($skipped | Where-Object { $_.id -eq $shot.id })) {
            $skipped.Add([pscustomobject]@{ id = $shot.id; title = $shot.title; why = 'needs the PULSE_SHOT_STAGE hook (not in this build)' })
        }
        return $false
    }
    return $true
}

function Set-RailPrefs([bool]$on) {
    $gj = Join-Path $data 'gui.json'
    if ($on) { Write-Ascii $gj '{"font_size":13.0,"last_cwd":"C:\\","sidebar_collapsed":true}' }
    else { Remove-Item -LiteralPath $gj -ErrorAction SilentlyContinue }
}

# ---------------------------------------------------------------- run ------
# Each scale gets its own freshly seeded universe: the terminal grid differs
# per scale (cells snap to whole pixels), and a PTY resized under existing
# output makes ConPTY repaint it (duplicated rows, lost block anchors).
function Reset-Data {
    foreach ($id in @(Get-SandboxPids)) { Stop-Pid $id }
    Start-Sleep -Seconds 2
    foreach ($id in @(Get-SandboxPids)) { Stop-Pid $id }
    $daemonPids.Clear()
    $script:seeded = $false
    for ($i = 0; $i -lt 5; $i++) {
        Get-ChildItem -LiteralPath $data -Force -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
        if (-not (Get-ChildItem -LiteralPath $data -Force -ErrorAction SilentlyContinue)) { break }
        Start-Sleep -Seconds 1
    }
}

try {
    Log "sandbox $root"
    foreach ($s in $scales) {
        Log "=== scale $s"
        Reset-Data
        # Phase A: the empty state, before anything is seeded.
        if (Want $emptyShot) {
            Start-Daemon | Out-Null
            $h = Start-Gui $emptyShot $s $Width
            Capture $emptyShot $s $h
            Stop-Gui
            Reset-Data
        }
        # Phase B: seeded content (skipped when -Only names none of it).
        if (-not ($Shots | Where-Object { Want $_ })) { continue }
        Seed-State
        Start-Daemon | Out-Null
        Seed-Content $s
        foreach ($shot in $Shots) {
            if ($shot.ContainsKey('banner') -and $shot.banner) { continue }
            if (-not (Want $shot)) { continue }
            Log "shot $($shot.id)"
            if ($shot.ContainsKey('prefs')) { Set-RailPrefs $true } else { Set-RailPrefs $false }
            $w = $Width
            if ($shot.ContainsKey('narrow') -and $shot.narrow) { $w = $NarrowWidth }
            $h = Start-Gui $shot $s $w
            Capture $shot $s $h
            Stop-Gui
        }
        Set-RailPrefs $false
        # Last: end the daemon under a running GUI (it restarts one itself).
        $banner = $Shots | Where-Object { $_.id -eq 'banner' }
        if ($banner -and (Want $banner)) {
            Log 'shot banner'
            $h = Start-Gui $banner $s $Width
            $d = Get-DaemonPidFromInfo
            if ($d -and ((Get-SandboxPids) -contains $d)) {
                Stop-Pid $d
                Start-Sleep -Milliseconds 1500
                Capture $banner $s $h '-down'
                Start-Sleep -Seconds 4
                Capture $banner $s $h '-back'
            } else { Log '  daemon pid not provably sandbox-owned; banner skipped' }
            Stop-Gui
        }
    }} catch {
    Log "ERROR: $($_.Exception.Message) at $($_.InvocationInfo.ScriptLineNumber)"
    throw
} finally {
    Stop-Gui
    $left = @(Get-SandboxPids)
    foreach ($id in $left) { Stop-Pid $id }
    Start-Sleep -Seconds 2
    $again = @(Get-SandboxPids)
    foreach ($id in $again) { Stop-Pid $id }
    if ($left.Count -gt 0) { Log "ended sandbox pids: $($left -join ', ')" }
    Start-Sleep -Seconds 1
    # Keep the sandbox's logs beside the shots (diagnosis of a bad stage).
    $logDir = Join-Path $Out 'logs'
    New-Item -ItemType Directory -Force $logDir | Out-Null
    Get-ChildItem -LiteralPath $data -Filter '*.log*' -ErrorAction SilentlyContinue | ForEach-Object { Copy-Item -LiteralPath $_.FullName $logDir -Force -ErrorAction SilentlyContinue }
    if ($ownWork) {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath $work) { Start-Sleep -Seconds 2; Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue }
        if (Test-Path -LiteralPath $work) { Log "WARNING: could not delete $work" } else { Log "deleted $work" }
    }
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path $root) { Start-Sleep -Seconds 3; Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue }
    if (Test-Path $root) { Log "WARNING: could not delete $root" } else { Log "deleted $root" }
    foreach ($v in $savedEnv.Keys) { [Environment]::SetEnvironmentVariable($v, $savedEnv[$v], 'Process') }
}

# ---------------------------------------------------------------- sheet ----
function HtmlEnc([string]$s) { [System.Net.WebUtility]::HtmlEncode($s) }
$sb = New-Object Text.StringBuilder
[void]$sb.Append(@"
<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Pulse shots $(HtmlEnc $Label)</title>
<style>
:root { --bg:#111318; --card:#1a1d24; --text:#e6e8ee; --muted:#9097a6; --bad:#ff6b6b; }
* { box-sizing:border-box; }
body { margin:0; padding:24px 16px; background:var(--bg); color:var(--text); font:14px/1.45 system-ui,Segoe UI,sans-serif; }
h1 { font-size:20px; margin:0 0 4px; } h2 { font-size:15px; margin:28px 0 10px; color:var(--muted); text-transform:uppercase; letter-spacing:.06em; }
.meta { color:var(--muted); margin-bottom:8px; }
.grid { display:grid; grid-template-columns:repeat(auto-fill,minmax(420px,1fr)); gap:16px; }
figure { margin:0; background:var(--card); border-radius:10px; padding:10px; }
figure img { width:100%; display:block; border-radius:6px; }
figcaption { margin-top:8px; } figcaption b { display:block; } figcaption span { color:var(--muted); font-size:12px; }
.crops { display:flex; gap:6px; flex-wrap:wrap; margin-top:6px; } .crops a { color:#9aa6ff; font-size:12px; }
.blank { color:var(--bad); font-weight:600; }
ul { color:var(--muted); }
@media (max-width:480px) { .grid { grid-template-columns:1fr; } }
</style></head><body>
<h1>Pulse UI shots $(HtmlEnc $Label)</h1>
<div class="meta">$(HtmlEnc $Exe) &middot; $(Get-Date -Format 'yyyy-MM-dd HH:mm') &middot; staging hook: $hooks &middot; scales: $($scales -join ', ') &middot; window $Width x $Height pt</div>
"@)
$groups = @($results | ForEach-Object { $_.group } | Select-Object -Unique)
foreach ($g in $groups) {
    [void]$sb.Append("<h2>$(HtmlEnc $g)</h2><div class=`"grid`">`n")
    foreach ($r in ($results | Where-Object { $_.group -eq $g })) {
        $crops = ($r.crops | ForEach-Object { "<a href=`"$_`">$(HtmlEnc (($_ -replace '^.*?-(\w+)@.*$', '$1'))) crop</a>" }) -join ' '
        $warn = if ($r.blank) { '<div class="blank">capture looked blank</div>' } else { '' }
        [void]$sb.Append("<figure id=`"$($r.id)-$($r.scale)`"><a href=`"$($r.file)`"><img loading=`"lazy`" src=`"$($r.file)`" alt=`"$(HtmlEnc $r.title)`"></a><figcaption><b>$(HtmlEnc $r.title) &middot; $($r.scale)</b><span>$(HtmlEnc $r.id) &middot; $(HtmlEnc $r.how)</span>$warn<div class=`"crops`">$crops</div></figcaption></figure>`n")
    }
    [void]$sb.Append("</div>`n")
}
if ($skipped.Count -gt 0) {
    [void]$sb.Append("<h2>Not captured on this build</h2><ul>")
    foreach ($k in $skipped) { [void]$sb.Append("<li><b>$(HtmlEnc $k.id)</b> &mdash; $(HtmlEnc $k.title): $(HtmlEnc $k.why)</li>") }
    [void]$sb.Append('</ul>')
}
[void]$sb.Append('</body></html>')
Write-Ascii (Join-Path $Out 'index.html') $sb.ToString()
Log "contact sheet: $(Join-Path $Out 'index.html')"
