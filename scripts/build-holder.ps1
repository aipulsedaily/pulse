# Build the remote session holder (pulse-hold) for both Linux arches and
# stage it where build.rs embeds it into pulse.exe:
#   target\pulse-hold\x86_64\pulse-hold
#   target\pulse-hold\aarch64\pulse-hold
#
# Static musl, linked with the toolchain's own rust-lld (.cargo\config.toml):
# no gcc / musl-gcc needed. One-time setup:
#   rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
#
# Run this BEFORE `cargo build --release` when the build should carry remote
# persistence; without it pulse.exe still builds and ssh terminals simply
# stay non-persistent ("holder not bundled").

# (No global ErrorActionPreference=Stop: cargo reports progress on stderr,
# which Windows PowerShell turns into error records when a caller redirects
# it. Failures are caught through $LASTEXITCODE instead.)
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    foreach ($pair in @(@('x86_64', 'x86_64-unknown-linux-musl'), @('aarch64', 'aarch64-unknown-linux-musl'))) {
        $arch = $pair[0]
        $triple = $pair[1]
        cargo build -p pulse-hold --profile hold --target $triple
        if ($LASTEXITCODE -ne 0) { throw "pulse-hold build failed for $triple" }
        $dst = Join-Path $root "target\pulse-hold\$arch"
        New-Item -ItemType Directory -Force $dst | Out-Null
        Copy-Item (Join-Path $root "target\$triple\hold\pulse-hold") (Join-Path $dst 'pulse-hold') -Force
        $h = (Get-FileHash (Join-Path $dst 'pulse-hold') -Algorithm SHA256).Hash.ToLower()
        Write-Host "pulse-hold $arch -> $dst  sha256 $h"
    }
}
finally {
    Pop-Location
}
