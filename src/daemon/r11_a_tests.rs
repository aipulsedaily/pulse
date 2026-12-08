//! Review round 11, section A (daemon side): the generated scripts.
//! (Their execution in real shells, on a real host, is the
//! `generated_scripts` probe's; the holder side is in the pulse-hold crate.)

use super::bootstrap;

/// The longest promotion there is: a reattach (`--since` at its longest)
/// offering both builds, for a root login.
fn worst_spawn() -> bootstrap::HeldSpawn {
    bootstrap::HeldSpawn {
        id: uuid::Uuid::new_v4(),
        htok: "0123456789abcdef".into(),
        since: Some(format!("{}:{}", "f".repeat(12), u64::MAX)),
        hashes: vec!["eba6ee0c157d".into(), "0123456789ab".into()],
        reap_days: 14,
    }
}

/// R11 (A5, Opus B R10-2): the longest promotion leaves a real margin in
/// each payload line — pinned at ≥ 650 bytes under `NESTED_LINE_MAX`
/// (itself unchanged, well inside Linux's 4095-byte canonical line). R10's
/// plain rc left 105. History of the pin: 800 until round 2, when two
/// hook-body additions landed together in the packed bash body — r2-08's
/// fixes that keep the user's `$?`, aliases, DEBUG trap, extdebug and
/// exported PROMPT_COMMAND intact (~150 bytes of a line), and r2-04's
/// read-only `hist` reporter (`HIST_FN`, the composer's remote Up-arrow
/// history). Lead decision at the round-2 integration: the pin is 650.
/// Why that is still safe: `NESTED_LINE_MAX` (3800) itself sits ~296 bytes
/// under the kernel's 4095-byte canonical line, so ≥ 650 here is ≥ 940
/// bytes of real margin; and the typed-promotion lane that carries this
/// packed body is off by default. Freeing more (shipping the hook functions
/// with `declare -f` from the already-hooked shell instead of packed) is a
/// persistence change, left for its own round.
#[test]
fn the_longest_promotion_leaves_line_headroom() {
    let s = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &worst_spawn(), &bootstrap::TypedExtras { login_root: true, ..Default::default() });
    let longest = bootstrap::nested_injection_with(&s).payload_lines().iter().map(String::len).max().unwrap();
    assert_eq!(bootstrap::NESTED_LINE_MAX, 3800, "the cap itself is not raised");
    assert!(longest + 650 <= bootstrap::NESTED_LINE_MAX, "the longest promotion line is {longest} bytes: under 650 to spare");
}

/// R11 (for B1-2, Astra 2): an attach-only promotion can never CREATE a
/// shell — its attach line has no `--create` — while the ordinary one
/// still does.
#[test]
fn an_attach_only_promotion_never_creates() {
    let held = worst_spawn();
    let only = bootstrap::TypedExtras { attach_only: true, ..Default::default() };
    let s = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &held, &only);
    assert!(s.contains(&format!("attach --id {} --reap-days", held.id)), "{s}");
    assert!(!s.contains("--create"), "attach-only never creates");
    let s = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &held, &bootstrap::TypedExtras::default());
    assert!(s.contains(&format!("attach --id {} --create --reap-days", held.id)), "control: the ordinary promotion creates");
}

