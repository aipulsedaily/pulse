//! r2-02: interactive-prompt detection: "is the RUNNING program asking the
//! user something right now, and how would they answer it?"
//!
//! The busy-Compose editor (the permanent editor) keeps the keyboard while a
//! command runs: typing becomes the next command and Enter queues it for the
//! next prompt. That is right for a long `cargo build` and exactly wrong when
//! the program stops to ask a question. A missed question is the worst
//! failure: the answer is queued instead of sent, the program hangs, and when
//! the user finally interrupts it the queued `yes` runs AS A COMMAND at the
//! fresh prompt. This module decides when the editor must step aside, and
//! which one-click answers the lane can offer.
//!
//! Everything reads the grid at the CURSOR: a program printing ordinary output
//! leaves the cursor on a fresh empty row, and only a program waiting for
//! input (or a `\r` progress line) parks it at the end of text. Every shape is
//! END-anchored on the logical line left of the cursor (soft-wrapped rows
//! joined), so question-looking text earlier in the output can never match.
//!
//! Each detected prompt carries the output QUIET it needs before the editor
//! yields ([`Prompt::quiet`]):
//! - **secrets** (password, passphrase, PIN, one-time code): none. A
//!   muscle-memory password must never land in a visible editor.
//! - **unmistakable questions** (host keys, bracketed y/n menus, "press any
//!   key", login names, arrow-key menus): [`SHAPE_QUIET`], a few frames, so a
//!   read boundary that splits an ordinary output line right after `[Y/n]`
//!   cannot yield the editor for the rest of a build.
//! - **free-text questions** (`…? `, `Enter a value: `,
//!   `Country Name (2 letter code) [AU]:`) and a confirm printed on the row
//!   ABOVE an empty cursor row: [`QUESTION_QUIET`]. A program still
//!   streaming is not waiting for an answer.
//!
//! Out of scope by agreement with section 01 (whose yield runs right after
//! this one): REPL prompts, pagers on the primary screen and shell-prompt-
//! shaped rows. The free-text tier refuses anything
//! `composer::looks_like_shell_prompt` accepts, so those rows reach that
//! branch untouched.

use std::time::{Duration, Instant};

use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Flags, LineLength};

use super::composer::looks_like_shell_prompt;
use super::term_backend::TermBackend;

/// Output quiet before an unmistakable non-secret question yields: a few
/// frames, enough for the rest of a split output line to arrive.
pub(crate) const SHAPE_QUIET: Duration = Duration::from_millis(80);

/// Output quiet before a free-text question yields. It matches the heuristic
/// prompt latch's quiet window (`HEUR_QUIET`): long enough that a line still
/// being written in chunks does not count, short enough to land before a
/// typing user notices.
pub(crate) const QUESTION_QUIET: Duration = Duration::from_millis(300);

/// Soft-wrapped rows joined into the logical line, at most. A PowerShell
/// choice prompt is about 95 columns, so on an 80-column grid its tail
/// `(default is "Y"): ` sits alone on the cursor row.
const LOGICAL_ROWS: i32 = 4;

/// Rows around the cursor scanned for the arrow-key menu hints.
const MENU_SCAN_ROWS: i32 = 8;

/// What kind of question is on the cursor row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PromptKind {
    /// Password / passphrase / PIN / one-time code: echo is usually off.
    Secret,
    /// ssh's unknown-host confirmation (`yes`/`no`/fingerprint).
    HostKey,
    /// A choice menu: `[Y/n]`, `(y)`, `(Y)es/(N)o`, PowerShell's
    /// `[Y] Yes [N] No … (default is "Y"):`.
    Confirm,
    /// "Press any key / Enter to continue".
    AnyKey,
    /// An arrow-key menu (inquirer, prompts, survey, clack).
    Menu,
    /// A free-text question: a name, a value, a file path.
    Question,
}

/// A detected question.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Prompt {
    pub kind: PromptKind,
    /// `false` = the free-text tier (QUESTION_QUIET).
    pub immediate: bool,
    /// A Confirm/HostKey menu offers a yes answer / a no answer.
    pub yes: bool,
    pub no: bool,
    /// The answers are the WORDS `yes`/`no`, not the letters.
    pub words: bool,
    /// The default the program applies on a bare Enter: `Some(true)` = yes.
    pub default: Option<bool>,
    /// The program reads ONE key, no Enter (e2fsck's `Fix<y>?`, zsh's
    /// `[yn]?`): a quick answer must not send `\r`, because a stray Enter
    /// would answer the next question.
    pub single_key: bool,
    /// The lane may offer one-click answers. Off for long comma menus
    /// (`git add -p`'s `[y,n,q,a,d,e,?]`): with `interactive.singleKey` git
    /// reads one key, and `y` + Enter would answer TWO hunks.
    pub answerable: bool,
}

impl Prompt {
    fn new(kind: PromptKind, immediate: bool) -> Self {
        Prompt {
            kind,
            immediate,
            yes: false,
            no: false,
            words: false,
            default: None,
            single_key: false,
            answerable: true,
        }
    }

    /// Output quiet this prompt needs before the editor yields to it.
    pub(crate) fn quiet(&self) -> Duration {
        match (self.kind, self.immediate) {
            (PromptKind::Secret, _) => Duration::ZERO,
            (_, true) => SHAPE_QUIET,
            (_, false) => QUESTION_QUIET,
        }
    }
}

/// One clickable answer for the lane.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct QuickAnswer {
    pub label: &'static str,
    /// The keystrokes the click sends to the program.
    pub send: &'static str,
    /// Painted in the accent colour: the program's default answer, or the
    /// only answer there is. Never a destructive yes against a `[y/N]`.
    pub primary: bool,
}

/// The answers the lane offers for `p`, left to right. Never for secrets
/// (the user types those), arrow-key menus or free-text questions.
pub(crate) fn quick_answers(p: &Prompt) -> Vec<QuickAnswer> {
    let mut out = Vec::new();
    if !p.answerable {
        return out;
    }
    match p.kind {
        PromptKind::Confirm | PromptKind::HostKey => {
            let send = |yes: bool| -> &'static str {
                match (p.words, yes, p.single_key) {
                    (true, true, _) => "yes\r",
                    (true, false, _) => "no\r",
                    (false, true, true) => "y",
                    (false, false, true) => "n",
                    (false, true, false) => "y\r",
                    (false, false, false) => "n\r",
                }
            };
            if p.yes {
                out.push(QuickAnswer {
                    label: "Yes",
                    send: send(true),
                    // A lone `(y)` (npm) is the only answer there is. A host
                    // key is never pushed visually: trusting a key is the
                    // user's decision.
                    primary: p.kind == PromptKind::Confirm && (p.default == Some(true) || !p.no),
                });
            }
            if p.no {
                out.push(QuickAnswer {
                    label: "No",
                    send: send(false),
                    primary: p.kind == PromptKind::Confirm && p.default == Some(false),
                });
            }
        }
        PromptKind::AnyKey => out.push(QuickAnswer {
            label: "Continue",
            send: "\r",
            primary: true,
        }),
        PromptKind::Secret | PromptKind::Menu | PromptKind::Question => {}
    }
    out
}

