//! Bug-hunt probes (arch) — REPRODUCED divergences from vim 9.1.1752.
//!
//! Every expectation below is double-sided evidence: the same case table was run
//! through `/usr/bin/vim -Nu NONE -N -i NONE -n -s keys file` (state dumped with
//! `:redir` + `getreg`/`getregtype`/`getline(1,'$')`/`getpos`) and through the
//! engine harness. Oracle case ids are quoted per test (`P01`, `Y02`, …); the
//! scratch workbooks lived under /tmp and are gone, so this file is the record.
//!
//! The still-open divergences carry `#[ignore = "F…: …"]` — each asserts what
//! VIM does, never what the engine does, so DO NOT relax an assertion to make it
//! pass. Fixing the engine drops the attribute and the case turns green; the
//! ids map onto the NOTES.md §5 divergence entries of the same number.
//!
//! Buffer-text convention: the oracle reports rows plus the `'fileformat'`/`eol`
//! state, the engine one string. `[""]` (one empty line) is `""` in the engine,
//! `["","y"]` is `"\ny\n"`. F12 is the exception that became a rule: a linewise
//! register is newline-terminated even for a newline-less last line, so the
//! noeol difference no longer leaks into register contents.

mod common;

use common::Fixture;
use vimcore::buffer::VimBuffer;
use vimcore::mode::Mode;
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

fn is_normal(f: &Fixture) -> bool {
    !matches!(f.vim.mode(), Mode::Visual { .. } | Mode::CommandLine { .. })
}

fn ex(f: &mut Fixture, line: &str) {
    let mut keys: Vec<String> = vec![":".to_owned()];
    keys.extend(line.chars().map(|c| c.to_string()));
    keys.push("<CR>".to_owned());
    f.feed(keys);
}

// ---------------------------------------------------------------------------
// F7 — operator-pending `l`/`<Space>` + count: the span stops one char short
// ---------------------------------------------------------------------------

/// vim `src/normal.c` `nv_right()`: the loop breaks when the motion cannot
/// advance, and for an operator it then sets `cap->oap->inclusive = TRUE`
/// (`if (!LINEEMPTY(curwin->w_cursor.lnum)) cap->oap->inclusive = TRUE;`,
/// normal.c:3869-3878). So `d{N}l` deletes `min(N, chars_to_EOL)` characters —
/// the character under the cursor is INCLUDED when the count runs out before the
/// line end. The engine's `Motion::Right` (src/motions.rs:266-285) refuses to
/// land on the newline position and always reports `MotionKind::Exclusive`, so
/// every overrun case deletes exactly ONE CHARACTER FEWER than vim. This is not
/// a last-line-only bug: it fires on any line as soon as `count >=
/// line_len - col`.
///
/// oracle (buffer `abcdef\nghi\n`, cursor 1,1):
///   Y02 `d6l` -> `["","ghi"]`, reg `"` = `abcdef` (charwise)
///   Y03 `d7l` -> same (the count clamps at the line end)
///   W08 `d3l` on `a\tb\n` -> `[""]`, reg `a\tb`
///   P07 `d6l` on `abcdef\n` -> `[""]`, reg `abcdef`
///   Y04 `d4l` from col 3 -> `ab\nghi\n`, cursor offset 1, reg `cdef`
/// engine: Y02/Y03 -> `f\nghi\n` reg `abcde`; W08 -> `b\n` reg `a\t`;
///   P07 -> `f\n`; Y04 -> `abf\nghi\n` reg `cde`.
#[test]
fn arch_op_l_count_span_is_inclusive_to_line_end() {
    // Y02: count == the line's length must wipe the whole line (keep the break)
    let mut f = Fixture::at("abcdef\nghi\n", 0, 0);
    f.feed(["d", "6", "l"]);
    assert_eq!(f.text(), "\nghi\n", "Y02: d6l deletes all of 'abcdef'");
    assert_eq!(
        unnamed(&f),
        Some(("abcdef".to_owned(), RegisterKind::Charwise)),
        "Y02: register holds the whole line"
    );
    assert!(is_normal(&f), "Y02: ends in normal mode");

    // Y03: an over-big count clamps to the same span (never crosses the break)
    let mut f = Fixture::at("abcdef\nghi\n", 0, 0);
    f.feed(["d", "7", "l"]);
    assert_eq!(f.text(), "\nghi\n", "Y03: d7l clamps at the line end");

    // W08: tabs count as one character each (the same off-by-one)
    let mut f = Fixture::at("a\tb\n", 0, 0);
    f.feed(["d", "3", "l"]);
    // `[""]` == one empty row == b"\n": the charwise delete leaves the break
    assert_eq!(f.text(), "\n", "W08: d3l on 'a\\tb' empties the row");
    assert_eq!(
        unnamed(&f),
        Some(("a\tb".to_owned(), RegisterKind::Charwise)),
        "W08: register 'a\\tb'"
    );

    // Y04: mid-line start, the last char of the line is inside the span
    let mut f = Fixture::at("abcdef\nghi\n", 0, 2);
    f.feed(["d", "4", "l"]);
    assert_eq!(f.text(), "ab\nghi\n", "Y04: d4l from col 3 eats 'cdef'");
    assert_eq!(f.cursor(), 1, "Y04: cursor parks on 'b' (vim 1:2)");
    assert_eq!(
        unnamed(&f),
        Some(("cdef".to_owned(), RegisterKind::Charwise)),
        "Y04: register 'cdef'"
    );
}

