//! Ex search ADDRESS edge cases (`:/pat` / `:?pat` as a range prefix).
//!
//! Source: vim 9.1 `src/ex_docmd.c` `get_address()`. The delimiter scan
//! skips an escaped byte, so `:/a\/b` has NO terminator and the whole rest of
//! the line is the pattern. Every expectation below was re-probed against
//! `/usr/bin/vim` (9.1).

mod common;

use common::Fixture;

fn ex(f: &mut Fixture, line: &str) {
    let mut keys = vec![":".to_owned()];
    keys.extend(line.chars().map(|c| c.to_string()));
    keys.push("<CR>".to_owned());
    f.feed(keys);
}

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
