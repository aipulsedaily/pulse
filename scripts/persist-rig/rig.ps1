# A DISPOSABLE Alpine sshd target under WSL for the remote-persistence probes.
# Used by CI (.github/workflows/ci.yml, job persist-probes) and by developers.
#
#   rig.ps1 -Action up   [-Name pulse-ci-wsl1] [-Port 2313] [-Version 1] [-WorkDir <dir>] [-RootFs <tar>]
#   rig.ps1 -Action down [-Name pulse-ci-wsl1] [-WorkDir <dir>]
#
# `up` imports a pinned Alpine minirootfs as its own WSL distro (WSL1 by
# default: GitHub-hosted Windows runners have no nested virtualization, so no
# WSL2), runs setup.sh in it, starts sshd on 127.0.0.1:<Port> (WSL1 and WSL2
# both share the host's loopback), generates a throwaway key and known_hosts,
# and writes `<WorkDir>\rig.env` with the TC_PERSIST_RIG value the probes read.
# `down` stops that sshd, unregisters the distro and removes WorkDir.
#
# Safety: it only ever touches a distro whose name starts with pulse-ci-,
# pulse-persist-, pulse-r2- or pulse-probe- (refuses anything else), never
# another distro.
# Windows PowerShell 5.1 and pwsh 7 compatible.
param(
    [Parameter(Mandatory)][ValidateSet('up', 'down')][string]$Action,
    [string]$Name = 'pulse-ci-wsl1',
    [int]$Port = 2313,
    [ValidateSet(1, 2)][int]$Version = 1,
    [string]$WorkDir = '',
    [string]$RootFs = ''
)
# Not 'Stop': Windows PowerShell 5.1 turns a native tool's stderr into
# terminating errors under it. Failures are checked explicitly instead.
$ErrorActionPreference = 'Continue'
if ($Name -notmatch '^pulse-(ci|persist|r2|probe)-[a-z0-9-]+$') {
    throw "refusing: the rig distro name must start with pulse-ci-, pulse-persist-, pulse-r2- or pulse-probe- (got '$Name')"
}
if (-not $WorkDir) {
    $tmp = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { $env:TEMP }
    $WorkDir = Join-Path $tmp "pulse-persist-rig\$Name"
}
# Pinned Alpine minirootfs (x86_64). Bump URL and sha256 together.
$RootFsUrl = 'https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/x86_64/alpine-minirootfs-3.24.4-x86_64.tar.gz'
$RootFsSha = 'cdaa38cb8de3537967ee5b6c9b6cd00cc962da2b018e6eea48696bb274923012'

function Get-RigDistros {
    # wsl.exe -l prints UTF-16; strip the NULs.
    $raw = & wsl.exe -l -q 2>$null
    @($raw | ForEach-Object { ($_ -replace "`0", '').Trim() } | Where-Object { $_ })
}

$pidFile = Join-Path $WorkDir 'sshd.pid'

if ($Action -eq 'down') {
    if (Test-Path $pidFile) {
        $p = [int](Get-Content $pidFile)
        $pr = Get-CimInstance Win32_Process -Filter "ProcessId=$p" -ErrorAction SilentlyContinue
        # Only the launcher this script started (its command line names the distro).
        if ($pr -and $pr.CommandLine -like "*-d $Name *") {
            Stop-Process -Id $p -Force -ErrorAction SilentlyContinue
            "stopped sshd launcher $p"
        }
    }
    if ((Get-RigDistros) -contains $Name) {
        & wsl.exe --terminate $Name 2>$null | Out-Null
        & wsl.exe --unregister $Name 2>$null | Out-Null
        "unregistered $Name"
    }
    Remove-Item -Recurse -Force $WorkDir -ErrorAction SilentlyContinue
    "rig $Name down"
    return
}

New-Item -ItemType Directory -Force (Join-Path $WorkDir 'fs'), (Join-Path $WorkDir 'ssh') | Out-Null

# 1. The pinned rootfs, hash-checked.
if (-not $RootFs) {
    $RootFs = Join-Path $WorkDir 'alpine-minirootfs.tar.gz'
    if (-not (Test-Path $RootFs)) {
        "downloading $RootFsUrl"
        $ProgressPreference = 'SilentlyContinue'
        Invoke-WebRequest -UseBasicParsing -Uri $RootFsUrl -OutFile $RootFs
    }
}
$got = (Get-FileHash -Algorithm SHA256 $RootFs).Hash.ToLower()
if ($got -ne $RootFsSha) { throw "rootfs sha256 mismatch: $got (want $RootFsSha)" }

