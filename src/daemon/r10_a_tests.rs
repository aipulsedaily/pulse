//! Review round 10, section A (daemon side): every line Pulse TYPES into a
//! shell's line editor survives an interactive shell (Opus B R9-1/R9-3).
//! The execution of the same lines at a real interactive bash and zsh
//! prompt, through a pty, is the `generated_scripts` probe's.

use super::bootstrap;
use super::persist;

/// Every line Pulse types into a remote shell's tty, as it types it: the
/// nested reader, each payload line of every payload kind (hook injection,
/// a token-guarded payload, the promotion, the kill phase, the in-band arch
/// and upload steps), the completion trigger and its payload, and the
/// in-band upload's stream lines.
fn typed_lines() -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = Vec::new();
    let tok = "cafebabe12345678";
    let mut hooks = bootstrap::nested_injection(tok);
    hooks.erase_row = Some(17);
    let held = bootstrap::HeldSpawn {
        id: uuid::Uuid::new_v4(),
        htok: "0123456789abcdef".into(),
        since: Some("0123456789ab:4242".into()),
        hashes: vec!["abc123def456".into(), "0123456789ab".into()],
        reap_days: 14,
    };
    let promo = bootstrap::typed_promotion_script(tok, "5555666677778888", &held, &bootstrap::TypedExtras { login_root: true, ..Default::default() });
    assert!(!promo.is_empty(), "premise: a promotion");
    let kills = bootstrap::typed_kill_script(&held.hashes, &[uuid::Uuid::new_v4()], "a1a2a3a4a5a6a7a8", false);
    assert!(!kills.is_empty(), "premise: a kill phase");
    let payloads = [
        ("hook injection", hooks),
        ("promotion", bootstrap::nested_injection_with(&promo)),
        ("kill phase", bootstrap::nested_payload_for(tok, &kills).expect("payload")),
        ("arch step", bootstrap::nested_payload_for(tok, &bootstrap::inband_arch_script("b1b2b3b4b5b6b7b8")).expect("payload")),
        (
            "upload step",
            bootstrap::nested_payload_for(tok, &bootstrap::inband_upload_script("b1b2b3b4b5b6b7b8", "abc123def456", &"ab".repeat(32))).expect("payload"),
        ),
    ];
    for (kind, inj) in payloads {
        v.push((format!("{kind}: the reader"), inj.reader.clone()));
        for (i, l) in inj.payload_lines().into_iter().enumerate() {
            v.push((format!("{kind}: payload line {}", i + 1), l));
        }
    }
    v.push(("completion trigger".into(), bootstrap::COMP_READER.to_string()));
    for (i, l) in bootstrap::comp_query_payload("/home/u/some dir/ünï", Some(3)).into_iter().enumerate() {
        v.push((format!("completion payload line {}", i + 1), l));
    }
    // Incompressible (an LCG): the stream runs to many lines, as a real binary's does.
    let blob: Vec<u8> = (0..70_000u32).map(|i| (i.wrapping_mul(2_654_435_761).rotate_left(13) >> 7) as u8).collect();
    for (i, l) in persist::inband_lines(&blob).into_iter().enumerate() {
        v.push((format!("upload stream line {}", i + 1), l.trim_end_matches(['\r', '\n']).to_string()));
    }
    v
}

/// R10 (Opus B R9-1): no line Pulse types contains `!` — the history
/// expansion character of every interactive bash and zsh (zsh `BANG_HIST`
/// rejected R9's reader over `[!0-9]`; a `!!` in a stray line would re-run
/// the user's last command) — nor starts with `^` (quick substitution);
/// none holds a TAB (completion in a line editor) or any other control
/// character, nor a line break of its own.
#[test]
fn typed_lines_survive_an_interactive_shell() {
    let lines = typed_lines();
    assert!(lines.len() >= 30 && lines.iter().any(|(w, _)| w == "upload stream line 2"), "premise: every kind of typed line is here ({})", lines.len());
    for (what, l) in &lines {
        assert!(!l.contains('!'), "{what}: a `!` is history expansion at an interactive prompt: {:?}", excerpt(l, '!'));
        assert!(!l.starts_with('^'), "{what}: a leading `^` is a quick substitution");
        assert!(!l.chars().any(|c| c.is_control()), "{what}: a control character in a typed line");
    }
    let reader = &bootstrap::nested_injection("cafebabe12345678").reader;
    assert!(reader.contains("case $__pulse_r in ''|*[^0-9]*);;"), "the erase row is checked digits-only with `[^0-9]`");
}

/// R10 (Opus B R9-3): a stray tagged payload line is inert where it can
/// land — a comment where interactive comments exist, and in zsh (none by
/// default) ONE command word per line, never anything that runs Pulse's
/// code: no `;`, `&`, `$`, backquote, quote, parenthesis, brace or
/// redirection in any line — only the erase line's `|` pipeline of words
/// that name no command (`#pe:<row>`, then decimal checksums).
#[test]
fn stray_payload_lines_are_inert_in_zsh_too() {
    let mut inj = bootstrap::nested_injection("cafebabe12345678");
    inj.erase_row = Some(17);
    let lines = inj.payload_lines();
    for (i, l) in lines.iter().enumerate() {
        assert!(l.starts_with(bootstrap::NESTED_TAGS[i]), "line {i} carries its tag");
        let word = l.trim_start();
        assert!(word.starts_with('#'), "a comment where interactive comments exist");
        for c in [';', '&', '$', '`', '\'', '"', '(', ')', '{', '}', '<', '>', '\\', '*', '?', '[', '~'] {
            assert!(!word.contains(c), "line {i}: {c:?} could make a stray line more than an unknown command word");
        }
        if i < 3 {
            assert!(!word.contains(' ') && !word.contains('|'), "line {i} is one word");
        }
    }
    // The erase line: `#pe:<row>|<crc> <len>|<crc> <len>` — a pipeline whose
    // commands are `#pe:17` and decimal numbers: none can name a command.
    let e = lines[3].trim_start();
    for stage in e.split('|') {
        let cmd = stage.split(' ').next().unwrap_or_default();
        assert!(cmd.starts_with("#pe:") || cmd.bytes().all(|b| b.is_ascii_digit()), "{cmd:?}");
    }
}

