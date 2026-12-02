//! `l` / `<Space>` / `<Right>` under an operator and in visual mode — the F7 +
//! F11 pins (2026-12 review pass #4).
//!
//! The rule is vim's `nv_right` (src/normal.c): `inclusive` starts FALSE, and
//! when a count step cannot advance, an armed operator sets `inclusive = TRUE`
//! unless the line is empty. Visual mode instead takes `past_line` (vim's
//! `VIsual_active && *p_sel != 'o'`) and may PARK the cursor on the line's
//! terminator, which is what makes the newline part of the selection.
//!
//! Source: vim src/normal.c `nv_right`; every expectation below is from the
//! oracle matrix run through `-c normal!` with the register dumped via
//! `string(getreg('"'))`.
mod common;

use common::Fixture;
use vimcore::buffer::VimBuffer;
use vimcore::registers::RegisterKind;

fn unnamed(f: &Fixture) -> Option<(String, RegisterKind)> {
    f.vim
        .registers
        .lock()
        .unwrap()
        .get('"')
        .cloned()
        .map(|r| (r.text.clone(), r.kind))
}

fn lines(f: &Fixture) -> usize {
    f.buf.line_count()
}

/// An operator run that OVERRUNS the line deletes through the last character;
/// a count with room left (`d5l` on a 6-char row) stays exclusive. The pair is
/// what proves the rule is about the overrun, not about `l` being inclusive.
#[test]
fn operator_overrun_reaches_the_line_end() {
    for (count, want_buf, want_reg) in [
        (1usize, "bcdef\nghi\n", "a"),
        (5, "f\nghi\n", "abcde"),
        (6, "\nghi\n", "abcdef"),
        (7, "\nghi\n", "abcdef"),
        (9, "\nghi\n", "abcdef"),
    ] {
        let mut f = Fixture::at("abcdef\nghi\n", 0, 0);
        let count = count.to_string();
        f.feed(["d", count.as_str(), "l"]);
        assert_eq!(f.text(), want_buf, "d{count}l buffer");
        assert_eq!(
            unnamed(&f),
            Some((want_reg.to_owned(), RegisterKind::Charwise)),
            "d{count}l register stays charwise, never linewise"
        );
        assert_eq!(f.cursor(), 0, "cursor parks at the deletion point");
    }
}

/// Not last-line-specific: with no row below, `d6l` still takes the whole row
/// and leaves the break (one empty row survives, not zero — a charwise delete
/// never removes a newline).
#[test]
fn operator_overrun_on_the_last_line_leaves_the_break() {
    let mut f = Fixture::at("abcdef\n", 0, 0);
    f.feed(["d", "6", "l"]);
    assert_eq!(f.text(), "\n", "d6l on the only row empties it");
    assert_eq!(lines(&f), 1, "one empty row survives");
    assert_eq!(
        unnamed(&f),
        Some(("abcdef".to_owned(), RegisterKind::Charwise)),
        "reg 'abcdef'"
    );
}

/// vim's `!LINEEMPTY(...)` guard: on an EMPTY line nothing becomes inclusive,
/// the operator cancels — `dl`/`d2l` on `"\nabc\n"` delete nothing and leave the
/// register alone.
#[test]
fn empty_line_never_arms_the_inclusive_stop() {
    let mut f = Fixture::at("\nabc\n", 0, 0);
    f.feed(["d", "l"]);
    assert_eq!(f.text(), "\nabc\n", "dl on an empty row deletes nothing");
    assert_eq!(unnamed(&f), None, "no register is written");

    let mut f = Fixture::at("\nabc\n", 0, 0);
    f.feed(["d", "2", "l"]);
    assert_eq!(f.text(), "\nabc\n", "d2l ditto");
    assert_eq!(unnamed(&f), None, "no register is written");
}

/// Mid-line start: the overrun includes the last character and the cursor lands
/// one character back (vim 1:2 after `d4l` from col 3).
#[test]
fn operator_overrun_mid_line_parks_one_char_back() {
    let mut f = Fixture::at("abcdef\nghi\n", 0, 2);
    f.feed(["d", "4", "l"]);
    assert_eq!(f.text(), "ab\nghi\n", "d4l from col 3 eats 'cdef'");
    assert_eq!(f.cursor(), 1, "cursor on 'b' (vim 1:2)");
    assert_eq!(
        unnamed(&f),
        Some(("cdef".to_owned(), RegisterKind::Charwise)),
        "reg 'cdef'"
    );

    // count 5 from the same start overruns too, so it deletes the SAME span —
    // the clamp, not the count, decides the end
    let mut f = Fixture::at("abcdef\nghi\n", 0, 2);
    f.feed(["d", "5", "l"]);
    assert_eq!(f.text(), "ab\nghi\n", "d5l from col 3 == d4l");
}

