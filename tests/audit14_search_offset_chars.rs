//! Search-offset character shifts (`/pat/e±N`, `/pat/s±N`).
//!
//! Source: vim 9.1 `src/search.c` do_search "add character offset" walks with
//! `incl()`/`decl()` — one CHARACTER at a time, crossing line boundaries.
//! The engine used byte arithmetic, so multi-byte matches were shifted by the
//! wrong amount and a shift across a newline kept the match column instead of
//! walking to the next line. The oracle lines below come from
//! `vim -Nu NONE -N` probes (see the comments on each assertion).

mod common;

use common::Fixture;

// Buffer "x中y\n" — 中 starts at byte 1 (3 bytes) and the `e` anchor sits ON
// it (offset 1). vim 9.1: `/中/e-1` lands on `x` (col 1), `/中/e+1` on the
// char after 中 (`y`, col 5 = byte 4), `/中/e+2` wraps to line 2 col 1.
#[test]
fn multibyte_e_shift_counts_chars_not_bytes() {
    let mut a = Fixture::at("x中y\nabcdef\n", 0, 0);
    a.feed(["/", "中", "/", "e", "-", "1", "<CR>"]);
    assert_eq!(a.cursor(), 0, "/中/e-1 → x");

    let mut b = Fixture::at("x中y\nabcdef\n", 0, 0);
    b.feed(["/", "中", "/", "e", "+", "1", "<CR>"]);
    assert_eq!(b.cursor(), 4, "/中/e+1 → y (one char past the 3-byte 中)");

    let mut c = Fixture::at("x中y\nabcdef\n", 0, 0);
    c.feed(["/", "中", "/", "e", "+", "2", "<CR>"]);
    assert_eq!(
        c.cursor(),
        6,
        "/中/e+2 crosses the newline onto line 2 col 1"
    );
}

// ASCII cross-line shapes (vim 9.1 probes): buffer
// "aaaaaaaaaa\nbbbbbbbbbb\nccc foo\ndddddddddd\neeeeeeeeee\n".
#[test]
fn ascii_e_and_s_shifts_match_vim() {
    let buf = "aaaaaaaaaa\nbbbbbbbbbb\nccc foo\ndddddddddd\neeeeeeeeee\n";

    let mut a = Fixture::at(buf, 0, 0);
    a.feed(["/", "f", "o", "o", "/", "e", "2", "<CR>"]);
    assert_eq!(a.cursor(), 31, "/foo/e2 = last char (28) + 2 chars");

    let mut b = Fixture::at(buf, 0, 0);
    b.feed(["/", "f", "o", "o", "/", "e", "+", "2", "<CR>"]);
    assert_eq!(b.cursor(), 31, "/foo/e+2 agrees with /foo/e2");

    let mut c = Fixture::at(buf, 0, 0);
    c.feed(["/", "f", "o", "o", "/", "b", "2", "<CR>"]);
    assert_eq!(c.cursor(), 28, "/foo/b2 = match start (26) + 2 chars");

    let mut d = Fixture::at(buf, 0, 0);
    d.feed(["/", "f", "o", "o", "/", "s", "-", "2", "<CR>"]);
    assert_eq!(d.cursor(), 24, "/foo/s-2 = match start - 2 chars");
}

// A backward shift that leaves the match's line lands on the PREVIOUS line's
// last character, not its newline (vim `decl`); the following forward shift
// crosses to the next line's first character (vim `incl`).
#[test]
fn e_shift_across_lines_uses_decl_and_incl() {
    let mut a = Fixture::at("aa\nab\n", 1, 0);
    a.feed(["/", "a", "b", "/", "e", "-", "1", "<CR>"]);
    assert_eq!(a.cursor(), 3, "/ab/e-1 → previous line's last char");

    let mut b = Fixture::at("aa\nab\n", 1, 1);
    b.feed(["/", "a", "b", "/", "e", "+", "1", "<CR>"]);
    assert_eq!(b.cursor(), 4, "/ab/e+1 → next line col 1 (offset 4)");

    // no previous line: a shift past the buffer start saturates at 0
    let mut c = Fixture::at("ab\ncd\n", 0, 0);
    c.feed(["/", "a", "b", "/", "s", "-", "2", "<CR>"]);
    assert_eq!(c.cursor(), 0, "/ab/s-2 clamps at the buffer start");
}
