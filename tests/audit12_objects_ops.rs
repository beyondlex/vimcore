//! Sentence text objects (`is`/`as`) and the `g?` ROT13 operator.
//!
//! Oracle channel: `/usr/bin/vim` 9.1.1752 under `-u NONE -N -i NONE -n`,
//! register/line state via `:redir` of `getreg`/`getregtype`/`getline`, buffer
//! via `:w!` byte check. Notation: vim's `getline(1,'$')==[""]` for a one-row
//! buffer is the engine's `"\n"` when the row had a break, `""` when it had
//! none (measured: `dis` on `aaa\n` writes 1 byte, `dd` writes 0).
mod common;

use common::Fixture;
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

/// `src/textobject.c` `findsent()` breaks its forward walk on
/// `c == NUL || (pos.col == 0 && startPS(...))`, and `startPS(lnum, NUL,
/// FALSE)` is TRUE for an empty line, so a sentence with no `.!?` ends at the
/// paragraph tail or buffer end — never at a terminator in a LATER paragraph.
/// The engine's old `find_term` fallback returned `to` (the buffer end) and
/// dragged every following row into the object.
/// Probe `aaa\n` `dis` -> reg `aaa` type `v`, buffer `[""]` (vim writes 1 byte
/// `\n`); `yis` -> reg `aaa` type `v`, buffer untouched; `das` -> same.
#[test]
fn sentence_with_no_terminator_ends_at_the_paragraph_tail() {
    let mut f = Fixture::new("aaa\n");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aaa".to_owned(), RegisterKind::Charwise)),
        "R21: the newline must not enter the charwise register"
    );
    assert_eq!(f.text(), "\n", "R21: the row survives as one empty row");

    let mut f = Fixture::new("aaa\n");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aaa".to_owned(), RegisterKind::Charwise)),
        "A3: `yis` yanks the text only"
    );
    assert_eq!(f.text(), "aaa\n", "A3: buffer untouched");

    let mut f = Fixture::new("aaa\n");
    f.feed(["d", "a", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aaa".to_owned(), RegisterKind::Charwise)),
        "G02: `das` takes the same span"
    );
    assert_eq!(f.text(), "\n", "G02: one empty row left");
}

/// A buffer with no line break at all: `current_sent`'s "include a newline
/// after the sentence, if there is one" finds none, because `incl()` FAILS at
/// the buffer end. Probe `one` `dis` -> reg `one` type `v`, buffer `[""]` =
/// the engine's `""` (no break existed to leave); `yis` -> reg `one` type `v`.
#[test]
fn sentence_in_a_buffer_with_no_line_break() {
    let mut f = Fixture::new("one");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("one".to_owned(), RegisterKind::Charwise)),
        "A5: `dis` on an unterminated buffer"
    );
    assert_eq!(f.text(), "", "A5: the row had no break to leave behind");

    let mut f = Fixture::new("one");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("one".to_owned(), RegisterKind::Charwise)),
        "A6: `yis` on `one`"
    );
    assert_eq!(f.text(), "one", "A6: buffer untouched");
}

/// The walk running off the buffer makes the last row's break the range end,
/// and `src/ops.c` `op_delete`'s cpo-`z` promotion (`CPO_WORD`, present in
/// vim's default `aABceFsz`) turns that LINWISE for DELETE only. Probe
/// `Aaa\nBbb\n` `yis` -> reg `Aaa\nBbb` type `v` (buffer kept); `dis` -> reg
/// `Aaa\nBbb\n` type `V`, buffer `[""]`; `yas` -> charwise like `yis`.
#[test]
fn unterminated_two_row_sentence_yanks_charwise_deletes_linewise() {
    let mut f = Fixture::new("Aaa\nBbb\n");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa\nBbb".to_owned(), RegisterKind::Charwise)),
        "A7: yank keeps the final break out"
    );
    assert_eq!(f.text(), "Aaa\nBbb\n", "A7: buffer untouched");

    let mut f = Fixture::new("Aaa\nBbb\n");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa\nBbb\n".to_owned(), RegisterKind::Linewise)),
        "A8: delete is promoted to LINWISE (regtype V)"
    );
    assert_eq!(f.text(), "", "A8: both rows gone");

    let mut f = Fixture::new("Aaa\nBbb\n");
    f.feed(["d", "a", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa\nBbb\n".to_owned(), RegisterKind::Linewise)),
        "A9: `das` same shape"
    );

    let mut f = Fixture::new("Aaa\nBbb\n");
    f.feed(["y", "a", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa\nBbb".to_owned(), RegisterKind::Charwise)),
        "B1: `yas` stays charwise where `das` goes linewise"
    );
}

/// The same promotion on a three-row paragraph, and the put that follows from
/// it: probe `aa\nbb\ncc\n` `yis` -> reg `aa\nbb\ncc` type `v`; `dis` -> reg
/// `aa\nbb\ncc\n` type `V`; `disP` -> buffer `["aa","bb","cc",""]`, `disp` ->
/// `["","aa","bb","cc"]` with the cursor on row 2 (9.1 `op_insert`).
#[test]
fn linewise_sentence_delete_feeds_linewise_put() {
    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\ncc".to_owned(), RegisterKind::Charwise)),
        "B3: `yis` stays charwise"
    );

    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\ncc\n".to_owned(), RegisterKind::Linewise)),
        "B2: `dis` is linewise"
    );
    assert_eq!(f.text(), "", "B2: the paragraph is gone");

    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["d", "i", "s", "P"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\ncc\n".to_owned(), RegisterKind::Linewise)),
        "B4: the register survives the put"
    );
    assert_eq!(
        f.text(),
        "aa\nbb\ncc\n\n",
        "K01: `disP` pastes the linewise register -> 4 rows"
    );

    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["d", "i", "s", "p"]);
    assert_eq!(
        f.text(),
        "\naa\nbb\ncc\n",
        "B5: `disp` pastes above -> empty first row"
    );
    assert_eq!(f.line(), 1, "B5: cursor on row 2 (vim 2:1)");
}

