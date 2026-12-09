//! Regression tests from the 2026-11 review pass #3.
//!
//! Every test pins a behavior re-verified against real vim 9.1 before the
//! fix (the `-es` typeahead channel LIES on some shapes — the cross-line
//! `i(` matrix was PTY-verified, see the per-test notes).

mod common;

use common::{edit, Fixture};
use vimcore::key::Key;
use vimcore::state::CtxRo;
use vimcore::tck::TckHostRo;

// ---- i( / i{ inner block: the cross-line shape matrix ----------------------
//
// vim's current_block (textobject.c): the start is one char past the open
// bracket (incl skips the line break when the open ends the line), the end
// walks back from the close over its leading indent (arming `sol`), and the
// sol end takes the do_pending_operator column-1 adjustment (linewise when
// the start sits at/before its first non-blank, otherwise inclusive at the
// previous line's last char). PTY oracle A1-A11.

#[test]
fn inner_block_close_at_column_zero_deletes_content_only() {
    // A1: `di(` on "x = (foo" + ")" deletes just "foo" — both rows survive.
    // The old branch (a close-in-column-0 condition) deleted NOTHING here.
    let f = edit("x = (foo\n)\n", 0, 4, &["d", "i", "("]);
    assert_eq!(
        f.text(),
        "x = (\n)\n",
        "PTY A1: di( deletes 'foo', rows kept"
    );
    assert_eq!(f.cursor(), 4, "vim: the cursor parks at the deletion point");

    // A3: an indented close arms `sol` the same way.
    let f = edit("x = (foo\n  )\n", 0, 4, &["d", "i", "("]);
    assert_eq!(
        f.text(),
        "x = (\n  )\n",
        "PTY A3: di( deletes 'foo', indent kept"
    );
}

#[test]
fn inner_block_open_at_line_end_deletes_to_close_line() {
    // A2: the open ends its line → the start skips the line break; the close
    // is mid-line → no sol, inclusive span "  foo".
    let f = edit("x = (\n  foo)\n", 0, 4, &["d", "i", "("]);
    assert_eq!(
        f.text(),
        "x = (\n)\n",
        "PTY A2: di( deletes '  foo', rows kept"
    );
}

#[test]
fn inner_block_both_brackets_mid_line_joins() {
    // A4: neither bracket at a line boundary → the span covers the newline.
    let f = edit("x = (foo\nbar)\n", 0, 4, &["d", "i", "("]);
    assert_eq!(f.text(), "x = ()\n", "PTY A4: di( joins the rows");
}

#[test]
fn inner_block_brackets_on_own_lines_promotes_linewise() {
    // A5: the start lands at column 0 at/before its first non-blank → the
    // column-1 adjustment promotes the span to LINEWISE over the middle.
    let f = edit("(\nfoo\n)\n", 0, 0, &["d", "i", "("]);
    assert_eq!(f.text(), "(\n)\n", "PTY A5: di( removes the middle line");

    // B-15 (audit5): `di[` on the multi-line shape keeps the same promotion.
    let f = edit(" \n[\none [two]\nthre\n]\n", 2, 3, &["d", "i", "["]);
    assert_eq!(
        f.text(),
        " \n[\n]\n",
        "B-15: di[ removes the two content lines"
    );
}

#[test]
fn inner_block_empty_pairs_stay_insertable() {
    // A6: `di(` on `(` + `)` deletes nothing (zero-width ON the close line).
    let f = edit("(\n)\n", 0, 0, &["d", "i", "("]);
    assert_eq!(
        f.text(),
        "(\n)\n",
        "PTY A6: the empty cross-line pair is a no-op"
    );

    // A11: the same zero-width shape with the open ending its line.
    let f = edit("x = (\n)\n", 0, 4, &["d", "i", "("]);
    assert_eq!(f.text(), "x = (\n)\n", "PTY A11: di( deletes nothing");

    // `ci(` still inserts between the brackets (on the close line).
    let mut f = edit("x = (\n)\n", 0, 4, &["c", "i", "("]);
    f.type_text("new");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "x = (\nnew)\n", "ci( inserts on the close line");
}