/// The same off-by-one visible through the NON-deleting operators, which is
/// where it silently corrupts data instead of leaving an obvious stub behind.
///
/// oracle: P08 `y6l` on `abcdef\n` -> reg `"` = `abcdef`;
///   P10 `gU6l` on `abcdef\n` -> `ABCDEF\n`;
///   P09 `c6lx<Esc>` on `abcdef\n` -> `x\n`;
///   W04 `gU2l` on `ab\n(cd\n` -> `AB\n(cd\n`.
/// engine: P08 reg `abcde`; P10 `ABCDEf`; P09 `xf\n`; W04 `Ab\n(cd\n`.
/// (Y01 `d5l` on a 6-char line and W05 `y4l` DO agree — `count < chars_to_EOL`
/// never trips the rule, which is why the bug reads as "harmless" in review.)
#[test]
fn arch_op_l_count_yank_and_case_reach_line_end() {
    let mut f = Fixture::at("abcdef\n", 0, 0);
    f.feed(["y", "6", "l"]);
    assert_eq!(
        unnamed(&f),
        Some(("abcdef".to_owned(), RegisterKind::Charwise)),
        "P08: y6l yanks the whole line"
    );

    let mut f = Fixture::at("abcdef\n", 0, 0);
    f.feed(["g", "U", "6", "l"]);
    assert_eq!(f.text(), "ABCDEF\n", "P10: gU6l uppercases all 6 chars");

    let mut f = Fixture::at("ab\n(cd\n", 0, 0);
    f.feed(["g", "U", "2", "l"]);
    assert_eq!(
        f.text(),
        "AB\n(cd\n",
        "W04: gU2l covers both chars of the row"
    );

    let mut f = Fixture::at("abcdef\n", 0, 0);
    f.feed(["c", "6", "l"]);
    f.type_text("x");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "x\n", "P09: c6lx<Esc> replaces the whole line");
}

// ---------------------------------------------------------------------------
// F7b — `dw`/`d2w`/`d2W` on the LAST line cancel entirely
// ---------------------------------------------------------------------------

/// `src/word.rs:217` `fwd_word_operator()` bails out with `None` whenever
/// the walk hits `Inc::Eol | Inc::Crossed` while `started_last_line` (src/word.rs:235),
/// and `span_from_word_operator` (src/ops.rs:310-326) turns that `None` into an
/// EMPTY span — so the operator is a silent no-op. vim cancels only when the
/// motion moved NOTHING at all (`n == cap->count1` -> beep, normal.c:3869);
/// otherwise the landing past the last word is the end of the operated text, so
/// the last character of the buffer is deleted.
///
/// oracle: P11 `dw` on `a\n` (1,1) -> `[""]`, reg `"` = `a` (charwise);
///   Q03 `dw` on `ab\ncd\n` (2,2) -> `["ab","c"]`, reg `d`, cursor offset 3;
///   Q04 `dw` on `b\na\n` (2,1) -> `["b",""]`, reg `a`;
///   Q12 `d2w` on `a b\n` -> `[""]`, reg `a b`.
/// engine: every one of the four leaves the buffer, cursor and registers
/// untouched (no delete, no `"1` shift, no `-` change).
#[test]
fn arch_word_operator_at_last_line_deletes_the_last_char() {
    let mut f = Fixture::new("a\n");
    f.feed(["d", "w"]);
    // the oracle's `[""]` is one empty row, i.e. b"\n" — the break survives a
    // charwise delete
    assert_eq!(
        f.text(),
        "\n",
        "P11: dw on a one-word buffer empties the row"
    );
    assert_eq!(
        unnamed(&f),
        Some(("a".to_owned(), RegisterKind::Charwise)),
        "P11: register 'a'"
    );

    let mut f = Fixture::at("ab\ncd\n", 1, 1);
    f.feed(["d", "w"]);
    assert_eq!(
        f.text(),
        "ab\nc\n",
        "Q03: dw on the last row's 'd' deletes it"
    );
    assert_eq!(
        f.cursor(),
        3,
        "Q03: cursor stays at the deletion point (2,1)"
    );
    assert_eq!(
        unnamed(&f),
        Some(("d".to_owned(), RegisterKind::Charwise)),
        "Q03: register 'd'"
    );

    let mut f = Fixture::at("b\na\n", 1, 0);
    f.feed(["d", "w"]);
    assert_eq!(
        f.text(),
        "b\n\n",
        "Q04: dw on the last row's 'a' empties it"
    );

    let mut f = Fixture::new("a b\n");
    f.feed(["d", "2", "w"]);
    assert_eq!(f.text(), "\n", "Q12: d2w spans to the end of the buffer");
    assert_eq!(
        unnamed(&f),
        Some(("a b".to_owned(), RegisterKind::Charwise)),
        "Q12: register 'a b'"
    );
}

