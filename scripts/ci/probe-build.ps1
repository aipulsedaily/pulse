# The persist-probes shards' pulse.exe build (.github/workflows/ci.yml), run
# in the BACKGROUND so the WSL1 set-up and the rig come up while it compiles.
#
#   probe-build.ps1 -Start [-Next]   start the build detached (no window), return at once
#   probe-build.ps1 -Wait            wait for it, print its log, exit with its code
#
# The build (both modes call this script without -Start/-Wait for it):
#   -Next: first the NEXT pulse.exe (embedding the next-protocol holder,
#   target\pulse-hold-next) set aside in target\next-exe for the update probe,
#   then the packaged build over it - only the pulse crate recompiles.
#   Always: cargo build --bin pulse, embedding both holders or failing
#   (PULSE_REQUIRE_HOLDERS=1).
# Windows PowerShell 5.1 and pwsh 7 compatible.
param(
    [switch]$Start,
    [switch]$Wait,
    [switch]$Next,
    [string]$Dir = '',
    [int]$TimeoutMin = 30
)
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if (-not $Dir) {
    $tmp = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { $env:TEMP }
    $Dir = Join-Path $tmp 'probe-build'
}
$log = Join-Path $Dir 'build.log'
$exitFile = Join-Path $Dir 'exit'
$pidFile = Join-Path $Dir 'pid'

if ($Start) {
    Remove-Item -Recurse -Force $Dir -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force $Dir | Out-Null
    . (Join-Path $root 'scripts\persist-rig\nowin.ps1')
    $shell = (Get-Process -Id $PID).Path
    $nextArg = if ($Next) { ' -Next' } else { '' }
    $p = Start-NoWindow "`"$shell`" -NoProfile -NonInteractive -File `"$PSCommandPath`" -Dir `"$Dir`"$nextArg" -Out $log -Cwd $root
    Set-Content -Path $pidFile -Value $p.Id
    "probe build started in the background (pid $($p.Id), log $log)"
    return
}

if ($Wait) {
    $buildPid = [int](Get-Content $pidFile -ErrorAction Stop)
    $deadline = (Get-Date).AddMinutes($TimeoutMin)
    $started = Get-Date
    while (-not (Test-Path $exitFile)) {
        if (-not (Get-Process -Id $buildPid -ErrorAction SilentlyContinue)) {
            Start-Sleep -Milliseconds 500
            if (-not (Test-Path $exitFile)) { break }
        }
        if ((Get-Date) -gt $deadline) { break }
        Start-Sleep -Milliseconds 500
    }
    "--- probe build log (waited $([int]((Get-Date) - $started).TotalSeconds)s) ---"
    Get-Content $log -ErrorAction SilentlyContinue
    Get-Content "$log.err" -ErrorAction SilentlyContinue
    if (-not (Test-Path $exitFile)) {
        Stop-Process -Id $buildPid -Force -ErrorAction SilentlyContinue
        "::error::the probe build never finished (pid $buildPid, timeout $TimeoutMin min, or it was ended)"
        exit 1
    }
    $code = [int](Get-Content $exitFile)
    if ($code -ne 0) { "::error::the probe build failed ($code)" }
    exit $code
}

# The build itself (started by -Start).
$code = 1
Push-Location $root
try {
    $env:PULSE_REQUIRE_HOLDERS = '1'
    $t0 = Get-Date
    if ($Next) {
        $env:PULSE_HOLD_DIR = Join-Path $root 'target\pulse-hold-next'
        cargo build
        if ($LASTEXITCODE -ne 0) { throw "cargo build (next) failed ($LASTEXITCODE)" }
        New-Item -ItemType Directory -Force target\next-exe | Out-Null
        Copy-Item target\debug\pulse.exe, target\debug\pulse-ctl.exe target\next-exe\ -Force
        Remove-Item target\debug\pulse-ctl.exe -Force
        Remove-Item Env:PULSE_HOLD_DIR
        "next build: $([int]((Get-Date) - $t0).TotalSeconds)s"
    }
    cargo build --bin pulse
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
    "build: $([int]((Get-Date) - $t0).TotalSeconds)s"
    $code = 0
}
catch {
    "$_"
}
finally {
    Pop-Location
    Set-Content -Path $exitFile -Value $code
}