fn excerpt(l: &str, c: char) -> String {
    let i = l.find(c).unwrap_or(0);
    l.chars().skip(i.saturating_sub(20)).take(40).collect()
}

/// R10 (Astra): the reader first clears every staging name it will use —
/// an inherited, already EXPORTED `__pulse_b` (an R8 shell under `set -a`
/// exported them to its children) would otherwise keep its export attribute
/// through `set +a` and hand the encoded body (the token) to every external
/// the reader runs. Nothing is read, assigned or run before that.
#[test]
fn the_reader_clears_inherited_staging_first() {
    let r = bootstrap::nested_injection("cafebabe12345678").reader;
    let names = ["a", "b", "c", "z", "e", "h", "r", "k", "s", "d"];
    let clear = format!(" unset {};", names.iter().map(|n| format!("__pulse_{n}")).collect::<Vec<_>>().join(" "));
    assert!(r.starts_with(&clear), "the reader starts by clearing its staging: {}", &r[..120]);
    let after = clear.len();
    for n in names {
        let v = format!("__pulse_{n}");
        if let Some(i) = r[after..].find(&format!("{v}=")) {
            assert!(i > 0, "{v} is assigned only after it was cleared");
        }
    }
    assert!(r.find("stty -echo").unwrap() > clear.len() - 1, "no external runs before the clear");
}

/// R10 (Astra, Neon 1/2): every executable payload runs NOTHING before its
/// guard — the history scrub included (R9 prepended it outside: a wrong
/// bash shell had a `__tc_hscrub` of its own replaced and unset).
#[test]
fn a_payload_runs_nothing_before_its_guard() {
    let tok = "cafebabe12345678";
    let held = bootstrap::HeldSpawn {
        id: uuid::Uuid::new_v4(),
        htok: "0123456789abcdef".into(),
        since: None,
        hashes: vec!["abc123def456".into()],
        reap_days: 14,
    };
    let promo = bootstrap::typed_promotion_script(tok, "5555666677778888", &held, &bootstrap::TypedExtras::default());
    let bodies = [
        ("guarded payload", bootstrap::nested_payload_for(tok, "echo X").expect("payload"), format!("if [ \"${{__TC_TOK-}}\" = '{tok}' ]; then\n")),
        ("promotion", bootstrap::nested_injection_with(&promo), format!("if [ \"${{__TC_TOK-}}\" = {tok} ]; then ")),
    ];
    for (what, inj, guard) in bodies {
        let body = String::from_utf8(b64_decode(&inj.bash_b64)).unwrap();
        assert!(body.starts_with(&guard), "{what}: the guard comes first: {:?}", &body[..80.min(body.len())]);
        assert!(body[guard.len()..].starts_with("__tc_hscrub()"), "{what}: the history scrub runs first INSIDE the guard");
        assert_eq!(body.matches("__tc_hscrub()").count(), 1, "{what}: one scrub");
    }
    // The promotion keeps its own variables out of the holder's
    // environment under allexport (off while it runs, restored after).
    assert!(promo.contains("case $- in *a*)set +a;__pra=1;;*)__pra=;;esac;"), "allexport off for the promotion");
    assert!(promo.contains("\nfi\n[ -n \"$__pra\" ]&&set -a; unset __pra; unset __pr __h; "), "restored when it does not exec");
}

/// R10 (Astra): the hook bodies run under `set -u` — every expansion of a
/// variable the shell may not have (`COMP_LINE` outside completion, `USER`
/// and `HOME` in a bare environment, `PS1`, the completion reader's second
/// line) carries a default. (Executed under `set -u`, interactively and
/// not, by `generated_scripts`.)
#[test]
fn the_hooks_never_trip_set_u() {
    let inj = bootstrap::nested_injection("cafebabe12345678");
    let bash = String::from_utf8(b64_decode(&inj.bash_b64)).unwrap();
    let zsh = String::from_utf8(b64_decode(&inj.zsh_b64)).unwrap();
    for (what, body) in [("bash", &bash), ("zsh", &zsh)] {
        for bare in ["$COMP_LINE", "\"$USER\"", "\"$HOME\"", "=$HOME", "case $PS1 ", "${PS1}", "case $e in\n    ' #tce:'"] {
            assert!(!body.contains(bare), "{what}: `{bare}` aborts a `set -u` shell when unset");
        }
    }
    assert!(bash.contains("[ -n \"${COMP_LINE-}\" ] && return"), "the DEBUG trap's completion check");
}

/// Our own base64, decoded (the bytes the remote shell evaluates).
fn b64_decode(s: &str) -> Vec<u8> {
    const AL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0u32);
    for c in s.bytes().take_while(|c| *c != b'=') {
        acc = (acc << 6) | AL.iter().position(|a| *a == c).expect("base64 alphabet") as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}