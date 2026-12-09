# Run the remote-persistence probes (cases.txt) against the rig rig.ps1 brought
# up, with an ISOLATED daemon (its own TC_DATA_DIR - never the machine's).
#
#   run-probes.ps1 -Exe target\debug\pulse.exe [-RigEnv <WorkDir>\rig.env] [-Cases a,b] [-DataDir <dir>]
#   run-probes.ps1 ... -Shard <k> -ShardCount <n>
#
# -Shard: only the cases.txt cases tagged `@k` (an untagged case is shard 0),
# CI running each shard on its own runner and rig. Every tag must be below
# -ShardCount, so no case can sit in a shard nobody runs. -ListOnly prints the
# selected cases and runs nothing.
#
# Green only when EVERY listed case ran and PASSED: a FAIL, a SKIP (an
# environment-gated case that could not run is not a pass) or a missing
# case fails the run. Windows PowerShell 5.1 and pwsh 7 compatible.
param(
    [string]$Exe = '',
    [string]$RigEnv = '',
    [string]$Cases = '',
    [int]$Shard = -1,
    [int]$ShardCount = 0,
    [string]$DataDir = '',
    [int]$TimeoutMin = 45,
    [switch]$ListOnly
)
$ErrorActionPreference = 'Continue'
if (-not $Cases) {
    # One case per line, optionally tagged with its CI shard: `name @k`.
    $entries = @(Get-Content (Join-Path $PSScriptRoot 'cases.txt') |
        ForEach-Object { ($_ -replace '#.*$', '').Trim() } | Where-Object { $_ } | ForEach-Object {
            if ($_ -notmatch '^([A-Za-z0-9_]+)(?:\s+@(\d+))?$') { throw "cases.txt: bad line '$_'" }
            [pscustomobject]@{ Name = $Matches[1]; Shard = $(if ($Matches[2]) { [int]$Matches[2] } else { 0 }) }
        })
    if ($Shard -ge 0) {
        if ($ShardCount -le $Shard) { throw "-Shard $Shard needs -ShardCount above it (got $ShardCount)" }
        $orphans = @($entries | Where-Object { $_.Shard -ge $ShardCount })
        if ($orphans.Count) { throw "cases.txt tags case(s) with a shard CI does not run (-ShardCount $ShardCount): $(($orphans | ForEach-Object { "$($_.Name) @$($_.Shard)" }) -join ', ')" }
        $entries = @($entries | Where-Object { $_.Shard -eq $Shard })
    }
    $Cases = ($entries | ForEach-Object { $_.Name }) -join ','
}
$list = @($Cases -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ })
if ($list.Count -eq 0) { throw 'no probe cases' }
if ($ListOnly) { $list; return }

$tmp = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { $env:TEMP }
if (-not $Exe) { throw '-Exe is required' }
$Exe = (Resolve-Path $Exe).Path
if (-not $DataDir) { $DataDir = Join-Path $tmp 'tc-persist-probe' }

# The rig: rig.env from rig.ps1, or TC_PERSIST_RIG already in the env.
if ($RigEnv) {
    $line = Get-Content $RigEnv | Where-Object { $_ -like 'TC_PERSIST_RIG=*' } | Select-Object -First 1
    if (-not $line) { throw "no TC_PERSIST_RIG in $RigEnv" }
    $env:TC_PERSIST_RIG = $line.Substring('TC_PERSIST_RIG='.Length)
}
if (-not $env:TC_PERSIST_RIG) { throw 'TC_PERSIST_RIG is not set (run rig.ps1 -Action up, pass -RigEnv)' }
# The nested-shell probes take a complete opener over the same real sshd.
$env:TC_COMP_SSH_RIG = "ssh $($env:TC_PERSIST_RIG)"
Remove-Item Env:TC_SSH_VIA_WSL -ErrorAction SilentlyContinue


function Stop-Ours {
    # Only processes running THIS exact binary (the isolated daemon and any
    # daemon a case restarted) - never another Pulse.
    Get-Process pulse -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $Exe } |
        ForEach-Object { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue; "stopped $($_.Id)" }
}

$env:TC_DATA_DIR = $DataDir
Remove-Item -Recurse -Force $DataDir -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $DataDir | Out-Null
$out = Join-Path $DataDir 'probe.out'
$err = Join-Path $DataDir 'probe.err'
$failed = $true
try {
    # R15: no window, ever (a debug pulse.exe is a console program; see nowin.ps1).
    . (Join-Path $PSScriptRoot 'nowin.ps1')
    $d = Start-NoWindow "`"$Exe`" --daemon"
    "isolated daemon pid $($d.Id), data dir $DataDir"
    for ($i = 0; $i -lt 60 -and -not (Test-Path (Join-Path $DataDir 'daemon.json')); $i++) { Start-Sleep -Milliseconds 500 }
    if (-not (Test-Path (Join-Path $DataDir 'daemon.json'))) { throw 'the isolated daemon never wrote daemon.json' }

    "probing: $($list -join ', ')"
    # Output to files, and wait for THIS process only: a daemon a case
    # restarts inherits console handles and would hold a pipe open forever.
    $p = Start-Process -FilePath $Exe -ArgumentList '--probe', ($list -join ',') -PassThru -NoNewWindow `
        -RedirectStandardOutput $out -RedirectStandardError $err
    $null = $p.Handle  # keeps ExitCode readable after exit
    if (-not $p.WaitForExit($TimeoutMin * 60 * 1000)) {
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
        throw "the probe run exceeded $TimeoutMin min"
    }
    $text = Get-Content -Raw -Encoding UTF8 $out
    $etext = Get-Content -Raw -Encoding UTF8 $err -ErrorAction SilentlyContinue
    $text
    if ($etext) { "--- stderr ---"; $etext }
    $missing = @($list | Where-Object { $text -notmatch ('\[probe\] ' + [regex]::Escape($_) + ' ') })
    $allPass = $text -match '\[probe\] all cases PASS'
    "probe exit code $($p.ExitCode)"
    if ($missing.Count) { "::error::cases that never ran: $($missing -join ', ')" }
    elseif ($p.ExitCode -ne 0 -or -not $allPass) { '::error::a persistence probe FAILED or was SKIPPED (a skip is not a pass)' }
    else { $failed = $false; "all $($list.Count) persistence probes PASS" }
}
finally {
    Stop-Ours
}
if ($failed) { exit 1 }