// ---------------------------------------------------------------------------
// F1 — visual `p`/`P` with an empty register must still delete the selection
// ---------------------------------------------------------------------------

/// vim `nv_put_opt` (src/normal.c:7406-7465): with `VIsual_active` the selected
/// text is deleted FIRST (`cap->cmdchar = 'd'; nv_operator(cap);
/// do_pending_operator(...)`) and only then `do_put` reports E353 and pastes
/// nothing (the E353 comes from src/register.c). So the selection is GONE and
/// the mode returns to normal. The engine early-returns on the unset register
/// (`src/state/mod.rs:6173` for `PutReplace` = `p`, `src/state/mod.rs:6103` for
/// `PutReplaceKeep` = `P`, `src/state/mod.rs:5815` for
/// `block_put_replace_impl`), leaving the buffer untouched AND still in Visual
/// mode with the selection alive — a mode/selection/buffer mismatch for the
/// host. The comment at `src/state/mod.rs:6171-6172` states the wrong rule
/// outright: "an unset register: vim reports E353 and leaves the selection
/// INTACT — delete-then-nothing would lose it".
///
/// This also falsifies NOTES.md "Round 4 fix #7" (and the pin
/// `tests/parity_round4.rs:270`), which claims vim keeps the selection.
///
/// oracle (buffer `aa\nbb\ncc\n`, cursor 1,1; `-s` channel):
///   P01 `<C-v>jjp` -> `["a","b","c"]`, mode `n`, E353, reg `"` = blockwise `a\nb\nc`
///   P02 `vjp`      -> `["b","cc"]`,     mode `n`, reg `"` = charwise `aa\nb`
///   P03 `Vp`       -> `["bb","cc"]`,    mode `n`, reg `"` = linewise `aa\n`
///   H01 `<C-v>jjP` -> `["a","b","c"]`,  mode `n`, E353, reg `"` stays EMPTY
///   H03 `<C-v>jj"ap` -> `["a","b","c"]`, E353 "register a", reg `"` blockwise `a\nb\nc`
/// engine: buffer unchanged in all five, mode still `V-BLOCK`/`VISUAL`/`V-LINE`,
/// `visual_selection()` still live, registers untouched.
#[test]

fn arch_visual_put_with_empty_register_still_deletes_selection() {
    // P01 blockwise: the block is deleted, the paste contributes nothing
    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["<C-v>", "j", "j", "p"]);
    assert_eq!(f.text(), "a\nb\nc\n", "P01: vim deletes the block first");
    assert!(
        !matches!(f.vim.mode(), Mode::Visual { .. }),
        "P01: vim ends in normal mode, engine is stuck in {:?}",
        f.vim.mode_indicator()
    );
    assert_eq!(f.vim.visual_selection(), None, "P01: no live selection");
    assert_eq!(
        unnamed(&f),
        Some(("a\nb\nc".to_owned(), RegisterKind::Blockwise)),
        "P01: the deleted block lands in the unnamed register"
    );

    // P02 charwise
    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["v", "j", "p"]);
    assert_eq!(f.text(), "b\ncc\n", "P02: vim deletes 'aa\\nb' then E353");
    assert!(is_normal(&f), "P02: normal mode after the failed put");

    // P03 linewise
    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["V", "p"]);
    assert_eq!(f.text(), "bb\ncc\n", "P03: the selected row is deleted");

    // H01 `P` (keep_registers arm): same delete-then-nothing shape
    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["<C-v>", "j", "j", "P"]);
    assert_eq!(f.text(), "a\nb\nc\n", "H01: P also deletes the block");
    assert!(is_normal(&f), "H01: normal mode");

    // H03 named-but-unset register: still deletes, and names the register in E353
    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["<C-v>", "j", "j", "\"", "a", "p"]);
    assert_eq!(
        f.text(),
        "a\nb\nc\n",
        "H03: `\"a` being empty does not save the block"
    );
    assert!(
        f.host
            .statuses
            .iter()
            .any(|s| s.contains("E353") && s.contains('a')),
        "H03: E353 names register a; statuses = {:?}",
        f.host.statuses
    );
}

// ---------------------------------------------------------------------------
// F2 — `'[` / `']` are set the moment a buffer is read
// ---------------------------------------------------------------------------