/// The grid facts the classifier needs, read once.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CursorProbe {
    /// The logical line LEFT of the cursor (soft-wrapped rows above joined),
    /// trim-end'd.
    pub text: String,
    /// Blank cells between the end of `text` and the cursor.
    pub gap: usize,
    /// An arrow-key menu hint is on screen near the cursor.
    pub menu_hint: bool,
}

/// Read the probe from the live grid: one bounded walk (≤ LOGICAL_ROWS rows
/// joined, ±MENU_SCAN_ROWS rows scanned), primary-screen viewport only.
pub(crate) fn probe(backend: &TermBackend) -> CursorProbe {
    let grid = backend.term.grid();
    let cols = backend.size.cols as usize;
    let rows = backend.size.rows as i32;
    let cur = backend.cursor_line();
    let in_grid = |line: i32| cols > 0 && line >= -(backend.history_size() as i32) && line < rows;
    let row_string = |line: i32, upto: usize| -> String {
        let row = &grid[Line(line)];
        let mut s = String::with_capacity(upto);
        for c in 0..upto.min(cols) {
            let cell = &row[Column(c)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            s.push(if cell.c == '\0' { ' ' } else { cell.c });
        }
        s
    };
    if !in_grid(cur) {
        return CursorProbe::default();
    }
    // A prompt that ends exactly in the last column leaves the cursor ON
    // that cell with the wrap pending: the cell itself is the prompt's last
    // character (`?`, `:`, `]`), not the cursor's resting place.
    let pending_wrap = grid.cursor.input_needs_wrap;
    let col = backend.cursor_col() + usize::from(pending_wrap);
    let line_text = row_string(cur, col);
    let trimmed = line_text.trim_end();
    let gap = if pending_wrap {
        0
    } else {
        line_text.chars().count() - trimmed.chars().count()
    };
    let mut text = trimmed.to_string();
    let mut line = cur - 1;
    while cur - line <= LOGICAL_ROWS
        && in_grid(line)
        && grid[Line(line)][Column(cols - 1)]
            .flags
            .contains(Flags::WRAPLINE)
    {
        text = row_string(line, cols) + &text;
        line -= 1;
    }
    let mut menu_hint = false;
    if (0..rows).contains(&cur) {
        let lo = (cur - MENU_SCAN_ROWS).max(0);
        let hi = (cur + MENU_SCAN_ROWS).min(rows - 1);
        let mut active_clack = false;
        for l in lo..=hi {
            let s = row_string(l, cols);
            if has_menu_hint(&s) {
                menu_hint = true;
                break;
            }
            if l <= cur && s.trim_start().starts_with('\u{25c6}') {
                active_clack = true;
            }
        }
        // clack (`npm create …`, astro, svelte): the ACTIVE step is `◆`
        // (answered steps turn into `◇`), its input row hangs off a `│`.
        let cursor_row = row_string(cur, cols);
        let t = cursor_row.trim_start();
        if active_clack && (t.starts_with('\u{2502}') || t.starts_with('\u{25c6}')) {
            menu_hint = true;
        }
    }
    CursorProbe {
        text,
        gap,
        menu_hint,
    }
}

/// Does screen-y `y` fall on the LIVE rows of the grid: the cursor row down
/// to the card's bottom edge? `card` is the grid widget's whole rect.
/// term_view pins the last meaningful row (the cursor, or text printed below
/// it) to the bottom edge of the padded grid on the primary screen (the
/// sub-cell remainder is parked at the TOP), so the cursor row sits
/// `rows_below + 1` cells above it. Scrolled back, nothing is live.
///
/// r3-04 (r3-02's request): the row above the cursor counts only when it
/// is the question an empty cursor row is waiting under (`echo "Continue?
/// [y/N]"; read ans`). It used to count always, so a click on a running
/// bot's newest log line — to select or read it — handed the keyboard to
/// the bot.
pub(crate) fn live_rows_contain(backend: &TermBackend, card: egui::Rect, y: f32) -> bool {
    let grid = backend.term.grid();
    if grid.display_offset() != 0 {
        return false;
    }
    let cell_h = backend.size.cell_height.max(1.0);
    let rows = backend.size.rows as i32;
    let cur = backend.cursor_line();
    let mut last = cur;
    for line in ((cur + 1).max(0)..rows).rev() {
        if grid[Line(line)].line_length().0 > 0 {
            last = line;
            break;
        }
    }
    let bottom = card.max.y - super::term_view::PAD_B;
    let cursor_top = bottom - (last - cur + 1) as f32 * cell_h;
    let cols = backend.size.cols as usize;
    let question_above = backend.cursor_col() == 0
        && grid[Line(cur)].line_length().0 == 0
        && cur > -(backend.history_size() as i32)
        && {
            let row = &grid[Line(cur - 1)];
            let text: String = (0..cols)
                .map(|c| &row[Column(c)])
                .filter(|cell| {
                    !cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                })
                .map(|cell| if cell.c == '\0' { ' ' } else { cell.c })
                .collect();
            classify_row(text.trim_end(), 0).is_some()
        };
    let top = if question_above { cursor_top - cell_h } else { cursor_top };
    y >= top && y <= card.max.y
}

/// The unmistakable arrow-key menu hints of the JS/Go prompt libraries.
fn has_menu_hint(row: &str) -> bool {
    let l = row.to_lowercase();
    [
        "(use arrow keys",
        "use arrow-keys",
        "[use arrows to move",
        "return to submit",
        "(press <space> to select",
        "<space> to select",
        "to move, enter to select",
        "\u{2191}/\u{2193} to move",
    ]
    .iter()
    .any(|h| l.contains(h))
}

/// The yield verdict for one busy frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Verdict {
    /// Yield the editor now.
    Yield(Prompt),
    /// A question is on the cursor row, waiting out its quiet window:
    /// re-check at this instant (an idle terminal makes no frames).
    Pending(Instant),
    None,
}

/// The tick's decision: classify the probe, then apply the prompt's quiet.
/// `last_output` is the backend's live-output clock (`None` = nothing live
/// since attach, which counts as quiet: a reattached terminal sitting at a
/// question has been quiet the whole time).
pub(crate) fn verdict(p: &CursorProbe, last_output: Option<Instant>, now: Instant) -> Verdict {
    let Some(prompt) = classify(p) else {
        return Verdict::None;
    };
    verdict_for(prompt, last_output, now)
}

