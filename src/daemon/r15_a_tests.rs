//! Review round 15, section A (daemon side): the reader line typed at the
//! nested shell's prompt fits busybox ash's line editor (Opus B R14-1,
//! reproduced: R14's 2583-byte line wedged an interactive Alpine ash in a
//! `> ` continuation, swallowing the payload and the user's commands).
//!
//! The line's real behaviour at an interactive busybox ash on a pty is
//! `generated_scripts`' ash leg; after `sudo su` into root's ash, the
//! `nohook_ash` probe. These pin the cap itself.

use super::bootstrap::{self, NESTED_LINE_MAX, READER_LINE_MAX};

/// The cap: at most 2000 bytes (ash cuts at about 2048: 2000 measured to
/// run, 2100 cut), and its OWN constant — the payload lines keep
/// `NESTED_LINE_MAX` (they are read by `read`, not edited).
#[test]
fn the_reader_line_fits_busybox_ashs_line_editor() {
    const { assert!(READER_LINE_MAX <= 2000 && READER_LINE_MAX < NESTED_LINE_MAX) };
    let hook = bootstrap::nested_injection("cafebabe12345678");
    let payload = bootstrap::nested_payload_for("cafebabe12345678", "echo X").expect("payload");
    let with = bootstrap::nested_injection_with("echo Y");
    for (what, inj) in [("hook injection", &hook), ("payload", &payload), ("injection with a body", &with)] {
        assert!(inj.reader.len() <= READER_LINE_MAX, "{what}: the reader is {} bytes, over the line editor's {READER_LINE_MAX}", inj.reader.len());
        assert!(inj.within_line_limit(), "{what}: within its limits");
    }
    // The limit is the line editor's, applied to the reader only: a reader
    // one byte over it is refused; the payload lines may be longer.
    let mut over = hook.clone();
    over.reader = format!("{}{}", hook.reader, " ".repeat(READER_LINE_MAX + 1 - hook.reader.len()));
    assert!(!over.within_line_limit(), "a reader over the cap is refused");
    assert!(hook.payload_lines().iter().any(|l| l.len() > READER_LINE_MAX), "premise: payload lines are longer than the reader cap (their own limit)");
    assert!(hook.payload_lines().iter().all(|l| l.len() <= NESTED_LINE_MAX));
    // Still recognized as Pulse's own noise, and so is R14's (longer) line.
    assert!(bootstrap::is_nested_reader(&hook.reader));
}