#[test]
fn inner_block_single_line_and_yank_shapes() {
    // A7: the single-line baseline.
    let f = edit("x = (foo bar)\n", 0, 4, &["d", "i", "("]);
    assert_eq!(
        f.text(),
        "x = ()\n",
        "A7: the single-line inner deletes 'foo bar'"
    );

    // yip on A1 yanks "foo" charwise (the range itself, not the rows).
    let mut f = edit("x = (foo\n)\n", 0, 4, &["y", "i", "("]);
    let regs = f.vim.registers.lock().unwrap();
    assert_eq!(
        regs.get('"').map(|r| r.text.clone()),
        Some("foo".into()),
        "PTY A1: yi( yanks 'foo'"
    );
    drop(regs);
    f.feed(["p"]);
    // yi( leaves the cursor ON the yank start ('f', byte 5 — the char after
    // the open bracket), so p inserts after it: PTY `4lyi(p` → "x = (ffoooo"
    assert_eq!(f.text(), "x = (ffoooo\n)\n", "the yanked inner pastes back");
}

// ---- /e±N: the End anchor sits on the match's last character ---------------

#[test]
fn search_end_anchor_offsets_count_from_last_char() {
    // oracle B: "hello worldXXYY", match "world" spans [6,11) — the last
    // char 'd' is byte 10. vim: e+2 → byte 12, e-2 → byte 8, bare e/e+0 →
    // byte 10 (the exclusive-end base + bare-e -1 pairing only masked the
    // bare form; e±N was off by one).
    let f = edit(
        "hello worldXXYY\n",
        0,
        0,
        &["/", "w", "o", "r", "l", "d", "/", "e", "+", "2", "<CR>"],
    );
    assert_eq!(f.cursor(), 12, "/world/e+2 lands on the second X (byte 12)");
    let f = edit(
        "hello worldXXYY\n",
        0,
        0,
        &["/", "w", "o", "r", "l", "d", "/", "e", "-", "2", "<CR>"],
    );
    assert_eq!(f.cursor(), 8, "/world/e-2 lands on 'r' (byte 8)");
    let f = edit(
        "hello worldXXYY\n",
        0,
        0,
        &["/", "w", "o", "r", "l", "d", "/", "e", "<CR>"],
    );
    assert_eq!(f.cursor(), 10, "bare /world/e lands on 'd' (byte 10)");
    let f = edit(
        "hello worldXXYY\n",
        0,
        0,
        &["/", "w", "o", "r", "l", "d", "/", "e", "+", "0", "<CR>"],
    );
    assert_eq!(f.cursor(), 10, "/world/e+0 agrees with the bare form");
}

// ---- search-jump wrap feedback ----------------------------------------------

#[test]
fn search_wrap_reports_bottom_message_and_bells() {
    // PTY n1: `n` wrapping to the first match shows "search hit BOTTOM,
    // continuing at TOP" and beeps. The engine used to wrap silently.
    let mut f = Fixture::new("aaa\nfoo\naaa\n");
    f.feed(["/", "a", "a", "a", "<CR>"]); // lands on the line-3 match
    f.feed(["n"]); // wrap to the line-1 match
    assert_eq!(f.cursor(), 0, "the wrap lands on the first match");
    assert_eq!(
        f.host.statuses.last().map(String::as_str),
        Some("search hit BOTTOM, continuing at TOP"),
        "vim: the wrap shows the BOTTOM/TOP message"
    );
    assert!(f.host.bells >= 1, "vim: the wrap beeps");
}

// ---- * on punctuation: vim's two-pass ident probe ---------------------------

#[test]
fn star_on_punctuation_finds_the_next_word_first() {
    // PTY F1: `*` on the `!` of "foo !!! bar" searches \<bar\> and jumps to
    // bar — the old stop-at-first-non-blank searched the single `!`.
    let f = edit("foo !!! bar\n", 0, 4, &["*"]);
    assert_eq!(f.cursor(), 8, "F1: * jumps to 'bar' (byte 8)");
}

#[test]
fn star_without_a_word_ahead_takes_the_nonblank_run() {
    // PTY F2: `foo !!!` — no word ahead → the run `!!!` is the pattern. The
    // old code searched `!` alone, so `n` walked the run one char at a time.
    let f = edit("foo !!!\nzzz !!!\n", 0, 4, &["*"]);
    assert_eq!(f.cursor(), 12, "F2: * jumps to the next `!!!` run");
    let f = edit("foo !!!\nzzz !!!\n", 0, 4, &["*", "n"]);
    assert_eq!(f.cursor(), 4, "F2: n wraps back to the first run");

    // a single occurrence: the wrap lands back on the run WITH the wrap
    // feedback (PTY F2: cursor stays, bell)
    let mut f = Fixture::new("foo !!!\n");
    f.feed(["4", "l", "*"]);
    assert_eq!(
        f.cursor(),
        4,
        "F2: the wrapped match is the cursor's own run"
    );
    assert!(f.host.bells >= 1, "F2: the wrap beeps");
}

