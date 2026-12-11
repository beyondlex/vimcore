//! audit26: state-machine edge cases outside the motion/Ex/operator suites.

mod common;

use common::{ex, Fixture};

/// `_` is a Vim KEYWORD character: the word `_foo` is not the abbreviation
/// `foo`, and `a_foo` is the single keyword `a_foo`.
///
/// Oracle: vim 9.1, `:iabbrev foo BAR` + `i_foo <Esc>` / `ia_foo <Esc>` leave
/// the text untouched (`vim_iswordc` includes `_`).
#[test]
fn iabbrev_does_not_match_inside_an_underscore_word() {
    for typed in ["_foo ", "a_foo "] {
        let mut f = Fixture::new("x\n");
        ex(&mut f, "iabbrev foo BAR");
        f.feed(["i"]);
        f.type_text(typed);
        f.feed(["<Esc>"]);
        assert_eq!(
            f.text(),
            format!("{typed}x\n"),
            "`{typed}` is one keyword; foo must not expand"
        );
    }
}

/// An expansion leaves the RHS's trailing keyword text before the cursor
/// (`foo` -> `BAR`); the NEXT chunk must not re-expand that existing suffix
/// when it carries no new LHS.
///
/// Oracle: vim 9.1 `ifoo<Esc>0ifoo,bar <Esc>` on `x` gives `BAR,bar BARx`
/// (each `foo` closes once; the `bar` in the remainder never expands).
#[test]
fn iabbrev_does_not_re_expand_after_escape() {
    let mut f = Fixture::new("x\n");
    ex(&mut f, "iabbrev foo BAR");
    f.feed(["i"]);
    f.type_text("foo");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "BARx\n", "Esc closes the first word");
    f.feed(["0", "i"]);
    f.type_text("foo,bar ");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "BAR,bar BARx\n", "only the typed foo closes");
}

/// Abbreviation termination matrix measured on vim 9.1 (`feedkeys`, with
/// `:iabbrev foo BAR` and `:iabbrev bar BAZ`, buffer `x`):
/// `foo` -> `BARx`, `foo ` -> `BAR x`, `_foo ` -> `_foo x`,
/// `(foo) ` -> `(BAR) x`, `foo<BS> ` -> `fo x`, `afoo ` -> `afoo x`,
/// `foo1 ` -> `foo1 x`, `-foo ` -> `-BAR x`, `foo.. ` -> `BAR.. x`,
/// `foo,bar ` -> `BAR,BAZ x`.
#[test]
fn iabbrev_termination_matrix_matches_vim() {
    // "text:..." goes through the IME chunk channel, everything else is a
    // key keystroke (printables never reach the engine as keys).
    let cases: &[(&[&str], &str)] = &[
        (&["i", "text:foo", "<Esc>"], "BARx\n"),
        (&["i", "text:foo ", "<Esc>"], "BAR x\n"),
        (&["i", "text:_foo ", "<Esc>"], "_foo x\n"),
        (&["i", "text:(foo) ", "<Esc>"], "(BAR) x\n"),
        (&["i", "text:foo", "<BS>", "text: ", "<Esc>"], "fo x\n"),
        (&["i", "text:afoo ", "<Esc>"], "afoo x\n"),
        (&["i", "text:foo1 ", "<Esc>"], "foo1 x\n"),
        (&["i", "text:-foo ", "<Esc>"], "-BAR x\n"),
        (&["i", "text:foo.. ", "<Esc>"], "BAR.. x\n"),
        (&["i", "text:foo,bar ", "<Esc>"], "BAR,BAZ x\n"),
    ];
    for (keys, want) in cases {
        let mut f = Fixture::new("x\n");
        ex(&mut f, "iabbrev foo BAR");
        ex(&mut f, "iabbrev bar BAZ");
        for key in *keys {
            match key.strip_prefix("text:") {
                Some(text) => f.type_text(text),
                None => {
                    f.feed([*key]);
                }
            }
        }
        assert_eq!(f.text(), *want, "keys = {keys:?}");
    }
}

/// Every word a chunk closes runs the abbreviation lookup, exactly like the
/// same keys typed one at a time.
///
/// Oracle: vim 9.1 `feedkeys("ifoo bar \x1b")` on `x` gives `BAR BAZ x`, and
/// `ifoo<Esc>0ifoo,bar <Esc>` gives `BAR,BAZ BARx`.
#[test]
fn iabbrev_chunk_runs_each_closed_word() {
    let mut f = Fixture::new("x\n");
    ex(&mut f, "iabbrev foo BAR");
    ex(&mut f, "iabbrev bar BAZ");
    f.feed(["i"]);
    f.type_text("foo,bar ");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "BAR,BAZ x\n");

    let mut f = Fixture::new("x\n");
    ex(&mut f, "iabbrev foo BAR");
    ex(&mut f, "iabbrev bar BAZ");
    f.feed(["i"]);
    f.type_text("foo");
    f.feed(["<Esc>"]);
    f.feed(["0", "i"]);
    f.type_text("foo,bar ");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "BAR,BAZ BARx\n");
}