/// A grapheme is one character: a tab counts as one step and so does each
/// precomposed accented letter (a byte-oriented step would overrun).
#[test]
fn overrun_counts_graphemes_not_bytes() {
    let mut f = Fixture::at("a\tb\n", 0, 0);
    f.feed(["d", "3", "l"]);
    assert_eq!(f.text(), "\n", "d3l on 'a\\tb' empties the row");
    assert_eq!(
        unnamed(&f),
        Some(("a\tb".to_owned(), RegisterKind::Charwise)),
        "the register keeps the raw tab"
    );

    let mut f = Fixture::at("äöü\n", 0, 0);
    f.feed(["d", "2", "l"]);
    assert_eq!(f.text(), "ü\n", "d2l takes two chars, not two bytes");

    let mut f = Fixture::at("äöü\n", 0, 0);
    f.feed(["d", "4", "l"]);
    assert_eq!(f.text(), "\n", "d4l overruns and takes all three");
    assert_eq!(
        unnamed(&f),
        Some(("äöü".to_owned(), RegisterKind::Charwise)),
        "reg 'äöü'"
    );
}

/// The non-deleting operators take the same span. `y6l` is the shape that
/// silently lost data before the fix (five chars instead of six); `gU6l`
/// corrupted it in place.
#[test]
fn yank_and_case_use_the_inclusive_overrun() {
    let mut f = Fixture::at("abcdef\n", 0, 0);
    f.feed(["y", "6", "l"]);
    assert_eq!(f.text(), "abcdef\n", "yank leaves the buffer");
    assert_eq!(
        unnamed(&f),
        Some(("abcdef".to_owned(), RegisterKind::Charwise)),
        "y6l yanks all six"
    );

    // a count with room left is still exclusive
    let mut f = Fixture::at("abcdef\nghi\n", 0, 0);
    f.feed(["y", "3", "l"]);
    assert_eq!(
        unnamed(&f),
        Some(("abc".to_owned(), RegisterKind::Charwise)),
        "y3l yanks three"
    );

    let mut f = Fixture::at("abcdef\n", 0, 0);
    f.feed(["g", "U", "6", "l"]);
    assert_eq!(f.text(), "ABCDEF\n", "gU6l uppercases all six");
}

/// `c{N}l` over the whole row then typing replaces exactly that span, leaving
/// one row (oracle: `c6lx` on `abcdef\n` -> `x\n`).
#[test]
fn change_overrun_leaves_one_row() {
    let mut f = Fixture::at("abcdef\n", 0, 0);
    // typed text is a HOST event in this engine (`handle_key`'s insert arm
    // covers control keys; characters arrive through the IME path), so the
    // fixture types it with `type_text`, like `tests/audit5_c.rs` does
    f.feed(["c", "6", "l"]);
    f.type_text("x");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "x\n", "c6lx -> 'x' on the same row");
    assert_eq!(
        unnamed(&f),
        Some(("abcdef".to_owned(), RegisterKind::Charwise)),
        "the changed text is yanked as 'abcdef'"
    );

    // the non-overrun control: a count with room left keeps its exclusive span
    let mut f = Fixture::at("abcdef\n", 0, 0);
    f.feed(["c", "3", "l"]);
    f.type_text("x");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "xdef\n", "c3lx replaces only 'abc'");
}

/// F11 — charwise visual `l` reaches the line-end position, so the newline is
/// inside the selection and `x` joins the rows.
#[test]
fn visual_l_selects_the_line_break() {
    let mut f = Fixture::new("a\nb\n");
    f.feed(["v", "l", "x"]);
    assert_eq!(f.text(), "b\n", "vlx joins the rows");
    assert_eq!(
        unnamed(&f),
        Some(("a\n".to_owned(), RegisterKind::Charwise)),
        "the selection covers the newline"
    );

    let mut f = Fixture::new("ab\ncd\n");
    f.feed(["v", "2", "l", "x"]);
    assert_eq!(f.text(), "cd\n", "v2lx reaches past EOL");

    let mut f = Fixture::new("abcdef\nghi\n");
    f.feed(["v", "6", "l", "x"]);
    assert_eq!(f.text(), "ghi\n", "v6lx takes the first row and its break");

    // `past_line` parks ON the break and the NEXT step breaks there, so a big
    // count buys nothing: `v8l` selects the same `ab\n` as `v2l` (oracle m21 ->
    // buffer `cd\n`, reg `ab` + the break)
    let mut f = Fixture::new("ab\ncd\n");
    f.feed(["v", "8", "l", "x"]);
    assert_eq!(f.text(), "cd\n", "v8lx stops at the line-end position");
}