// ---- "add: the numbered ring shifts for explicit registers too --------------

#[test]
fn named_register_big_delete_shifts_the_numbered_ring() {
    // oracle C: `"add` → @1 = "aaa\n" AND @a = "aaa\n" (the shift condition
    // is motion-type/size based, independent of the register name);
    // `"bdd` then shifts @2 = "aaa\n", @1 = "bbb\n". The engine used to
    // skip the ring entirely for named registers.
    let mut f = Fixture::new("aaa\nbbb\nccc\n");
    f.feed(["\"", "a", "d", "d"]);
    let regs = f.vim.registers.lock().unwrap();
    assert_eq!(
        regs.get('1').map(|r| r.text.clone()),
        Some("aaa\n".into()),
        "C1: \"add writes @1"
    );
    assert_eq!(
        regs.named_text('a'),
        Some("aaa\n".into()),
        "C1: \"add writes @a"
    );
    assert_eq!(
        regs.get('-').map(|r| r.text.clone()),
        None,
        "C1: a named delete writes no small-delete"
    );
    drop(regs);

    let mut f = Fixture::new("aaa\nbbb\nccc\n");
    // after `"add` the buffer is bbb/ccc, so `j` reaches the "ccc" row —
    // oracle C2: @1 = "ccc\n" (newest), @2 = "aaa\n" (shifted)
    f.feed(["\"", "a", "d", "d", "j", "\"", "b", "d", "d"]);
    let regs = f.vim.registers.lock().unwrap();
    assert_eq!(
        regs.get('2').map(|r| r.text.clone()),
        Some("aaa\n".into()),
        "C2: the ring shifted"
    );
    assert_eq!(
        regs.get('1').map(|r| r.text.clone()),
        Some("ccc\n".into()),
        "C2: @1 holds the newest delete"
    );
    drop(regs);
}

#[test]
fn d_sentence_and_star_write_the_numbered_ring() {
    // oracle E: `d)` and `d*` are use_reg_one motions — the ring shifts AND
    // the small-delete register is written (two independent writes).
    let mut f = Fixture::new("Aaa. Bbb.\n");
    f.feed(["d", ")"]);
    let regs = f.vim.registers.lock().unwrap();
    assert_eq!(
        regs.get('1').map(|r| r.text.clone()),
        Some("Aaa. ".into()),
        "E1: d) writes @1"
    );
    assert_eq!(
        regs.get('-').map(|r| r.text.clone()),
        Some("Aaa. ".into()),
        "E1: d) writes @-"
    );
    drop(regs);

    let mut f = Fixture::new("one two one\n");
    f.feed(["d", "*"]);
    let regs = f.vim.registers.lock().unwrap();
    assert_eq!(
        regs.get('1').map(|r| r.text.clone()),
        Some("one two ".into()),
        "E2: d* writes @1"
    );
    assert_eq!(
        regs.get('-').map(|r| r.text.clone()),
        Some("one two ".into()),
        "E2: d* writes @-"
    );
    drop(regs);
}

// ---- insert-mode C-u / C-w: the ins_bs join ---------------------------------

#[test]
fn ctrl_u_and_ctrl_w_join_at_column_zero() {
    // PTY D: `2G0i<C-u><Esc>` / `<C-w>` on ['aaaa','bbbb'] → ['aaaabbbb']
    // (ins_bs "Delete newline!"; the 9.1 backspace default contains eol).
    // The round-30 no-join probes sat on LINE 1, where ins_bs refuses.
    let f = edit(
        "aaaa\nbbbb\n",
        0,
        0,
        &["2", "G", "0", "i", "<C-u>", "<Esc>"],
    );
    assert_eq!(f.text(), "aaaabbbb\n", "D1: C-u joins at column 0");
    let f = edit(
        "aaaa\nbbbb\n",
        0,
        0,
        &["2", "G", "0", "i", "<C-w>", "<Esc>"],
    );
    assert_eq!(f.text(), "aaaabbbb\n", "D2: C-w joins at column 0");

    // D3: line 1 column 0 is the hard refusal (lnum == 1 in ins_bs).
    let f = edit("aaaa\nbbbb\n", 0, 0, &["i", "<C-u>", "<Esc>"]);
    assert_eq!(f.text(), "aaaa\nbbbb\n", "D3: line 1 C-u does not join");
}

