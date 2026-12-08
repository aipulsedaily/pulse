//! r3-09: window chrome and connection honesty.

use super::*;

/// The one "disconnected" truth: down whenever the client is not connected
/// — including while a skew refusal is said INSTEAD of the generic banner
/// (the link is down just the same, so the composer must be disarmed and
/// the dots must say so) — except while the very first connect is under way.
#[test]
fn disconnected_is_the_link_not_the_banner() {
    assert!(!link_disconnected(true, false), "connected");
    assert!(link_disconnected(false, false), "lost");
    assert!(!link_disconnected(false, true), "the first connect, under way");
    // The banner hides for a refusal; the link stays down.
    assert!(disconnected_banner_hidden(false, true, false));
    assert!(link_disconnected(false, false), "a refusal is still a link down");
}

/// The banners speak the user's language: no "daemon", no "journal".
#[test]
fn banners_use_no_jargon() {
    let (down, danger) = disconnected_line(None, 0);
    assert!(danger);
    for line in [down.as_str(), DOWN_LINE, BACK_LINE] {
        let l = line.to_lowercase();
        assert!(!l.contains("daemon") && !l.contains("journal"), "{line}");
    }
    assert!(DOWN_LINE.contains("reconnecting"), "{DOWN_LINE}");
    // No "terminals restored" claim when there were none (Neon 09 #20).
    assert_eq!(back_line(false), BACK_LINE);
    assert!(!back_line(true).contains("terminals"), "{}", back_line(true));
    assert!(!back_line(true).to_lowercase().contains("daemon"));
}

/// The narrow window keeps its cwd (round-2 narrow-main: a bare name over
/// ~330px of empty bar), and an open search no longer hides it: beside the
/// search field only the hard drag floor is reserved (bar width 0 = no 40%
/// goal on top of the 330px field).
#[test]
fn the_titlebar_cwd_ellipsizes_before_it_hides() {
    // 900px window: span ~330 from the name to the right cluster.
    let (name, cwd) = bar_text_budget(900.0, 330.0, 30.0, 170.0);
    assert!(name == 30.0 && cwd == 170.0, "({name}, {cwd})");
    // A long cwd in the same span ellipsizes instead of hiding.
    let (_, cwd) = bar_text_budget(900.0, 330.0, 30.0, 400.0);
    assert!((MIN_CWD_PX..400.0).contains(&cwd), "{cwd}");
    // Search open (bar width 0): only the drag floor is reserved, so the
    // cwd stays whole where the 40% goal would have squeezed it.
    let (name, cwd) = bar_text_budget(0.0, 700.0, 70.0, 170.0);
    assert!(name == 70.0 && cwd == 170.0, "search open keeps the cwd: ({name}, {cwd})");
    let (_, squeezed) = bar_text_budget(1280.0, 700.0, 70.0, 170.0);
    assert!(squeezed < 170.0, "premise: the 40% goal squeezes it ({squeezed})");
}

/// S5: a titlebar tool is invisible at rest, revealed by the bar's hover,
/// and always shown while its surface is open.
#[test]
fn titlebar_tools_hide_at_rest_and_show_when_open() {
    assert_eq!(tool_opacity(0.0, false), 0.0, "at rest: hidden");
    assert_eq!(tool_opacity(1.0, false), 1.0, "bar hovered: shown");
    assert_eq!(tool_opacity(0.5, false), 0.5, "fading at the chrome rate");
    assert_eq!(tool_opacity(0.0, true), 1.0, "its surface open: shown");
}

/// One toggle, one place: expanded it collapses; railed (peeking or not)
/// it expands — the same titlebar slot in every layout.
#[test]
fn the_sidebar_toggle_role_follows_the_layout() {
    assert_eq!(sidebar_toggle_role(false), ("Collapse sidebar", true));
    assert_eq!(sidebar_toggle_role(true), ("Expand sidebar", false));
}
