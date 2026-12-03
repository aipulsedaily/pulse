//! Review round 12, section A (daemon side): the generated scripts.
//! (Executed in real shells on a real host: the `generated_scripts` probe;
//! the holder side is in the pulse-hold crate's `r12_a_tests`.)

use super::bootstrap;
use pulse_hold::verbs::{self, Verb};

fn spawn() -> bootstrap::HeldSpawn {
    bootstrap::HeldSpawn {
        id: uuid::Uuid::new_v4(),
        htok: "0123456789abcdef".into(),
        since: Some(format!("{}:{}", "f".repeat(12), u64::MAX)),
        hashes: vec!["eba6ee0c157d".into(), "0123456789ab".into()],
        reap_days: 14,
    }
}

/// The hex `__pn` is set to for `why`, and the note the promotion prints
/// with it, as Pulse decodes it: (kind, text).
fn note_for(s: &str, held: &bootstrap::HeldSpawn, why: &str) -> (usize, Option<(String, String)>) {
    let set = format!("__pn={}", pulse_hold::hex(why.as_bytes()));
    let at = s.find(&set).filter(|&i| matches!(s.as_bytes().get(i + set.len()), Some(b';' | b' '))).unwrap_or_else(|| panic!("`{why}` is said: {s}"));
    let pre = format!("printf '\\033]7717;{};hnote;", held.htok);
    let line = s[s.find(&pre).expect("the note is printed under the spawn's nonce") + pre.len()..].split('\'').next().unwrap();
    let line = line.strip_suffix("\\007").expect("the OSC's BEL");
    let hex = line.replacen("%s", &pulse_hold::hex(why.as_bytes()), 1);
    let json = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
    let note = match verbs::decode(verbs::HNOTE, &json) {
        Some(Verb::Note(n)) => Some((n.kind, n.text)),
        _ => None,
    };
    (at, note)
}

/// R12 (A4, Astra medium; agreed with B1): a promotion that does NOT exec
/// the attach client says why, in ONE `hnote` under the spawn's nonce
/// (Pulse's `rt.nonce`), which B1 retires that unconfirmed runtime on:
///  - `not-run` is set before anything can fail (inside the guard);
///  - `undecoded` before the rc is unpacked, replaced by `no-holder` only
///    when it unpacked (`&&`), and only then is a holder tried;
///  - the note is printed after the attempt (an exec never reaches it),
///    still inside the guard, and `__pn` is unset after it.
#[test]
fn a_promotion_that_does_not_exec_says_why() {
    let held = spawn();
    for extras in [bootstrap::TypedExtras::default(), bootstrap::TypedExtras { attach_only: true, login_root: true }] {
        let s = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &held, &extras);
        let [not_run, undecoded, no_holder] = bootstrap::PROMO_NOT_EXECED;
        assert_eq!(bootstrap::PROMO_NOT_EXECED, ["not-run", "undecoded", "no-holder"], "the words B1 maps");
        let mut at = Vec::new();
        for why in [not_run, undecoded, no_holder] {
            let (pos, note) = note_for(&s, &held, why);
            assert_eq!(note, Some((bootstrap::PROMO_NOTE_KIND.to_string(), why.to_string())), "Pulse reads the note for `{why}`");
            at.push(pos);
        }
        let unpack = s.find("| base64 -d 2>/dev/null | gzip -dc >> \"$__pr\" 2>/dev/null && ").expect("the unpack");
        let tried = s.find("for __h in").expect("the holders tried");
        let printed = s.find("printf '\\033]7717;").expect("the note");
        let guard_end = s.rfind("\nfi\n").expect("the guard's end");
        assert!(s.find("__TC_TOK-}\" = feedfacecafebeef ]").unwrap() < at[0], "said only inside the guard");
        assert!(at[0] < s.find("__pr=$(mktemp").unwrap(), "`not-run` holds before any step can fail");
        assert!(at[1] < unpack && unpack < at[2] && at[2] < tried, "`undecoded` until the rc unpacked, `no-holder` until a holder execs");
        assert!(s[unpack..at[2]].ends_with("&& "), "`no-holder` only when the unpack succeeded");
        assert!(tried < s.find("rm -f -- \"$__pr\"\nfi\n").unwrap() && s.find("rm -f -- \"$__pr\"\nfi\n").unwrap() < printed, "printed after every attempt");
        assert!(printed < guard_end && s[printed..].contains("unset __pra __pn;"), "inside the guard; its name cleared after");
        assert_eq!(s.matches("hnote;").count(), 1, "one note per promotion");
    }
}

/// R12 (A4): the note fits the promotion's line budget — R11's ≥ 800 bytes
/// of headroom under `NESTED_LINE_MAX` still hold for the longest one.
#[test]
fn the_promotion_with_its_note_keeps_line_headroom() {
    let s = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &spawn(), &bootstrap::TypedExtras { login_root: true, ..Default::default() });
    let longest = bootstrap::nested_injection_with(&s).payload_lines().iter().map(String::len).max().unwrap();
    assert!(longest + 800 <= bootstrap::NESTED_LINE_MAX, "the longest promotion line is {longest} bytes");
}