#[test]
fn ctrl_u_still_deletes_typed_text_mid_line() {
    // D4: typed text then C-u deletes the typing, not the row. (The insert
    // session's printables are DECLINED to the host, so the typing rides
    // type_text, the same contract the other insert tests use.)
    let mut f = edit("aaaa\nbbbb\n", 0, 0, &["2", "G", "0", "i"]);
    f.type_text("ab");
    f.feed(["<C-u>", "<Esc>"]);
    assert_eq!(f.text(), "aaaa\nbbbb\n", "D4: C-u deletes the typed 'ab'");
}

// ---- blockwise d / c mirror the host clipboard ------------------------------

#[test]
fn block_delete_and_change_sync_the_clipboard() {
    // D-1: the block `d`/`c` arms route through store_block_rows, which now
    // mirrors `"+` into the host clipboard like their D/C/yank siblings.
    let mut f = Fixture::new("abc\ndef\nghi\n");
    f.feed(["\"", "+", "<C-v>", "j", "l", "l", "d"]);
    assert_eq!(
        f.host.clipboard.as_deref(),
        Some("abc\ndef"),
        "vim: op_delete mirrors every +-register write (blockwise too)"
    );

    let mut f = Fixture::new("abc\ndef\nghi\n");
    f.feed(["\"", "+", "<C-v>", "j", "l", "l", "c"]);
    assert_eq!(
        f.host.clipboard.as_deref(),
        Some("abc\ndef"),
        "block c stores the deleted rows and mirrors the clipboard"
    );
}

// ---- undo/redo mark-restore pairing ------------------------------------------
//
// The restore parks a mark on its line's LAST character (the documented 9.1
// oracle: `ma dd u` on "  foo" → getpos("'a") = (1,5), the trailing 'o').

#[test]
fn mark_restore_pairing_survives_undo_redo_cycles() {
    // audit E4 cycle: `ma x u <C-r> u` — the redo unsets the mark, the next
    // undo restores it again.
    let mut f = Fixture::new("abcd\n");
    f.feed(["m", "a", "x", "u"]);
    assert_eq!(
        f.vim.marks.get('a'),
        Some(3),
        "u restores mark a (line's last char)"
    );
    f.feed(["<C-r>"]);
    assert_eq!(f.vim.marks.get('a'), None, "<C-r> unsets the restored mark");
    f.feed(["u"]);
    assert_eq!(
        f.vim.marks.get('a'),
        Some(3),
        "the next undo restores it again"
    );
}

#[test]
fn consecutive_undos_restore_the_older_mark_batch() {
    // `ma x j mb x u u` — the second undo must pop the OLDER batch (mark a's
    // pre-edit position), not replay the first batch. The old unconditional
    // take() re-restored b. (A destroyed mark stays SET at its adjusted
    // position until the undo re-parks it — vim keeps marks alive across
    // edits via adjustment.)
    let mut f = Fixture::new("abcd\nefgh\n");
    f.feed(["m", "a", "x", "j", "m", "b", "x", "u"]);
    // the first undo restores the buffer to "bcd\nefgh\n" — line 2's last
    // char 'g' is byte 7 there
    assert_eq!(
        f.vim.marks.get('b'),
        Some(7),
        "the first undo restores b (line 2's last char)"
    );
    assert_eq!(
        f.vim.marks.get('a'),
        Some(0),
        "a stays at its adjusted position (the deletion point)"
    );
    f.feed(["u"]);
    assert_eq!(
        f.vim.marks.get('a'),
        Some(3),
        "the second undo re-parks a at its PRE-EDIT position (the OLDER batch)"
    );
    assert_eq!(f.vim.marks.get('b'), Some(7), "b stays restored");
}

#[test]
fn a_new_edit_kills_the_mark_restore_pairing() {
    // `ma x u <C-r> j mb x u` — the last undo must restore b (the newest
    // destroyed batch), not the stale batch parked by the earlier undo.
    let mut f = Fixture::new("abcd\nefgh\n");
    f.feed(["m", "a", "x", "u"]);
    f.feed(["<C-r>"]); // a unset again; the batch parks for redo
    f.feed(["j", "m", "b", "x"]); // a NEW edit: the pairing dies
    f.feed(["u"]);
    assert_eq!(
        f.vim.marks.get('b'),
        Some(7),
        "the undo after a fresh edit restores the fresh batch (b)"
    );
    assert_eq!(
        f.vim.marks.get('a'),
        None,
        "the stale batch is not replayed"
    );
}