/// vim seeds the operator marks during file input: `src/fileio.c:2641-2644`
/// sets `b_op_start.lnum = from + 1` / `b_op_end.lnum = to` before the buffer is
/// ever touched, so a freshly read buffer already answers `` `[ ``/`` `] ``
/// (`:enew` clears them again — they belong to the READ, not to an operator).
/// The engine has no seeding at all (`src/marks.rs::resolve` only knows what an
/// edit wrote), so the very first `` `] `` on a host-loaded buffer reports
/// `E20: Mark '] not set` and the motion dies.
///
/// oracle (buffer `aa\nbb\ncc\ndd\nee\n`, cursor 3,1):
///   s1 `:echo line("'[") ":" col("'[") " .. " line("']") ":" col("']")`
///     -> `OPMARKS 1:1 .. 5:1`
///   P19 `` `]x ``  -> `["aa","bb","cc","dd","e"]` (jump to 5:1, delete `e`)
///   Q01 ``d`]``   -> `["aa","bb","e"]`, reg `"` charwise `e`, reg `1` linewise `cc\ndd\n`
///   Q02 `` `[x``  -> `["a","bb","cc","dd","ee"]` (jump to 1:1, delete `a`)
/// engine: P19/Q01/Q02 all report `E20: Mark '[/'] not set`, no motion, no
/// delete; `marks.resolve('[')` and `resolve(']')` are `None`.
///
/// Harness note: the crate exposes no "buffer loaded" hook (hosts build a
/// `VimState` and hand over the text), so `Fixture::new(text)` stands in for
/// "vim just read this file" — which is exactly the state vim seeds the marks
/// in. The last two blocks are the behavior-level repro and do not depend on
/// that proxy.
#[test]
#[ignore = "F2: no buffer-load hook seeds '[/']"]
fn arch_operator_marks_are_seeded_on_a_loaded_buffer() {
    // the state-level claim: a loaded buffer already knows its read range
    let f = Fixture::new("aa\nbb\ncc\ndd\nee\n");
    assert_eq!(
        f.vim.marks.resolve('[', &f.buf),
        Some(0),
        "vim: `'[` = 1:1 after reading a file (fileio.c:2641)"
    );
    assert_eq!(
        f.vim.marks.resolve(']', &f.buf),
        Some(12),
        "vim: `']` = 5:1 (the last line of the read range); engine offset for 5:1 is 12"
    );

    // the behavioral claims, one per mark
    let mut f = Fixture::at("aa\nbb\ncc\ndd\nee\n", 2, 0);
    f.feed(["d", "`", "]"]);
    assert_eq!(f.text(), "aa\nbb\nee\n", "Q01: d`] deletes lines 3-4");
    assert_eq!(f.cursor(), 6, "Q01: cursor parks on the new line 3 (3:1)");
    assert_eq!(
        unnamed(&f),
        Some(("cc\ndd\n".to_owned(), RegisterKind::Linewise)),
        "Q01: linewise register over the read range"
    );

    let mut f = Fixture::at("aa\nbb\ncc\ndd\nee\n", 2, 0);
    f.feed(["`", "[", "x"]);
    assert_eq!(
        f.text(),
        "a\nbb\ncc\ndd\nee\n",
        "Q02: `[ jumps to 1:1 and x deletes one 'a'"
    );
    assert_eq!(f.cursor(), 0, "Q02: cursor at 1:1");

    let mut f = Fixture::at("aa\nbb\ncc\ndd\nee\n", 2, 0);
    f.feed(["`", "]", "x"]);
    assert_eq!(
        f.text(),
        "aa\nbb\ncc\ndd\ne\n",
        "P19: `] jumps to 5:1 and x deletes one 'e'"
    );
    assert_eq!(f.cursor(), 12, "P19: cursor at 5:1");
}

// ---------------------------------------------------------------------------
// F4 — sentence objects: register text/kind, not (only) the buffer
// ---------------------------------------------------------------------------

/// vim's `current_search()` (src/search.c) reports FAIL when the sentence end
/// lands on the line tail, so a single-line sentence clamps to the last
/// character and the newline never enters the operated text; and when the
/// sentence DOES run over row breaks the operator range becomes LINewise
/// (`getregtype('"') == "V"`). The engine's `find_term` fallback
/// (`src/objects.rs:145-150`) keeps searching into the following rows, so
/// `dis`/`das` produce
///   * a charwise register whose text ends in `\n` (single-row sentence), and
///   * a CHARWISE register where vim's is LINEWISE (cross-row sentence), which
///     then changes every downstream put.
///
/// oracle (buffer `aaa\n`, cursor 1,1): R21 `dis` -> `getline(1,'$')==[""]`,
///   reg `"` = `aaa` type `'v'`; R23 `dis"ap` -> same register, E353 for `a`;
///   G02 `das` -> identical.
/// engine: reg `"` = `aaa\n` type charwise (buffer state matches vim's —
/// `[""]` is the engine's `"\n"`).
///
/// oracle (buffer `aa\nbb\ncc\n`, cursor 1,1): K01 `disP` ->
///   `["aa","bb","cc",""]`, reg `"` = `aa\nbb\ncc\n` type `'V'`.
/// engine: `disP` -> `aa\nbb\ncc\n` (3 rows), reg type charwise.
#[test]
fn arch_sentence_object_register_text_and_kind() {
    let mut f = Fixture::new("aaa\n");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aaa".to_owned(), RegisterKind::Charwise)),
        "R21: dis must not pull the newline into the charwise register"
    );
    // the oracle's `[""]` is one empty row, i.e. b"\n" — a CHARWISE delete
    // leaves the break behind (`dd` on the same buffer is what writes 0 bytes;
    // measured: vim `dis` -> 1 byte, vim `dd` -> 0 bytes)
    assert_eq!(f.text(), "\n", "R21: the row survives as one empty line");

    let mut f = Fixture::new("aaa\n");
    f.feed(["d", "a", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aaa".to_owned(), RegisterKind::Charwise)),
        "G02: das, same shape"
    );

    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["d", "i", "s"]);
    assert_eq!(
        unnamed(&f),
        Some(("aa\nbb\ncc\n".to_owned(), RegisterKind::Linewise)),
        "K01: a cross-row sentence is a LINWISE delete in vim (regtype 'V')"
    );

    let mut f = Fixture::new("aa\nbb\ncc\n");
    f.feed(["d", "i", "s", "P"]);
    assert_eq!(
        f.text(),
        "aa\nbb\ncc\n\n",
        "K01: disP pastes the linewise register -> 4 rows (engine keeps 3)"
    );
}

