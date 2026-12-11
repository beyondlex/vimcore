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

/// Decimal arithmetic is UNSIGNED 64-bit, exactly like `do_addsub`: the u64
/// range is fully reachable and crossing zero re-reads the result as
/// negative. A literal that does not fit u64 sets vim's `overflow` flag and
/// is left untouched (it is not saturated).
///
/// Source: vim 9.1 `src/charset.c` `vim_str2nr()` (unsigned parse +
/// `overflow`) and `src/ops.c` `do_addsub()` (the wrap/sign-flip block).
/// Every expected string below is a `vim -Nu NONE -N -es` + `feedkeys(…,
/// 'x')` probe.
#[test]
fn decimal_arithmetic_is_unsigned_64_bit() {
    assert_eq!(run("9223372036854775807\n", &["<C-a>"]), "9223372036854775808\n");
    assert_eq!(run("9223372036854775807\n", &["<C-x>"]), "9223372036854775806\n");
    assert_eq!(run("-9223372036854775808\n", &["<C-x>"]), "-9223372036854775809\n");
    assert_eq!(run("-9223372036854775808\n", &["<C-a>"]), "-9223372036854775807\n");

    // 2^64 does not fit: `overflow` leaves the literal alone in BOTH
    // directions (the old clamp answered 9223372036854775807).
    assert_eq!(run("18446744073709551616\n", &["<C-a>"]), "18446744073709551616\n");
    assert_eq!(run("18446744073709551616\n", &["<C-x>"]), "18446744073709551616\n");
}

/// vim caps a typed count at 999999999 (`normal.c`), so the `C-a` amount can
/// never overflow the arithmetic: `99999999999999999999<C-a>` adds the cap
/// instead of failing or wrapping.
///
/// Source: vim 9.1 `src/normal.c` (`cap->count0 = 999999999L`).
#[test]
fn an_absurd_count_uses_the_billion_cap() {
    // the harness parses "999…" in one string as a single Key: feed digits
    // individually like a real key stream
    let mut keys: Vec<&str> = vec!["9"; 20];
    keys.push("<C-a>");
    assert_eq!(run("5\n", &keys), "1000000004\n");
}