# 2. The distro (WSL1 by default).
if ((Get-RigDistros) -notcontains $Name) {
    & wsl.exe --import $Name (Join-Path $WorkDir 'fs') $RootFs --version $Version
    if ($LASTEXITCODE -ne 0) { throw "wsl --import $Name (version $Version) failed ($LASTEXITCODE)" }
}

# 3. A throwaway client key (no passphrase).
$key = Join-Path $WorkDir 'ssh\id_ed25519'
if (-not (Test-Path $key)) {
    # Windows PowerShell 5.1 drops an empty-string native argument; pwsh 7
    # passes it. Feed -N the empty passphrase either way.
    if ($PSVersionTable.PSVersion.Major -ge 7) { & ssh-keygen.exe -q -t ed25519 -N '' -f $key } else { & ssh-keygen.exe -q -t ed25519 -N '""' -f $key }
    if (-not (Test-Path $key)) { throw 'ssh-keygen failed' }
}
$pubWsl = (& wsl.exe -d $Name -u root -- wslpath -a ($key -replace '\\', '/')).Trim() + '.pub'

# 4. Users, sudo, sshd config (setup.sh), fed on stdin without a BOM/CRs.
# WSL1 can generate a resolv.conf with only IPv6 site-local placeholders
# (fec0:0:0:ffff::1) that resolve nothing; setup.sh falls back to the host's
# IPv4 resolvers (WSL1 shares the host's network stack) in that case only.
$dns = @(Get-NetIPConfiguration -ErrorAction SilentlyContinue |
    Where-Object { $_.IPv4DefaultGateway -and $_.NetAdapter.Status -eq 'Up' } |
    ForEach-Object { $_.DNSServer | Where-Object { $_.AddressFamily -eq 2 } | ForEach-Object { $_.ServerAddresses } } |
    Where-Object { $_ -match '^\d+\.\d+\.\d+\.\d+$' } | Select-Object -Unique)
$dnsArg = if ($dns.Count) { $dns -join ',' } else { '-' }
# Written as a BOM-free LF file and run by path (stdin through a native pipe
# picks up the console encoding's BOM on Windows PowerShell).
$setupCopy = Join-Path $WorkDir 'setup.sh'
$script = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'setup.sh')) -replace "`r", ''
[IO.File]::WriteAllText($setupCopy, $script, (New-Object System.Text.UTF8Encoding $false))
$setupWsl = (& wsl.exe -d $Name -u root -- wslpath -a ($setupCopy -replace '\\', '/')).Trim()
$out = & wsl.exe -d $Name -u root -- sh $setupWsl $Port $pubWsl $dnsArg 2>&1
$out | ForEach-Object { "  setup: $_" }
if (-not ($out -match 'setup-ok')) { throw "rig setup failed in $Name" }

# 5. sshd in the foreground, kept alive by its wsl.exe launcher. NO
# Start-Process redirection: that path creates the launcher with inherited
# handles, and a long-lived child holding the caller's stdout pipe hangs
# whoever reads it (a CI step never ends). sshd logs to a file in the distro.
# R15: started with NO window at all (`nowin.ps1`): where Windows Terminal
# is the default console host it ignores -WindowStyle Hidden, and the
# launcher stood on the desktop for the rig's life.
. (Join-Path $PSScriptRoot 'nowin.ps1')
$p = Start-NoWindow "wsl.exe -d $Name -u root -- sh -c `"exec /usr/sbin/sshd -D -e -f /etc/ssh/sshd_rig 2>>/var/log/sshd_rig.log`""
$p.Id | Set-Content $pidFile

# 6. Wait for it, pin its host key, prove key auth.
$kh = Join-Path $WorkDir 'ssh\known_hosts'
Remove-Item $kh -ErrorAction SilentlyContinue
$ok = $false
for ($i = 0; $i -lt 30 -and -not $ok; $i++) {
    Start-Sleep 1
    $r = & ssh.exe -i $key -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=$kh -o BatchMode=yes -o ConnectTimeout=5 -p $Port tester@127.0.0.1 'echo rig-ssh-ok' 2>&1
    $ok = [bool]($r -match 'rig-ssh-ok')
}
if (-not $ok) { & wsl.exe -d $Name -u root -- tail -n 20 /var/log/sshd_rig.log; throw "sshd on 127.0.0.1:$Port never answered" }
$rig = "-i $key -o UserKnownHostsFile=$kh -p $Port tester@127.0.0.1"
"TC_PERSIST_RIG=$rig" | Set-Content (Join-Path $WorkDir 'rig.env') -Encoding ascii
"rig $Name up (WSL$Version, port $Port)"
"TC_PERSIST_RIG=$rig"
