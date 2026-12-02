//! Review round 13, section A (daemon side): the reader's "no hooks here"
//! note (Opus A R12-1; the format agreed with r13-b2, who consumes it).
//! The reader's real behaviour — the note in busybox ash and dash, none in
//! a shell that carries a token, none when bash or zsh evaluated its body,
//! `decode` when bash had no `cksum` — runs in real shells on the rig: the
//! `generated_scripts` probe. These pin the contract the probe executes.

use super::bootstrap::{self, NESTED_TAGS, NOHOOK_KIND, NOHOOK_NOTE_DECODE_JSON, NOHOOK_NOTE_FAMILY_JSON};
use pulse_hold::verbs::{self, Verb};

/// The `hnote` the reader prints, as Pulse decodes it.
fn decoded(json: &str) -> (String, serde_json::Value) {
    let v: serde_json::Value = serde_json::from_str(json).unwrap();
    match verbs::decode(verbs::HNOTE, json.as_bytes()) {
        Some(Verb::Note(n)) => (n.kind, v),
        other => panic!("an hnote: {other:?}"),
    }
}

/// The two notes are the agreed JSON, decode as `hnote` kind `nohook`, and
/// the reader prints exactly their hex — after `stty echo`, after the
/// family's eval, guarded by: all four tags ours (the token is assigned only inside their gate), nothing
/// evaluated (the eval path unsets the token first), no Pulse token in the
/// shell, a hex token.
#[test]
fn the_reader_says_no_hooks_here_only_where_nothing_was_evaluated() {
    for (json, why) in [(NOHOOK_NOTE_FAMILY_JSON, "family"), (NOHOOK_NOTE_DECODE_JSON, "decode")] {
        let (kind, v) = decoded(json);
        assert_eq!(kind, NOHOOK_KIND);
        assert_eq!((v["v"].as_u64(), v["why"].as_str()), (Some(1), Some(why)));
    }
    let inj = bootstrap::nested_injection("cafebabe12345678");
    // (R14, A4: the POSIX reader follows fish's head — inert in POSIX.)
    let full = &inj.reader;
    let r = &full[full.find(";#';").expect("the fish head") + 4..];
    let fam = pulse_hold::hex(NOHOOK_NOTE_FAMILY_JSON.as_bytes());
    let dec = pulse_hold::hex(NOHOOK_NOTE_DECODE_JSON.as_bytes());
    let note = r.find(r#"printf '\033]7717;%s;hnote;%s\007' "$__pulse_t" "$__pulse_x""#).expect("the note is printed");
    assert_eq!(r.matches("hnote").count(), 1, "once");
    let guard = r
        .find(r#"[ -z "${__TC_TOK-}" ]&&case ${__pulse_t-} in ''|*[^0-9a-f]*);;*)case $__pulse_k in '')__pulse_x="#)
        .expect("nothing evaluated, all four tags ours, no token in this shell, a hex token");
    assert!(r[guard..note].contains(&format!("__pulse_x={fam};;*)__pulse_x={dec};;esac;")), "no family (no sum to check) → family; else decode");
    assert!(r.find("stty echo").unwrap() < guard, "after the echo is back");
    assert!(r.find("eval").unwrap() < guard, "after the family's eval");
    let ok = r.find("__pulse_t=").expect("the token is assigned");
    let gate = r.find(&format!("case $__pulse_e in \"{}\"*)", NESTED_TAGS[3])).unwrap();
    assert!(gate < ok && r.matches("__pulse_t=").count() == 1, "only inside the innermost tag case: no line of the user's can be taken for one");
    let v = r.find("{ unset __pulse_b __pulse_c __pulse_z __pulse_e __pulse_h __pulse_r __pulse_k __pulse_s __pulse_t;").expect("the eval path drops the note's token");
    assert!(v < r.find("eval \"$__pulse_d\"").unwrap() && r[..v].contains("base64 -d"), "just before the eval, after a decode");
    // The token is the erase line's last field, split off before either
    // family takes its sum (`${__pulse_e#*|}` is zsh's).
    let t = r.find("__pulse_t=${__pulse_e##*|};__pulse_e=${__pulse_e%|*};").expect("the token is split off");
    assert!(t < r.find("[ -n \"${BASH_VERSION-}\" ]").unwrap());
    // Every staging name is reset first and unset last.
    for n in ["__pulse_t", "__pulse_x"] {
        assert!(r.starts_with(" unset ") && r[..r.find(';').unwrap()].contains(n), "{n} reset first");
        assert!(r.rsplit("unset ").nth(1).is_some_and(|last| last.contains(n)), "{n} unset at the end");
    }
    assert!(inj.within_line_limit() && !full.contains('!'), "fits, and no history expansion");
    assert!(bootstrap::is_nested_reader(full), "the line is Pulse's own noise");
}

/// Only a hook injection carries a token for the note; a payload for a
/// hooked shell (the promotion, a run-in-shell body) carries none — the
/// erase line keeps its fourth field, empty, and the reader stays silent.
#[test]
fn only_a_hook_injection_carries_the_notes_token() {
    let hook = bootstrap::nested_injection("0123456789abcdef");
    assert_eq!(hook.ack_tok.as_deref(), Some("0123456789abcdef"));
    assert!(hook.payload_lines()[3].ends_with("|0123456789abcdef'"));
    for inj in [bootstrap::nested_injection_with("true"), bootstrap::nested_payload_for("T1", "true").unwrap()] {
        assert_eq!(inj.ack_tok, None);
        let e = &inj.payload_lines()[3];
        assert!(e.ends_with("|'") && e.matches('|').count() == 3, "four fields, the last empty: {e}");
    }
}
