#!/usr/bin/env bash
# CI (Linux): build the static holders the harness and holder-arm64 use.
#   target/pulse-hold/{x86_64,aarch64}/pulse-hold   the packaged builds
#   target/pulse-hold-next/x86_64/pulse-hold        the NEXT wire protocol
#                                                  (test-proto-next,test-faults; S9, S15)
# Each packaged build is checked static (no PT_INTERP). Same commands the
# holder-linux job ran inline before CI was sharded.
set -eu
cd "$(dirname "$0")/../.."
for pair in x86_64:x86_64-unknown-linux-musl aarch64:aarch64-unknown-linux-musl; do
    arch=${pair%%:*}; triple=${pair#*:}
    cargo build -p pulse-hold --profile hold --target "$triple"
    mkdir -p "target/pulse-hold/$arch"
    cp "target/$triple/hold/pulse-hold" "target/pulse-hold/$arch/pulse-hold"
    if readelf -l "target/pulse-hold/$arch/pulse-hold" | grep -q INTERP; then
        echo "::error::pulse-hold $arch is dynamically linked (PT_INTERP present)"; exit 1
    fi
    sha256sum "target/pulse-hold/$arch/pulse-hold"
done
cargo build -p pulse-hold --profile hold --target x86_64-unknown-linux-musl --features test-proto-next,test-faults
mkdir -p target/pulse-hold-next/x86_64
cp target/x86_64-unknown-linux-musl/hold/pulse-hold target/pulse-hold-next/x86_64/pulse-hold
sha256sum target/pulse-hold-next/x86_64/pulse-hold
target/pulse-hold/x86_64/pulse-hold version
