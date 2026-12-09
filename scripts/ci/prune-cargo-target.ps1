# Trim target\ before the CI cargo cache saves it (.github/workflows/ci.yml):
# keep the DEPENDENCIES' build units, drop the workspace's own units and
# every final artifact (a checkout gives the workspace sources new mtimes,
# so its crates rebuild on every run anyway; caching them only costs
# transfer time).
#
# Why not Swatinem/rust-cache: cargo's build-dir layout (cargo 1.100) keeps
# each unit in <profile>\build\<package>\<hash>\. rust-cache (v2.9.x) cleans
# that directory by stripping the name after its last '-' and keeping only
# names it knows, so every hyphenated package (cfg-if, proc-macro2, ...) was
# deleted before the save, and each "warm" run rebuilt ~170 crates.
#
# Units superseded during this job (a dependency bumped after a partial
# cache restore: a new <hash> appeared beside the restored ones) are dropped
# too, so the cache does not grow with every lockfile change. "During this
# job" = written after the marker the workflow leaves right after the
# restore (-Marker); without it nothing is treated as superseded.
#
#   pwsh scripts/ci/prune-cargo-target.ps1 [-Target target] [-Marker target/.cache-restored]
param(
    [string]$Target = 'target',
    [string]$Marker = '',
    [string[]]$Workspace = @('pulse', 'pulse-hold'),
    # Not cargo profiles: separately cached (holders) or job-local outputs.
    [string[]]$Skip = @('pulse-hold', 'pulse-hold-next', 'next-exe')
)
$ErrorActionPreference = 'Stop'
if (-not (Test-Path $Target)) { "no $Target - nothing to prune"; return }

$since = $null
if ($Marker -and (Test-Path $Marker)) {
    # -Force: a dot-file is hidden on Linux.
    $since = (Get-Item -Force $Marker).LastWriteTimeUtc
    Remove-Item -Force $Marker
}

# Profile dirs: target\<profile> and target\<triple>\<profile>, each with a build\.
$profiles = @()
foreach ($d in Get-ChildItem -Directory -Force $Target) {
    if ($Skip -contains $d.Name) { continue }
    if (Test-Path (Join-Path $d.FullName 'build')) { $profiles += $d; continue }
    foreach ($e in Get-ChildItem -Directory -Force $d.FullName) {
        if (Test-Path (Join-Path $e.FullName 'build')) { $profiles += $e }
    }
}

$dropped = 0
foreach ($p in $profiles) {
    # Everything but build\ (final artifacts, incremental, locks).
    Get-ChildItem -Force $p.FullName | Where-Object { $_.Name -ne 'build' } |
        Remove-Item -Recurse -Force
    $build = Join-Path $p.FullName 'build'
    foreach ($pkg in Get-ChildItem -Directory -Force $build) {
        if ($Workspace -contains $pkg.Name) {
            Remove-Item -Recurse -Force $pkg.FullName
            continue
        }
        if ($since) {
            $units = @(Get-ChildItem -Directory -Force $pkg.FullName)
            $fresh = @($units | Where-Object { $_.LastWriteTimeUtc -ge $since })
            if ($fresh.Count -gt 0 -and $fresh.Count -lt $units.Count) {
                foreach ($u in $units | Where-Object { $_.LastWriteTimeUtc -lt $since }) {
                    Remove-Item -Recurse -Force $u.FullName
                    $dropped++
                }
            }
        }
    }
    "pruned $($p.FullName)"
}
"superseded units dropped: $dropped"