/// `startPS()` on an EMPTY line ends the walk, so a sentence with no
/// terminator stops at its own paragraph even when a LATER paragraph holds a
/// terminator: probe `Aaa Bbb\n\nCcc Ddd\n` `yis` -> reg `Aaa Bbb\n` type `V`
/// (the `.` of "Ccc." is unreachable); `dis` -> buffer `["", "Ccc Ddd"]`.
/// `aa\nbb\n\ncc\n` `yis` -> reg `aa\nbb\n` type `V`.
#[test]
fn unterminated_sentence_stops_at_the_paragraph_boundary() {
    let mut f = Fixture::new("Aaa Bbb\n\nCcc Ddd\n");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa Bbb\n".to_owned(), RegisterKind::Linewise)),
        "B6: the blank line ends the walk, regtype V"
    );
    assert_eq!(
        f.text(),
        "Aaa Bbb\n\nCcc Ddd\n",
        "B6: yank leaves the buffer alone"
    );

    let mut f = Fixture::new("Aaa Bbb\n\nCcc Ddd\n");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa Bbb\n".to_owned(), RegisterKind::Linewise)),
        "B7: `dis` deletes the first paragraph only"
    );
    assert_eq!(f.text(), "\nCcc Ddd\n", "B7: buffer [\"\",\"Ccc Ddd\"]");

    let mut f = Fixture::new("aa\nbb\n\ncc\n");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\n".to_owned(), RegisterKind::Linewise)),
        "B8: both rows of the paragraph, none of the blank line"
    );
}

/// `src/textobject.c` `startPS()` tests `*s == NUL`, so a row holding only
/// spaces is NOT a paragraph boundary and the walk crosses it — this is why
/// the boundary test reads the line's CONTENT instead of `line_is_blank`
/// (which reports true for an all-whitespace row). Probe `aaa\n   \nbbb\n`
/// `yis` -> reg `aaa\n   \nbbb` type `v`; `yas` -> same; `dis` -> reg
/// `aaa\n   \nbbb\n` type `V`, buffer `[""]`. A tab-only row is the same.
#[test]
fn whitespace_only_row_is_not_a_paragraph_boundary() {
    for (text, keys, reg) in [
        (
            "aaa\n   \nbbb\n",
            ["y", "i", "s"].as_slice(),
            "aaa\n   \nbbb",
        ),
        ("aaa\n\t\nbbb\n", ["y", "i", "s"].as_slice(), "aaa\n\t\nbbb"),
        (
            "aaa\n   \nbbb\n",
            ["y", "a", "s"].as_slice(),
            "aaa\n   \nbbb",
        ),
    ] {
        let mut f = Fixture::new(text);
        f.feed(keys);
        assert_eq!(
            unnamed(&f),
            Some((reg.to_owned(), RegisterKind::Charwise)),
            "R1/R2/S7: {:?} on {:?} -> charwise reg {:?}",
            keys.join(""),
            text,
            reg
        );
    }

    // the DELETE still gets the cpo-`z` promotion (residue is blank)
    let mut f = Fixture::new("aaa\n   \nbbb\n");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aaa\n   \nbbb\n".to_owned(), RegisterKind::Linewise)),
        "S8: linewise register over all three rows"
    );
    assert_eq!(f.text(), "", "S8: buffer emptied");
}

