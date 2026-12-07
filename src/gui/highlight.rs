//! Prompt syntax highlighting (Warp-study Tier-2a #1): a lightweight,
//! token-level colorizer for the composer's draft, fed to egui's TextEdit
//! through its `.layouter` closure. Rides the SAME whitespace tokenizer the
//! Tab completer uses (`complete::tokens` — family quote/escape rules
//! included), so a quoted token here IS a quoted token there. No syntax
//! tree, no new dependency, no state.
//!
//! Pure presentation over `state.draft`: the produced `LayoutJob` differs
//! from egui's default single-section job ONLY in per-token section colors —
//! same font, same wrap width, same `keep_trailing_whitespace`/`halign`, so
//! galley geometry (rows, wraps, caret rects) is byte-identical to an
//! uncolored draft. The zero-delay dispatch path never sees any of this.
//!
//! Doctrine: subtle, not christmas-tree. Only whole whitespace-separated
//! tokens are classified (an unspaced `a|b` stays plain — honest beats
//! clever), and every hue is an EXISTING palette constant from mod.rs.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use egui::text::{LayoutJob, TextFormat};
use egui::{Align, Color32, FontId};

use super::complete::{self, Family};

/// Command head (first word of each command segment): the app accent.
const HEAD: Color32 = super::ACCENT;
/// Flags (`-x`, `--long`, `-Verbose`): one step dimmer than arguments.
const FLAG: Color32 = super::TEXT_SECONDARY;
/// Quoted strings: the terminal palette's muted gold (TAG_COLORS "Gold").
const STR: Color32 = super::TAG_COLORS[2].0;
/// Operators (`| && > ;` …): punctuation, dim.
const OP: Color32 = super::TEXT_MUTED;
/// Variable refs (`$FOO`, `$env:FOO`, `%FOO%`): the palette teal.
const VAR: Color32 = super::TAG_COLORS[4].0;
/// Paths and plain arguments: exactly today's draft color.
const PLAIN: Color32 = super::TEXT;
/// `# comment` to the end of the line (pwsh/bash-shaped families): the same
/// recessive tone as operators — the shell will not run it, so it should
/// not read like something it will.
const COMMENT: Color32 = super::TEXT_MUTED;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Head,
    Flag,
    Str,
    Op,
    Var,
    Plain,
    /// `#` at the start of a token through the end of its line. One range
    /// covers the whole comment (its words are not classified separately).
    Comment,
}

pub(crate) fn color(c: Class) -> Color32 {
    match c {
        Class::Head => HEAD,
        Class::Flag => FLAG,
        Class::Str => STR,
        Class::Op => OP,
        Class::Var => VAR,
        Class::Plain => PLAIN,
        Class::Comment => COMMENT,
    }
}

/// Whole-token operators (whitespace-separated only). Covers the shared
/// pipeline/redirect set plus pwsh/bash stream forms (`2>`, `2>&1`, `*>`,
/// `&>`, `<<<`).
fn is_op(raw: &str) -> bool {
    matches!(
        raw,
        "|" | "||"
            | "&&"
            | ";"
            | "&"
            | ">"
            | ">>"
            | "<"
            | "<<"
            | "<<<"
            | "&>"
            | "&>>"
            | "1>"
            | "1>>"
            | "2>"
            | "2>>"
            | "2>&1"
            | "*>"
            | "*>>"
    )
}

/// Operators after which the NEXT token is a command head again
/// (`git log | grep x` colors both `git` and `grep`).
fn separates_commands(raw: &str) -> bool {
    matches!(raw, "|" | "||" | "&&" | ";" | "&")
}

/// The family's quote characters — the same set `complete::tokens` honors.
fn quotes(fam: &Family) -> &'static [char] {
    match fam {
        Family::Pwsh => &['\'', '"'],
        Family::Cmd | Family::Other => &['"'],
        Family::Wsl { .. } | Family::Remote => &['\'', '"'],
    }
}

/// The token begins with one of the family's quote characters — render the
/// whole token as a string literal.
fn is_quoted(fam: &Family, raw: &str) -> bool {
    raw.starts_with(quotes(fam))
}

