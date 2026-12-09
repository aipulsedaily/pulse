# A persist-probes shard's pulse.exe (.github/workflows/ci.yml): wait for the
# FIRST of the probe-build jobs' artifacts named <Prefix><builder> to exist
# in this run, and download it into -Dest. The shards do not `needs:` the
# builders: they set up WSL1 and their rig while the build runs, and two
# builders race so one slow runner does not hold every shard up.
#
#   fetch-probe-exe.ps1 -Prefix probe-exe-<attempt>- -Dest target\debug
#
# Needs GH_TOKEN (actions: read), GITHUB_REPOSITORY, GITHUB_RUN_ID,
# GITHUB_RUN_ATTEMPT. Fails at once when every builder has finished without
# uploading one, or after -TimeoutMin. Windows PowerShell 5.1 / pwsh 7.
param(
    [Parameter(Mandatory)][string]$Prefix,
    [Parameter(Mandatory)][string]$Dest,
    [string]$BuilderJobs = 'probe-build',
    [int]$TimeoutMin = 25,
    [int]$PollSec = 4
)
$ErrorActionPreference = 'Stop'
$repo = $env:GITHUB_REPOSITORY
$run = $env:GITHUB_RUN_ID
$attempt = $env:GITHUB_RUN_ATTEMPT
$t0 = Get-Date
$deadline = $t0.AddMinutes($TimeoutMin)
$name = $null
$polls = 0
while (-not $name) {
    $names = @(gh api "repos/$repo/actions/runs/$run/artifacts?per_page=100" --jq '.artifacts[] | select(.expired | not) | .name')
    if ($LASTEXITCODE -ne 0) { Write-Host "(artifact list failed: $LASTEXITCODE; retrying)" }
    $name = $names | Where-Object { $_ -like "$Prefix*" } | Sort-Object | Select-Object -First 1
    if ($name) { break }
    $polls++
    if ($polls % 5 -eq 0) {
        # Every builder done and none uploaded: the build failed; say so now.
        $jobs = @(gh api "repos/$repo/actions/runs/$run/attempts/$attempt/jobs?per_page=100" --jq ".jobs[] | select(.name | startswith(`"$BuilderJobs`")) | .status")
        if ($LASTEXITCODE -eq 0 -and $jobs.Count -gt 0 -and -not ($jobs | Where-Object { $_ -ne 'completed' })) {
            Start-Sleep -Seconds $PollSec  # (an upload that landed as the job ended)
            $names = @(gh api "repos/$repo/actions/runs/$run/artifacts?per_page=100" --jq '.artifacts[] | .name')
            $name = $names | Where-Object { $_ -like "$Prefix*" } | Sort-Object | Select-Object -First 1
            if (-not $name) { throw "every $BuilderJobs job finished and none uploaded $Prefix* (see their logs)" }
            break
        }
    }
    if ((Get-Date) -gt $deadline) { throw "no $Prefix* artifact after $TimeoutMin min" }
    Start-Sleep -Seconds $PollSec
}
$waited = [int]((Get-Date) - $t0).TotalSeconds
New-Item -ItemType Directory -Force $Dest | Out-Null
gh run download $run -R $repo -n $name -D $Dest
if ($LASTEXITCODE -ne 0) { throw "downloading $name failed ($LASTEXITCODE)" }
"$name -> $Dest (waited ${waited}s, $([int]((Get-Date) - $t0).TotalSeconds)s with the download)"
Get-ChildItem $Dest -File | ForEach-Object { "  $($_.Name)  $([int]($_.Length / 1MB)) MB" }
