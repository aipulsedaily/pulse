# Pulse - Velopack release publisher.
#
# This is the single pack/publish engine. Normal releases run it FROM GitHub
# Actions (.github\workflows\release.yml, triggered by pushing a vX.Y.Z tag);
# running it locally is the emergency/offline fallback and for staging proofs.
#
# Local flows:
#   .\installer\publish.ps1                        # pack + upload to GitHub Releases
#   .\installer\publish.ps1 -Local C:\tcfeed       # pack into a local feed dir (staging proof)
#   .\installer\publish.ps1 -Local C:\tcfeed -SkipBuild   # reuse target\release binaries
#   .\installer\publish.ps1 -SkipBuild -NoUpload   # full GitHub-path rehearsal, no publish
#
# Facts this script encodes (do not drift):
# - packId is AIPulseDaily.Pulse - NEVER bare "Pulse": Velopack's
#   uninstaller deletes its install dir, and the bare id would co-locate with
#   the data dir (%LOCALAPPDATA%\Pulse) and wipe journals/state. The org
#   prefix also keeps us clear of the crowded "Pulse" package namespace.
# - Version single-source: Cargo.toml [package] version.
# - --noPortable: a portable build of THIS app is a foot-gun (it would still
#   prefer the bin\ daemon).
# - Icon/splash are passed only when the assets exist (they are committed;
#   the guard keeps the script working even if they're ever absent).
# - Velopack manages NO startup shortcut: autostart stays the HKCU Run key,
#   self-healed by the daemon.
#
# Prereqs: Rust toolchain; vpk (`dotnet tool install -g vpk`); for the GitHub
# path additionally a GH token (VPK_GITHUB_TOKEN / --token).