// ---------------------------------------------------------------------------
// F9 — `g?` is an operator in vim; the engine falls into the search prompt
// ---------------------------------------------------------------------------

/// `src/tables.rs:462-466` registers `gu`/`gU`/`g~`/`gq`/`gw` as operators and
/// there is no `Operator::Rot13` (`src/ops.rs:20-45`), so after `g` the `?` is
/// not consumed as an operator: it reaches the `?`-backwards-search builtin and
/// the engine parks in `Mode::CommandLine`, waiting for a pattern. Besides the
/// missing rot13, that STOLEN keystroke corrupts the search state: the pattern
/// typed to escape the prompt overwrites `@/` (and the next `n`/`//` searches
/// for it).
///
/// oracle: P17 `g?l` on `aaa\nbbb\n` -> `naa\nbbb\n`, mode `n`;
///   K04 `g?l` on `abcdef\nghi\n` -> `nbcdef\nghi\n`;
///   P18 `g?G` on `aaa\nbbb\n` -> `nnn\nooo\n` (motion `G` = whole buffer);
///   Q05 `/b<CR>g?G<CR>` -> `["aaa","ooo"]`, `@/` STILL `b`, no E486.
/// engine: P17/P18 -> `mode=CMDLINE`, buffer untouched; Q05 -> E486 "Pattern not
/// found: G" and `@/` = `G`.
#[test]
#[ignore = "F9: g? is not registered as an operator"]
fn arch_g_rot13_is_an_operator() {
    let mut f = Fixture::new("aaa\nbbb\n");
    f.feed(["g", "?", "l"]);
    assert_eq!(f.text(), "naa\nbbb\n", "P17: g?l rot13s one character");
    assert!(
        is_normal(&f),
        "P17: must not fall into a prompt; engine mode = {}",
        f.vim.mode_indicator()
    );

    let mut f = Fixture::new("aaa\nbbb\n");
    f.feed(["g", "?", "G"]);
    assert_eq!(f.text(), "nnn\nooo\n", "P18: g?G rot13s the buffer");

    // the collateral damage: @/ must survive
    let mut f = Fixture::new("aaa\nbbb\n");
    f.feed(["/", "b", "<CR>"]);
    f.feed(["g", "?", "G"]);
    f.feed(["<CR>"]);
    let slash = f
        .vim
        .registers
        .lock()
        .unwrap()
        .get('/')
        .cloned()
        .map(|r| r.text);
    assert_eq!(slash.as_deref(), Some("b"), "Q05: g? must not overwrite @/");
    assert_eq!(f.text(), "aaa\nooo\n", "Q05: and it must rot13, not search");
    assert!(
        !f.host.statuses.iter().any(|s| s.contains("E486")),
        "Q05: engine statuses = {:?}",
        f.host.statuses
    );
}

// ---------------------------------------------------------------------------
// F11 — visual `l`/`<Space>`/count-`v` never step onto the line break
// ---------------------------------------------------------------------------

/// The other half of `nv_right`: `past_line = VIsual_active && *p_sel != 'o'`
/// (normal.c:3827) — inside Visual mode the motion is allowed to reach the
/// position ONE PAST the last character (the newline), which is how vim selects
/// a line break and joins rows with `x`. `'selection'` is `inclusive` by default,
/// so this is the ordinary config, not an option trick. The engine's
/// `Motion::Right` (src/motions.rs:266-285, `Some(next) if next < end`) clamps at
/// the last character in EVERY mode, so a visual `l` at EOL silently stops and
/// the break can never be selected — the same root cause as F7 but a different
/// user-visible failure (rows that refuse to join).
///
/// oracle: J01 `vlx` on `a\nb\n` -> `["b"]`, reg `"` = `a\n` charwise;
///   O04 `v6lx` on `abcdef\nghi\n` -> `["ghi"]`, reg `abcdef\n`;
///   D03 `4vx` on `ab\ncd\n` -> `["cd"]`, reg `ab\n`;
///   Q21 `v2lx` on `ab\ncd\n` -> `["cd"]`, reg `ab\n`.
///   (J04 `2vx` -> `["","cd"]` reg `ab` and O01-O03 `v3l..v5l` DO agree: no
///   break-crossing is required there.)
/// engine: J01 -> `\nb\n` reg `a`; O04 -> `\nghi\n` reg `abcdef`;
///   D03 -> `\ncd\n` reg `ab`; Q21 -> same as D03.
#[test]
fn arch_visual_l_can_select_the_line_break() {
    let mut f = Fixture::new("a\nb\n");
    f.feed(["v", "l", "x"]);
    assert_eq!(f.text(), "b\n", "J01: vlx on a 1-char row joins the rows");
    assert_eq!(
        unnamed(&f),
        Some(("a\n".to_owned(), RegisterKind::Charwise)),
        "J01: the selection covers the newline"
    );

    let mut f = Fixture::new("ab\ncd\n");
    f.feed(["v", "2", "l", "x"]);
    assert_eq!(f.text(), "cd\n", "Q21: v2lx reaches past EOL");

    let mut f = Fixture::new("abcdef\nghi\n");
    f.feed(["v", "6", "l", "x"]);
    assert_eq!(f.text(), "ghi\n", "O04: v6lx deletes 'abcdef' + the break");
    assert_eq!(
        unnamed(&f),
        Some(("abcdef\n".to_owned(), RegisterKind::Charwise)),
        "O04: register keeps the newline"
    );

    let mut f = Fixture::new("ab\ncd\n");
    f.feed(["4", "v", "x"]);
    assert_eq!(f.text(), "cd\n", "D03: 4vx counts the break as a position");
    assert_eq!(
        unnamed(&f),
        Some(("ab\n".to_owned(), RegisterKind::Charwise)),
        "D03: register 'ab\\n'"
    );
}

