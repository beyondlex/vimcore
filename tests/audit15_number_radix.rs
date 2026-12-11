//! `C-a`/`C-x` on radix literals (`nrformats=bin,octal,hex`).
//!
//! Source: vim 9.1 `src/ops.c` `do_addsub()` — for a prefixed literal
//! (`0x`/`0b`/octal) vim drops the `-` from the replaced range and does
//! UNSIGNED arithmetic on the magnitude, leaving the `-` as plain text; only
//! decimal keeps a signed value. The engine used signed arithmetic for every
//! radix, so `0x0` + C-x went negative instead of wrapping, `-0x0` + C-x
//! produced a second minus, and `-077` stepped in the wrong direction.
//!
//! Every expected string below is from a `vim -Nu NONE -N` probe.

mod common;

use common::edit;

fn run(text: &str, keys: &[&str]) -> String {
    edit(text, 0, 0, keys).text()
}

#[test]
fn prefixed_literals_wrap_unsigned_and_keep_the_minus() {
    // unsigned underflow wraps to the full 64-bit width, no sign flips in
    assert_eq!(
        run("0x0\n", &["<C-x>"]),
        "0xffffffffffffffff\n",
        "C-x underflows 0x0 to u64::MAX"
    );
    assert_eq!(
        run("0b0\n", &["<C-x>"]),
        "0b1111111111111111111111111111111111111111111111111111111111111111\n"
    );
    assert_eq!(run("00\n", &["<C-x>"]), "01777777777777777777777\n");
}

#[test]
fn negative_prefixed_literal_keeps_one_minus() {
    // the '-' is ordinary text: it must not be re-emitted by the formatter
    assert_eq!(run("-0x0\n", &["<C-x>"]), "-0xffffffffffffffff\n");
    assert_eq!(run("-0x1\n", &["<C-x>"]), "-0x0\n");
    assert_eq!(run("-0x0\n", &["<C-a>"]), "-0x1\n");
}

#[test]
fn negative_prefixed_literal_increments_the_magnitude() {
    // C-a grows the magnitude: -0x1f → -0x20, -0b101 → -0b110, -077 → -0100
    assert_eq!(run("-0x1f\n", &["<C-a>"]), "-0x20\n");
    assert_eq!(run("-0x1f\n", &["<C-x>"]), "-0x1e\n");
    assert_eq!(run("-0b101\n", &["<C-a>"]), "-0b110\n");
    assert_eq!(run("-0b101\n", &["<C-x>"]), "-0b100\n");
    assert_eq!(run("-077\n", &["<C-a>"]), "-0100\n");
    assert_eq!(run("-077\n", &["<C-x>"]), "-076\n");
}

#[test]
fn decimal_stays_signed() {
    assert_eq!(run("-0\n", &["<C-a>"]), "1\n");
    assert_eq!(run("-1\n", &["<C-a>"]), "0\n");
    assert_eq!(run("-1\n", &["<C-x>"]), "-2\n");
}

#[test]
fn a_dot_ahead_is_not_a_float_token() {
    // vim's do_addsub() (src/ops.c) parses integers only. With the cursor on
    // the `.` of `1.5` it walks to the next digit run and increments THAT, so
    // the fractional digit goes up and the integer part stays: `1.6`, not a
    // float `2.5`. 9.1 typeahead probe (cursor column 1 and 2 agree).
    assert_eq!(run("1.5\n", &["l", "<C-a>"]), "1.6\n");
    assert_eq!(run("12.5\n", &["2", "l", "<C-a>"]), "12.6\n");
    assert_eq!(run("-1.5\n", &["2", "l", "<C-a>"]), "-1.6\n");
}
