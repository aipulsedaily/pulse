//! pulse-hold — the remote half of Pulse's session persistence.
//!
//! One holder process per Pulse terminal owns the remote PTY and the shell
//! (and therefore `sudo su` and the `claude` running inside it). It keeps a
//! screen-only terminal mirror, a bounded byte ring with keyframes, and the
//! marks the local daemon quotes back on reconnect. When Pulse reattaches,
//! the holder rebuilds "every line that scrolled since your last mark, plus
//! the live screen" with Pulse's OWN serializer (`src/daemon/serialize.rs`,
//! compiled here unmodified through the shim below), so the local journal
//! can be spliced gaplessly.
//!
//! This library half is portable on purpose — the engine, the wire and the
//! in-band verbs are unit-tested on Windows next to the daemon that consumes
//! them. Only `src/unix` (PTY, sockets, fork/exec) is Linux-specific.

pub mod engine;
pub mod ground;
pub mod replies;
pub mod verbs;
pub mod wire;

/// Pulse's serializer, compiled unmodified. It names its dependencies by
/// their daemon-relative paths (`super::session::EventProxy`,
/// `super::ImmediateProcessor`), so the same module tree is reproduced here
/// with shims of identical shape.
///
/// The inline module names Pulse's own `src/daemon` directory as its path:
/// a `#[path]` inside an inline module resolves relative to the module's
/// directory, which without this would be `crates/pulse-hold/src/daemon/` —
/// a directory that does not exist, so `../..` from it resolves on Windows
/// (lexically) but not on Linux (the kernel walks every component). Every
/// path here therefore traverses existing directories only.
#[path = "../../../src/daemon"]
pub mod daemon {
    pub mod session {
        use alacritty_terminal::event::{Event, EventListener};
        use std::sync::mpsc;

        /// Same shape as Pulse's `daemon::session::EventProxy`.
        pub struct EventProxy(mpsc::Sender<Event>);

        impl EventProxy {
            pub fn new(tx: mpsc::Sender<Event>) -> Self {
                Self(tx)
            }
        }

        impl EventListener for EventProxy {
            fn send_event(&self, event: Event) {
                let _ = self.0.send(event);
            }
        }
    }

    use alacritty_terminal::vte::ansi::{Processor, Timeout};
    use std::time::Duration;

    /// Same as Pulse's `daemon::NoSync`: synchronized-output blocks are
    /// applied immediately (a mirror must never sit on a `?2026h` frame).
    #[derive(Default)]
    pub struct NoSync;

    impl Timeout for NoSync {
        fn set_timeout(&mut self, _: Duration) {}
        fn clear_timeout(&mut self) {}
        fn pending_timeout(&self) -> bool {
            false
        }
    }

    pub type ImmediateProcessor = Processor<NoSync>;

    /// Pulse's `src/daemon/serialize.rs`, byte-for-byte the daemon's file.
    #[path = "serialize.rs"]
    pub mod serialize;

    /// serialize.rs exposes this one to its daemon siblings only; surfacing
    /// it here keeps the shared file warning-free in both builds (the
    /// daemon's anchor mapping is its other consumer).
    pub fn emitted_grid_rows(
        term: &alacritty_terminal::term::Term<session::EventProxy>,
    ) -> Vec<(i32, bool)> {
        serialize::emitted_grid_rows(term)
    }
}

/// Pulse's query palette, so a detached holder answers OSC color queries with
/// exactly what the local daemon would have answered.
#[path = "../../../src/palette.rs"]
pub mod palette;

/// serialize.rs's own tests use the daemon's ANSI stripper.
#[cfg(test)]
#[path = "../../../src/strip.rs"]
pub mod strip;

/// Holder ⇄ attach-client protocol generation. The attach client re-execs
/// the holder's own binary when a sidecar says the holder speaks another
/// generation, so the two always agree; Pulse ⇄ holder talk only through the
/// append-only in-band verbs (`verbs`) and the versioned pipe framing.
#[cfg(not(feature = "test-proto-next"))]
pub const PROTO: u32 = 1;
/// The harness's "next version" build (see Cargo.toml `test-proto-next`).
#[cfg(feature = "test-proto-next")]
pub const PROTO: u32 = 2;

/// Lowercase hex sha256 of `bytes` — the content address of a holder binary
/// (`~/.pulse/rt/<sha256[..12]>/pulse-hold`) and its self-check.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in d.iter() {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Hex-encode bytes (the OSC 7717 payload encoding).
pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Inverse of `hex`; None on odd length or a non-hex digit.
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    for pair in b.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            super::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hex_round_trip() {
        let v = b"{\"m\":7}\x07\x1b;".to_vec();
        assert_eq!(super::unhex(&super::hex(&v)).unwrap(), v);
        assert!(super::unhex("abc").is_none());
        assert!(super::unhex("zz").is_none());
    }
}