/// CONTROL (passes today): `2vx` needs no newline position, so the engine and
/// vim agree on the span, and the mode/selection teardown is clean. Kept so a
/// F7/F11 fix cannot regress the shape that already works.
#[test]
fn arch_count_visual_leaves_no_selection() {
    let mut f = Fixture::new("ab\ncd\nef\n");
    f.feed(["2", "v", "x"]);
    assert_eq!(f.text(), "\ncd\nef\n", "Q26: 2vx deletes just 'ab'");
    assert_eq!(f.vim.visual_selection(), None);
    assert_eq!(
        unnamed(&f).map(|(t, _)| t),
        Some("ab".to_owned()),
        "Q26: reg `\"` = 'ab'"
    );
    assert!(is_normal(&f), "Q26: back in normal mode");
}

// ---------------------------------------------------------------------------
// F6 — `:map` / `:noremap` / `:abbrev` family reports E492  (NEEDS SECOND LOOK)
// ---------------------------------------------------------------------------

/// Mappings exist only through the rc file (`src/config.rs:202-253`), and there
/// is no `:map`/`:noremap`/`:map!`/`:abbrev`/`:iabbrev`/`:unmap` verb in
/// `src/cmdline/mod.rs`, so the whole family reports
/// `E492: Not an editor command`. vim installs them from the command line.
///
/// FLAGGED FOR REVIEW, not asserted as a bug: NOTES divergence #12 documents
/// `:g`/`:normal`/functions/autocmd as the deliberate E492 set, and
/// `:map`/`:abbrev` are NOT in it; NOTES:2213 even discusses `:map j gj` as if
/// the verb existed. Either the ledger gains an entry or the verbs get built.
///
/// oracle (buffer `aa\nbb\ncc\n`, cursor 1,1, keys `jjQ` after the definition):
///   a1 `:map Q x`     -> `["aa","bb","c"]` (Q fired as `x`, reg `"` = `c`)
///   a2 `:noremap Q x` -> `["aa","bb","c"]`
///   a3 no definition  -> `["aa","bb","cc"]` (control: `Q` alone is Ex mode/no-op)
///   V01 `:map Q x` + `0GQ` on `abc\ndef\n` -> `["abc","ef"]`
///   U03 `:iabbrev foo bar` then insert ` foo ` -> `" bar x"`
/// engine: every spelling -> `E492: Not an editor command: map Q x` and the
///   mapping is simply absent; U03 -> E492, insert yields `" foo x"`.
#[test]
#[ignore = "F6: the :map family is unimplemented (rc-only mappings)"]
fn arch_ex_map_installs_a_normal_mode_mapping() {
    let mut f = Fixture::new("abc\ndef\n");
    ex(&mut f, "map Q x");
    assert!(
        !f.host.statuses.iter().any(|s| s.contains("E492")),
        "V01: vim accepts `:map` from the command line; statuses = {:?}",
        f.host.statuses
    );
    f.feed(["0", "G", "Q"]);
    assert_eq!(f.text(), "abc\nef\n", "V01: Q expands to x and deletes 'd'");
}

/// `:iabbrev` is the insert-mode half of the same missing verb family.
///
/// oracle U03: `:iabbrev foo bar` then `I foo <Esc>` on `x\n` -> `" bar x"`
///   (the typed `foo` expanded when the trailing space was typed);
///   U04 without the abbrev -> `" foo x"`.
/// engine U03: `E492: Not an editor command: iabbrev foo bar`, buffer `" foo x"`.
#[test]
#[ignore = "F6: :iabbrev is unimplemented"]
fn arch_ex_iabbrev_expands_in_insert_mode() {
    let mut f = Fixture::new("x\n");
    ex(&mut f, "iabbrev foo bar");
    assert!(
        !f.host.statuses.iter().any(|s| s.contains("E492")),
        "U03: vim accepts `:iabbrev`; statuses = {:?}",
        f.host.statuses
    );
    f.feed(["I", " "]);
    f.type_text("foo ");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), " bar x\n", "U03: 'foo' expanded to 'bar'");
}

