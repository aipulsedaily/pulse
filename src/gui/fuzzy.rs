//! Ctrl-R history-search matcher (Warp-study Tier-2b #1): a tiny,
//! self-contained scorer over single-line command strings, written from
//! scratch for Pulse (idea parity only with "exact → prefix → fuzzy"
//! suggestion ordering; no external code, no dependency).
//!
//! Contract: `fuzzy_match(query, cand)` returns `Some((score, positions))`
//! when every query char appears in `cand` in order (ASCII case-insensitive
//! — command lines are overwhelmingly ASCII; non-ASCII compares exact), else
//! `None`. Higher score = better. Tier bases guarantee the ordering
//! whole-string exact > prefix > contiguous substring > scattered
//! subsequence; within the substring tier a word-boundary occurrence beats a
//! mid-word one, and within the subsequence tier contiguous runs and
//! word-boundary hits outrank scattered matches; the subsequence tier scores
//! (and highlights) the BEST alignment, not the first one. `positions` are CHAR
//! indices into `cand` (the overlay's highlight spans). The empty query
//! matches everything at score 0 (callers keep their own recency order).

/// Tier bases — far above any per-char bonus sum, so tiers never overlap.
const TIER_EXACT: i32 = 3_000_000;
const TIER_PREFIX: i32 = 2_000_000;
const TIER_SUBSTR: i32 = 1_000_000;
/// Substring tier: a match starting at a word boundary beats any mid-word
/// occurrence regardless of position; earlier starts win among equals.
const SUBSTR_WORD_BONUS: i32 = 100_000;
/// Subsequence tier per-char shaping: contiguity beats scatter, word starts
/// beat mid-word hits, and every skipped char costs a little (capped per gap
/// so one long argument can't drown a good tail match).
const ADJ_BONUS: i32 = 16;
const WORD_BONUS: i32 = 8;
const GAP_CAP: i32 = 8;

/// `prev` is the char immediately before the match (None = string start).
/// Besides separators, the chars that open a value inside an argument count:
/// `--format=json`, `a,b`, `(x)`, `"msg"`, `git@host`.
fn word_start(prev: Option<char>) -> bool {
    prev.is_none_or(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '-' | '_' | '.' | '/' | '\\' | ':' | '=' | ',' | '(' | '[' | '{' | '"' | '\'' | '@'
            )
    })
}

/// The query as matched: leading whitespace dropped and every whitespace run
/// folded to one space. A stray leading space or a doubled space is a typo,
/// not intent — it must not turn `cargo  test` into "no matches". A single
/// trailing space is kept (`git ` meaning "git, then an argument").
fn normalize_query(query: &str) -> Vec<char> {
    let mut q = Vec::with_capacity(query.len());
    for ch in query.trim_start().chars() {
        if ch.is_whitespace() {
            if q.last() != Some(&' ') {
                q.push(' ');
            }
        } else {
            q.push(ch.to_ascii_lowercase());
        }
    }
    q
}

pub(crate) fn fuzzy_match(query: &str, cand: &str) -> Option<(i32, Vec<usize>)> {
    let q = normalize_query(query);
    let c: Vec<char> = cand.chars().map(|c| c.to_ascii_lowercase()).collect();
    if q.is_empty() {
        return Some((0, Vec::new()));
    }
    if q == c {
        return Some((TIER_EXACT, (0..c.len()).collect()));
    }
    if c.len() > q.len() && c[..q.len()] == q[..] {
        return Some((TIER_PREFIX, (0..q.len()).collect()));
    }
    // Contiguous substring: scan every occurrence, keep the best-scored one.
    let mut best: Option<(i32, usize)> = None;
    if c.len() > q.len() {
        for start in 1..=c.len() - q.len() {
            if c[start..start + q.len()] == q[..] {
                let bonus = if word_start(Some(c[start - 1])) {
                    SUBSTR_WORD_BONUS
                } else {
                    0
                };
                let score = TIER_SUBSTR + bonus - (start as i32).min(1000);
                if best.is_none_or(|(b, _)| score > b) {
                    best = Some((score, start));
                }
            }
        }
    }
    if let Some((score, start)) = best {
        return Some((score, (start..start + q.len()).collect()));
    }
    // Scattered subsequence. A cheap greedy pass first: it decides WHETHER
    // the query matches at all (most history lines don't), and it is the
    // fallback alignment for oversized candidates.
    let greedy = greedy_positions(&q, &c)?;
    if q.len() * c.len() > DP_CELLS {
        return Some((alignment_score(&c, &greedy), greedy));
    }
    let pos = best_positions(&q, &c);
    Some((alignment_score(&c, &pos), pos))
}