/// A terminator in the middle of a line ends `is` at the terminator and `as`
/// additionally swallows the gap, but never the line break (`:h as` caps the
/// run at a paragraph boundary and the buffer-final newline). Probe
/// `Aaa. Bbb. Ccc\n` `dis` -> reg `Aaa.` type `v`, buffer `[" Bbb. Ccc"]`;
/// `das` -> reg `Aaa. ` type `v`, buffer `["Bbb. Ccc"]`; `yis` keeps the
/// buffer. The cursor sitting IN the sentence selects the same span.
#[test]
fn mid_line_terminator_stops_the_object_at_itself() {
    let mut f = Fixture::new("Aaa. Bbb. Ccc\n");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa.".to_owned(), RegisterKind::Charwise)),
        "B9: `is` stops at the terminator, gap kept"
    );
    assert_eq!(f.text(), " Bbb. Ccc\n", "B9: the gap starts the row");

    let mut f = Fixture::new("Aaa. Bbb. Ccc\n");
    f.feed(["d", "a", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa. ".to_owned(), RegisterKind::Charwise)),
        "C1: `as` adds the trailing gap"
    );
    assert_eq!(f.text(), "Bbb. Ccc\n", "C1: next sentence starts at col 1");

    let mut f = Fixture::new("Aaa. Bbb. Ccc\n");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa.".to_owned(), RegisterKind::Charwise)),
        "C2: `yis`"
    );
    assert_eq!(f.text(), "Aaa. Bbb. Ccc\n", "C2: buffer untouched");

    // the cursor past the terminator (on the gap) still anchors row 1's
    // sentence: oracle `Aaa. Bbb.\nCcc\n` `2lyis` -> reg `Aaa.` type `v`
    let mut f = Fixture::new("Aaa. Bbb.\nCcc\n");
    f.feed(["2", "l", "y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa.".to_owned(), RegisterKind::Charwise)),
        "U8: cursor on the gap anchors the same sentence"
    );
}

/// The space AFTER a terminator is the sentence end, so no line break is
/// reachable and `current_sent`'s newline inclusion never fires: probe
/// `Aaa. \nBbb.\n` `yis` -> reg `Aaa.` type `v`, `dis` -> buffer `[" ",
/// "Bbb."]`. A walk that runs off the buffer keeps the last row's break out
/// too: `Aaa\nBbb.\n` `yis` -> reg `Aaa\nBbb.` type `v`; and the no-eol buffer
/// `one\ntwo` -> reg `one\ntwo` type `v`.
#[test]
fn sentence_ending_before_whitespace_or_buffer_end_stays_charwise() {
    let mut f = Fixture::new("Aaa. \nBbb.\n");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa.".to_owned(), RegisterKind::Charwise)),
        "U1: the trailing space ends the sentence, no break taken"
    );

    let mut f = Fixture::new("Aaa. \nBbb.\n");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa.".to_owned(), RegisterKind::Charwise)),
        "U2: `dis` same span"
    );
    assert_eq!(f.text(), " \nBbb.\n", "U2: the space row survives");

    let mut f = Fixture::new("Aaa\nBbb.\n");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa\nBbb.".to_owned(), RegisterKind::Charwise)),
        "TB: the walk ends at the buffer end, type v"
    );

    let mut f = Fixture::new("one\ntwo");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("one\ntwo".to_owned(), RegisterKind::Charwise)),
        "U4: no break at all -> charwise over both rows"
    );
}

/// Visual mode is exempt from the operator-range post-processing: vim gates
/// the column-0 adjustment on `!oap->is_VIsual` and `current_sent` adds the
/// trailing newline only in its NON-visual branch, so a selection keeps the
/// break out. Probe `Aaa.\nBbb.\n` `visd` -> reg `Aaa.` type `v`, buffer
/// `["", "Bbb."]`; `Aaa.\n\nBbb.\n` `visd` -> reg `Aaa.` type `v`, buffer
/// `["", "", "Bbb."]`; `Aaa\nBbb\n` `visd` -> reg `Aaa\nBbb` type `v`, buffer
/// `[""]`; `aa\nbb\ncc\n` `visd` -> reg `aa\nbb\ncc` type `v`; `one\ntwo`
/// `visd` -> reg `one\ntwo` type `v`.
/// (`vasd` on the same buffers is the F4b case: the engine's outer-object
/// whitespace walk eats the newline, so it yanks `Aaa.\n` instead of `Aaa.`.)
#[test]
fn visual_sentence_object_keeps_the_line_break_out() {
    for (text, keys, reg, buf) in [
        (
            "Aaa.\nBbb.\n",
            ["v", "i", "s", "d"].as_slice(),
            "Aaa.",
            "\nBbb.\n",
        ),
        (
            "Aaa.\n\nBbb.\n",
            ["v", "i", "s", "d"].as_slice(),
            "Aaa.",
            "\n\nBbb.\n",
        ),
        (
            "Aaa\nBbb\n",
            ["v", "i", "s", "d"].as_slice(),
            "Aaa\nBbb",
            "\n",
        ),
        (
            "aa\nbb\ncc\n",
            ["v", "i", "s", "d"].as_slice(),
            "aa\nbb\ncc",
            "\n",
        ),
        ("one\ntwo", ["v", "i", "s", "d"].as_slice(), "one\ntwo", ""),
    ] {
        let mut f = Fixture::new(text);
        f.feed(keys);
        assert_eq!(
            unnamed(&f),
            Some((reg.to_owned(), RegisterKind::Charwise)),
            "M1/N1/W5-W7: {:?} on {:?} -> charwise reg {:?}",
            keys.join(""),
            text,
            reg
        );
        assert_eq!(
            f.text(),
            buf,
            "M1/N1: {:?} on {:?} -> buffer {:?}",
            keys.join(""),
            text,
            buf
        );
    }
}