/// `:noremap` belongs to the same missing verb set.
/// oracle: `:noremap Q x` + `0GQ` deletes `d` (same evidence class as V01,
/// sampled with the `-s` channel); engine: E492 for every spelling.
///
/// (`:unmap` is deliberately not asserted here: in vim an UNMAPPED `Q` is `gQ`,
/// "go to Ex mode", so the post-unmap shape is a different probe.)
#[test]
#[ignore = "F6: :noremap/:unmap are unimplemented"]
fn arch_ex_noremap_unmap_verbs_exist() {
    // a2: buffer `aa\nbb\ncc\n`, cursor 1,1, `jjQ` -> `["aa","bb","c"]`
    let mut f = Fixture::new("aa\nbb\ncc\n");
    ex(&mut f, "noremap Q x");
    f.feed(["j", "j", "Q"]);
    assert_eq!(
        f.text(),
        "aa\nbb\nc\n",
        "a2: :noremap Q x installed the map"
    );
    assert_eq!(
        unnamed(&f),
        Some(("c".to_owned(), RegisterKind::Charwise)),
        "a2: reg `\"` = 'c' from the mapped x"
    );

    // a3 control: without the definition the same keys must NOT delete
    let mut g = Fixture::new("aa\nbb\ncc\n");
    g.feed(["j", "j", "Q"]);
    assert_eq!(g.text(), "aa\nbb\ncc\n", "a3 control: Q alone is not x");
}

// ---------------------------------------------------------------------------
// F12 — a linewise register taken from a line with no trailing newline is
// stored WITHOUT vim's mandatory line terminator
// ---------------------------------------------------------------------------

fn reg_text(f: &Fixture, name: char) -> Option<(String, RegisterKind)> {
    f.vim
        .registers
        .lock()
        .unwrap()
        .get(name)
        .cloned()
        .map(|r| (r.text.clone(), r.kind))
}

/// vim's MLINE contract: a linewise register's text always ends with the
/// terminator `\n` of its last line — even when that line had NO newline in the
/// buffer (`:set noeol` file, or a never-written buffer). 9.1 oracle, workbooks
/// `/tmp/vp3/{reg,f12,f12c,f12d,u}.tsv`:
///   `dd` on `a`                -> `"` = `"a\n"` `'V`   (G001/L005)
///   `Y`  on `abc`              -> `"` = `"abc\n"` `'V`  (L004/Q002)
///   `Y`  on `abc\ndef` @2:1    -> `"` = `"def\n"` `'V`  (L001/N005)
///   `jY` on `a\nb\nc`          -> `"` = `"c\n"` `'V`    (N003)
///   `"add` on `a\rb\r`         -> `a` = `"a\rb\r\n"` `'V` (G006)
/// and `:registers` RENDERS it (`l  ""  def^J`), so this is user-visible state,
/// not an internal encoding choice.
///
/// The engine stores the raw buffer slice: `yank_span` (src/ops.rs:768) and
/// `delete_span` (src/ops.rs:564) hand `ctx.buf.slice(span)` straight to
/// `store_yank`/`store_delete` (src/registers.rs:361 / :387) tagged
/// `RegisterKind::Linewise`. `put_data` hides the gap on ONE path by pushing the
/// `\n` before repeating (src/ops.rs:1401, whose own comment admits the storage
/// side is "bare"), so plain `Yp` looks correct — while `:reg`, `getreg`-style
/// readers, register append and insert-mode `<C-r>` all see the truncated text.
#[test]
fn arch_linewise_register_keeps_the_line_terminator() {
    let mut f = Fixture::at("abc\ndef", 1, 0);
    f.feed(["\"", "a", "Y"]);
    assert_eq!(
        reg_text(&f, 'a'),
        Some(("def\n".to_owned(), RegisterKind::Linewise)),
        "U001/L001: linewise yank of a newline-less row stores \"def\\n\""
    );

    let mut f = Fixture::at("abc\ndef", 1, 0);
    f.feed(["Y"]);
    assert_eq!(
        unnamed(&f),
        Some(("def\n".to_owned(), RegisterKind::Linewise)),
        "L001: same through the unnamed register"
    );

    let mut f = Fixture::new("a");
    f.feed(["d", "d"]);
    assert_eq!(
        unnamed(&f),
        Some(("a\n".to_owned(), RegisterKind::Linewise)),
        "L005: dd on a one-row noeol buffer stores \"a\\n\" (and the ring copy)"
    );

    let mut f = Fixture::new("a\rb\r");
    f.feed(["\"", "a", "d", "d"]);
    assert_eq!(
        reg_text(&f, 'a'),
        Some(("a\rb\r\n".to_owned(), RegisterKind::Linewise)),
        "G006: a CR-only buffer (no \\n anywhere) still gets the terminator"
    );
}

