//! Final-B: the one way a command line, and how long ago it ran, reaches
//! the screen.
//!
//! A command line sits on chrome that stays up for hours (the sidebar's
//! second line, a dashboard card, a tooltip), so a secret typed into it
//! (`API_SECRET=abc ./bot`) used to stay readable all that time. Every
//! surface that SHOWS a command runs it through [`display_cmd`]; a line
//! with nothing secret in it comes back as it is, borrowed.

use std::borrow::Cow;

/// The command line as it may be shown: unchanged unless
/// `remote_hist::looks_secret` flags it, then with the secret values masked
/// (`API_SECRET=••• ./bot`, `deploy --password •••`, `curl •••`).
pub(crate) fn display_cmd(cmd: &str) -> Cow<'_, str> {
    if crate::daemon::looks_secret(cmd) {
        Cow::Owned(crate::daemon::mask_secrets(cmd))
    } else {
        Cow::Borrowed(cmd)
    }
}

/// The one compact duration on the status surfaces (sidebar, dashboard
/// card, rail): `42s`, `12m`, `2h 5m`, `3d`. Relative ages in the lists
/// (History, Blocks, launcher) say `2m ago` through `launcher::age_words`.
pub(crate) fn span(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => {
            let m = (secs % 3600) / 60;
            if m == 0 {
                format!("{}h", secs / 3600)
            } else {
                format!("{}h {m}m", secs / 3600)
            }
        }
        _ => format!("{}d", secs / 86_400),
    }
}

/// The one failure mark: `✕ 101`.
pub(crate) fn exit_mark(code: i64) -> String {
    format!("\u{2715} {code}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_line_is_borrowed_unchanged() {
        for c in ["cargo build --release", "IS_SANDBOX=1 claude", "export PATH=$PATH:/opt/bin"] {
            assert!(matches!(display_cmd(c), Cow::Borrowed(s) if s == c), "{c}");
        }
    }

    #[test]
    fn a_secret_line_is_masked_keeping_the_names() {
        assert_eq!(display_cmd("API_SECRET=abc123 ./bot"), "API_SECRET=\u{2022}\u{2022}\u{2022} ./bot");
        assert_eq!(
            display_cmd("deploy.ps1 -Token hunter2 -Env prod"),
            "deploy.ps1 -Token \u{2022}\u{2022}\u{2022} -Env prod"
        );
        let jwt = "curl -H 'Authorization: Bearer abcdef123' https://api.x";
        let m = display_cmd(jwt);
        assert!(!m.contains("abcdef123"), "{m}");
    }

    #[test]
    fn one_span_and_one_exit_mark() {
        assert_eq!(span(42), "42s");
        assert_eq!(span(125), "2m");
        assert_eq!(span(3600), "1h");
        assert_eq!(span(3600 + 5 * 60 + 9), "1h 5m");
        assert_eq!(span(3 * 86_400 + 7), "3d");
        assert_eq!(exit_mark(101), "\u{2715} 101");
    }
}
