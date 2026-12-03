//! `*`/`#` on a word with a combining mark.
//!
//! Source: vim 9.1 treats a base char plus its combining marks as one word
//! (`utf_class` inherits the base class), so `*` on `"e\u{301}x"` searches the
//! WHOLE `e`+U+0301+`x` word. The engine's `word_bounds_at` classified the
//! mark as punctuation and stopped the run there, searching `\be\b` (or `x`
//! when the cursor sat on the mark) — E486 against a buffer that does contain
//! the word. Oracle: `*` from either `e` or the mark jumps to the next line.

mod common;

use common::Fixture;

const TEXT: &str = "e\u{301}x foo\ne\u{301}x bar\n";

#[test]
fn star_from_the_base_char_finds_the_word() {
    let mut f = Fixture::new(TEXT);
    f.feed(["*"]);
    assert_eq!(f.line(), 1, "star jumps to the second occurrence");
    assert_eq!(f.cursor(), 9, "…on its first char");
    assert!(
        f.host.statuses.iter().all(|m| !m.contains("E486")),
        "the pattern must be found; statuses = {:?}",
        f.host.statuses
    );
}

#[test]
fn star_from_the_mark_finds_the_word() {
    let mut f = Fixture::new(TEXT);
    f.feed(["l"]); // onto U+0301
    f.feed(["*"]);
    assert_eq!(f.line(), 1, "star on the mark also jumps");
    assert_eq!(f.cursor(), 9);
    assert!(
        f.host.statuses.iter().all(|m| !m.contains("E486")),
        "statuses = {:?}",
        f.host.statuses
    );
}
