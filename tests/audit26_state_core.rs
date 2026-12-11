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