/// Byte offset of the first quote that OPENS a string inside a token that
/// does not start with one (`--msg="fix bug"`, `~/'my dir/'`), honoring the
/// tokenizer's bash escape rule (`a\"b` has no string). The span from there
/// to the token's end is painted as a string — presentation only; the token
/// keeps its class everywhere else.
fn inner_quote(fam: &Family, raw: &str) -> Option<usize> {
    let bs = matches!(fam, Family::Wsl { .. } | Family::Remote);
    let mut it = raw.char_indices().skip(1);
    while let Some((i, c)) = it.next() {
        if bs && c == '\\' {
            it.next();
        } else if quotes(fam).contains(&c) {
            return Some(i);
        }
    }
    None
}

/// A POSIX environment prefix (`RUST_LOG=debug cargo test`): `NAME=value` in
/// the command-head slot is an assignment for the command that FOLLOWS, so
/// it paints as a variable and the head slot stays open for `cargo`.
fn is_assignment(fam: &Family, raw: &str) -> bool {
    if !matches!(fam, Family::Wsl { .. } | Family::Remote) {
        return false;
    }
    let Some(eq) = raw.find('=') else { return false };
    let name = &raw[..eq];
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Environment/variable reference: `$FOO` / `${FOO}` / `$env:FOO` for
/// pwsh/bash-shaped families, `%FOO%` for cmd (and WT-style Other, which
/// expands both spellings).
fn is_var(fam: &Family, raw: &str) -> bool {
    let dollar = raw.len() >= 2 && raw.starts_with('$');
    // `%NAME%` needs a name between the signs: `%%a` (a batch loop var)
    // and `%%` are not references.
    let percent = raw.len() >= 3
        && raw.starts_with('%')
        && raw[1..].find('%').is_some_and(|i| i > 0);
    match fam {
        Family::Cmd => percent,
        Family::Other => dollar || percent,
        Family::Pwsh | Family::Wsl { .. } | Family::Remote => dollar,
    }
}

/// `-x` / `--long` / `-Verbose` — but NOT bare negative numbers (`head -1`
/// keeps its argument plain). cmd's own switch spelling (`dir /s /b`,
/// `robocopy /MIR`, `cmd /v:on`, `/?`) counts there too; pwsh and the posix
/// families keep `/…` plain, because there it is just as likely a path.
fn is_flag(fam: &Family, raw: &str) -> bool {
    if raw.len() >= 2 && raw.starts_with('-') && !raw.as_bytes()[1].is_ascii_digit() {
        return true;
    }
    matches!(fam, Family::Cmd)
        && raw.len() >= 2
        && raw.starts_with('/')
        && raw[1..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '?' | ':' | '/' | '-' | '+'))
}

/// `#` opens a comment at the START of a token in pwsh and bash; cmd (and
/// WT-style Other) have no such syntax, so `#` there is an ordinary char.
fn opens_comment(fam: &Family, raw: &str) -> bool {
    raw.starts_with('#') && !matches!(fam, Family::Cmd | Family::Other)
}

/// The family's line continuation: a token ending in it, IMMEDIATELY
/// followed by a newline, carries the command onto the next line (pwsh's
/// backtick, cmd's caret). Bash's `\`+LF never reaches here — the
/// tokenizer's escape rule folds the newline into the token — but with a
/// CRLF draft the escape takes the `\r` and the `\n` still ends the token.
fn continues_line(fam: &Family, raw: &str, after: &str) -> bool {
    let at_eol = after.starts_with('\n') || after.starts_with("\r\n");
    match fam {
        Family::Pwsh => raw.ends_with('`') && at_eol,
        Family::Cmd => raw.ends_with('^') && at_eol,
        Family::Wsl { .. } | Family::Remote => raw.ends_with("\\\r") && after.starts_with('\n'),
        Family::Other => false,
    }
}

/// A token that is NOTHING but a continuation mark (`` ` `` / `^` / bash's
/// `\`+newline): punctuation, painted like an operator.
fn is_continuation_mark(fam: &Family, raw: &str, continued: bool) -> bool {
    match fam {
        Family::Pwsh => continued && raw == "`",
        Family::Cmd => continued && raw == "^",
        Family::Wsl { .. } | Family::Remote => matches!(raw, "\\\n" | "\\\r"),
        Family::Other => false,
    }
}