// ---- :set operator forms and numeric literals --------------------------------

#[test]
fn set_operator_forms_compute_on_the_current_value() {
    // J/K probes: ts+=2 → 6 (ts=4 default), ts^=2 → 12, ts+=-2 → 10,
    // ts-=3 → 7 — the operand is a full signed vim number.
    let mut f = Fixture::new("x\n");
    f.feed([":", "s", "e", "t", " ", "t", "s", "+", "=", "2", "<CR>"]);
    assert_eq!(f.vim.options.tabstop, 6, "ts+=2 on the ts=4 default");
    f.feed([":", "s", "e", "t", " ", "t", "s", "^", "=", "2", "<CR>"]);
    assert_eq!(f.vim.options.tabstop, 12, "ts^=2 doubles");
    f.feed([
        ":", "s", "e", "t", " ", "t", "s", "+", "=", "-", "2", "<CR>",
    ]);
    assert_eq!(f.vim.options.tabstop, 10, "ts+=-2 subtracts 2");
    f.feed([":", "s", "e", "t", " ", "t", "s", "-", "=", "3", "<CR>"]);
    assert_eq!(f.vim.options.tabstop, 7, "ts-=3 subtracts 3");
}

#[test]
fn set_value_accepts_hex_octal_binary_literals() {
    // J1-J3/K1-K2 probes: ts=0x10 → 16, ts=010 → 8, ts=09 → 9 (the 0-run
    // with 8/9 falls back to DECIMAL), ts=0b101 → 5.
    let mut f = Fixture::new("x\n");
    f.feed([
        ":", "s", "e", "t", " ", "t", "s", "=", "0", "x", "1", "0", "<CR>",
    ]);
    assert_eq!(f.vim.options.tabstop, 16, "ts=0x10 is hex");
    f.feed([
        ":", "s", "e", "t", " ", "t", "s", "=", "0", "1", "0", "<CR>",
    ]);
    assert_eq!(f.vim.options.tabstop, 8, "ts=010 is octal");
    f.feed([":", "s", "e", "t", " ", "t", "s", "=", "0", "9", "<CR>"]);
    assert_eq!(f.vim.options.tabstop, 9, "ts=09 falls back to decimal");
    f.feed([
        ":", "s", "e", "t", " ", "t", "s", "=", "0", "b", "1", "0", "1", "<CR>",
    ]);
    assert_eq!(f.vim.options.tabstop, 5, "ts=0b101 is binary");
}

#[test]
fn set_operator_error_shapes_quote_the_whole_argument() {
    // PTY K: booleans take no value (E474), a negative result is E487, both
    // quoting the FULL argument; the option is left unchanged.
    let mut f = Fixture::new("x\n");
    f.feed([":", "s", "e", "t", " ", "i", "c", "+", "=", "1", "<CR>"]);
    assert!(f.host.bells >= 1, "ic+=1 is E474: Invalid argument: ic+=1");
    assert!(
        f.host
            .statuses
            .iter()
            .any(|m| m.contains("E474") && m.contains("ic+=1")),
        "the E474 quotes the whole argument"
    );
    f.feed([
        ":", "s", "e", "t", " ", "t", "s", "-", "=", "1", "0", "<CR>",
    ]);
    assert_eq!(f.vim.options.tabstop, 4, "ts-=10 from 4 is refused (E487)");
    assert!(
        f.host
            .statuses
            .iter()
            .any(|m| m.contains("E487") && m.contains("ts-=10")),
        "the E487 quotes the whole argument"
    );
}