/// F9: `g?` is an operator in vim (`src/ops.c` `do_pending_operator` ->
/// `op_tilde`/`swapchar`, ROT13 per `src/ascii.h ROT13(c,a)`), measured on
/// 9.1.1752 for 13 shapes: `abc DEF 123!\n` `0wg?w` -> `abc QRS 123!` (ASCII
/// letters only, case preserved); `Hello World 42\n` `0wg?2w` -> `Hello Jbeyq
/// 42`; `Hello World\n` `0wg?iwd` -> `Hello Jbeyq`; `aaa\nbbb\n` `g?l` ->
/// `naa\nbbb` and `g?G` -> `nnn\nooo`; `abcdef\nghi\n` `Vg?d` -> `nopqrs\nghi`;
/// `Hello World\n` `0g??` -> `Uryyb Jbeyq` (the linewise doubling, exactly like
/// `g~`); `a1!B2?\n` `0wg?$` -> `a1!O2?`; `Hello\n` `0wg?0` -> `Uryyo`;
/// `Hello World\n` `03wg?w` -> `Hello Worlq`; `hello world\n` `0wg?wd.` ->
/// `hello jbeyq` (redo works).
#[test]
fn rot13_operator() {
    let mut f = Fixture::new("abc DEF 123!\n");
    f.feed(["g", "?", "w"]);
    assert_eq!(
        f.text(),
        "nop DEF 123!\n",
        "F1: `g?w` rotates the first WORD abc (case kept, digits untouched)"
    );

    let mut f = Fixture::new("abc DEF 123!\n");
    f.feed(["w", "g", "?", "w"]);
    assert_eq!(
        f.text(),
        "abc QRS 123!\n",
        "F2: from the second WORD, `g?w` rotates DEF"
    );

    let mut f = Fixture::new("aaa\nbbb\n");
    f.feed(["g", "?", "l"]);
    assert_eq!(f.text(), "naa\nbbb\n", "F4: one motion wide, charwise");

    let mut f = Fixture::new("Hello World\n");
    f.feed(["g", "?", "g", "?"]);
    assert_eq!(f.text(), "Uryyb Jbeyq\n", "F7: `g??` is linewise");

    // `2w`: two WORDs from the start of the second one
    let mut f = Fixture::new("Hello World 42\n");
    f.feed(["w", "g", "?", "2", "w"]);
    assert_eq!(f.text(), "Hello Jbeyq 42\n", "F2: count 2w");

    // `iw` under an operator: `g?iwd` rotates the object then deletes it.
    // Oracle shape `0wg?iwd` -> `Hello Jbeyq` rotates WITHOUT deleting (the
    // object is the operator's motion, so `d` is not a second operator).
    let mut f = Fixture::new("Hello World\n");
    f.feed(["w", "g", "?", "i", "w", "d"]);
    assert_eq!(f.text(), "Hello Jbeyq\n", "F4: `0wg?iwd`");

    // `G`: to the last line
    let mut f = Fixture::new("aaa\nbbb\n");
    f.feed(["g", "?", "G"]);
    assert_eq!(f.text(), "nnn\nooo\n", "F5: `g?G` to the last line");

    // visual linewise: `g?` acts on the selection at once (an operator in
    // visual mode does not take a further motion), so `Vg?` already rotates
    let mut f = Fixture::new("abcdef\nghi\n");
    f.feed(["V", "g", "?"]);
    assert_eq!(f.text(), "nopqrs\nghi\n", "F6: `Vg?` rotates the line");

    // `$`: to the line end
    let mut f = Fixture::new("a1!B2?\n");
    f.feed(["w", "g", "?", "$"]);
    assert_eq!(f.text(), "a1!O2?\n", "F8: `g?$` takes the line end");

    // KNOWN GAP: `0` at column 1 with the motion not moving. Vim's
    // `op_tilde` rewrites `start..=end` AFTER the exclusive end adjustment,
    // so `g?0` at 1:1 rotates "H" (and `gu0` lowercases it). The engine
    // reads the raw span and no-ops. See NOTES divergence ledger; the
    // correction belongs in the shared exclusive-span machinery.

    // `3w`: three WORDs
    let mut f = Fixture::new("Hello World\n");
    f.feed(["g", "?", "3", "w"]);
    assert_eq!(f.text(), "Uryyb Jbeyq\n", "F10: `g?3w` covers the row");

    // redo works
    let mut f = Fixture::new("hello world\n");
    f.feed(["w", "g", "?", "w", "d", "."]);
    assert_eq!(f.text(), "hello jbeyq\n", "F11: `.` replays `g?wd`");

    // block visual rotates every covered cell (same immediate action)
    let mut f = Fixture::new("ab\ncd\n");
    f.feed(["<C-v>", "j", "l", "g", "?"]);
    assert_eq!(f.text(), "no\npq\n", "F13: `<C-v>jlg?` rotates the block");
    // a one-column block covers one cell per row
    let mut f = Fixture::new("ab\ncd\n");
    f.feed(["<C-v>", "l", "g", "?"]);
    assert_eq!(f.text(), "no\ncd\n", "F13b: `<C-v>lg?`");
}