/// r3-04 (S1): the quiet rule alone, for a prompt classified earlier (the
/// attention model caches the classification per consumed byte and applies
/// the clock every frame).
pub(crate) fn verdict_for(prompt: Prompt, last_output: Option<Instant>, now: Instant) -> Verdict {
    match last_output {
        Some(t) if now < t + prompt.quiet() => Verdict::Pending(t + prompt.quiet()),
        _ => Verdict::Yield(prompt),
    }
}

/// Classify a probe: the row classifier, then the menu hint. A question
/// printed on the row ABOVE an empty cursor row is deliberately not read:
/// `Are you sure (y/n)?` followed by a newline is ordinary output far more
/// often than it is `echo …; read ans` (click-to-yield covers that one).
pub(crate) fn classify(p: &CursorProbe) -> Option<Prompt> {
    if let Some(found) = classify_row(&p.text, p.gap) {
        return Some(found);
    }
    // r3-04 (Neon #12): a menu's hint left within reach of the shell prompt
    // that came back after it (`gh auth login` exited inside an unhooked
    // `sudo su`) is not a menu on the prompt.
    (p.menu_hint && !looks_like_shell_prompt(&p.text, p.gap))
        .then(|| Prompt::new(PromptKind::Menu, true))
}

/// Normalize a row's tail: fullwidth `：`/`？` to ASCII, and a box-drawing
/// border (clack, boxen, rich) painted right of the question dropped.
fn normalize(text: &str) -> String {
    let mut t = text
        .trim_end()
        .trim_end_matches(['\u{2502}', '\u{2503}', '\u{2551}'])
        .trim_end()
        .to_string();
    if let Some(s) = t.strip_suffix('\u{ff1a}') {
        t = format!("{s}:");
    } else if let Some(s) = t.strip_suffix('\u{ff1f}') {
        t = format!("{s}?");
    }
    t
}

/// The row classifier (pure). `text` is the logical line left of the
/// cursor; `gap` the blank cells between its end and the cursor.
pub(crate) fn classify_row(text: &str, gap: usize) -> Option<Prompt> {
    let norm = normalize(text);
    let t = norm.as_str();
    // The cursor must sit right after the text: a prompt leaves it there,
    // a full-screen paint parks it anywhere. gcloud ends its questions in
    // two spaces.
    if t.is_empty() || gap > 3 || t.chars().count() > 400 {
        return None;
    }
    if let Some(p) = host_key(t) {
        return Some(p);
    }
    if is_secret(t) {
        return Some(Prompt::new(PromptKind::Secret, true));
    }
    if let Some(p) = confirm(t) {
        return Some(p);
    }
    if is_any_key(t) {
        return Some(Prompt::new(PromptKind::AnyKey, true));
    }
    if is_login(t) {
        return Some(Prompt::new(PromptKind::Question, true));
    }
    if let Some(p) = survey(t) {
        return Some(p);
    }
    if gap <= 2 && is_question(t, gap) {
        return Some(Prompt::new(PromptKind::Question, false));
    }
    None
}

fn host_key(t: &str) -> Option<Prompt> {
    let l = t.to_lowercase();
    let hit = l.ends_with("(yes/no)?")
        || l.ends_with("(yes/no/[fingerprint])?")
        // OpenSSH's re-ask after an unrecognized answer.
        || l.ends_with("please type 'yes', 'no' or the fingerprint:")
        || l.ends_with("please type 'yes' or 'no':");
    hit.then(|| Prompt {
        yes: true,
        no: true,
        words: true,
        ..Prompt::new(PromptKind::HostKey, true)
    })
}

/// Replace every character inside '…', "…", (…) and […] with a space
/// (same length in chars), so `Enter password (user:root):`, `Password for 'https://u@github.com':` and `Enter passphrase
/// for key 'C:\Users\…\id_ed25519':` keep no colon but their last one. The
/// old auth classifier read the URL's (or the drive letter's) colon as the
/// end of the keyword run: git's HTTPS credential prompts and every Windows
/// OpenSSH key passphrase were missed.
fn blank_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut quote: Option<char> = None;
    let mut prev: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => {
                quote = None;
                out.push(c);
            }
            Some(_) => out.push(' '),
            None => {
                // An apostrophe INSIDE a word (`alice@box's password:`) is
                // not a quote: only one at a word start opens a run.
                let quote_open =
                    (c == '\'' || c == '"') && !prev.is_some_and(char::is_alphanumeric);
                if quote_open {
                    quote = Some(c);
                } else if c == '(' {
                    quote = Some(')');
                } else if c == '[' {
                    quote = Some(']');
                }
                out.push(c);
            }
        }
        prev = Some(c);
    }
    out
}

/// A colon that ENDS a label, as opposed to one inside a path or URL:
/// `C:\Users\…`, `C:/…`, `https://…` are followed by a slash.
fn has_label_colon(s: &str) -> bool {
    let b = s.as_bytes();
    b.iter()
        .enumerate()
        .any(|(i, &c)| c == b':' && !matches!(b.get(i + 1), Some(b'/') | Some(b'\\')))
}

/// A word character for keyword boundaries (`my_password_hash` is one word).
fn word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Byte index of the last whole-word occurrence of `kw` in `s`.
fn rfind_word(s: &str, kw: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut end = s.len();
    while let Some(i) = s[..end].rfind(kw) {
        let before = i == 0 || !word_byte(b[i - 1]);
        let j = i + kw.len();
        let after = j >= b.len() || !word_byte(b[j]);
        if before && after {
            return Some(i);
        }
        if i == 0 {
            break;
        }
        end = i;
    }
    None
}

/// Words that make a `password:`-shaped row a STATUS line, not a question
/// (`Error: invalid password:`, `Password changed:`).
const STATUS_WORDS: &[&str] = &[
    "invalid",
    "incorrect",
    "wrong",
    "failed",
    "denied",
    "mismatch",
    "expired",
    "error",
    "changed",
    "updated",
    "unchanged",
];

/// `<keyword>…:` at the row end with no colon between the keyword and the
/// final one (quoted runs ignored), like the auth classifier's
/// `(?i)(password|…)[^:]*:\s*$`, but whole-word, never a status line, never
/// a `file:line:` diagnostic.
fn keyword_colon(t: &str, keywords: &[&str]) -> bool {
    let Some(body) = t.strip_suffix(':') else {
        return false;
    };
    if t.chars().count() > 200 || file_line_prefix(t) {
        return false;
    }
    let l = blank_quoted(&body.to_lowercase());
    if STATUS_WORDS.iter().any(|w| rfind_word(&l, w).is_some()) {
        return false;
    }
    keywords
        .iter()
        .any(|kw| rfind_word(&l, kw).is_some_and(|i| !has_label_colon(&l[i + kw.len()..])))
}