[CmdletBinding()]
param(
    # Local feed directory: skip GitHub download/upload, emit the release
    # (Setup.exe + full/delta .nupkg + releases.win.json) into this dir.
    [string]$Local,
    # GitHub repo URL for download (delta base) + upload. Defaults to the
    # repo in Cargo.toml `repository`.
    [string]$Repo = 'https://github.com/aipulsedaily/pulse',
    # Reuse existing target\release binaries instead of rebuilding.
    [switch]$SkipBuild,
    # GitHub path, but stop before the upload: still downloads the delta base
    # and packs, publishes nothing. Used by the release workflow's dry_run and
    # for local pipeline rehearsal.
    [switch]$NoUpload
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot   # repo root (this file lives in installer\)

# -- version from Cargo.toml (single source) -----------------------------
$cargo = Get-Content (Join-Path $root 'Cargo.toml')
$verLine = $cargo | Where-Object { $_ -match '^\s*version\s*=\s*"([^"]+)"' } | Select-Object -First 1
if (-not $verLine) { throw 'Could not read version from Cargo.toml' }
$version = [regex]::Match($verLine, '"([^"]+)"').Groups[1].Value
Write-Host "Packaging Pulse v$version"

# -- vpk present? --------------------------------------------------------
$vpk = Get-Command vpk -ErrorAction SilentlyContinue
if (-not $vpk) {
    throw "vpk not found. Install it with: dotnet tool install -g vpk"
}

# -- build ---------------------------------------------------------------
if (-not $SkipBuild) {
    Write-Host 'scripts\build-holder.ps1 + cargo build --release (holders required)'
    Push-Location $root
    try {
        & (Join-Path $root 'scripts\build-holder.ps1')
        if ($LASTEXITCODE -ne 0) { throw "holder build failed ($LASTEXITCODE)" }
        $env:PULSE_REQUIRE_HOLDERS = '1'
        cargo build --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
    } finally {
        Remove-Item Env:PULSE_REQUIRE_HOLDERS -ErrorAction SilentlyContinue
        Pop-Location
    }
}

# -- the shipped pulse.exe must carry both session holders ----------------
# (a release without them silently keeps no ssh session alive)
# pulse.exe is a GUI-subsystem exe in release builds: `&` does not wait for
# it, so its output is lost. Wait for it and capture its output to a file.
$holdersOut = Join-Path ([System.IO.Path]::GetTempPath()) "pulse-holders-$PID.json"
$hp = Start-Process (Join-Path $root 'target\release\pulse.exe') -ArgumentList '--holders' -NoNewWindow -Wait -PassThru -RedirectStandardOutput $holdersOut
if ($hp.ExitCode -ne 0) { throw "pulse.exe --holders exited $($hp.ExitCode)" }
$holders = Get-Content $holdersOut -Raw | ConvertFrom-Json
Remove-Item $holdersOut -ErrorAction SilentlyContinue
foreach ($a in 'x86_64', 'aarch64') {
    $e = $holders | Where-Object { $_.arch -eq $a }
    if (-not $e -or $e.len -le 0 -or $e.sha -ne $e.manifest) {
        throw "pulse.exe does not embed a valid $a session holder - run scripts\build-holder.ps1 and rebuild"
    }
    $f = Join-Path $root "target\pulse-hold\$a\pulse-hold"
    if ((Test-Path $f) -and ((Get-FileHash $f -Algorithm SHA256).Hash.ToLower() -ne $e.sha)) {
        throw "pulse.exe embeds a different $a holder than target\pulse-hold - rebuild"
    }
}

# -- stage the pack dir (exactly the two shipped binaries) ---------------
$publish = Join-Path $root 'target\publish'
if (Test-Path $publish) { Remove-Item -Recurse -Force $publish }
New-Item -ItemType Directory -Force $publish | Out-Null
foreach ($bin in 'pulse.exe', 'pulse-ctl.exe') {
    $src = Join-Path $root "target\release\$bin"
    if (-not (Test-Path $src)) { throw "missing $src - build first" }
    Copy-Item $src $publish
}

# -- delta base: pull the previous release (GitHub path only) ------------
$outDir = Join-Path $root 'target\releases'
if ($Local) {
    $outDir = $Local
    New-Item -ItemType Directory -Force $outDir | Out-Null
} else {
    New-Item -ItemType Directory -Force $outDir | Out-Null
    Write-Host "vpk download github ($Repo)"
    vpk download github --repoUrl $Repo --outputDir $outDir
    # A missing previous release is fine (first publish) - vpk reports it;
    # deltas simply won't be generated.
}

# -- pack ----------------------------------------------------------------
$packArgs = @(
    'pack',
    '--packId', 'AIPulseDaily.Pulse',
    '--packTitle', 'Pulse',
    '--packAuthors', 'AI Pulse Daily',
    '--packVersion', $version,
    '--packDir', $publish,
    '--mainExe', 'pulse.exe',
    '--outputDir', $outDir,
    '--noPortable',
    # Quiet install (update-plan Axis 2): Start-menu entry only - no Desktop
    # shortcut, and NEVER a Startup shortcut (it would launch the GUI, not
    # --daemon; autostart stays the daemon-healed HKCU Run key).
    '--shortcuts', 'StartMenuRoot'
)
$icon = Join-Path $root 'assets\icon.ico'
if (Test-Path $icon) { $packArgs += @('--icon', $icon) }
$splash = Join-Path $root 'assets\splash.png'
if (Test-Path $splash) { $packArgs += @('--splashImage', $splash) }

Write-Host "vpk $($packArgs -join ' ')"
vpk @packArgs
if ($LASTEXITCODE -ne 0) { throw "vpk pack failed ($LASTEXITCODE)" }

# -- upload (GitHub path only) -------------------------------------------
if ($Local) {
    Write-Host "Local feed ready: $outDir"
    Write-Host "Point the app at it with: TC_UPDATE_FEED=$outDir"
} elseif ($NoUpload) {
    Write-Host "Dry run: pack complete, nothing uploaded. Artifacts in $outDir"
} else {
    Write-Host "vpk upload github ($Repo)"
    # vpk 1.2 does not read VPK_GITHUB_TOKEN from the environment on upload
    # (proven by the v0.1.0 run: ArgumentNullException 'token') — pass it.
    if (-not $env:VPK_GITHUB_TOKEN) { throw "VPK_GITHUB_TOKEN is not set (required for upload; use -NoUpload to rehearse)" }
    vpk upload github --repoUrl $Repo --outputDir $outDir --publish --releaseName "Pulse v$version" --tag "v$version" --token $env:VPK_GITHUB_TOKEN
    if ($LASTEXITCODE -ne 0) { throw "vpk upload failed ($LASTEXITCODE)" }
    Write-Host "Published v$version to $Repo"
}
