//! `g_` skips only VIM_ISWHITE blanks (space and tab), not Unicode
//! whitespace.
//!
//! Source: vim 9.1 `src/normal.c` `nv_g_underscore_cmd()` — the backward scan
//! tests `VIM_ISWHITE(ptr[col])`, i.e. `' '`/`'\t'`. A U+3000 ideographic
//! space or a NBSP is an ordinary character, so `g_` parks ON it. The engine
//! used `char::is_whitespace`, which skipped them and landed on the previous
//! letter. Oracle: `a　` (U+3000) + `g_` → col 2.

mod common;

use common::{edit, Fixture};

#[test]
fn unicode_blank_is_a_landing_spot() {
    let f = edit("a\u{3000}\n", 0, 0, &["$", "g", "_"]);
    assert_eq!(f.cursor(), "a".len(), "g_ parks on U+3000, not on `a`");

    let f = edit("a\u{a0}\n", 0, 0, &["$", "g", "_"]);
    assert_eq!(f.cursor(), "a".len(), "g_ parks on NBSP");
}

#[test]
fn ascii_blanks_are_still_skipped() {
    let f = edit("ab  \n", 0, 0, &["$", "g", "_"]);
    assert_eq!(f.cursor(), 1, "trailing spaces: g_ lands on `b`");
}

#[test]
fn whitespace_only_line_parks_on_first_blank() {
    // vim: g_ on a line of only spaces stops at column 1 (the loop ends at
    // col 0), and the cursor never rests on the newline.
    let mut f = Fixture::at("a\n   \n", 1, 0);
    f.feed(["g", "_"]);
    assert_eq!(f.line(), 1);
}