/// `src/auth.rs:42:` / `main.c:7:3:`: a compiler or grep location prefix.
fn file_line_prefix(t: &str) -> bool {
    let Some(first) = t.split_whitespace().next() else {
        return false;
    };
    let mut parts = first.split(':');
    let file = parts.next().unwrap_or("");
    !file.is_empty()
        && file.contains('.')
        && parts
            .next()
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn is_secret(t: &str) -> bool {
    keyword_colon(
        t,
        &[
            "password",
            "passphrase",
            "pass phrase",
            "passcode",
            "pin",
            "otp",
            "verification code",
            "one-time code",
            "one-time password",
            "security code",
            "authentication code",
            "2fa code",
            "mfa code",
        ],
    )
}

/// `Username for 'https://github.com':`, `login:`, `Email:`: a credential
/// question that echoes. Immediate: these come in pairs with a password,
/// and git asks the username first.
fn is_login(t: &str) -> bool {
    keyword_colon(
        t,
        &[
            "username",
            "user name",
            "login",
            "login as",
            "email",
            "e-mail",
            "email address",
        ],
    )
}

/// The trailing bracket group of `s`: `(rest, interior, closer)`.
fn trailing_group(s: &str) -> Option<(&str, &str, char)> {
    let close = s.chars().last()?;
    let open = match close {
        ')' => '(',
        ']' => '[',
        '>' => '<',
        _ => return None,
    };
    let body = &s[..s.len() - close.len_utf8()];
    let mut depth = 0usize;
    for (i, c) in body.char_indices().rev() {
        if c == close {
            depth += 1;
        } else if c == open {
            if depth == 0 {
                return Some((&s[..i], &body[i + open.len_utf8()..], close));
            }
            depth -= 1;
        }
    }
    None
}

/// Strip trailing `?`, `:`, whitespace and the prompt libraries' `›`.
fn strip_tail(s: &str) -> &str {
    s.trim_end_matches(|c: char| c == '?' || c == ':' || c == '\u{203a}' || c.is_whitespace())
}

/// A default annotation: `default=N`, `default: y`, `default is "Y"`.
fn default_group(interior: &str) -> Option<Option<bool>> {
    let l = interior.trim().to_lowercase();
    let rest = l.strip_prefix("default")?;
    let v = rest
        .trim_start_matches(|c: char| c == '=' || c == ':' || c.is_whitespace())
        .trim_start_matches("is")
        .trim()
        .trim_matches(|c| c == '"' || c == '\'');
    Some(match v {
        "y" | "yes" => Some(true),
        "n" | "no" => Some(false),
        _ => None,
    })
}

/// A choice list's parse.
struct Choices {
    yes: bool,
    no: bool,
    words: bool,
    default: Option<bool>,
    /// zsh's `[yn]` / `[nyae]`: one run of letters, read as a single key.
    letter_run: bool,
    /// git's `y,n,q,a,d,e,?` shape: a long comma menu.
    long_comma: bool,
}

/// `[Y]es` / `(N)o`: a letter in brackets followed by the rest of its word.
fn bracket_letter_word(tok: &str) -> Option<char> {
    let b = tok.as_bytes();
    if b.len() < 4 || !b[1].is_ascii_alphabetic() {
        return None;
    }
    let ok = (b[0] == b'[' && b[2] == b']') || (b[0] == b'(' && b[2] == b')');
    (ok && tok[3..].chars().all(|c| c.is_ascii_alphabetic())).then(|| b[1] as char)
}

/// Is this bracket interior a confirm CHOICE LIST? Every token (split on
/// `/ , |` and spaces) must be a single letter, `?`, a choice word, or a
/// `[Y]es`-style letter word; `[y]` marks a default (conda); `-`/`to` are
/// filler (choco's `[A]ll - yes to all`). It must offer yes; and offer no
/// unless it is the single `(y)`/`(yes)` confirm (npm). So `(main)`,
/// `(HEAD)`, `(1.2s)`, `(a)`, `(n)` and `(y/n/whatever)` never match.
fn parse_choices(interior: &str) -> Option<Choices> {
    let s = interior.trim();
    if s.is_empty() || s.chars().count() > 64 {
        return None;
    }
    let mut c = Choices {
        yes: false,
        no: false,
        words: false,
        default: None,
        letter_run: false,
        long_comma: false,
    };
    // zsh: `[yn]`, `[nyae]` (distinct letters, no separators).
    if (2..=5).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase()) {
        let mut seen = [false; 26];
        if s.bytes()
            .all(|b| !std::mem::replace(&mut seen[(b - b'a') as usize], true))
            && s.contains('y')
            && s.contains('n')
        {
            c.yes = true;
            c.no = true;
            c.letter_run = true;
            return Some(c);
        }
    }
    let toks: Vec<&str> = s
        .split(|ch: char| ch == '/' || ch == ',' || ch == '|' || ch.is_whitespace())
        .filter(|t| !t.is_empty() && *t != "-" && !t.eq_ignore_ascii_case("to"))
        .collect();
    if toks.is_empty() || toks.len() > 16 {
        return None;
    }
    c.long_comma = s.contains(',') && toks.len() >= 4;
    let mut upper_y = false;
    let mut upper_n = false;
    let mut letters_lower = 0;
    for raw in &toks {
        let (tok, marked) = match raw.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            Some(inner) => (inner, true),
            None => (*raw, false),
        };
        let lower = match bracket_letter_word(tok) {
            Some(letter) => letter.to_ascii_lowercase().to_string(),
            None => tok.to_ascii_lowercase(),
        };
        let is_letter = lower.chars().count() == 1
            && lower
                .chars()
                .all(|ch| ch.is_ascii_alphabetic() || ch == '?');
        let is_word = matches!(
            lower.as_str(),
            "yes"
                | "no"
                | "all"
                | "none"
                | "quit"
                | "skip"
                | "always"
                | "never"
                | "cancel"
                | "abort"
                | "help"
                | "retry"
                | "ignore"
        );
        if !is_letter && !is_word {
            return None;
        }
        let y = lower == "y" || lower == "yes";
        let n = lower == "n" || lower == "no";
        c.yes |= y;
        c.no |= n;
        c.words |= tok.eq_ignore_ascii_case("yes") || tok.eq_ignore_ascii_case("no");
        if marked && (y || n) {
            c.default = Some(y);
        }
        if tok.chars().count() == 1 && tok.chars().all(|ch| ch.is_ascii_lowercase()) {
            letters_lower += 1;
        }
        upper_y |= tok == "Y";
        upper_n |= tok == "N";
    }
    if !c.yes || (!c.no && toks.len() > 1) {
        return None;
    }
    // apt/pip convention: the capital letter is the default, when the rest
    // are lower case (`Y/n`, `y/N`). All-capital menus (`Y/N`, dpkg's
    // `Y/I/N/O/D/Z`) carry no default this way.
    if c.default.is_none() && letters_lower > 0 && upper_y != upper_n {
        c.default = Some(upper_y);
    }
    Some(c)
}

