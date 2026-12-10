//! Ex search ADDRESS edge cases (`:/pat` / `:?pat` as a range prefix).
//!
//! Source: vim 9.1 `src/ex_docmd.c` `get_address()`. The delimiter scan
//! skips an escaped byte, so `:/a\/b` has NO terminator and the whole rest of
//! the line is the pattern. Every expectation below was re-probed against
//! `/usr/bin/vim` (9.1).

mod common;

use common::{ex, Fixture};

/// An unterminated search address still becomes the ACTIVE search: `@/` is
/// written and `n` continues it. vim 9.1: `:/b` on `b1/xx/b2` parks on the
/// second `b` (line 3) and `:put /` inserts a literal `b`; a following `n`
/// wraps past the buffer end to the first `b` (line 1).
#[test]
fn unterminated_search_address_arms_the_search() {
    let mut f = Fixture::new("b1\nxx\nb2\n");
    ex(&mut f, "/b");
    ex(&mut f, "put /");
    assert_eq!(
        f.text(),
        "b1\nxx\nb2\nb\n",
        "the unterminated address must mirror into @/ (vim: :put / pastes 'b')"
    );

    let mut g = Fixture::new("b1\nxx\nb2\n");
    ex(&mut g, "/b");
    assert_eq!(g.line(), 2, "vim 9.1: :/b lands on the second b");
    g.feed(["n"]);
    assert_eq!(g.line(), 0, "vim 9.1: n wraps to the first b");
}

/// An ESCAPED delimiter does not close the address, so the pattern is the
/// literal path. The naive `contains('/')` read `a\/b` as a closed `a\` plus a
/// bogus `b`, leaving the cursor put and reporting E492/E16.
#[test]
fn escaped_delimiter_in_unterminated_address_is_part_of_the_pattern() {
    let mut f = Fixture::new("x\na/b\ny\n");
    ex(&mut f, "/a\\/b");
    assert!(
        f.host.statuses.is_empty(),
        "vim 9.1: :/a\\/b is a plain search for a/b; engine says {:?}",
        f.host.statuses
    );
    ex(&mut f, "put /");
    assert!(
        f.text().contains("a\\/b"),
        "the pattern (escaped spelling) reaches @/: {:?}",
        f.text()
    );
}

/// A CLOSED search address used as a range bound still arms the search
/// (vim runs every range search through `searchit`): after `:1,/bar/d`, `@/`
/// is `bar` and `n` continues it.
#[test]
fn closed_search_range_bounds_arm_the_search() {
    let mut f = Fixture::new("xx\nbar\nbaz\n");
    ex(&mut f, "1,/bar/d");
    assert_eq!(f.text(), "baz\n");
    ex(&mut f, "put /");
    assert_eq!(
        f.text(),
        "baz\nbar\n",
        "vim 9.1: :1,/bar/d leaves @/ = bar (the range ran the search)"
    );
}

/// The range search becomes the ACTIVE search even when only an address is
/// typed, so the match cache must be re-keyed: `n` continues the NEW
/// pattern. vim 9.1 (`-s` typeahead): `/bar<CR>` lands on line 3,
/// `:1,/foo/` parks on the last line, and the following `n`s step to foo on
/// lines 2 and 4 — never back onto bar's stale match set.
#[test]
fn range_search_rekeys_the_match_cache_for_n() {
    let mut f = Fixture::new("bar\nfoo\nbar\nfoo\n");
    ex(&mut f, "set noignorecase");
    f.feed(["/", "b", "a", "r", "<CR>"]);
    assert_eq!(f.line(), 2, "/bar lands on the bar below the cursor");
    ex(&mut f, "1,/foo/");
    assert_eq!(f.line(), 3, ":1,/foo/ parks on the last matching line");
    f.feed(["n"]);
    assert_eq!(f.line(), 1, "n skips the containing foo and walks forward");
    f.feed(["n"]);
    assert_eq!(f.line(), 3, "and wraps to the next foo");
}

/// A search address after a COMMA starts from the cursor, while after a
/// SEMICOLON it starts from the previous address (vim's `get_address` keeps
/// the running line local to one address; only `;` moves the cursor).
/// 9.1 oracle on `bar/foo/bar/foo` with the cursor on line 3:
/// `:1,/foo/` parks on line 4, `:1;/foo/` on line 2.
#[test]
fn comma_search_starts_at_cursor_semicolon_at_previous_address() {
    let mut f = Fixture::new("bar\nfoo\nbar\nfoo\n");
    ex(&mut f, "set noignorecase");
    f.feed(["3", "G"]);
    ex(&mut f, "1,/foo/");
    assert_eq!(f.line(), 3, "comma search starts from the cursor line");

    let mut f = Fixture::new("bar\nfoo\nbar\nfoo\n");
    ex(&mut f, "set noignorecase");
    f.feed(["3", "G"]);
    ex(&mut f, "1;/foo/");
    assert_eq!(f.line(), 1, "semicolon search starts after line 1");
}