/// F12's user-visible damage: insert-mode `<C-r>` inserts a linewise register
/// VERBATIM, and the terminator is what makes it SPLIT the row.
/// 9.1 oracle U001 — buffer `abc\ndef` (noeol), cursor 2:1, keys
///   `"aY` `i` `<CR>` `i` `<C-r>a` `<Esc>`  ->  `["abc","","idef","def"]`
/// Engine -> `["abc","","idefdef"]` (one row short, text glued together).
///
/// NOTES.md's falsification list records "insert `<C-r>` pasting a linewise
/// register inserts the text verbatim (the register's trailing `\n` splits
/// lines) — consistent", but every case behind that line had a real newline in
/// the buffer, so the noeol shape was never probed.
#[test]
fn arch_insert_ctrl_r_of_noeol_linewise_register_splits_the_line() {
    let mut f = Fixture::at("abc\ndef", 1, 0);
    // the printable `i` goes through `type_text`: `Fixture::feed` delivers
    // KEYS, and the host (not the engine) places printable text, so a bare
    // `feed(["i"])` silently dropped it and the case measured the harness
    f.feed(["\"", "a", "Y", "i", "<CR>"]);
    f.type_text("i");
    f.feed(["<C-r>", "a", "<Esc>"]);
    assert_eq!(
        f.text(),
        "abc\n\nidef\ndef",
        "U001: <C-r> of the linewise register adds a row; got {:?}",
        f.text()
    );
    assert_eq!(f.buf.line_count(), 4, "U001: four rows");
}

// ---------------------------------------------------------------------------
// F13 — a host drag-select (`set_visual_range`) is invisible to `'<`/`'>`, so
// Ex ranges either E20 or silently act on the PREVIOUS selection
// ---------------------------------------------------------------------------

/// vim keeps `b_visual.vi_start/vi_end` — the `'<`/`'>` marks, and the range a
/// visual-mode `:` seeds `'<,'>` with — in sync with the LIVE selection. Every
/// path that operates on or ends visual rewrites them from `VIsual`/`w_cursor`
/// (`src/normal.c:1168-1169` in `end_visual_mode_keep_button`, `src/ops.c:4006-4011`
/// in `do_pending_operator`, reached from `nv_colon` -> `nv_operator` when
/// `VIsual_active`). A mouse drag activates visual exactly like a typed motion,
/// so after dragging over rows 2-3, `:d` deletes rows 2-3.
///
/// The engine's host entry point `VimState::set_visual_range`
/// (src/state/mod.rs:3095-3112) sets `mode`, `visual_anchor` and the cursor but
/// NOT `marks.active_visual` — unlike its sibling `set_cursor_offset`
/// (src/state/mod.rs:3081, through `sync_visual_range`, src/state/mod.rs:3124) and unlike
/// `enter_visual` (src/state/mod.rs:3137) or the visual search path
/// (src/cmdline/mod.rs:618). Because `Marks::resolve` reads only `last_visual`
/// for `<`/`>` (src/marks.rs:94-98) and the Ex `'<,'>` range reads
/// `active_visual` first (src/cmdline/mod.rs:2674-2690), a dragged selection is
/// reported to the host through `visual_selection()` yet is unusable:
///   `:d` / `:s` -> `E20: Mark not set`, nothing deleted (vim deletes the rows);
///   with an older visual session, the OLD range is used -> silent wrong-line
///   deletion (the data-loss variant, proven by the second test below).
#[test]
fn arch_host_drag_selection_drives_the_visual_marks() {
    let text = "aa\nbb\ncc\ndd\nee\n";
    let mut f = Fixture::at(text, 1, 0);
    f.vim.set_visual_range(&f.buf, 3, 6); // same geometry as the typed `vj`
    assert_eq!(
        f.vim.visual_selection().map(|(a, b, _)| (a, b)),
        Some((3, 6)),
        "setup: the drag hands the host a live selection"
    );
    assert_eq!(
        f.vim.marks.active_visual(),
        Some((3, 7)),
        "F13: the drag must keep '<,'> in sync (typed vj gives Some((3,7)))"
    );
    f.feed([":", "d", "<CR>"]);
    assert_eq!(
        f.text(),
        "aa\ndd\nee\n",
        "drag + `:d` deletes the dragged rows; got {:?}",
        f.text()
    );
    assert!(
        f.host.statuses.iter().all(|s| !s.contains("E20")),
        "no E20 while a selection is live; statuses={:?}",
        f.host.statuses
    );
}

/// The silent half of F13: a drag taken AFTER an earlier visual session leaves
/// `last_visual` pointing at the OLD rows, so `:d` deletes lines the user never
/// selected. Nothing is reported — the wrong text just disappears.
#[test]
fn arch_host_drag_after_previous_visual_uses_the_live_range() {
    let text = "aa\nbb\ncc\ndd\nee\n";
    let mut f = Fixture::new(text);
    f.feed(["v", "i", "w", "<Esc>"]); // earlier charwise selection on row 1
    assert!(
        f.vim.marks.last_visual.is_some(),
        "setup: a previous visual range exists"
    );
    f.vim.set_visual_range(&f.buf, 6, 10); // live selection: rows 3-4
    assert_eq!(
        f.vim.visual_selection().map(|(a, b, _)| (a, b)),
        Some((6, 10)),
        "setup: the live range is cc/dd"
    );
    f.feed([":", "d", "<CR>"]);
    assert_eq!(
        f.text(),
        "aa\nbb\nee\n",
        "F13: `:d` must act on the live (dragged) range, not the stale one; got {:?}",
        f.text()
    );
}
