//! audit21: display-column and character-class corners found in the
//! 2026-12 review pass.
//!
//! Oracle: `/usr/bin/vim -Nu NONE -N -i NONE -es` with a `-S` script (the
//! `-c "execute 'normal! ...'"` and `feedkeys` channels both fail to deliver
//! CTRL-E inside a `r` command; a sourced script's literal `\x05` works).

mod common;

use common::{edit, Fixture};
use std::ops::Range;
use vimcore::buffer::VimBuffer;
use vimcore::host::VimHostRo;

/// `r<C-E>` reads the neighbor character at VIRTUAL column `'tabstop'`
/// (vim's `ins_copychar` speaks `w_virtcol`, not byte columns). On
/// `"\tabc"` at ts=4 the cursor's 'a' sits at column 5, so `r<C-E>` copies
/// the neighbor's column-5 char 'e'; with ts=1-style byte columns it copied
/// 'b' instead.
/// Source: vim 9.1 script probe (`set ts=4` / `normal! 0lr` + CTRL-E):
/// ts=2 → 'c', ts=4 → 'e', ts=8 → beep (neighbor too short).
#[test]
fn r_ctrl_e_reads_the_neighbor_at_the_tabstop_virtual_column() {
    let f = edit("\tabc\nZbcdeQ\n", 0, 1, &["r", "<C-e>"]);
    assert_eq!(
        f.text(),
        "\tebc\nZbcdeQ\n",
        "vim 9.1 ts=4: the copied char is the neighbor's column-5 'e'"
    );
    // ts=2: the cursor column is 3, so the copy is 'c'
    let mut f = Fixture::at("\tabc\nZbcdeQ\n", 0, 1);
    f.feed([":", "s", "e", "t", " ", "t", "s", "=", "2", "<CR>"]);
    f.feed(["r", "<C-e>"]);
    assert_eq!(f.text(), "\tcbc\nZbcdeQ\n", "vim 9.1 ts=2: column 3 is 'c'");
}

/// `ge` treats a bare CR as PUNCT, like every other word motion (audit B8
/// fixed `w`/`b`/`e`; `prev_word_end` kept the `is_whitespace` blanket and
/// stepped over the ^M).
/// Source: vim 9.1 `call setline(1, "ab\rcd")` + `$ge` → col 3 (the CR).
#[test]
fn ge_stops_on_a_bare_cr() {
    let f = edit("ab\rcd\n", 0, 0, &["$", "g", "e"]);
    assert_eq!(f.cursor(), 2, "vim 9.1: $ge lands on the bare ^M");
    let f = edit("ab\rcd\n", 0, 0, &["$", "2", "g", "e"]);
    assert_eq!(
        f.cursor(),
        1,
        "the next ge lands on 'b' (end of the ab run)"
    );
}

/// A host that violates the TCK's `line_count() >= 1` must not panic the
/// page-motion clamp (`i64::clamp` panics when min > max).
struct ZeroLine;
struct QuietHost;

impl VimHostRo for QuietHost {
    fn viewport(&self) -> (usize, usize) {
        (0, 9)
    }
    fn scroll_to_line(&mut self, _line: usize) {}
    fn clipboard_write(&mut self, _text: &str) {}
    fn set_search_highlights(&mut self, _m: &[Range<usize>], _c: Option<Range<usize>>) {}
}

impl VimBuffer for ZeroLine {
    fn len(&self) -> usize {
        0
    }
    fn line_count(&self) -> usize {
        0
    }
    fn char_at(&self, _offset: usize) -> Option<char> {
        None
    }
    fn prev_char_offset(&self, _offset: usize) -> Option<usize> {
        None
    }
    fn line_range(&self, _line: usize) -> Range<usize> {
        0..0
    }
    fn offset_to_line(&self, _offset: usize) -> usize {
        0
    }
    fn slice(&self, _range: Range<usize>) -> String {
        String::new()
    }
}

#[test]
fn zero_line_host_buffer_does_not_panic_the_scroll_motion() {
    let buf = ZeroLine;
    let mut host = QuietHost;
    let mut vim = vimcore::state::VimState::new();
    for key in ["<C-f>", "<C-b>", "<C-d>", "<C-u>", "j", "k"] {
        let mut ctx = vimcore::state::CtxRo {
            buf: &buf,
            host: &mut host,
        };
        let _ = vim.handle_key_ro(&mut ctx, vimcore::key::Key::parse(key));
    }
    assert_eq!(vim.cursor.offset, 0);
}

/// A block window is measured in VIRTUAL columns: with ts=4, the digit after
/// a TAB sits at column 4, so a block over column 4 covers BOTH rows and both
/// increment. A ts=1 column read would see the tab row's digit at column 1
/// and leave it alone.
/// Source: vim 9.1 (`set ts=4`, `\tabc`-style probe: setline `"    9"` /
/// `"\t9"`, cursor col 5, `<C-v>jg<C-a>` → `"    10"` / `"\t11"`).
#[test]
fn block_gctrl_a_uses_tabstop_columns() {
    let mut f = Fixture::at("    9\n\t9\n", 0, 4);
    f.feed([":", "s", "e", "t", " ", "t", "s", "=", "4", "<CR>"]);
    f.feed(["<C-v>", "j", "g", "<C-a>"]);
    assert_eq!(
        f.text(),
        "    10\n\t11\n",
        "vim 9.1 ts=4: the block's column 4 covers both digits"
    );
}

/// Block `D`/`C` start at the selection's LEFT display column, measured with
/// 'tabstop' expansion: on `"abcdef"` / `"\tabcde"` at ts=4 the tab covers
/// columns 0-3, so a block starting at column 4 deletes `"ef"` / `"abcde"`
/// and the tab row keeps its tab.
/// Source: vim 9.1 (`set ts=4`, `<C-v>jlD` from column 5) →
/// `["abcd", "\t"]`.
#[test]
fn block_delete_to_end_uses_tabstop_columns() {
    let mut f = Fixture::at("abcdef\n\tabcde\n", 0, 4);
    f.feed([":", "s", "e", "t", " ", "t", "s", "=", "4", "<CR>"]);
    f.feed(["<C-v>", "j", "l", "D"]);
    assert_eq!(f.text(), "abcd\n\t\n", "vim 9.1 ts=4");
}

/// `gq` with `'textwidth'` 0 wraps to the host's window width minus one
/// (vim's `comp_textwidth`: `Columns - 1`), not to a one-column fallback
/// that put one word per line.
/// Source: vim 9.1 `-es` (`set tw=0`, 30 one-char-free words) → lines of 79
/// columns; the host's `columns()` is 80 by default.
#[test]
fn gq_with_zero_textwidth_uses_the_window_width() {
    let mut f = Fixture::at("aaa bbb ccc ddd eee fff ggg hhh iii jjj kkk lll\n", 0, 0);
    f.vim.options_mut().textwidth = 0;
    f.feed(["g", "q", "q"]);
    assert_eq!(
        f.text().lines().count(),
        1,
        "vim 9.1: 47 columns fit in the 79-column fallback"
    );
}