/// The y/n choice-menu family.
fn confirm(t: &str) -> Option<Prompt> {
    if let Some(p) = ps_choice(t) {
        return Some(p);
    }
    if let Some(p) = letter_word_choice(t) {
        return Some(p);
    }
    // apt's "type the phrase" safeguard ends in a bare ` ?] `.
    if t.trim() == "?]" {
        return Some(Prompt::new(PromptKind::Question, true));
    }
    let mut default = None;
    let (rest, mut interior, mut closer) = trailing_group(strip_tail(t))?;
    // `[default=N] ?` (dpkg) / `(default: y)`: a default annotation trails
    // the real menu; read it and look one group further left.
    if let Some(d) = default_group(interior) {
        default = d;
        (_, interior, closer) = trailing_group(strip_tail(rest))?;
    }
    let parsed = parse_choices(interior).or_else(|| {
        // PuTTY/plink: `(y/n, Return cancels connection, i for more info)`
        // — a choice list, then prose.
        let (first, tail) = interior.split_once(',')?;
        (tail.chars().count() <= 60)
            .then(|| parse_choices(first))
            .flatten()
            .filter(|c| c.yes && c.no)
    })?;
    // cmd's `choice` reads one key: `Continue [Y,N]?`, capital letters
    // and the `?` glued to the bracket.
    let choice_exe = closer == ']'
        && t.trim_end().ends_with("]?")
        && interior
            .split(',')
            .all(|l| l.len() == 1 && l.bytes().all(|b| b.is_ascii_uppercase()));
    Some(Prompt {
        yes: parsed.yes,
        no: parsed.no,
        words: parsed.words,
        default: parsed.default.or(default),
        // e2fsck reads one key (`Fix<y>? `), and so does zsh (`[yn]?`).
        single_key: closer == '>' || parsed.letter_run || choice_exe,
        answerable: !parsed.long_comma,
        ..Prompt::new(PromptKind::Confirm, true)
    })
}

/// PowerShell's `PromptForChoice` and winget:
/// `[Y] Yes  [A] Yes to All  [N] No  [L] No to All  [S] Suspend  [?] Help (default is "Y"):`,
/// `[Y] Yes  [N] No:`.
fn ps_choice(t: &str) -> Option<Prompt> {
    let body = t.strip_suffix(':')?.trim_end();
    let squeezed = body
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !(squeezed.contains("[y] yes") && squeezed.contains("[n] no")) {
        return None;
    }
    let default = match trailing_group(body) {
        Some((_, interior, ')')) => default_group(interior).flatten(),
        _ => None,
    };
    Some(Prompt {
        yes: true,
        no: true,
        default,
        ..Prompt::new(PromptKind::Confirm, true)
    })
}

/// Letter-in-brackets word menus as the row's tail: certbot's
/// `(Y)es/(N)o:` and `(A)gree/(C)ancel:`, unzip's
/// `replace a.txt? [y]es, [n]o, [A]ll, [N]one, [r]ename:`.
fn letter_word_choice(t: &str) -> Option<Prompt> {
    let s = strip_tail(t);
    let tail = s.rsplit('?').next().unwrap_or(s);
    let toks: Vec<&str> = tail
        .split(|c: char| c == '/' || c == ',' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .collect();
    // Only the trailing run of letter words counts (prose may precede it).
    let run: Vec<char> = toks
        .iter()
        .rev()
        .map_while(|w| bracket_letter_word(w))
        .collect();
    if run.len() < 2 {
        return None;
    }
    let has = |c: char| run.contains(&c);
    Some(Prompt {
        yes: has('y') || has('Y'),
        // r3-04 (Neon #13): certbot's `(Y)es/(N)o:` capitalises both; the
        // lowercase-only test dropped the No answer and made Yes primary.
        no: has('n') || has('N'),
        ..Prompt::new(PromptKind::Confirm, true)
    })
}

/// "Press any key / Enter to continue": cmd's `pause`, `read -n1`,
/// add-apt-repository's `Press [ENTER] to continue`, cmd's `timeout`.
/// Deliberately NOT "Press CTRL+C to quit" (every dev server prints it).
fn is_any_key(t: &str) -> bool {
    let l = t.to_lowercase();
    [
        "press any key",
        "press a key",
        "hit any key",
        "strike any key",
        "press enter",
        "press [enter]",
        "press <enter>",
        "press return",
        "press [return]",
        "press <return>",
        "hit enter",
        "hit return",
        "hit [enter]",
        "press the enter key",
        "press the return key",
        "press space",
        "press <space>",
        "press spacebar",
    ]
    .iter()
    .any(|k| l.contains(k))
}

/// inquirer / survey / prompts: the active question row starts `? `.
fn survey(t: &str) -> Option<Prompt> {
    let s = t.trim_start();
    let q = s.strip_prefix("? ")?;
    if q.chars().filter(|c| c.is_alphabetic()).count() < 2 {
        return None;
    }
    if has_menu_hint(q) {
        return Some(Prompt::new(PromptKind::Menu, true));
    }
    // An open question; `? Project name: › vite-project` is prompts' text
    // input with its default typed in.
    let tail = q.trim_end();
    (tail.ends_with('?') || tail.ends_with(':') || tail.ends_with(')') || q.contains('\u{203a}'))
        .then(|| Prompt::new(PromptKind::Question, true))
}

/// Words that make a `…:` row a question rather than a status label.
const ASK_WORDS: &[&str] = &[
    "enter", "type", "choose", "select", "input", "provide", "specify", "please", "pick", "answer",
    "retype", "re-enter", "confirm", "name", "value", "choice", "option", "number", "what",
    "which", "where",
];

/// Free-text questions (the quiet tier): `…?` rows, and `…:` rows that
/// carry a default (`[AU]:`, `(/root/.ssh/id_ed25519):`, npm init's
/// `package name: (proj)`) or an asking word (`Enter a value:`). Never a
/// shell-prompt shape (section 01's branch owns those), never a log line.
fn is_question(t: &str, gap: usize) -> bool {
    if looks_like_shell_prompt(t, gap) || looks_like_log_line(t) || file_line_prefix(t) {
        return false;
    }
    if t.trim() == "#?" {
        return true; // bash `select`'s PS3
    }
    if t.chars().filter(|c| c.is_alphabetic()).count() < 2 {
        return false;
    }
    if t.ends_with('?') {
        return !t.ends_with("??");
    }
    // npm init: `label: (default)` / `label: [default]`.
    if let Some((rest, interior, _)) = trailing_group(t) {
        let r = rest.trim_end();
        return r.ends_with(':')
            && interior.chars().count() <= 80
            && r.chars().filter(|c| c.is_alphabetic()).count() >= 2;
    }
    let Some(body) = t.strip_suffix(':') else {
        return false;
    };
    let b = body.trim_end();
    if b.ends_with(')') || b.ends_with(']') {
        if let Some((_, interior, _)) = trailing_group(b) {
            if interior.chars().count() <= 80 {
                return true;
            }
        }
    }
    let l = blank_quoted(&b.to_lowercase());
    ASK_WORDS.iter().any(|w| rfind_word(&l, w).is_some())
}

/// Timestamped / levelled log lines end in `:` all the time.
fn looks_like_log_line(t: &str) -> bool {
    let s = t.trim_start();
    if s.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return true;
    }
    if s.starts_with('[') && s.chars().nth(1).is_some_and(|c| c.is_ascii_digit()) {
        return true;
    }
    [
        " INFO", " DEBUG", " WARN", " ERROR", " TRACE", "INFO:", "DEBUG:", "WARNING:", "ERROR:",
    ]
    .iter()
    .any(|lvl| s.contains(lvl))
}

