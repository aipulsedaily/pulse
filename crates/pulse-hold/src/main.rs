//! The `pulse-hold` executable. Linux-only by nature (it owns a Linux PTY);
//! on other platforms it is a stub so the workspace still builds and the
//! portable library tests still run there.

#[cfg(unix)]
mod unix;

#[cfg(unix)]
fn main() {
    std::process::exit(unix::main());
}

#[cfg(not(unix))]
fn main() {
    eprintln!("pulse-hold runs on the remote Linux host; this platform only builds its library");
    std::process::exit(2);
}
