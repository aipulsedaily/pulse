//! Review round 14, section A (daemon side): the reader's fish head (Astra
//! 15: fish never answered the injection — its held input waited out the
//! 10 s backstop, and the payload lines landed at its prompt).
//!
//! The reader now opens with a polyglot head that POSIX shells and fish
//! split differently (see `bootstrap::NESTED_READER_TEMPLATE`). Its real
//! behaviour — the note in fish, no note in a fish carrying a token, the
//! POSIX reader unchanged in busybox sh, dash, bash and zsh — runs in real
//! shells on the rig (`generated_scripts`). These pin the quoting the
//! probe relies on, with each family's own single-quote rule.

use super::bootstrap::{self, NOHOOK_NOTE_FAMILY_JSON};

/// The byte offsets of `s` OUTSIDE single quotes (code, double-quoted
/// strings included), per a family's rule:
/// POSIX has no escape inside single quotes; fish takes `\'` and `\\` there.
/// Returns (unquoted byte offsets, where a `#` comment starts, if any).
fn unquoted(s: &str, fish: bool) -> (Vec<usize>, Option<usize>) {
    let b = s.as_bytes();
    let (mut out, mut i, mut inq, mut indq) = (Vec::new(), 0, false, false);
    while i < b.len() {
        let c = b[i];
        if indq {
            // Inside double quotes (both families): code, not a single-
            // quoted literal; `\` escapes the next byte; `'` and `#` are
            // literal.
            out.push(i);
            if c == b'\\' {
                out.push(i + 1);
                i += 2;
                continue;
            }
            if c == b'"' {
                indq = false;
            }
        } else if inq {
            if fish && c == b'\\' && matches!(b.get(i + 1), Some(b'\'' | b'\\')) {
                i += 2;
                continue;
            }
            if c == b'\'' {
                inq = false;
            }
        } else if c == b'\'' {
            inq = true;
        } else if c == b'"' {
            out.push(i);
            indq = true;
        } else {
            // A comment starts at a `#` that begins a word.
            if c == b'#' && (i == 0 || matches!(b[i - 1], b' ' | b';' | b'\t')) {
                return (out, Some(i));
            }
            out.push(i);
        }
        i += 1;
    }
    (out, None)
}

/// Astra 15 (fish): the head ` true '\' ; : ';<FISH>;#'; ` — POSIX quotes
/// the whole fish reader (it is `:`'s argument) and runs the POSIX reader
/// that follows; fish runs the fish reader and takes everything after it
/// for a comment. The fish reader reads exactly the four payload lines (in
/// a `sh` with echo off), checks the four tags, and says "no hooks here"
/// (family) under the injection's token only in a shell with no Pulse
/// token — after the reads, evaluating nothing.
#[test]
fn fish_runs_its_own_reader_and_posix_quotes_it() {
    let inj = bootstrap::nested_injection("cafebabe12345678");
    let r = &inj.reader;
    let head = " true '\\' ; : ';";
    assert!(r.starts_with(head), "the polyglot head: {}", &r[..40]);
    let end = r.find(";#';").expect("the fish reader's end");
    let fish = &r[head.len()..end];
    assert!(!fish.contains('\'') && !fish.contains('!'), "nothing in it ends POSIX's quote or expands history");
    // POSIX: every byte of the fish reader is quoted; no comment; the POSIX
    // reader runs (` unset` right after the head, unquoted).
    // (Scanned through the head and the first bytes of the POSIX reader.)
    let span = &r[..end + 12];
    let (posix_bare, posix_comment) = unquoted(span, false);
    assert!(posix_comment.is_none(), "POSIX takes no part of the line for a comment");
    assert!((head.len()..end).all(|i| !posix_bare.contains(&i)), "POSIX: the fish reader is one quoted word");
    let posix_at = end + 4;
    assert!(r[posix_at..].starts_with(" unset __qa ") && posix_bare.contains(&(posix_at + 1)), "POSIX: its reader runs");
    // fish: the string ends right before `;<FISH>` (its `\'` is a quote);
    // the fish reader is code; the `#` after it starts the comment.
    let (fish_bare, fish_comment) = unquoted(span, true);
    assert_eq!(fish_comment, Some(end + 1), "fish: everything after its reader is a comment");
    assert!((head.len()..end).all(|i| fish_bare.contains(&i)), "fish: the fish reader is code");
    // The fish reader itself.
    let opens = fish.matches("begin;").count() + fish.matches("if ").count();
    assert_eq!(opens, fish.matches("end").count(), "balanced blocks");
    let reads = fish.find("head -n 4").expect("reads the four lines");
    assert!(fish[..reads].contains("stty -echo") && fish[reads..].find("stty echo").is_some(), "with echo off, restored");
    // R15 (A9): the four tags in order, in one anchored match over the
    // first nine bytes of each line (` : ' #pX:` — `.` for the quote fish's
    // code may not spell; a regex: fish 4's globs have no `?`); the
    // trailing "" keeps `string sub` off stdin when fewer lines came.
    assert!(
        fish.contains("string match -qr -- \"^ : . #pb: : . #pc: : . #pz: : . #pe:\\$\" (string join \"\" (string sub -l 9 -- $__pulse_b \"\"))"),
        "the four tags checked, in order"
    );
    let note = fish.find("hnote").expect("the note");
    assert!(reads < note && fish[..note].contains("not set -q __TC_TOK"), "after the reads, never in a shell with a Pulse token");
    assert!(fish[note..].contains(&pulse_hold::hex(NOHOOK_NOTE_FAMILY_JSON.as_bytes())), "the family note");
    assert!(!fish.contains("eval") && !fish.contains("source"), "fish evaluates nothing");
    assert!(inj.within_line_limit(), "the whole line fits the line editor's limit: {}", r.len());
    assert!(bootstrap::is_nested_reader(r));
}