/// A bare `l` (no operator, no visual) never lands on the newline; leaving
/// visual steps off it (audit3 C11's shape); `<Space>` is the same motion.
#[test]
fn plain_l_stops_on_the_last_character() {
    let mut f = Fixture::at("abcdef\n", 0, 0);
    f.feed(["l", "l", "l", "l", "l", "l", "l"]);
    assert_eq!(f.cursor(), 5, "7 l on a 6-char row stops at the last char");

    let mut f = Fixture::new("abcdef\n");
    f.feed(["v", "l", "l", "l", "l", "l", "l", "<Esc>"]);
    assert_eq!(f.cursor(), 5, "Esc steps off the line-end position");

    // <Space> maps to Motion::Right too (src/tables.rs)
    let mut f = Fixture::at("abcdef\nghi\n", 0, 0);
    f.feed(["d", "6", "<Space>"]);
    assert_eq!(f.text(), "\nghi\n", "d6<Space> == d6l");
}

/// Leaving a Block selection that ran off the buffer end: the Visual cursor
/// sits at `len` (past the final terminator), and `adjust_cursor_eol` must
/// step back from the line's terminator, not from the raw offset — stepping
/// from `len` lands ON the `\n` and the fuzz GB4 invariant breaks.
///
/// Source: vim src/ops.c `adjust_cursor_eol()` (`gchar_cursor() == NUL` is the
/// line terminator, so `dec_cursor()` starts from there).
#[test]
fn leaving_block_at_buffer_end_steps_onto_the_last_character() {
    let mut f = Fixture::new("\u{301}abc\n");
    // The exact fuzz round-25 corpus#2 round#36 prefix (before the final Esc):
    // it leaves a Block visual parked past the buffer end (`len + 1`), and the
    // pre-fix Esc stepped back from that virtual position onto the `\n`.
    let keys: &[&str] = &[
        "<BS>",
        "g",
        "U",
        "g",
        "a",
        "r",
        "3",
        "u",
        "N",
        "<BS>",
        "x",
        "<C-u>",
        "a\n",
        "q",
        ",",
        "x",
        "3",
        "v",
        "r",
        "d",
        ".",
        "l",
        "g",
        "N",
        "U",
        "d",
        "N",
        "E",
        "|",
        ":",
        "d",
        "e",
        "w",
        "'",
        "<BS>",
        "n",
        "<C-v>",
        "N",
        "c",
        "g",
        "l",
        "E",
        "X",
        ":",
        "s/x/Y/g\n",
        "u",
        "F",
        "`",
        "'",
        "a",
        ",",
        "g",
        "g",
        "B",
        "{",
        "u",
        "w",
        "2",
        "q",
        "c",
        "V",
        "g",
        "J",
        "j",
        "V",
        "^",
        "k",
        "y",
        "i",
        "i",
        "x",
        "|",
        "*",
        "d",
        "a",
        "Y",
        "d",
        "d",
        "J",
        "g",
        "}",
        "d",
        "<BS>",
        "n",
        "~",
        "a\n",
        "y",
        "<CR>",
        "m",
        "a",
        "o",
        "1",
        "x",
        "U",
        "y",
        "z",
        "x",
        "g",
        "<C-a>",
        "f",
        "t",
        "G",
        "%",
        "E",
        "q",
        "t",
        ",",
        "<BS>",
        "U",
        "i",
        "z",
        "u",
        "d",
        "E",
        "d",
        "w",
        ":",
        "{",
        "%",
        "w",
        "x",
        "p",
        "I",
        "<C-v>",
        "u",
        "m",
        "G",
        "v",
        "U",
        "a",
        "x",
        "q",
        "<CR>",
        "u",
        "V",
        ",",
        "p",
        "x",
        "o",
        "a",
        "E",
        "<C-x>",
        "p",
        "<Esc>",
        "d",
        "x",
        "n",
        "<C-v>",
        "g",
    ];
    f.feed(keys.iter().copied());
    assert_eq!(
        f.vim.mode,
        vimcore::mode::Mode::Visual {
            kind: vimcore::mode::VisualKind::Block
        }
    );
    assert_eq!(f.text(), "dddm\n");
    assert_eq!(f.cursor(), 5, "Block visual parked past the buffer end");

    f.feed(["<Esc>"]);
    assert_eq!(f.vim.mode, vimcore::mode::Mode::Normal);
    assert_eq!(f.text(), "dddm\n");
    assert_eq!(
        f.cursor(),
        3,
        "Normal cursor steps onto 'm', never onto the trailing terminator"
    );
}