/// Classify every token of the draft. Ranges are byte ranges into `text`,
/// ordered and non-overlapping (the gaps between them are whitespace, which
/// the job builder fills with the plain color). Multiline drafts restart the
/// command-head rule per line (`\n` between tokens = new command), except
/// across a line continuation (`` ` `` / `^` / `\`), where the command goes
/// on. A POSIX `NAME=value` prefix leaves the head slot open.
/// A `#` comment runs to its line's end as ONE range, and tokenizing resumes
/// after it (a stray quote inside a comment never swallows the next line).
pub(crate) fn classify(fam: &Family, text: &str) -> Vec<(Range<usize>, Class)> {
    let mut out = Vec::new();
    let mut head_next = true;
    let mut prev_end = 0usize;
    let mut continued = false;
    let mut base = 0usize;
    'segments: loop {
        for t in complete::tokens(fam, &text[base..]) {
            let (start, end) = (base + t.start, base + t.end);
            let raw = &text[start..end];
            if text[prev_end..start].contains('\n') && !continued {
                head_next = true;
            }
            if opens_comment(fam, raw) {
                let eol = text[start..].find('\n').map_or(text.len(), |i| start + i);
                out.push((start..eol, Class::Comment));
                // Resume on the next line with a fresh tokenizer pass.
                prev_end = eol;
                continued = false;
                base = eol;
                continue 'segments;
            }
            continued = continues_line(fam, raw, &text[end..]);
            prev_end = end;
            if is_continuation_mark(fam, raw, continued) {
                // A bare continuation mark is punctuation, and it leaves the
                // head slot exactly as it found it.
                out.push((start..end, Class::Op));
                continue;
            }
            if head_next && is_assignment(fam, raw) {
                // `FOO=1 cmd`: the assignment, and the head slot stays open.
                out.push((start..end, Class::Var));
                continue;
            }
            let class = if is_op(raw) {
                Class::Op
            } else if is_quoted(fam, raw) {
                Class::Str
            } else if is_var(fam, raw) {
                Class::Var
            } else if is_flag(fam, raw) {
                Class::Flag
            } else if head_next {
                Class::Head
            } else {
                Class::Plain
            };
            // Only a command separator re-opens the head slot; any other token
            // (including `>` redirect targets) closes it for this segment.
            head_next = class == Class::Op && separates_commands(raw);
            out.push((start..end, class));
        }
        break;
    }
    out
}

/// Drafts at least this long go through the memo (below it, classifying is
/// cheaper than the key copy).
const MEMO_MIN: usize = 512;
/// Distinct drafts remembered (the composer lays out the draft, its popped
/// view and the history ghost in one frame).
const MEMO_SLOTS: usize = 4;

type Classes = Rc<Vec<(Range<usize>, Class)>>;