#[test]
fn set_operator_overflow_wraps_then_rejects() {
    // Oracle: the operand saturates to i64::MAX while parsed, then vim adds
    // with plain signed arithmetic. `sw=8` + i64::MAX wraps negative → E487;
    // i64::MAX-8 is the largest operand that still lands on a positive value.
    let mut f = Fixture::new("x\n");
    f.feed([
        ":", "s", "e", "t", " ", "s", "w", "+", "=", "9", "2", "2", "3", "3", "7", "2", "0", "3",
        "6", "8", "5", "4", "7", "7", "5", "8", "0", "8", "<CR>",
    ]);
    assert_eq!(
        f.vim.options.shiftwidth, 4,
        "overflowed sw+= leaves the default untouched"
    );
    assert!(
        f.host
            .statuses
            .iter()
            .any(|m| m.contains("E487") && m.contains("sw+=9223372036854775808")),
        "the E487 quotes the whole argument; statuses = {:?}",
        f.host.statuses
    );

    // the largest operand that does NOT wrap is still accepted (the engine
    // then applies its documented 1e6 ceiling, unlike vim's 2^31-1, but the
    // command must not error)
    let mut g = Fixture::new("x\n");
    g.feed([
        ":", "s", "e", "t", " ", "s", "w", "+", "=", "9", "2", "2", "3", "3", "7", "2", "0", "3",
        "6", "8", "5", "4", "7", "7", "5", "7", "9", "9", "<CR>",
    ]);
    assert!(
        !g.host.statuses.iter().any(|m| m.contains("E487")),
        "a non-wrapping operand is accepted; statuses = {:?}",
        g.host.statuses
    );
}

#[test]
fn rc_set_operator_and_inv_prefix_apply() {
    // the rc parser used to split `ts+=4` into Value("ts+", "4") (silently
    // ignored) and read `invic` as the unknown option "invic".
    let config = vimcore::config::parse("set ts+=2\nset invic\n");
    let mut vim = vimcore::state::VimState::new();
    let stats = vim.apply_config(&config);
    assert_eq!(stats.options, 2, "both settings apply");
    assert_eq!(vim.options.tabstop, 6, "ts+=2 computed on the default 4");
    // the engine's default is ignorecase=ON (divergence #2): invic toggles
    // it OFF
    assert!(
        !vim.options.ignorecase,
        "invic toggled the ic=on default OFF"
    );
}

// ---- pending_timeout_ro: the read-only pipeline can settle held prefixes ----

#[test]
fn readonly_pipeline_settles_a_held_prefix() {
    // P3-4: a viewing host owns a CtxRo and could only DROP a held mapping
    // prefix before pending_timeout_ro existed — vim executes the held key
    // when the timeout expires.
    use vimcore::keymap::ModeClass;

    let view = common::BufferView::from_text("alpha\nbeta\n");
    let mut host = TckHostRo::default();
    let mut vim = vimcore::state::VimState::new();
    // `jx` maps to `j`; a lone `j` is ambiguous → pending
    let (lhs, rhs) = (
        vimcore::key::parse_key_sequence("jx"),
        vimcore::key::parse_key_sequence("j"),
    );
    vim.keymaps_mut().map(ModeClass::Normal, &lhs, rhs, false);
    let mut ctx = CtxRo {
        buf: &view,
        host: &mut host,
    };
    vim.handle_key_ro(&mut ctx, Key::parse("j"));
    assert!(vim.has_pending_prefix(), "the lone j is held");
    vim.pending_timeout_ro(&mut ctx);
    assert_eq!(
        vim.cursor_offset(),
        6,
        "the settled j executes AS TYPED (cursor on 'beta', byte 6)"
    );
    assert!(
        !vim.has_pending_prefix(),
        "nothing is held after the settle"
    );
}

// ---- the "+ clipboard kind follows vim's MAUTO rule ------------------------

/// vim infers a clipboard register's type from the trailing newline only
/// (`str_to_reg`: MAUTO → MLINE when the text ENDS with `\n`, else MCHAR),
/// not from any interior newline. Oracle: with `abc\ndef` on the clipboard,
/// `j"+p` on `XXX\nYYY` yields `XXX\nYabc\ndefYY` (charwise, spliced onto the
/// cursor line); with `abc\ndef\n` it pastes the block BELOW as lines.
#[test]
fn clipboard_embedded_newline_without_terminator_is_charwise() {
    let mut f = Fixture::new("XXX\nYYY\n");
    f.host.clipboard = Some("abc\ndef".to_owned());
    f.feed(["j", "\"", "+", "p"]);
    assert_eq!(
        f.text(),
        "XXX\nYabc\ndefYY\n",
        "interior newline alone stays charwise (spliced on the cursor line)"
    );

    let mut f = Fixture::new("XXX\nYYY\n");
    f.host.clipboard = Some("abc\ndef\n".to_owned());
    f.feed(["j", "\"", "+", "p"]);
    assert_eq!(
        f.text(),
        "XXX\nYYY\nabc\ndef\n",
        "a trailing newline makes it linewise"
    );
}
