//! Build-time embedding for pulse.exe:
//!
//! 1. Windows resources: icon + FileVersion/ProductVersion for BOTH bins
//!    (pulse.exe and pulse-ctl.exe — winresource links the same compiled
//!    resource into every binary target). No-ops gracefully if
//!    `assets/icon.ico` is ever absent, so `cargo build` never needs the
//!    image toolchain (resvg/ImageMagick); the icon is committed, so a normal
//!    clone always takes the resource path. FileVersion/ProductVersion
//!    default from CARGO_PKG_VERSION — Cargo.toml stays the single version
//!    source.
//!
//! 2. The remote session holder (`pulse-hold`, static musl Linux binaries
//!    for x86_64 and aarch64) and their sha256 manifest. The binaries are
//!    built by `scripts/build-holder.ps1` (locally) or the release
//!    workflow's Linux job into `target/pulse-hold/<arch>/pulse-hold` (or
//!    `$PULSE_HOLD_DIR/<arch>/pulse-hold`). Embedding them — rather than
//!    shipping loose files — keeps a binary and its compiled-in hash
//!    impossible to tear apart across an update. A build without them still
//!    works: remote persistence then reports "holder not bundled" and every
//!    ssh terminal runs exactly as before.

use std::path::{Path, PathBuf};

fn embed_holders() {
    println!("cargo:rerun-if-env-changed=PULSE_HOLD_DIR");
    // A RELEASE build must carry both holders: set PULSE_REQUIRE_HOLDERS=1
    // (release.yml and installer/publish.ps1 do) and a missing or unusable
    // holder fails the build instead of shipping a pulse.exe that silently
    // cannot keep any session.
    println!("cargo:rerun-if-env-changed=PULSE_REQUIRE_HOLDERS");
    let required = std::env::var("PULSE_REQUIRE_HOLDERS").is_ok_and(|v| v == "1");
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let dir = std::env::var_os("PULSE_HOLD_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("target").join("pulse-hold"));
    // A directory rerun-if-changed is scanned recursively; create it so a
    // build without holders is not "always dirty".
    let _ = std::fs::create_dir_all(&dir);
    println!("cargo:rerun-if-changed={}", dir.display());
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    for arch in ["x86_64", "aarch64"] {
        let src = dir.join(arch).join("pulse-hold");
        // The files themselves, not just the directory: an artifact
        // extracted with an old mtime must still re-run this script.
        println!("cargo:rerun-if-changed={}", src.display());
        let bytes = std::fs::read(&src).unwrap_or_default();
        // Refuse anything that is not a static Linux ELF for this arch: an
        // accidentally copied Windows build must never be uploaded. A file
        // that IS there but is wrong is always an error — never a silent
        // empty holder.
        let ok = elf_ok(&bytes, arch);
        if !bytes.is_empty() && !ok {
            panic!("{} is not a static Linux ELF for {arch}", src.display());
        }
        if required && bytes.is_empty() {
            panic!("PULSE_REQUIRE_HOLDERS=1 but {} is missing (run scripts/build-holder.ps1)", src.display());
        }
        std::fs::write(out.join(format!("pulse-hold-{arch}")), &bytes).expect("write embedded holder");
        let sha = if bytes.is_empty() { String::new() } else { sha256_hex(&bytes) };
        println!("cargo:rustc-env=PULSE_HOLD_SHA_{}={sha}", arch.to_ascii_uppercase());
    }
}

/// ELF64 little-endian, the right machine, and no PT_INTERP (needs no libc
/// on the server).
fn elf_ok(b: &[u8], arch: &str) -> bool {
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 || b[5] != 1 {
        return false;
    }
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let machine = u16_at(18);
    let want = if arch == "x86_64" { 62 } else { 183 };
    if machine != want {
        return false;
    }
    let phoff = u64::from_le_bytes(b[32..40].try_into().unwrap()) as usize;
    let (phentsize, phnum) = (u16_at(54) as usize, u16_at(56) as usize);
    if phnum == 0 || phentsize < 4 {
        return false; // an executable has program headers
    }
    (0..phnum).all(|i| {
        let o = i.checked_mul(phentsize).and_then(|x| x.checked_add(phoff));
        o.and_then(|o| Some((o, o.checked_add(4)?)))
            .is_some_and(|(o, e)| e <= b.len() && u32::from_le_bytes(b[o..e].try_into().unwrap()) != 3)
    })
}

fn sha256_hex(b: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

fn main() {
    embed_holders();
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    if !Path::new("assets/icon.ico").exists() {
        // Defensive: no icon, no resource. Version resources without an
        // icon would still be nice, but winresource needs windres/rc
        // plumbing either way — keep a no-icon build a plain no-op.
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon.ico");
    // Task Manager / file-properties display names (the crate id is the
    // lowercase "pulse"; the product is "Pulse").
    res.set("ProductName", "Pulse");
    res.set("FileDescription", "Pulse");
    res.compile().expect("windows resource (icon/version) failed to compile");
}