thread_local! {
    static MEMO: RefCell<Vec<(Family, String, Classes)>> = const { RefCell::new(Vec::new()) };
    #[cfg(test)]
    static CLASSIFY_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn classify_counted(fam: &Family, text: &str) -> Vec<(Range<usize>, Class)> {
    #[cfg(test)]
    CLASSIFY_RUNS.with(|c| c.set(c.get() + 1));
    classify(fam, text)
}

/// `classify`, remembered for the last few long drafts. `classify` restarts
/// the tokenizer after every `#` comment and re-tokenizes everything after
/// it, so a pasted script costs O(comments × length) — 46 ms per call
/// (debug) for a 400-line script with 80 comments — and the layouter runs
/// it on EVERY frame (twice for a popped composer), while the draft sits
/// unchanged: the composer stalled at a few frames a second. Unchanged
/// text now costs one string compare per frame.
fn classify_memo(fam: &Family, text: &str) -> Classes {
    if text.len() < MEMO_MIN {
        return Rc::new(classify_counted(fam, text));
    }
    MEMO.with(|m| {
        let mut m = m.borrow_mut();
        if let Some(i) = m.iter().position(|(f, t, _)| f == fam && t == text) {
            let hit = m.remove(i);
            let out = hit.2.clone();
            m.insert(0, hit);
            return out;
        }
        let out: Classes = Rc::new(classify_counted(fam, text));
        m.insert(0, (fam.clone(), text.to_owned(), out.clone()));
        m.truncate(MEMO_SLOTS);
        out
    })
}

/// Build the composer TextEdit's layout job. Mirrors what egui's DEFAULT
/// layouter produces (`LayoutJob::simple(text, font, color, wrap_width)` +
/// `halign = LEFT` + `keep_trailing_whitespace = true`) except that token
/// spans carry their class colors — geometry-identical, colors only.
///
/// Runs inside the layouter closure, so it must tokenize the text it is
/// HANDED (mid-frame edits re-layout before the draft settles); cost is one
/// O(len) pass + section pushes per call, and egui's galley cache absorbs
/// repeated identical jobs across frames.
pub(crate) fn layout_job(fam: &Family, text: &str, font_id: &FontId, wrap_width: f32) -> LayoutJob {
    if text.is_empty() {
        // Match the default layouter's empty job exactly (one empty section
        // keeps the caret/row-height machinery identical).
        let mut job = LayoutJob::simple(String::new(), font_id.clone(), PLAIN, wrap_width);
        job.keep_trailing_whitespace = true;
        return job;
    }
    let mut job = LayoutJob {
        halign: Align::LEFT,
        keep_trailing_whitespace: true,
        ..Default::default()
    };
    job.wrap.max_width = wrap_width;
    let plain = TextFormat::simple(font_id.clone(), PLAIN);
    let mut cursor = 0usize;
    let fmt = |c: Color32| TextFormat::simple(font_id.clone(), c);
    for (r, class) in classify_memo(fam, text).iter().cloned() {
        if r.start > cursor {
            job.append(&text[cursor..r.start], 0.0, plain.clone());
        }
        let split = match class {
            Class::Head | Class::Flag | Class::Plain | Class::Var => {
                inner_quote(fam, &text[r.clone()])
            }
            _ => None,
        };
        match split {
            // `--msg=` keeps its class; `"fix bug"` reads as the string it is.
            Some(q) => {
                job.append(&text[r.start..r.start + q], 0.0, fmt(color(class)));
                job.append(&text[r.start + q..r.end], 0.0, fmt(STR));
            }
            None => job.append(&text[r.clone()], 0.0, fmt(color(class))),
        }
        cursor = r.end;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0, plain);
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::text::ByteIndex;

    fn pwsh() -> Family {
        Family::Pwsh
    }

    /// classify() output as (token text, class) pairs for terse assertions.
    fn classes<'a>(fam: &Family, s: &'a str) -> Vec<(&'a str, Class)> {
        classify(fam, s)
            .into_iter()
            .map(|(r, c)| (&s[r], c))
            .collect()
    }

    #[test]
    fn head_flags_args_and_operators() {
        assert_eq!(
            classes(&pwsh(), "git log --oneline -5 | grep fix > out.txt"),
            vec![
                ("git", Class::Head),
                ("log", Class::Plain),
                ("--oneline", Class::Flag),
                ("-5", Class::Plain), // negative-number rule
                ("|", Class::Op),
                ("grep", Class::Head), // head re-opens after a pipe
                ("fix", Class::Plain),
                (">", Class::Op),
                ("out.txt", Class::Plain), // redirect target is NOT a head
            ]
        );
        // && and ; also separate commands; 2>&1 is one operator token.
        assert_eq!(
            classes(&pwsh(), "cargo build && cargo test 2>&1 ; echo done"),
            vec![
                ("cargo", Class::Head),
                ("build", Class::Plain),
                ("&&", Class::Op),
                ("cargo", Class::Head),
                ("test", Class::Plain),
                ("2>&1", Class::Op),
                (";", Class::Op),
                ("echo", Class::Head),
                ("done", Class::Plain),
            ]
        );
        // Unspaced pseudo-operators stay plain (subtle beats clever).
        assert_eq!(
            classes(&pwsh(), "ls a|b")[1],
            ("a|b", Class::Plain),
        );
    }

    #[test]
    fn quotes_both_kinds_and_unterminated() {
        assert_eq!(
            classes(&pwsh(), r#"git commit -m 'fix: a b' "and this""#),
            vec![
                ("git", Class::Head),
                ("commit", Class::Plain),
                ("-m", Class::Flag),
                ("'fix: a b'", Class::Str),
                (r#""and this""#, Class::Str),
            ]
        );
        // Unterminated quote runs to the end (mid-edit state) — still a Str.
        assert_eq!(
            classes(&pwsh(), "echo 'half writ").last().copied(),
            Some(("'half writ", Class::Str))
        );
        // Cmd family: only double quotes are quotes.
        assert_eq!(
            classes(&Family::Cmd, r#"type "a b.txt" 'c"#),
            vec![
                ("type", Class::Head),
                (r#""a b.txt""#, Class::Str),
                ("'c", Class::Plain),
            ]
        );
    }

    #[test]
    fn variables_per_family() {
        assert_eq!(
            classes(&pwsh(), "echo $env:USERPROFILE $x"),
            vec![
                ("echo", Class::Head),
                ("$env:USERPROFILE", Class::Var),
                ("$x", Class::Var),
            ]
        );
        assert_eq!(
            classes(&Family::Cmd, "echo %USERPROFILE% $HOME %x"),
            vec![
                ("echo", Class::Head),
                ("%USERPROFILE%", Class::Var),
                ("$HOME", Class::Plain), // cmd never expands $
                ("%x", Class::Plain),    // no closing % — not a var ref
            ]
        );
        let wsl = Family::Wsl { distro: None };
        assert_eq!(
            classes(&wsl, "echo $HOME ${FOO}"),
            vec![
                ("echo", Class::Head),
                ("$HOME", Class::Var),
                ("${FOO}", Class::Var),
            ]
        );
    }

    #[test]
    fn multiline_restarts_the_head_rule_per_line() {
        assert_eq!(
            classes(&pwsh(), "ls -la\ncargo build --release"),
            vec![
                ("ls", Class::Head),
                ("-la", Class::Flag),
                ("cargo", Class::Head),
                ("build", Class::Plain),
                ("--release", Class::Flag),
            ]
        );
    }

    #[test]
    fn line_continuation_keeps_the_command_going() {
        // pwsh backtick: the continued line's first word is an ARGUMENT of
        // `git log`, not a new command head; the bare mark is punctuation.
        assert_eq!(
            classes(&pwsh(), "git log `\n  --oneline `\r\n  origin"),
            vec![
                ("git", Class::Head),
                ("log", Class::Plain),
                ("`", Class::Op),
                ("--oneline", Class::Flag),
                ("`", Class::Op),
                ("origin", Class::Plain),
            ]
        );
        // Glued to the word works too (pwsh only needs the backtick to be
        // the line's last char).
        assert_eq!(
            classes(&pwsh(), "Get-Item a`\nb")[2],
            ("b", Class::Plain)
        );
        // A backtick followed by a space is NOT a continuation: the next
        // line is a fresh command.
        assert_eq!(
            classes(&pwsh(), "ls ` \ncargo")[2],
            ("cargo", Class::Head)
        );
        // cmd's caret; and the head slot survives a continuation that
        // arrives while it is still open (`cmd ^` + newline + nothing yet).
        assert_eq!(
            classes(&Family::Cmd, "dir ^\n  /s"),
            vec![("dir", Class::Head), ("^", Class::Op), ("/s", Class::Flag)]
        );
        assert_eq!(
            classes(&pwsh(), "ls | `\n  sort"),
            vec![
                ("ls", Class::Head),
                ("|", Class::Op),
                ("`", Class::Op),
                ("sort", Class::Head),
            ]
        );
        // Other families have no such char: a newline is a new command.
        assert_eq!(
            classes(&Family::Wsl { distro: None }, "ls `\ncat")[2],
            ("cat", Class::Head)
        );
    }

    #[test]
    fn bash_backslash_continuation_lf_and_crlf() {
        let wsl = Family::Wsl { distro: None };
        // LF: the escape folds the newline into a bare `\`+LF token, which is
        // punctuation; the URL on the next line is an argument.
        assert_eq!(
            classes(&wsl, "curl -X POST \\\n  https://x.test"),
            vec![
                ("curl", Class::Head),
                ("-X", Class::Flag),
                ("POST", Class::Plain),
                ("\\\n", Class::Op),
                ("https://x.test", Class::Plain),
            ]
        );
        // CRLF: the escape takes the `\r`, the `\n` ends the token — still a
        // continuation, glued or bare.
        assert_eq!(classes(&wsl, "ls \\\r\n  -la")[1], ("\\\r", Class::Op));
        assert_eq!(classes(&wsl, "ls \\\r\n  -la")[2], ("-la", Class::Flag));
        assert_eq!(classes(&Family::Remote, "make all\\\r\nclean")[2], ("clean", Class::Plain));
    }

    #[test]
    fn posix_env_prefix_keeps_the_head_slot_open() {
        let wsl = Family::Wsl { distro: None };
        assert_eq!(
            classes(&wsl, "RUST_LOG=debug A_1=x cargo test x=y"),
            vec![
                ("RUST_LOG=debug", Class::Var),
                ("A_1=x", Class::Var),
                ("cargo", Class::Head),
                ("test", Class::Plain),
                ("x=y", Class::Plain), // an ARGUMENT, not an assignment
            ]
        );
        // Not identifier-shaped, or not posix: ordinary head.
        assert_eq!(classes(&wsl, "1X=2 ls")[0], ("1X=2", Class::Head));
        assert_eq!(classes(&wsl, "=x ls")[0], ("=x", Class::Head));
        assert_eq!(classes(&pwsh(), "FOO=1 ls")[0], ("FOO=1", Class::Head));
    }

    #[test]
    fn more_operators_and_percent_edge_cases() {
        let wsl = Family::Wsl { distro: None };
        assert_eq!(
            classes(&wsl, "make &> log ; cat <<< hi &>> log"),
            vec![
                ("make", Class::Head),
                ("&>", Class::Op),
                ("log", Class::Plain),
                (";", Class::Op),
                ("cat", Class::Head),
                ("<<<", Class::Op),
                ("hi", Class::Plain),
                ("&>>", Class::Op),
                ("log", Class::Plain),
            ]
        );
        // `%%a` (batch loop var) and `%%` are not variable references.
        assert_eq!(
            classes(&Family::Cmd, "echo %%a %% %OS%"),
            vec![
                ("echo", Class::Head),
                ("%%a", Class::Plain),
                ("%%", Class::Plain),
                ("%OS%", Class::Var),
            ]
        );
    }

    #[test]
    fn inner_quotes_paint_as_strings_without_reclassifying() {
        let font = FontId::monospace(14.0);
        // `--msg="fix bug"`: the flag part keeps FLAG, the quoted part STR.
        let s = r#"git commit --msg="fix bug""#;
        assert_eq!(classes(&pwsh(), s)[2], (r#"--msg="fix bug""#, Class::Flag));
        let job = layout_job(&pwsh(), s, &font, 320.0);
        assert_eq!(job.format_at_byte(ByteIndex(11)).color, FLAG); // -
        assert_eq!(job.format_at_byte(ByteIndex(16)).color, FLAG); // =
        assert_eq!(job.format_at_byte(ByteIndex(17)).color, STR); // "
        assert_eq!(job.format_at_byte(ByteIndex(s.len() - 1)).color, STR);
        // The completer's own `~/'my dir/'` output reads as a string tail.
        let wsl = Family::Wsl { distro: None };
        let s = "cd ~/'my dir/'";
        let job = layout_job(&wsl, s, &font, 320.0);
        assert_eq!(job.format_at_byte(ByteIndex(3)).color, PLAIN); // ~
        assert_eq!(job.format_at_byte(ByteIndex(5)).color, STR); // '
        // An escaped quote opens nothing (bash), and cmd's `'` is no quote.
        let s = r#"echo a\"b"#;
        let job = layout_job(&wsl, s, &font, 320.0);
        assert_eq!(job.format_at_byte(ByteIndex(7)).color, PLAIN);
        let s = "echo it's";
        let job = layout_job(&Family::Cmd, s, &font, 320.0);
        assert_eq!(job.format_at_byte(ByteIndex(7)).color, PLAIN);
        // Geometry is untouched: the job's text is still the draft, byte
        // for byte.
        assert_eq!(job.text, s);
    }

    #[test]
    fn cmd_switches_are_flags_only_in_cmd() {
        assert_eq!(
            classes(&Family::Cmd, "dir /s /b /a:-d robocopy /? x/y"),
            vec![
                ("dir", Class::Head),
                ("/s", Class::Flag),
                ("/b", Class::Flag),
                ("/a:-d", Class::Flag),
                ("robocopy", Class::Plain),
                ("/?", Class::Flag),
                ("x/y", Class::Plain),
            ]
        );
        // A lone slash and anything path-shaped stay plain.
        assert_eq!(classes(&Family::Cmd, "cd /")[1], ("/", Class::Plain));
        assert_eq!(
            classes(&Family::Cmd, r"type /a\b.txt")[1],
            (r"/a\b.txt", Class::Plain)
        );
        // pwsh: `/x` is as likely a root-relative path — never a flag.
        assert_eq!(classes(&pwsh(), "ls /Windows")[1], ("/Windows", Class::Plain));
    }

    #[test]
    fn comments_run_to_the_end_of_their_line() {
        assert_eq!(
            classes(&pwsh(), "git push # don't force\nls -la"),
            vec![
                ("git", Class::Head),
                ("push", Class::Plain),
                ("# don't force", Class::Comment),
                // The stray quote inside the comment did not swallow the
                // next line, and the next line is a fresh command.
                ("ls", Class::Head),
                ("-la", Class::Flag),
            ]
        );
        // A whole-line comment, then a command; the comment may be the
        // draft's last line too.
        assert_eq!(
            classes(&Family::Wsl { distro: None }, "# setup\nmake # all"),
            vec![
                ("# setup", Class::Comment),
                ("make", Class::Head),
                ("# all", Class::Comment),
            ]
        );
        // `#` mid-token is ordinary; cmd has no `#` comments at all.
        assert_eq!(classes(&pwsh(), "echo a#b")[1], ("a#b", Class::Plain));
        assert_eq!(
            classes(&Family::Cmd, "echo #x"),
            vec![("echo", Class::Head), ("#x", Class::Plain)]
        );
        // The layout job paints the comment, and only the comment, muted.
        let s = "ls # hi";
        let job = layout_job(&pwsh(), s, &FontId::monospace(14.0), 320.0);
        assert_eq!(job.format_at_byte(ByteIndex(0)).color, color(Class::Head));
        assert_eq!(job.format_at_byte(ByteIndex(3)).color, COMMENT);
        assert_eq!(job.format_at_byte(ByteIndex(6)).color, COMMENT);
    }

    #[test]
    fn layout_job_covers_every_byte_with_the_right_colors() {
        let font = FontId::monospace(14.0);
        let s = "git st | more";
        let job = layout_job(&pwsh(), s, &font, 320.0);
        assert_eq!(job.text, s);
        // Sections are contiguous 0..len (the LayoutJob invariant) — this is
        // exactly what format_at_byte's internal sanity check asserts.
        assert_eq!(job.format_at_byte(ByteIndex(0)).color, color(Class::Head)); // g
        assert_eq!(job.format_at_byte(ByteIndex(3)).color, PLAIN); // space gap
        assert_eq!(job.format_at_byte(ByteIndex(4)).color, PLAIN); // st
        assert_eq!(job.format_at_byte(ByteIndex(7)).color, color(Class::Op)); // |
        assert_eq!(job.format_at_byte(ByteIndex(9)).color, color(Class::Head)); // more
        // Geometry knobs match egui's default layouter exactly.
        assert_eq!(job.wrap.max_width, 320.0);
        assert!(job.break_on_newline);
        assert!(job.keep_trailing_whitespace);
        assert_eq!(job.halign, Align::LEFT);
        // Empty text still yields the one-empty-section job.
        let empty = layout_job(&pwsh(), "", &font, 320.0);
        assert_eq!(empty.sections.len(), 1);
        assert_eq!(empty.wrap.max_width, 320.0);
    }

    /// PERF (r2-10): a long pasted draft is classified once, not once per
    /// frame — `classify` is O(comments × length) and the layouter runs
    /// every frame. The memoized job is identical to a fresh one.
    #[test]
    fn long_drafts_are_classified_once_per_change() {
        let font = FontId::monospace(14.0);
        let fam = Family::Remote;
        let mut script = String::new();
        for i in 0..60 {
            if i % 5 == 0 {
                script.push_str("# don't touch the bot's config\n");
            } else {
                script.push_str("sudo systemctl restart bot --no-block \"$UNIT\"\n");
            }
        }
        let runs = || CLASSIFY_RUNS.with(|c| c.get());
        let before = runs();
        let a = layout_job(&fam, &script, &font, 320.0);
        let b = layout_job(&fam, &script, &font, 320.0); // the next frame
        assert_eq!(runs() - before, 1, "unchanged draft: classified once");
        assert_eq!(a.sections, b.sections);
        // An edit re-classifies, and the memo never serves another family.
        script.push('x');
        let c = layout_job(&fam, &script, &font, 320.0);
        assert_eq!(runs() - before, 2);
        let d = layout_job(&pwsh(), &script, &font, 320.0);
        assert_eq!(runs() - before, 3);
        assert_eq!(c.text, script);
        assert_eq!(d.text, script);
    }
}