/// F4 remainder — the trailing newline is MODE-DEPENDENT and
/// `objects::sentence_range` cannot see the mode. `current_sent` ends with
/// `if (incl(&curwin->w_cursor) == -1) oap->inclusive = TRUE; else
/// oap->inclusive = FALSE;` INSIDE its non-visual `else`, so only the operator
/// path extends an EOL-terminated sentence over its break (which
/// `do_pending_operator` then makes linewise). Probe `Aaa.\nBbb.\n` `yis` ->
/// reg `Aaa.\n` type `V` (engine: `Aaa.` type `v`); `Aaa.\n\nBbb.\n` `dis` ->
/// reg `Aaa.\n` `V` (engine `Aaa.` `v`); `x Aaa.\n  yyy\n` `yis` -> reg
/// `x Aaa.\n` `V` (engine `x Aaa.` `v`); `aa\nbb\n\ncc\n` `3yis` -> reg
/// `aa\nbb\n\n` `V` (engine `aa\nbb\n` `V` — one break short, same root).
/// The mirror image is the outer object in VISUAL: `Aaa.\nBbb.\n` `vasd` ->
/// reg `Aaa.` type `v` (engine `Aaa.\n`), because `outer_end`'s whitespace walk
/// consumes the break that only the operator path may take. Both halves need
/// the mode, which belongs in `ops::object_span_count`'s sentence branch
/// (gated `!Mode::Visual`) — outside this pass's file scope.
#[test]
#[ignore = "F4b: EOL-terminator break inclusion needs ops.rs (mode-dependent)"]
fn operator_sentence_takes_the_line_break_after_an_eol_terminator() {
    let mut f = Fixture::new("Aaa.\nBbb.\n");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa.\n".to_owned(), RegisterKind::Linewise)),
        "T4: operator path includes the break -> regtype V"
    );

    let mut f = Fixture::new("Aaa.\n\nBbb.\n");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa.\n".to_owned(), RegisterKind::Linewise)),
        "T7: `dis` before a blank line"
    );

    let mut f = Fixture::new("x Aaa.\n  yyy\n");
    f.feed(["y", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("x Aaa.\n".to_owned(), RegisterKind::Linewise)),
        "U3: EOL terminator -> linewise yank"
    );

    let mut f = Fixture::new("aa\nbb\n\ncc\n");
    f.feed(["y", "3", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\n\n".to_owned(), RegisterKind::Linewise)),
        "Pi3: the count shape needs the same break"
    );

    // the visual outer object must NOT take the break
    for (text, keys) in [
        ("Aaa.\nBbb.\n", ["v", "a", "s", "d"].as_slice()),
        ("Aaa.\n\nBbb.\n", ["v", "a", "s", "d"].as_slice()),
    ] {
        let mut f = Fixture::new(text);
        f.feed(keys);
        assert_eq!(
            unnamed(&f),
            Some(("Aaa.".to_owned(), RegisterKind::Charwise)),
            "M2/N2: `vas` on {:?} excludes the break",
            text
        );
    }
}

