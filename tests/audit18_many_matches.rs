//! Navigation over more matches than the render-side highlight cap.
//!
//! `all_matches` used to `take(10_000)`, which capped the list `n`/`N`/`gn`
//! index into: on a buffer with more matches the search wrapped early and
//! ignored everything past the cap. Highlighting stays capped
//! (`MAX_PUBLISHED_HIGHLIGHTS`), navigation does not.

mod common;

use common::{BufferView, Fixture};
use vimcore::search;

#[test]
fn search_walks_past_the_highlight_cap() {
    // 10_001 lines, each one match
    let mut text = String::new();
    for _ in 0..(search::MAX_PUBLISHED_HIGHLIGHTS + 1) {
        text.push_str("x\n");
    }
    let mut f = Fixture::new(&text);
    // /x from line 0 accepts the next match (line 1), not the current one
    f.feed(["/", "x", "<CR>"]);
    assert_eq!(f.line(), 1);
    // the remaining `n` presses walk to the last line without wrapping
    for i in 2..=search::MAX_PUBLISHED_HIGHLIGHTS {
        f.feed(["n"]);
        assert_eq!(f.line(), i, "n stepped to line {}", i);
    }
    assert!(
        f.host
            .statuses
            .iter()
            .all(|m| !m.contains("continuing at TOP")),
        "no early wrap: statuses = {:?}",
        &f.host.statuses[f.host.statuses.len().saturating_sub(3)..]
    );
}

#[test]
fn published_highlights_are_capped_but_keep_the_current_match() {
    let matches: Vec<_> = (0..(search::MAX_PUBLISHED_HIGHLIGHTS + 50))
        .map(|i| i..i + 1)
        .collect();
    let shown = search::published_highlights(&matches, None);
    assert_eq!(shown.len(), search::MAX_PUBLISHED_HIGHLIGHTS);

    // a current match past the cap is swapped in so the host can mark it
    let far = (search::MAX_PUBLISHED_HIGHLIGHTS + 10)..(search::MAX_PUBLISHED_HIGHLIGHTS + 11);
    let shown = search::published_highlights(&matches, Some(&far));
    assert_eq!(shown.len(), search::MAX_PUBLISHED_HIGHLIGHTS);
    assert!(
        shown.contains(&far),
        "the cursor's own match is still published"
    );
}

#[test]
fn all_matches_is_not_truncated() {
    let buf = BufferView::from_text(&"a\n".repeat(search::MAX_PUBLISHED_HIGHLIGHTS + 25));
    let vim = vimcore::state::VimState::new();
    assert_eq!(
        search::all_matches(&vim, &buf, "a").len(),
        search::MAX_PUBLISHED_HIGHLIGHTS + 25
    );
}
