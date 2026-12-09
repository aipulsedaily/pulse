# A persist-probes shard's pulse.exe (.github/workflows/ci.yml): wait for the
# FIRST of the probe-build jobs' artifacts named <Prefix><attempt>-<builder>
# to exist in this run, and download it into -Dest. Every attempt of a run
# builds the same commit, so any attempt's build is the right one: the
# NEWEST attempt that has one wins. ("Re-run failed jobs" reruns only the
# failed shard; its builders passed in an earlier attempt and are not
# rerun, so a shard that insisted on its own attempt's build found none.) The shards do not `needs:` the
# builders: they set up WSL1 and their rig while the build runs, and two
# builders race so one slow runner does not hold every shard up.
#
#   fetch-probe-exe.ps1 -Prefix probe-exe- -Dest target\debug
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
# <Prefix><attempt>-<builder>: the highest attempt, then the first builder.
function Select-Newest([string[]]$Names) {
    $Names | Where-Object { $_ -like "$Prefix*" } | ForEach-Object {
        if ($_.Substring($Prefix.Length) -match '^(\d+)-') { [pscustomobject]@{ Name = $_; Attempt = [int]$Matches[1] } }
    } | Sort-Object @{ Expression = 'Attempt'; Descending = $true }, Name | Select-Object -First 1 -ExpandProperty Name
}
$repo = $env:GITHUB_REPOSITORY
$run = $env:GITHUB_RUN_ID
$attempt = $env:GITHUB_RUN_ATTEMPT
$t0 = Get-Date
$deadline = $t0.AddMinutes($TimeoutMin)
$name = $null
$polls = 0
while (-not $name) {
    # (Listed with a size: an artifact is listed while its upload is still
    # being finalized, and cannot be downloaded until it is.)
    $names = @(gh api "repos/$repo/actions/runs/$run/artifacts?per_page=100" --jq '.artifacts[] | select((.expired | not) and .size_in_bytes > 0) | .name')
    if ($LASTEXITCODE -ne 0) { Write-Host "(artifact list failed: $LASTEXITCODE; retrying)" }
    $name = Select-Newest $names
    if ($name) { break }
    $polls++
    if ($polls % 5 -eq 0) {
        # Every builder done and none uploaded: the build failed; say so now.
        $jobs = @(gh api "repos/$repo/actions/runs/$run/attempts/$attempt/jobs?per_page=100" --jq ".jobs[] | select(.name | startswith(`"$BuilderJobs`")) | .status")
        if ($LASTEXITCODE -eq 0 -and $jobs.Count -gt 0 -and -not ($jobs | Where-Object { $_ -ne 'completed' })) {
            Start-Sleep -Seconds $PollSec  # (an upload that landed as the job ended)
            $names = @(gh api "repos/$repo/actions/runs/$run/artifacts?per_page=100" --jq '.artifacts[] | select(.size_in_bytes > 0) | .name')
            $name = Select-Newest $names
            if (-not $name) { throw "every $BuilderJobs job finished and none uploaded $Prefix* (see their logs)" }
            break
        }
    }
    if ((Get-Date) -gt $deadline) { throw "no $Prefix* artifact after $TimeoutMin min" }
    Start-Sleep -Seconds $PollSec
}
$waited = [int]((Get-Date) - $t0).TotalSeconds
New-Item -ItemType Directory -Force $Dest | Out-Null
# Retried: a just-listed artifact can still answer 404 for a few seconds.
for ($try = 1; ; $try++) {
    gh run download $run -R $repo -n $name -D $Dest
    if ($LASTEXITCODE -eq 0) { break }
    if ($try -ge 20) { throw "downloading $name failed ($LASTEXITCODE) after $try tries" }
    Start-Sleep -Seconds 3
}
"$name -> $Dest (waited ${waited}s, $([int]((Get-Date) - $t0).TotalSeconds)s with the download)"
Get-ChildItem $Dest -File | ForEach-Object { "  $($_.Name)  $([int]($_.Length / 1MB)) MB" }