/// The program named in a lane label: the command's first real word
/// (`sudo`, `doas`, env assignments and `time`/`nohup`/`env` skipped),
/// basename, extension dropped. `None` for an empty command.
pub(crate) fn asker(cmd: &str) -> Option<String> {
    let mut words = cmd.split_whitespace().peekable();
    while let Some(w) = words.next() {
        if w.contains('=') && !w.starts_with('-') && !w.starts_with('=') {
            continue;
        }
        let base = w.trim_matches(|c| c == '"' || c == '\'');
        let base = base.rsplit(['/', '\\']).next().unwrap_or(base);
        let lower = base.to_ascii_lowercase();
        let stem = [".exe", ".cmd", ".bat", ".ps1"]
            .iter()
            .find_map(|ext| lower.strip_suffix(ext))
            .unwrap_or(&lower);
        if matches!(
            stem,
            "sudo" | "doas" | "env" | "time" | "nohup" | "nice" | "command" | "exec"
        ) {
            // Skip the wrapper's own flags (`sudo -E`, `nice -n 5`).
            while words.peek().is_some_and(|n| n.starts_with('-')) {
                words.next();
            }
            continue;
        }
        if stem.is_empty() {
            continue;
        }
        return Some(base[..stem.len()].to_string());
    }
    None
}