/// Above this many query×candidate cells the subsequence tier keeps the
/// greedy alignment (a pasted multi-KB script must not cost a frame).
const DP_CELLS: usize = 64 * 1024;

/// Per-char score of one alignment: the subsequence tier's single formula,
/// shared by the greedy fallback and the optimal search.
fn char_score(c: &[char], i: usize, last: Option<usize>) -> i32 {
    let mut s = 0;
    if last.is_some_and(|l| l + 1 == i) {
        s += ADJ_BONUS;
    }
    if word_start(i.checked_sub(1).map(|p| c[p])) {
        s += WORD_BONUS;
    }
    let gap = match last {
        Some(l) => (i - l - 1) as i32,
        None => i as i32, // leading offset counts as a gap too
    };
    s - gap.min(GAP_CAP)
}

fn alignment_score(c: &[char], pos: &[usize]) -> i32 {
    let mut last = None;
    pos.iter()
        .map(|&i| {
            let s = char_score(c, i, last);
            last = Some(i);
            s
        })
        .sum()
}

/// Leftmost match of each query char in turn, or None if `q` is not a
/// subsequence of `c`.
fn greedy_positions(q: &[char], c: &[char]) -> Option<Vec<usize>> {
    let mut pos = Vec::with_capacity(q.len());
    let mut qi = 0usize;
    for (i, &ch) in c.iter().enumerate() {
        if qi < q.len() && ch == q[qi] {
            pos.push(i);
            qi += 1;
        }
    }
    (qi == q.len()).then_some(pos)
}