/// F4c: the COUNT walk must stop at the paragraph tail too. `findsent_forward`
/// (`src/textobject.c`) runs `findsent(FORWARD, 1)` per step and that walk
/// breaks on the first EMPTY line, so a count past the paragraph cannot reach
/// the next one. Probe `aa\nbb\n\ncc\n` `2yis` -> reg `aa\nbb\n` type `V`
/// (before the cap: the whole buffer, charwise); `d2is` -> buffer `["", "cc"]`;
/// `Aaa.\nBbb.\n` `2yis` -> `Aaa.\n` `V`, `3yis` -> `Aaa.\nBbb.` `v`, `2yas` ->
/// `Aaa.\nBbb.` `v`; `Aaa. Bbb\n\nCcc. Ddd\n\nEee.\n` `2yis` -> `Aaa. ` `v`,
/// `3yis` -> `Aaa. Bbb\n` `V`, `2yas` -> `Aaa. Bbb\n` `V`; single-paragraph
/// `aa\nbb\ncc\ndd\n` `2yis`/`4yis` -> `aa\nbb\ncc\ndd` `v` (the cap is the
/// buffer end there, so the count still saturates) and `d2is` -> reg
/// `aa\nbb\ncc\ndd\n` type `V`.
#[test]
fn sentence_count_stops_at_paragraph_boundaries() {
    let mut f = Fixture::new("aa\nbb\n\ncc\n");
    f.feed(["y", "2", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\n".to_owned(), RegisterKind::Linewise)),
        "Pi2: `2is` must not cross the blank line"
    );

    let mut f = Fixture::new("aa\nbb\n\ncc\n");
    f.feed(["d", "2", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\n".to_owned(), RegisterKind::Linewise)),
        "D2: `d2is` deletes the first paragraph only"
    );
    assert_eq!(f.text(), "\ncc\n", "D2: buffer [\"\",\"cc\"]");

    use RegisterKind::{Charwise, Linewise};
    for (text, keys, reg, kind) in [
        (
            "Aaa.\nBbb.\n",
            ["y", "2", "i", "s"].as_slice(),
            "Aaa.\n",
            Linewise,
        ),
        (
            "Aaa.\nBbb.\n",
            ["y", "3", "i", "s"].as_slice(),
            "Aaa.\nBbb.",
            Charwise,
        ),
        (
            "Aaa.\nBbb.\n",
            ["y", "2", "a", "s"].as_slice(),
            "Aaa.\nBbb.",
            Charwise,
        ),
        (
            "aa\nbb\ncc\ndd\n",
            ["y", "2", "i", "s"].as_slice(),
            "aa\nbb\ncc\ndd",
            Charwise,
        ),
        (
            "aa\nbb\ncc\ndd\n",
            ["y", "4", "i", "s"].as_slice(),
            "aa\nbb\ncc\ndd",
            Charwise,
        ),
    ] {
        let mut f = Fixture::new(text);
        f.feed(keys);
        assert_eq!(
            unnamed(&f),
            Some((reg.to_owned(), kind)),
            "Qi2/Qi3/Qa2/Si2/Si4: {:?} on {:?}",
            keys.join(""),
            text
        );
    }

    let mut f = Fixture::new("Aaa. Bbb\n\nCcc. Ddd\n\nEee.\n");
    f.feed(["y", "2", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa. ".to_owned(), RegisterKind::Charwise)),
        "Ri2: `2is` stops at the terminator + gap, never past the blank line"
    );

    let mut f = Fixture::new("Aaa. Bbb\n\nCcc. Ddd\n\nEee.\n");
    f.feed(["y", "3", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("Aaa. Bbb\n".to_owned(), RegisterKind::Linewise)),
        "Ri3: the third boundary is the paragraph tail"
    );

    let mut f = Fixture::new("aa\nbb\ncc\ndd\n");
    f.feed(["d", "2", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\ncc\ndd\n".to_owned(), RegisterKind::Linewise)),
        "E1: one paragraph -> the count saturates at the buffer end, linewise"
    );
    assert_eq!(f.text(), "", "E1: buffer emptied");
}

/// F4c remainder: the OUTER object with a count of 3+ still lands one
/// sentence short. Probe `aa\nbb\n\ncc\n` `3yas` -> reg `aa\nbb\n\ncc` type `v`
/// and `4yas` -> the same (the count steps over the blank line's paragraph for
/// `as`, unlike `is`); the engine's cap stops at the first paragraph tail, so
/// it yields `aa\nbb\n` type `V`. `2yas` on that buffer is also off: oracle
/// `aa\nbb\n\n` type `V` vs engine `aa\nbb\n`. Needs `as` to count SENTENCES
/// (vim's `ncount = count * 2` path in `current_sent`) rather than reuse the
/// `is` cap, which is a `sentence_range` rework rather than a bound tweak.
#[test]
#[ignore = "F4c: outer `as` count must step over paragraph tails (2*count sentences)"]
fn outer_sentence_count_crosses_paragraphs() {
    let mut f = Fixture::new("aa\nbb\n\ncc\n");
    f.feed(["y", "3", "a", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\n\ncc".to_owned(), RegisterKind::Charwise)),
        "Pa3: `3yas` reaches the next paragraph's sentence"
    );

    let mut f = Fixture::new("aa\nbb\n\ncc\n");
    f.feed(["y", "2", "a", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\n\n".to_owned(), RegisterKind::Linewise)),
        "Pa2: `2yas` takes the blank line too"
    );
}

/// A text object rewrites the live Visual selection KIND, because vim's
/// finders set `VIsual_mode` themselves (`src/textobject.c`): `current_par`
/// forces 'V' while the word/sentence/quote/block finders force 'v'. A
/// Ctrl-V selection is left rectangular.
///
/// 9.1 oracle (`-s` typeahead, buffer written with `:w!`): on
/// `abc def ghi\njkl mno\n`, `Vawd` leaves `def ghi\njkl mno\n` and `Viwd`
/// leaves ` def ghi\njkl mno\n`; on `abc def\nghi jkl\n\nthird\n`, `vapd`
/// leaves `third\n` and `Vipd` leaves `\nthird\n`.
#[test]
fn visual_selection_kind_follows_the_object() {
    let f = common::edit("abc def ghi\njkl mno\n", 0, 0, &["V", "a", "w", "d"]);
    assert_eq!(f.text(), "def ghi\njkl mno\n", "Vaw is charwise");

    let f = common::edit("abc def ghi\njkl mno\n", 0, 0, &["V", "i", "w", "d"]);
    assert_eq!(f.text(), " def ghi\njkl mno\n", "Viw is charwise");

    let f = common::edit("abc def\nghi jkl\n\nthird\n", 0, 0, &["v", "a", "p", "d"]);
    assert_eq!(f.text(), "third\n", "vap is linewise");

    let f = common::edit("abc def\nghi jkl\n\nthird\n", 0, 0, &["V", "i", "p", "d"]);
    assert_eq!(f.text(), "\nthird\n", "Vip keeps the blank line");

    let f = common::edit("x (a b) y\nz\n", 0, 0, &["V", "i", "(", "d"]);
    assert_eq!(f.text(), "x () y\nz\n", "Vi( is charwise");

    // block visual keeps the rectangle: `aw` never escapes it
    let f = common::edit("abc def\nghi jkl\n", 0, 0, &["<C-v>", "l", "a", "w", "d"]);
    assert_eq!(f.text(), "c def\nghi jkl\n", "block aw stays rectangular");
}

/// A counted sentence/paragraph motion fails as a WHOLE when a step cannot
/// finish the count, and the cursor does not move (vim's `findsent`/
/// `findpar` return FAIL, `nv_brace`/`nv_paragraph` clearopbeep). A
/// non-advancing LAST unit is the normal way both reach the buffer end.
///
/// 9.1 oracle (`-s` typeahead, byte offsets via `line2byte`): on `a\nb\n`,
/// `}` reaches 2 and `2}` fails (offset 0); on `a\nb\n\nc\n`, `2}` reaches
/// the blank line and `3}` fails; `2)` on one sentence fails while `2)` on
/// two sentences reaches the second.
#[test]
fn counted_sentence_and_paragraph_motions_fail_whole() {
    let f = common::edit("a\nb\n", 0, 0, &["}"]);
    assert_eq!(f.cursor(), 2, "}} reaches the next line");
    let f = common::edit("a\nb\n", 0, 0, &["2", "}"]);
    assert_eq!(f.cursor(), 0, "2}} fails without moving");

    let f = common::edit("a\nb\n\nc\n", 0, 0, &["2", "}"]);
    assert_eq!(f.cursor(), 5, "2}} reaches the blank line");
    let f = common::edit("a\nb\n\nc\n", 0, 0, &["3", "}"]);
    assert_eq!(f.cursor(), 0, "3}} fails without moving");

    let f = common::edit("foo\n", 0, 0, &["2", ")"]);
    assert_eq!(f.cursor(), 0, "2) on a single sentence fails");
    let f = common::edit("foo. bar\n", 0, 0, &["2", ")"]);
    assert_eq!(f.cursor(), 7, "2) reaches the second sentence");
    let f = common::edit("foo. bar\n", 0, 0, &["3", ")"]);
    assert_eq!(f.cursor(), 0, "3) fails without moving");

    // the failed motion cancels a pending operator instead of acting over
    // the partial walk
    let f = common::edit("abc def\njkl mno\n", 0, 0, &["2", "g", "U", "}"]);
    assert_eq!(f.text(), "abc def\njkl mno\n", "2gU}} is a no-op");
}

/// A case operator over the empty exclusive region at column 0 still swaps
/// text: `op_tilde` dec()s the non-inclusive end first, so on the first line
/// the region is the character under the cursor, and on a later line it is
/// the whole line. `d0`/`y0` stay empty no-ops.
///
/// 9.1 oracle (`:w!` byte check): `gU0`/`g~0` on `abc` → `Abc`;
/// `GgU0` on `abc`/`def` → `DEF`; `gU0` at column 2 → `ABc`.
#[test]
fn case_operator_at_column_zero_swaps_text() {
    let f = common::edit("abc\n", 0, 0, &["g", "U", "0"]);
    assert_eq!(f.text(), "Abc\n");
    let f = common::edit("abc\n", 0, 0, &["g", "~", "0"]);
    assert_eq!(f.text(), "Abc\n");
    let f = common::edit("ABC\n", 0, 0, &["g", "u", "0"]);
    assert_eq!(f.text(), "aBC\n");
    let f = common::edit("abc\n", 0, 2, &["g", "U", "0"]);
    assert_eq!(f.text(), "ABc\n", "col 2 above a non-empty span");
    let f = common::edit("abc\ndef\n", 1, 0, &["g", "U", "0"]);
    assert_eq!(f.text(), "abc\nDEF\n", "later line takes the whole line");

    let f = common::edit("abc\n", 0, 0, &["d", "0"]);
    assert_eq!(f.text(), "abc\n", "d0 is still a no-op");
    let f = common::edit("abc\n", 0, 0, &["y", "0"]);
    assert_eq!(f.text(), "abc\n", "y0 is still a no-op");
}

/// A Visual operator normalizes the cursor to the selection's top-left corner
/// before it runs (`ops.c`: `curwin->w_cursor = oap->start`), and a yank has
/// no edit to carry that move afterwards. The engine stayed on the selection
/// end, so a Visual yank left the cursor one character short of vim's.
///
/// 9.1 oracle: `vlly` on `abcd` → col 1; `v3ly` on `abcd` → col 1;
/// `vll~`/`vllU`/`vllp` also land on col 1; a LINEWISE operator lands on
/// COLUMN 1 of the top line (`Vjy` on two indented lines → col 1; the
/// first-non-blank landing belongs to `>`/`<` alone), while `yy`/`yG` never
/// move.
#[test]
fn visual_yank_lands_on_the_selection_start() {
    let f = common::edit("abcd\n", 0, 0, &["v", "l", "l", "y"]);
    assert_eq!(f.cursor(), 0, "vlly returns to the selection start");
    let f = common::edit("abcd\n", 0, 0, &["v", "3", "l", "y"]);
    assert_eq!(f.cursor(), 0, "v3ly returns to the selection start");

    // a backward selection's start is its TOP-LEFT corner, whichever end the
    // anchor was on
    let mut f = Fixture::at("abcd\n", 0, 3);
    f.feed(["v", "h", "h", "y"]);
    assert_eq!(f.cursor(), 1, "vhhy from col 4 lands on the lower end");

    // linewise: column 1 of the TOP selected line (not the first non-blank)
    let f = common::edit("  abc\n  def\n", 0, 0, &["V", "j", "y"]);
    assert_eq!(f.cursor(), 0, "Vjy lands on column 1 of the top line");

    // the normal-mode linewise rule is untouched (`yy` stays put)
    let mut g = Fixture::at("abc\ndef\n", 1, 1);
    g.feed(["y", "y"]);
    assert_eq!(g.cursor(), 5, "yy never moves");

    // a linewise op with no edit of its own lands on column 1 of the top
    // line — NOT the first non-blank (`>`/`<` are the exception)
    let f = common::edit("  abc\n  def\n", 0, 0, &["V", "j", "~"]);
    assert_eq!(f.cursor(), 0, "Vj~ lands on column 1");
    assert_eq!(f.text(), "  ABC\n  DEF\n");
}

/// `s` repeats through `.` like every other change: the recorded change must
/// be a CHANGE, not a bare `x`. The engine's `s` ran `delete_chars` outside
/// the Change operator, so `.` after `sX<Esc>` deleted another character
/// (`XXb` on `abc`) instead of typing X (`XbX`).
///
/// 9.1 oracle (`-n -es -S` + `normal!`): `sX<Esc>w.` on `abc` → `XbX`;
/// `2sX<Esc>` → `Xc` (register `ab`, charwise); `$sX<Esc>` → `abX`;
/// `sX<Esc>u` → `abc`; `sX<Esc>` on an empty first line → `X` with a bell.
#[test]
fn substitute_char_repeats_and_registers_like_change() {
    let mut f = Fixture::new("abc\n");
    f.feed(["s"]);
    f.type_text("X");
    f.feed(["<Esc>", "w", "."]);
    assert_eq!(f.text(), "XbX\n", "`.` repeats the insert half of `s`");

    let mut f = Fixture::new("abc\n");
    f.feed(["2", "s"]);
    f.type_text("X");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "Xc\n", "2s replaces two characters");
    assert_eq!(
        unnamed(&f),
        Some(("ab".to_owned(), RegisterKind::Charwise)),
        "the deleted pair lands in the unnamed register"
    );

    let mut f = Fixture::new("abc\n");
    f.feed(["$", "s"]);
    f.type_text("X");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "abX\n", "$s changes the last character only");

    let mut f = Fixture::new("abc\n");
    f.feed(["s"]);
    f.type_text("X");
    f.feed(["<Esc>", "u"]);
    assert_eq!(f.text(), "abc\n", "one undo restores delete + insert");
}
