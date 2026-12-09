# Run the `update_keeps_sessions` probe (R16, A9 — the USER REQUIREMENT: a
# Pulse update never ends a remote session) against the rig rig.ps1 brought
# up. It needs a NEXT build: a pulse.exe embedding a DIFFERENT holder build
# (the holder built with `test-proto-next,test-faults`, a genuinely other
# wire). This script builds it (its own target dirs under -NextDir), then runs
# the case through run-probes.ps1 with an ISOLATED daemon, the next build
# named in TC_PROBE_NEXT_EXE.
#
#   update-probe.ps1 -Exe target\debug\pulse.exe [-RigEnv <WorkDir>\rig.env] [-DataDir <dir>] [-NextDir <dir>]
#   update-probe.ps1 -Exe target\debug\pulse.exe -NextExe <next pulse.exe> ...
#
# -NextExe: a NEXT build made beforehand (CI builds it in the job's own
# target dir, PULSE_HOLD_DIR naming the next holders): steps 1-2 are skipped.
#
# Every process it starts is a console tool run inline (no window of its
# own) or started by run-probes.ps1 through nowin.ps1. The update deploys
# into the sandbox's bin\ (never %LOCALAPPDATA%\Pulse): what is left running
# from there is stopped by its exact path. Windows PowerShell 5.1 and pwsh 7.
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$RigEnv = '',
    [string]$DataDir = '',
    [string]$NextDir = '',
    [string]$NextExe = '',
    [int]$TimeoutMin = 30
)
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$tmp = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { $env:TEMP }
if (-not $DataDir) { $DataDir = Join-Path $tmp 'tc-update-probe' }
if (-not $NextDir) { $NextDir = Join-Path $root 'target\next' }
$Exe = (Resolve-Path $Exe).Path

if ($NextExe) {
    $next = (Resolve-Path $NextExe).Path
    if ($next -eq $Exe) { throw '-NextExe must be a different build from -Exe' }
    "next build (prebuilt): $next"
} else {
# 1. The next holder: x86_64 with the test-only "next version" features; the
# aarch64 holder as packaged (the rig is x86_64).
$holders = Join-Path $NextDir 'holders'
cargo build -p pulse-hold --profile hold --target x86_64-unknown-linux-musl --features test-proto-next,test-faults --target-dir (Join-Path $NextDir 'hold')
if ($LASTEXITCODE -ne 0) { throw 'the next holder did not build' }
New-Item -ItemType Directory -Force (Join-Path $holders 'x86_64'), (Join-Path $holders 'aarch64') | Out-Null
Copy-Item (Join-Path $NextDir 'hold\x86_64-unknown-linux-musl\hold\pulse-hold') (Join-Path $holders 'x86_64\pulse-hold') -Force
$packaged = Join-Path $root 'target\pulse-hold\aarch64\pulse-hold'
if (Test-Path $packaged) { Copy-Item $packaged (Join-Path $holders 'aarch64\pulse-hold') -Force }

# 2. The next pulse.exe, embedding it (its own target dir: the packaged
# build is untouched).
$saved = $env:PULSE_HOLD_DIR
$env:PULSE_HOLD_DIR = $holders
cargo build --target-dir (Join-Path $NextDir 'build')
$built = $LASTEXITCODE
$env:PULSE_HOLD_DIR = $saved
if ($built -ne 0) { throw 'the next pulse.exe did not build' }
$next = Join-Path $NextDir 'build\debug\pulse.exe'
"next build: $next (holder $((Get-FileHash (Join-Path $holders 'x86_64\pulse-hold') -Algorithm SHA256).Hash.ToLower().Substring(0, 12)))"
}

# 3. The case, against an isolated daemon.
$env:TC_PROBE_NEXT_EXE = $next
& (Join-Path $PSScriptRoot 'run-probes.ps1') -Exe $Exe -RigEnv $RigEnv -Cases update_keeps_sessions -DataDir $DataDir -TimeoutMin $TimeoutMin
$rc = $LASTEXITCODE
Remove-Item Env:TC_PROBE_NEXT_EXE -ErrorAction SilentlyContinue

# 4. Whatever still runs from the sandbox's bin\ (a case that failed half-way
# leaves the service it deployed there): stopped by its exact path only.
$binExe = Join-Path $DataDir 'bin\pulse.exe'
Get-CimInstance Win32_Process -Filter "Name='pulse.exe'" | Where-Object { $_.ExecutablePath -eq $binExe } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue; "stopped $($_.ProcessId) ($binExe)" }
exit $rc