/// The lane's sentence for a yielded prompt.
pub(crate) fn lane_label(p: &Prompt, who: Option<&str>) -> String {
    let who = who.unwrap_or("the program");
    match p.kind {
        PromptKind::Secret => {
            format!("{who} wants a password \u{2014} keys go straight to it, never shown or stored")
        }
        PromptKind::HostKey => "host key check \u{2014} answer yes or no".to_string(),
        PromptKind::Confirm => format!("{who} is waiting for an answer"),
        PromptKind::AnyKey => format!("{who} is waiting for a key"),
        PromptKind::Menu => format!("{who} is waiting \u{2014} arrow keys to choose, Enter to pick"),
        PromptKind::Question => {
            format!("{who} is waiting \u{2014} type your answer in the terminal")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(row: &str) -> Option<PromptKind> {
        classify_row(row, 1).map(|p| p.kind)
    }

    /// Real prompts, verbatim, from the tools the user runs (apt, npm, pip,
    /// conda, git, ssh, sudo, PowerShell, winget, choco, cmd, terraform,
    /// certbot, dpkg, e2fsck, gcloud, ufw, yum, pacman, zypper, docker,
    /// openssl, aws, ssh-keygen, adduser, unzip, zsh, inquirer/survey).
    #[test]
    fn corpus_positive() {
        use PromptKind::*;
        let table: &[(&str, PromptKind, bool)] = &[
            // secrets
            ("[sudo] password for alice: ", Secret, true),
            ("Password: ", Secret, true),
            ("alice@10.0.0.5's password: ", Secret, true),
            ("Enter passphrase for key '/root/.ssh/id_rsa': ", Secret, true),
            ("Enter passphrase for key 'C:\\Users\\alice\\.ssh\\id_ed25519': ", Secret, true),
            ("Password for 'https://alice@github.com': ", Secret, true),
            ("Enter PIN for 'PIV Card Holder pin (PIV_II)': ", Secret, true),
            ("Enter PEM pass phrase: ", Secret, true),
            ("Verification code: ", Secret, true),
            ("doas (alice@box) password: ", Secret, true),
            ("Enter passphrase (empty for no passphrase): ", Secret, true),
            ("Password for user postgres: ", Secret, true),
            ("(current) UNIX password: ", Secret, true),
            ("PASSCODE:", Secret, true),
            ("(alice@host) Password:", Secret, true),
            ("Enter passphrase for C:\\Users\\alice/.ssh/id_ed25519: ", Secret, true),
            ("Enter password (user:root): ", Secret, true),
            ("Passcode or option (1-1): ", Secret, true),
            // host keys
            ("Are you sure you want to continue connecting (yes/no/[fingerprint])? ", HostKey, true),
            ("Are you sure you want to continue connecting (yes/no)? ", HostKey, true),
            ("Continue connecting (Yes/No)? ", HostKey, true),
            ("Please type 'yes', 'no' or the fingerprint: ", HostKey, true),
            // confirm menus
            ("Do you want to continue? [Y/n] ", Confirm, true),
            ("Ok to proceed? (y) ", Confirm, true),
            ("Is this OK? (yes) ", Confirm, true),
            ("Proceed (Y/n)? ", Confirm, true),
            ("Proceed ([y]/n)? ", Confirm, true),
            ("Is this ok [y/N]: ", Confirm, true),
            ("Is this ok [y/d/N]: ", Confirm, true),
            (":: Proceed with installation? [Y/n] ", Confirm, true),
            ("Continue? [y/n/v/...? shows all options] (y): ", Confirm, true),
            ("Proceed with operation (y|n)? ", Confirm, true),
            ("Are you sure you want to continue? [y/N] ", Confirm, true),
            ("Do you want to continue (Y/n)?  ", Confirm, true),
            ("(1/1) Stage this hunk [y,n,q,a,d,e,?]? ", Confirm, true),
            ("(1/3) Stage this hunk [y,n,q,a,d,j,J,g,/,e,p,?]? ", Confirm, true),
            ("*** sshd_config (Y/I/N/O/D/Z) [default=N] ? ", Confirm, true),
            ("Fix<y>? ", Confirm, true),
            ("Overwrite b.txt? (Yes/No/All): ", Confirm, true),
            ("Overwrite C:\\foo.txt (Yes/No/All)? ", Confirm, true),
            ("C:\\tmp\\*, Are you sure (Y/N)? ", Confirm, true),
            ("Overwrite (y/n)? ", Confirm, true),
            ("Proceed anyway? (y,N) ", Confirm, true),
            ("Update cached key? (y/n, Return cancels connection, i for more info) ", Confirm, true),
            ("(Y)es/(N)o: ", Confirm, true),
            ("[Y] Yes  [A] Yes to All  [N] No  [L] No to All  [S] Suspend  [?] Help (default is \"Y\"): ", Confirm, true),
            ("[Y] Yes  [N] No: ", Confirm, true),
            ("Do you want to run the script?([Y]es/[A]ll - yes to all/[N]o/[P]rint): ", Confirm, true),
            ("replace foo.txt? [y]es, [n]o, [A]ll, [N]one, [r]ename: ", Confirm, true),
            ("zsh: sure you want to delete all 5 files in /tmp [yn]? ", Confirm, true),
            ("zsh: correct 'gti' to 'git' [nyae]? ", Confirm, true),
            ("Continue? [y / n] ", Confirm, true),
            ("Delete? [Y/n] (default: Y) ", Confirm, true),
            ("? Are you sure? (y/N) ", Confirm, true),
            ("? Continue? (Y/n) \u{203a} ", Confirm, true),
            ("crontab: really delete root's crontab? (y/n) ", Confirm, true),
            ("Continue? (y/n) \u{2502}", Confirm, true),
            ("\u{7d9a}\u{884c}\u{3057}\u{307e}\u{3059}\u{304b} [Y/n]\u{ff1f}", Confirm, true),
            // any key
            ("Press any key to continue . . . ", AnyKey, true),
            ("Press [ENTER] to continue or Ctrl-c to cancel adding it.", AnyKey, true),
            ("Waiting for 9 seconds, press a key to continue ...", AnyKey, true),
            ("Press Enter to continue", AnyKey, true),
            ("Press RETURN/ENTER to continue or any other key to abort:", AnyKey, true),
            // logins
            ("Username for 'https://github.com': ", Question, true),
            ("login as: ", Question, true),
            ("Username: ", Question, true),
            // survey / inquirer
            ("? What account do you want to log into?  [Use arrows to move, type to filter]", Menu, true),
            ("? Select a framework: (Use arrow keys)", Menu, true),
            ("? Project name: \u{203a} vite-project", Question, true),
            ("? Paste your authentication token: ", Question, true),
            // free-text questions (quiet tier)
            ("rm: remove regular file 'a.txt'? ", Question, false),
            ("cp: overwrite 'b'? ", Question, false),
            ("What is your name? ", Question, false),
            ("Continue? ", Question, false),
            ("  Enter a value: ", Question, false),
            ("Country Name (2 letter code) [AU]:", Question, false),
            ("AWS Access Key ID [None]: ", Question, false),
            ("Full Name []: ", Question, false),
            ("Enter file in which to save the key (/root/.ssh/id_ed25519): ", Question, false),
            ("package name: (my-app) ", Question, false),
            ("Enter name: ", Question, false),
            ("Path[0]: ", Question, false),
            ("Please enter your numeric choice:  ", Question, false),
            ("#? ", Question, false),
        ];
        for (row, want, immediate) in table {
            let got = classify_row(row.trim_end(), row.len() - row.trim_end().len())
                .unwrap_or_else(|| panic!("must detect {row:?}"));
            assert_eq!(got.kind, *want, "{row:?}");
            assert_eq!(got.immediate, *immediate, "tier of {row:?}");
        }
    }

    /// Rows a busy program prints that are NOT questions: the old table's
    /// negatives, the salvage branch's bracket decorations, status lines
    /// that end in a colon, and the shapes section 01 owns (shell prompts,
    /// REPLs, pagers).
    #[test]
    fn corpus_negative() {
        for row in [
            "PS C:\\> ",
            "root@box:/# ",
            "alice@host:~$ ",
            "Compiling pulse v0.1.4",
            "progress: 100%",
            "Elapsed time: 00:01:",
            "downloading... done",
            "echo hello world",
            "-- INSERT --",
            "",
            "branch (main)",
            "* main (HEAD)",
            "took (1.2s)",
            "result (42)",
            "cwd (~/src)",
            "(fetching)",
            "(master)",
            "(123)",
            "(default)",
            "ls src/*.(rs|toml)",
            "backup (2024) [old]",
            "On branch main (up to date)",
            "(a)",
            "(n)",
            "()",
            "(y/n/whatever)",
            "INFO:     Uvicorn running on http://127.0.0.1:8000 (Press CTRL+C to quit)",
            "  \u{279c}  press h + enter to show help",
            "Connecting to exchange: ",
            "Downloading: ",
            "2024-05-01 12:00:01 INFO loading name:",
            "[12:00:01] Select stage:",
            "Error: invalid password:",
            "Password changed:",
            "my_password_hash:",
            "src/auth.rs:42: // check password:",
            "src/main.rs:7: what is this?",
            ">>> ",
            "> ",
            ":",
            "(END)",
            "lines 1-23/45 51%",
            "--More--(42%)",
            "mysql> ",
            "Last login: Mon Dec  7 10:00:00 2026 from 10.0.0.2",
            "password reset link sent to alice@example.com",
            "Spinning:",
            "Building wheel for numpy (pyproject.toml): started",
        ] {
            assert_eq!(kind(row.trim_end()), None, "must hold for {row:?}");
        }
        // A cursor parked far from the text (full-screen paint) never reads
        // as a question, whatever the row says.
        assert_eq!(classify_row("Do you want to continue? [Y/n]", 12), None);
    }

    #[test]
    fn choice_defaults_and_answer_style() {
        let p = classify_row("Do you want to continue? [Y/n]", 1).unwrap();
        assert_eq!(
            (p.yes, p.no, p.words, p.default),
            (true, true, false, Some(true))
        );
        let p = classify_row("Is this ok [y/N]:", 1).unwrap();
        assert_eq!(p.default, Some(false));
        let p = classify_row("Proceed ([y]/n)?", 1).unwrap();
        assert_eq!(p.default, Some(true));
        let p = classify_row("*** sshd_config (Y/I/N/O/D/Z) [default=N] ?", 1).unwrap();
        assert_eq!(p.default, Some(false));
        let p = classify_row(
            "[Y] Yes  [A] Yes to All  [N] No  [L] No to All  [S] Suspend  [?] Help (default is \"N\"):",
            1,
        )
        .unwrap();
        assert_eq!(p.default, Some(false));
        let p = classify_row("Ok to proceed? (y)", 1).unwrap();
        assert_eq!((p.yes, p.no), (true, false));
        let p = classify_row("Continue? (yes)", 1).unwrap();
        assert!(p.words);
        let p = classify_row("Fix<y>?", 1).unwrap();
        assert!(p.single_key);
        let p = classify_row("zsh: correct 'gti' to 'git' [nyae]?", 1).unwrap();
        assert!(p.single_key);
        let p = classify_row("Continue [Y,N]?", 0).unwrap();
        assert!(p.single_key, "cmd choice reads one key");
        let p = classify_row("(A)gree/(C)ancel:", 1).unwrap();
        assert_eq!((p.kind, p.yes, p.no), (PromptKind::Confirm, false, false));
        let p = classify_row("(1/1) Stage this hunk [y,n,q,a,d,e,?]?", 1).unwrap();
        assert!(
            !p.answerable,
            "git's singleKey menus get no one-click answers"
        );
    }

    #[test]
    fn quick_answers_per_kind() {
        let send = |row: &str| -> Vec<(&'static str, &'static str, bool)> {
            quick_answers(&classify_row(row, 1).unwrap())
                .into_iter()
                .map(|a| (a.label, a.send, a.primary))
                .collect()
        };
        assert_eq!(
            send("Do you want to continue? [Y/n]"),
            vec![("Yes", "y\r", true), ("No", "n\r", false)]
        );
        assert_eq!(
            send("Are you sure you want to continue? [y/N]"),
            vec![("Yes", "y\r", false), ("No", "n\r", true)],
            "a destructive yes is never the accent"
        );
        assert_eq!(send("Ok to proceed? (y)"), vec![("Yes", "y\r", true)]);
        assert_eq!(
            send("Are you sure you want to continue connecting (yes/no/[fingerprint])?"),
            vec![("Yes", "yes\r", false), ("No", "no\r", false)]
        );
        assert_eq!(send("Fix<y>?"), vec![("Yes", "y", true)]);
        assert_eq!(
            send("Press any key to continue . . ."),
            vec![("Continue", "\r", true)]
        );
        assert!(send("[sudo] password for alice:").is_empty());
        assert!(send("(A)gree/(C)ancel:").is_empty());
        assert!(send("(1/1) Stage this hunk [y,n,q,a,d,e,?]?").is_empty());
    }

    #[test]
    fn quiet_per_kind() {
        let now = Instant::now();
        let at = |text: &str| CursorProbe {
            text: text.into(),
            gap: 1,
            ..Default::default()
        };
        // A secret yields the instant it appears.
        assert!(matches!(
            verdict(&at("[sudo] password for alice:"), Some(now), now),
            Verdict::Yield(Prompt {
                kind: PromptKind::Secret,
                ..
            })
        ));
        // A confirm waits out a few frames (a split output line).
        let confirm = at("Do you want to continue? [Y/n]");
        assert_eq!(
            verdict(&confirm, Some(now), now),
            Verdict::Pending(now + SHAPE_QUIET)
        );
        assert!(matches!(
            verdict(&confirm, Some(now), now + SHAPE_QUIET),
            Verdict::Yield(_)
        ));
        // A free-text question waits for real silence.
        let q = at("  Enter a value:");
        assert_eq!(
            verdict(&q, Some(now), now),
            Verdict::Pending(now + QUESTION_QUIET)
        );
        assert!(matches!(
            verdict(&q, Some(now), now + QUESTION_QUIET),
            Verdict::Yield(Prompt {
                kind: PromptKind::Question,
                ..
            })
        ));
        assert!(matches!(verdict(&q, None, now), Verdict::Yield(_)));
        // Arrow-key menu hint near the cursor.
        let menu = CursorProbe {
            text: "  Vanilla".into(),
            menu_hint: true,
            ..Default::default()
        };
        assert!(matches!(
            verdict(&menu, None, now),
            Verdict::Yield(Prompt {
                kind: PromptKind::Menu,
                ..
            })
        ));
    }

    #[test]
    fn asker_names_the_program() {
        assert_eq!(asker("sudo apt install nginx").as_deref(), Some("apt"));
        assert_eq!(asker("sudo -E npm i").as_deref(), Some("npm"));
        assert_eq!(
            asker("IS_SANDBOX=1 terraform apply").as_deref(),
            Some("terraform")
        );
        assert_eq!(
            asker("C:\\tools\\choco.exe install x").as_deref(),
            Some("choco")
        );
        assert_eq!(asker("/usr/bin/pip3 uninstall x").as_deref(), Some("pip3"));
        assert_eq!(asker("   ").as_deref(), None);
    }

    #[test]
    fn blank_quoted_hides_quoted_colons() {
        assert_eq!(blank_quoted("for 'a:b' x"), "for '   ' x");
        assert!(is_secret("Password for 'https://alice@github.com':"));
        assert!(is_secret(
            "Enter passphrase for key 'C:\\Users\\z\\.ssh\\id_ed25519':"
        ));
        assert!(!is_secret("password reset: done"));
        // Unquoted drive path (ssh-add): a SECRET, not merely a question.
        assert!(is_secret(
            r"Enter passphrase for C:\Users\alice/.ssh/id_ed25519:"
        ));
        assert!(is_secret("Enter password (user:root):"));
    }

    /// r3-04 (Neon #13): `(Y)es/(N)o:` offers both answers, neither pushed.
    #[test]
    fn capital_letter_word_menus_offer_no() {
        let p = classify_row("(Y)es/(N)o: ", 1).expect("a confirm");
        assert!(p.yes && p.no, "{p:?}");
        let labels: Vec<_> = quick_answers(&p).iter().map(|a| (a.label, a.primary)).collect();
        assert_eq!(labels, vec![("Yes", false), ("No", false)]);
    }

    /// r3-04 (Neon #12): a menu hint still on screen above the shell prompt
    /// that came back after the menu is not a menu.
    #[test]
    fn a_stale_menu_hint_over_a_shell_prompt_is_no_menu() {
        let probe = |text: &str| CursorProbe {
            text: text.into(),
            gap: 1,
            menu_hint: true,
        };
        assert_eq!(classify(&probe("root@vps-trader:/root/bot#")), None);
        assert_eq!(classify(&probe("PS C:\\Users\\alice>")), None);
        assert_eq!(
            classify(&probe("    Blue")).map(|p| p.kind),
            Some(PromptKind::Menu),
            "a live menu still classifies"
        );
    }
}