/// R11 (A5): what the promotion writes as the rc is EXACTLY R10's rc — the
/// plain head followed by the packed rest, decoded the way the host does
/// (base64, then gzip) — and the packed rest carries no token.
#[test]
fn the_packed_rc_is_the_whole_rc() {
    use std::io::Read as _;
    let s = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &worst_spawn(), &bootstrap::TypedExtras::default());
    let head = s.split("<<'__PULSE_RC_EOF__'\n").nth(1).and_then(|t| t.split("__PULSE_RC_EOF__\n").next()).expect("the rc head");
    let packed = s.split("printf %s ").nth(1).and_then(|t| t.split(' ').next()).expect("the packed rest");
    let gz = bootstrap::test_b64_decode(packed);
    let mut rest = String::new();
    flate2::read::GzDecoder::new(&gz[..]).read_to_string(&mut rest).expect("gzip");
    let whole = format!(
        "[ -f ~/.bashrc ] && . ~/.bashrc\n{}[ -n \"$TC_RC\" ] && rm -f -- \"$TC_RC\"\n",
        bootstrap::bash_hooks_body().replace("{TOKEN}", "c0ffee00c0ffee00")
    );
    assert_eq!(format!("{head}{rest}"), whole, "the rc, byte for byte");
    assert!(head.contains("__TC_TOK='c0ffee00c0ffee00'") && !rest.contains("c0ffee00c0ffee00"), "the token rides the plain head only");
    let unpack = s.find("| base64 -d 2>/dev/null | gzip -dc >> \"$__pr\" 2>/dev/null && ").expect("unpacked, and only then…");
    assert!(unpack < s.find("exec \"$__h\" attach").unwrap(), "…the attach can run");
}

/// R11 (A2, Astra 10): a stray payload line (a desync left it at a live
/// prompt) PARSES as the `:` no-op with exactly ONE argument, in bash and
/// in zsh alike: ` : '<tag>'<base64>` or ` : '<tag><row>|<sums>'`. Nothing
/// after the quoted part but base64 (no metacharacter, no glob or
/// extended-glob character, no `=`-expansion at a word start): nothing is
/// looked up as a command — no command-not-found handler ever sees the
/// payload — no pipeline, no bad pattern. R10's ` #pb:<b64>` was a command
/// word in an interactive zsh (handed whole to its handler) and its erase
/// line a pipeline. (Executed at real interactive bash and zsh prompts with
/// an observing handler: the `generated_scripts` probe.)
#[test]
fn stray_payload_lines_are_a_no_op_in_every_shell() {
    let mut inj = bootstrap::nested_injection("cafebabe12345678");
    inj.erase_row = Some(17);
    for (i, l) in inj.payload_lines().iter().enumerate() {
        assert!(l.starts_with(bootstrap::NESTED_TAGS[i]), "line {i} carries its tag");
        let arg = l.strip_prefix(" : '").unwrap_or_else(|| panic!("line {i} is the `:` builtin and a quoted word: {l:?}"));
        let close = arg.find('\'').unwrap_or_else(|| panic!("line {i}: its quote closes"));
        let (quoted, after) = (&arg[..close], &arg[close + 1..]);
        assert!(quoted.starts_with(" #p"), "line {i}: the tag inside the quote");
        assert!(
            after.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)) && !after.starts_with('='),
            "line {i}: only base64 after the quote: {:?}",
            &after[..after.len().min(40)]
        );
        if i == 3 {
            assert!(after.is_empty() && quoted.contains('|'), "the erase line is quoted to its end, its `|`s inside");
        }
    }
}

/// R11 (A2, Astra 10): before the promotion assigns any of its own names
/// (or `SH_TRUST`'s `__phome` assigns `__PH`), it clears them — an export
/// attribute they arrived with included.
#[test]
fn the_promotion_clears_its_names_before_assigning_them() {
    let s = bootstrap::typed_promotion_script("feedfacecafebeef", "c0ffee00c0ffee00", &worst_spawn(), &bootstrap::TypedExtras::default());
    let unset = s.find("unset __pra __pr __h __PH __ph_ __pa_ __pn;").expect("the names are cleared");
    for first_use in ["__pra=", "__phome; ", "__pn=", "__pr=$(mktemp", "for __h in"] {
        assert!(unset < s.find(first_use).unwrap(), "cleared before `{first_use}`");
    }
    assert!(s.starts_with("if [ \"${__TC_TOK-}\" = feedfacecafebeef ]; then __tc_hscrub()"), "inside the guard, after the scrub");
}