/// The highest-scoring alignment of `q` in `c` (the caller has already
/// proven one exists). Greedy grabs the FIRST occurrence of each char, so
/// `dc` over `docker compose` lit up `do[c]ker` and ranked it as a buried
/// match; the best alignment lands on `[c]ompose`, the word the user meant.
///
/// `best[k][i]` = best score of matching `q[..=k]` with `q[k]` at `c[i]`.
/// The predecessor term is `char_score`'s: +ADJ when adjacent, else
/// −min(gap, GAP_CAP) — so every predecessor further than GAP_CAP+1 back
/// costs the same, and one running maximum covers all of them. That keeps
/// the search O(q·c·GAP_CAP). Ties keep the EARLIEST predecessor, so equal
/// alignments highlight the same chars as before.
fn best_positions(q: &[char], c: &[char]) -> Vec<usize> {
    const NONE: i32 = i32::MIN / 2;
    let (n, m) = (q.len(), c.len());
    let word = |i: usize| {
        if word_start(i.checked_sub(1).map(|p| c[p])) {
            WORD_BONUS
        } else {
            0
        }
    };
    let mut best = vec![vec![NONE; m]; n];
    let mut from = vec![vec![usize::MAX; m]; n];
    for i in 0..m {
        if c[i] == q[0] {
            best[0][i] = word(i) - (i as i32).min(GAP_CAP);
        }
    }
    let far = GAP_CAP as usize + 1; // predecessors at least this far back
    for k in 1..n {
        let (done, rest) = best.split_at_mut(k);
        let (prev, cur) = (&done[k - 1], &mut rest[0]);
        // Running max over prev[..=i-far-1] (the flat −GAP_CAP band).
        let mut far_max = (NONE, usize::MAX);
        for i in 0..m {
            if i > far {
                let j = i - far - 1;
                if prev[j] > far_max.0 {
                    far_max = (prev[j], j);
                }
            }
            if c[i] != q[k] || i == 0 {
                continue;
            }
            let mut pick = (NONE, usize::MAX);
            if far_max.0 > NONE {
                pick = (far_max.0 - GAP_CAP, far_max.1);
            }
            let lo = i.saturating_sub(far);
            for (j, &b) in prev.iter().enumerate().take(i).skip(lo) {
                if b == NONE {
                    continue;
                }
                let step = if j + 1 == i {
                    ADJ_BONUS
                } else {
                    -((i - j - 1) as i32).min(GAP_CAP)
                };
                let s = b + step;
                if s > pick.0 || (s == pick.0 && j < pick.1) {
                    pick = (s, j);
                }
            }
            if pick.0 > NONE {
                cur[i] = pick.0 + word(i);
                from[k][i] = pick.1;
            }
        }
    }
    // Best end, earliest on ties; then walk the predecessors back.
    let mut end = usize::MAX;
    for i in 0..m {
        if best[n - 1][i] > NONE && (end == usize::MAX || best[n - 1][i] > best[n - 1][end]) {
            end = i;
        }
    }
    let mut pos = vec![0usize; n];
    let mut i = end;
    for k in (0..n).rev() {
        pos[k] = i;
        i = from[k][i];
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(q: &str, c: &str) -> i32 {
        fuzzy_match(q, c).expect("expected a match").0
    }

    #[test]
    fn tiers_exact_over_prefix_over_substring_over_subsequence() {
        let exact = score("git", "git");
        let prefix = score("git", "git status");
        let substr = score("git", "my git tool");
        let subseq = score("git", "grep -i toml");
        assert!(exact > prefix, "exact must beat prefix");
        assert!(prefix > substr, "prefix must beat substring");
        assert!(substr > subseq, "substring must beat subsequence");
    }

    #[test]
    fn word_boundary_beats_mid_word() {
        // Substring tier: "com" at a word start vs. buried mid-word.
        assert!(
            score("com", "git commit") > score("com", "incoming"),
            "boundary substring must outrank mid-word substring"
        );
        // Subsequence tier: word-start hits shape the score. "gco" over
        // "git checkout" (g / c at word starts) must beat the same letters
        // buried mid-word in "magic clover" (no boundary hits).
        assert!(
            score("gco", "git checkout") > score("gco", "magic clover"),
            "boundary subsequence must outrank buried subsequence"
        );
    }

    #[test]
    fn contiguity_bonus_within_subsequence() {
        // Both are subsequences of "abc"; the contiguous run scores higher.
        assert!(
            score("abc", "xxabcxx") > score("abc", "a-b-c"),
            "contiguous run must beat scattered chars"
        );
    }

    #[test]
    fn no_match_and_empty_query() {
        assert_eq!(fuzzy_match("xyz", "ls -la"), None);
        assert_eq!(fuzzy_match("gitx", "git"), None, "extra chars never match");
        assert_eq!(fuzzy_match("", "anything"), Some((0, Vec::new())));
        assert_eq!(fuzzy_match("a", ""), None, "empty candidate can't match");
    }

    #[test]
    fn case_insensitive_with_correct_positions() {
        let (s, pos) = fuzzy_match("GIT", "Git Status").expect("match");
        assert_eq!(s, TIER_PREFIX);
        assert_eq!(pos, vec![0, 1, 2]);
        // Substring positions land on the real occurrence.
        let (_, pos) = fuzzy_match("stat", "Git Status").expect("match");
        assert_eq!(pos, vec![4, 5, 6, 7]);
        // Subsequence positions are the matched char indices in order.
        let (_, pos) = fuzzy_match("gc", "git checkout").expect("match");
        assert_eq!(pos, vec![0, 4]);
    }

    #[test]
    fn subsequence_highlights_the_word_the_user_meant() {
        // Greedy took the first `c` (do[c]ker); the best alignment is the
        // word start in `compose`.
        let (_, pos) = fuzzy_match("dc", "docker compose up").expect("match");
        assert_eq!(pos, vec![0, 7]);
        // `rt`: [r]un --[t]arget, not ca[r]go run --[t]arget.
        let (_, pos) = fuzzy_match("rt", "cargo run --target x").expect("match");
        assert_eq!(pos, vec![6, 12]);
        // A contiguous run still beats two word starts: `gst` keeps the
        // adjacent `st` of `status`.
        let (_, pos) = fuzzy_match("gst", "git status").expect("match");
        assert_eq!(pos, vec![0, 4, 5]);
        // Ranking follows: the boundary alignment now outscores the same
        // letters buried mid-word.
        assert!(score("dc", "docker compose") > score("dc", "ladle mice"));
    }

    #[test]
    fn best_alignment_never_scores_below_greedy_and_is_valid() {
        let cases = [
            ("gco", "git checkout origin"),
            ("dc", "docker compose up -d"),
            ("abc", "a-b-c abc"),
            ("ab", "xaxxxxxxxxxxxxxxxbab"),
            ("pt", "cargo test -p pulse --test probe"),
            ("aaa", "a a a aaa"),
            ("cl", "cargo clippy --all-targets"),
        ];
        for (q, cand) in cases {
            let qc: Vec<char> = q.chars().collect();
            let cc: Vec<char> = cand.chars().collect();
            let greedy = greedy_positions(&qc, &cc).expect("subsequence");
            let (s, pos) = fuzzy_match(q, cand).expect("match");
            if s < TIER_SUBSTR / 2 {
                assert!(
                    s >= alignment_score(&cc, &greedy),
                    "{q} in {cand}: best {s} < greedy"
                );
                assert_eq!(s, alignment_score(&cc, &pos), "score is the shown alignment's");
            }
            assert!(pos.windows(2).all(|w| w[0] < w[1]), "{q} in {cand}: increasing");
            for (k, &i) in pos.iter().enumerate() {
                assert_eq!(cc[i], qc[k], "{q} in {cand}: position {k} hits its char");
            }
        }
    }

    #[test]
    fn stray_whitespace_in_the_query_is_forgiven() {
        // Leading space and doubled space are typos, not intent.
        assert_eq!(score(" git", "git status"), TIER_PREFIX);
        assert_eq!(score("cargo  test", "cargo test"), TIER_EXACT);
        let (_, pos) = fuzzy_match("\tcargo \t test", "cargo test -p x").expect("match");
        assert_eq!(pos, (0..10).collect::<Vec<_>>());
        // An all-whitespace query is the empty query (everything, score 0).
        assert_eq!(fuzzy_match("   ", "ls"), Some((0, Vec::new())));
        // One trailing space is kept: `git ` is "git, then an argument".
        assert!(fuzzy_match("git ", "gitk").is_none());
        assert_eq!(score("git ", "git log"), TIER_PREFIX);
    }

    #[test]
    fn values_inside_arguments_start_words() {
        // `json` after `=` is a word start, not a buried mid-word hit.
        assert!(
            score("json", "rg --format=json x") > score("json", "rg --formatjson x"),
            "= opens a value"
        );
        let (_, pos) = fuzzy_match("gh", "git clone git@host:repo").expect("match");
        assert_eq!(pos, vec![0, 14], "@ starts the host");
    }

    #[test]
    fn oversized_candidates_fall_back_to_greedy() {
        // Past DP_CELLS the greedy alignment is kept (bounded per-frame
        // cost); it still matches and still highlights valid chars.
        let long = format!("x{}y", "-".repeat(DP_CELLS));
        let (_, pos) = fuzzy_match("xy", &long).expect("match");
        assert_eq!(pos, vec![0, DP_CELLS + 1]);
    }

    #[test]
    fn exact_positions_cover_the_whole_candidate() {
        let (s, pos) = fuzzy_match("cargo test", "Cargo Test").expect("match");
        assert_eq!(s, TIER_EXACT);
        assert_eq!(pos.len(), "cargo test".chars().count());
    }
}
