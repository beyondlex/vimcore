//! Pins for the buffer scans whose hot loops read through ONE
//! `VimBuffer::slice` instead of a `char_at` + `next_char_offset` round-trip per
//! character, and for the memoized regex compile.
//!
//! A byte scan over a slice is equivalent to a character walk only if every
//! guard that made the walk fail, stop, or stay on its line is reproduced, so
//! each pin below IS such a guard: a cursor that is not on a character
//! boundary, a scan window that has to widen, a pattern whose effective case
//! changes while its text does not.

mod common;

use common::BufferView;
use vimcore::buffer::VimBuffer;
use vimcore::search;
use vimcore::state::VimState;
use vimcore::word;

const CJK_MID: char = '\u{4e2d}'; // width-2, 3 bytes
const CJK_WEN: char = '\u{6587}';
const WIDE_OPEN: char = '\u{ff08}';
const WIDE_CLOSE: char = '\u{ff09}';

// ---------------------------------------------------------------------------
// `%`: the character-boundary guards around the byte scan
// ---------------------------------------------------------------------------

/// A cursor in the MIDDLE of a multi-byte character is not a position `%` can
/// start from, and a cursor past the buffer's last byte is not one either.
/// A byte scan reads interior bytes as ordinary non-bracket text and would
/// silently continue from the next boundary, so the walk's "no character here"
/// failure has to be reproduced explicitly.
#[test]
fn pct_fails_on_a_cursor_that_is_not_a_character() {
    let buf = BufferView::from_text(&format!("a{CJK_MID}(b)"));
    // 'a' at 0, the CJK char at 1..=3, '(' at 4, 'b' at 5, ')' at 6
    assert_eq!(
        word::match_bracket(&buf, 0),
        Some(6),
        "pairs the line's first bracket"
    );
    assert_eq!(
        word::match_bracket(&buf, 1),
        Some(6),
        "char start is a position"
    );
    assert_eq!(
        word::match_bracket(&buf, 2),
        None,
        "interior byte is no position"
    );
    assert_eq!(
        word::match_bracket(&buf, 3),
        None,
        "interior byte is no position"
    );
    assert_eq!(word::match_bracket(&buf, 4), Some(6));
    assert_eq!(
        word::match_bracket(&buf, 6),
        Some(4),
        "backwards from the closer"
    );
    assert_eq!(word::match_bracket(&buf, 7), None, "past the last byte");
}

/// The bracket that anchors `%` is the first one on the cursor's OWN line, at or
/// after the cursor — so a cursor ON a line's newline (or past the buffer end)
/// has no line content to search, while a bracket on a LATER line is still
/// reachable from a cursor that sits on a real character.
#[test]
fn pct_anchor_is_the_first_bracket_at_or_after_the_cursor_on_its_line() {
    let buf = BufferView::from_text("one (\ntwo\n) three\n");
    // '(' at 4, its newline at 5, ')' at 10, "three" from 11
    assert_eq!(
        word::match_bracket(&buf, 4),
        Some(10),
        "the match crosses a line"
    );
    assert_eq!(
        word::match_bracket(&buf, 5),
        None,
        "the newline is past the line's content"
    );
    assert_eq!(
        word::match_bracket(&buf, 10),
        Some(4),
        "backwards, likewise"
    );
    assert_eq!(
        word::match_bracket(&buf, 14),
        None,
        "no bracket left on that line"
    );
}

/// Nesting is counted, and the two directions are deliberately asymmetric: the
/// forward scan RE-COUNTS the opener under the cursor (its depth starts empty
/// and its first character is that opener), while the backward scan EXCLUDES the
/// closer under the cursor. Off-by-one either way pairs `(((x)))` wrongly.
#[test]
fn pct_depth_is_counted_from_the_cursor_bracket_including_it_when_it_opens() {
    let buf = BufferView::from_text("(((x)))");
    assert_eq!(word::match_bracket(&buf, 0), Some(6));
    assert_eq!(word::match_bracket(&buf, 1), Some(5));
    assert_eq!(word::match_bracket(&buf, 2), Some(4));
    assert_eq!(word::match_bracket(&buf, 4), Some(2));
    assert_eq!(word::match_bracket(&buf, 5), Some(1));
    assert_eq!(word::match_bracket(&buf, 6), Some(0));
    // a non-bracket cursor anchors on the next bracket on the line
    assert_eq!(word::match_bracket(&buf, 3), Some(2));
}

/// An unbalanced run never pairs, and the two failure shapes are the edges of
/// the scanned window: the forward scan ends with the depth still open, the
/// backward scan with the opener count short. Both are the cases where the slice
/// runs to the end of the buffer or starts at byte 0.
#[test]
fn pct_unbalanced_brackets_fail_at_the_window_edges() {
    assert_eq!(word::match_bracket(&BufferView::from_text("((\n"), 0), None);
    assert_eq!(word::match_bracket(&BufferView::from_text("))\n"), 0), None);
    assert_eq!(
        word::match_bracket(&BufferView::from_text("a((b\n"), 1),
        None
    );
    // a closer with an extra opener before it pairs the INNERMOST opener
    assert_eq!(
        word::match_bracket(&BufferView::from_text("a(b))c"), 2),
        Some(1)
    );
    // the last line has no terminator, so its last byte is still a position
    assert_eq!(
        word::match_bracket(&BufferView::from_text("(\n)"), 0),
        Some(2)
    );
    assert_eq!(
        word::match_bracket(&BufferView::from_text("(\n)"), 2),
        Some(0)
    );
    assert_eq!(word::match_bracket(&BufferView::from_text("(\n)"), 3), None);
}

/// Only ASCII `'matchpairs'` entries are recognized, and a byte scan is safe
/// precisely because ASCII bytes never occur inside a multi-byte character: a
/// wide bracket must not pair, and ASCII brackets must pair ACROSS wide text.
#[test]
fn pct_pairs_ascii_brackets_across_wide_text_and_ignores_wide_brackets() {
    assert_eq!(
        word::match_bracket(
            &BufferView::from_text(&format!("{CJK_MID}{WIDE_OPEN}z{WIDE_CLOSE}\n")),
            0
        ),
        None,
        "no default matchpair for the fullwidth forms"
    );
    let buf = BufferView::from_text(&format!("({CJK_MID}{CJK_WEN})"));
    // '(' at 0, two 3-byte chars, ')' at 7; the buffer is 8 bytes
    assert_eq!(word::match_bracket(&buf, 0), Some(7));
    assert_eq!(word::match_bracket(&buf, 7), Some(0));
    assert_eq!(word::match_bracket(&buf, 8), None, "past the last byte");
}

// ---------------------------------------------------------------------------
// `f`/`t`/`F`/`T`: the line window and the `till` stop
// ---------------------------------------------------------------------------

/// The forward scan starts at the character AFTER the cursor and stops at the
/// line's terminator; the backward scan stops at the line's start. Those edges
/// are the slice's range, and a target equal to the cursor's own character is
/// not "ahead" of it.
#[test]
fn char_search_is_bounded_by_the_line() {
    let buf = BufferView::from_text("ab z\ncdz\n");
    // line 0 = 0..4, line 1 = 5..8 with 'z' at 7
    assert_eq!(word::find_char_forward(&buf, 0, 'z', false), Some(3));
    assert_eq!(
        word::find_char_forward(&buf, 3, 'z', false),
        None,
        "never crosses the newline"
    );
    assert_eq!(word::find_char_backward(&buf, 8, 'z', false), Some(7));
    assert_eq!(
        word::find_char_backward(&buf, 7, 'z', false),
        None,
        "the cursor's own char is behind it"
    );
}

/// `t`/`T` stop one character short of the hit and that stop must still be ON
/// the line: vim beeps rather than parking the cursor on a neighbouring line's
/// terminator, so a hit at a line's first/last content character fails.
#[test]
fn till_forms_fail_when_the_stop_would_leave_the_line() {
    assert_eq!(
        word::find_char_forward(&BufferView::from_text("zab\n"), 0, 'z', true),
        None
    );
    assert_eq!(
        word::find_char_backward(&BufferView::from_text("ab z\ncdz\n"), 8, 'z', true),
        None
    );
    // a target that only exists on another line fails without scanning them
    assert_eq!(
        word::find_char_forward(&BufferView::from_text("abc\nz"), 0, 'z', false),
        None
    );
}

/// The `till` stop is a GRAPHEME step, not a byte step: after a multi-byte base
/// the stop lands on the base's start, never inside its encoding.
#[test]
fn till_stop_respects_character_boundaries() {
    let buf = BufferView::from_text(&format!("a{CJK_MID}z"));
    assert_eq!(
        word::find_char_forward(&buf, 0, 'z', false),
        Some(4),
        "the hit itself"
    );
    assert_eq!(
        word::find_char_forward(&buf, 0, 'z', true),
        Some(1),
        "one char back, not one byte"
    );
}

/// An ASCII TARGET is the only one that may be compared as a byte: a
/// multi-byte target's encoding does occur inside other characters, so it has
/// to be matched by `char`. Both must find their target behind wide text.
#[test]
fn multi_byte_targets_match_by_character_and_ascii_targets_by_byte() {
    let buf = BufferView::from_text(&format!("a{CJK_MID}{CJK_WEN}qz"));
    // 'a' 0, CJK_MID 1..=3, CJK_WEN 4..=6, 'q' 7, 'z' 8
    assert_eq!(word::find_char_forward(&buf, 0, CJK_WEN, false), Some(4));
    assert_eq!(word::find_char_forward(&buf, 0, CJK_WEN, true), Some(1));
    assert_eq!(word::find_char_backward(&buf, 9, CJK_MID, false), Some(1));
    assert_eq!(
        word::find_char_forward(&buf, 0, 'z', false),
        Some(8),
        "ASCII past wide text"
    );
}

// ---------------------------------------------------------------------------
// `(` / `)`: the widening scan window
// ---------------------------------------------------------------------------

/// The sentence scan copies the buffer in windows, so a terminator OUTSIDE the
/// first window must still be found and a missing one must still be searched for
/// to the buffer's edge — the widening must not truncate the motion's reach.
#[test]
fn sentence_scan_widens_until_it_reaches_the_buffer_edges() {
    let text = format!("{}{} abc", "z".repeat(600), ".");
    let buf = BufferView::from_text(&text);
    assert_eq!(
        word::next_sentence(&buf, 0),
        602,
        "past the window, past the run"
    );
    assert_eq!(word::prev_sentence(&buf, 604), 602);

    let flat = "z".repeat(3000);
    let buf = BufferView::from_text(&flat);
    assert_eq!(
        word::next_sentence(&buf, 0),
        flat.len(),
        "no terminator: the buffer end"
    );
    assert_eq!(
        word::prev_sentence(&buf, flat.len() - 1),
        0,
        "no terminator: the buffer start"
    );
}

/// A terminator's whitespace run is part of the boundary decision: `)` needs a
/// character AFTER the run, so a run that reaches the window's edge is a reason
/// to widen, not a landing spot. Reaching the buffer's end instead yields vim's
/// failure (buffer end forwards, buffer start backwards).
#[test]
fn sentence_boundary_never_lands_inside_a_whitespace_run() {
    let text = format!("ab.{}\ncd\n", " ".repeat(700));
    let buf = BufferView::from_text(&text);
    assert_eq!(
        word::next_sentence(&buf, 0),
        704,
        "the run's far end, on the next line"
    );

    let tail = format!(". {}", " ".repeat(700));
    let buf = BufferView::from_text(&tail);
    assert_eq!(
        word::next_sentence(&buf, 0),
        tail.len(),
        "the run reaches EOF"
    );
    assert_eq!(
        word::prev_sentence(&buf, tail.len()),
        0,
        "no boundary before the cursor"
    );
}

/// `(` starts from the character BEFORE the cursor: no such character (buffer
/// start, or a cursor that is not a character) is vim's immediate failure — and
/// it is also what keeps the scanned window's end on a boundary the scanned
/// indices map back to. `)` likewise needs a character AT the cursor.
#[test]
fn sentence_scans_require_a_real_starting_character() {
    let buf = BufferView::from_text("aa. bb");
    assert_eq!(word::prev_sentence(&buf, 0), 0, "nothing before the cursor");
    assert_eq!(
        word::prev_sentence(&buf, 4),
        0,
        "the run reaches the cursor"
    );
    assert_eq!(
        word::prev_sentence(&buf, 5),
        4,
        "the next sentence's first char"
    );
    assert_eq!(
        word::prev_sentence(&buf, 99),
        0,
        "a cursor past the last byte"
    );
    assert_eq!(
        word::next_sentence(&buf, 99),
        buf.len(),
        "nothing ahead of it"
    );
}

// ---------------------------------------------------------------------------
// the memoized regex compile
// ---------------------------------------------------------------------------

/// The memo's key is (pattern text, EFFECTIVE case-insensitivity): `'ignorecase'`
/// can flip while the typed text stays identical, so the same text must be able
/// to hold two entries and a hit must never answer from the other mode's
/// automaton.
#[test]
fn compiled_memo_is_keyed_on_the_effective_case_mode() {
    let buf = BufferView::from_text("foo Foo\nbar foo\n");
    let mut vim = VimState::new();
    assert!(vim.options.ignorecase, "the engine's deliberate default");
    assert_eq!(search::all_matches(&vim, &buf, "foo").len(), 3);
    assert_eq!(vim.search.compiled_memo(), vec![("foo".into(), true)]);

    vim.options.ignorecase = false;
    assert_eq!(
        search::all_matches(&vim, &buf, "foo").len(),
        2,
        "the same pattern text must not reuse the case-insensitive regex"
    );
    assert_eq!(
        vim.search.compiled_memo(),
        vec![("foo".into(), false), ("foo".into(), true)],
        "both modes are memoized for one pattern text"
    );

    vim.options.ignorecase = true;
    assert_eq!(
        search::all_matches(&vim, &buf, "foo").len(),
        3,
        "and the other way round"
    );
    assert_eq!(
        vim.search.compiled_memo(),
        vec![("foo".into(), true), ("foo".into(), false)]
    );
}

/// A pattern that fails to compile never enters the memo, so every attempt
/// reports the same failure a no-cache engine would, and valid patterns around it
/// are unaffected.
#[test]
fn an_invalid_pattern_is_not_memoized() {
    let buf = BufferView::from_text("foo bar\n");
    let vim = VimState::new();
    for _ in 0..3 {
        assert!(search::all_matches(&vim, &buf, "(").is_empty());
    }
    assert_eq!(search::all_matches(&vim, &buf, "foo").len(), 1);
    assert!(search::all_matches(&vim, &buf, "(").is_empty());
    assert_eq!(
        vim.search.compiled_memo(),
        vec![("foo".into(), true)],
        "the invalid pattern left no entry behind"
    );
}

/// The memo is bounded and recycles most-recent-first, so a long session of
/// distinct searches cannot grow the search state; an evicted pattern simply
/// recompiles, with unchanged results.
#[test]
fn compiled_memo_is_bounded_and_recycles_without_changing_results() {
    let buf = BufferView::from_text("a b c d e f g h i j\n");
    let mut vim = VimState::new();
    for pattern in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] {
        assert_eq!(
            search::all_matches(&vim, &buf, pattern).len(),
            1,
            "{pattern}"
        );
        assert!(
            vim.search.compiled_memo().len() <= search::MAX_COMPILED,
            "the memo grew past its bound at {pattern}"
        );
    }
    let memo = vim.search.compiled_memo();
    let patterns: Vec<&str> = memo.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(patterns, vec!["j", "i", "h", "g", "f", "e", "d", "c"]);

    // a HIT moves the entry to the front and changes no length, so nothing is
    // evicted yet
    assert_eq!(search::all_matches(&vim, &buf, "h").len(), 1);
    let memo = vim.search.compiled_memo();
    let patterns: Vec<&str> = memo.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(patterns, vec!["h", "j", "i", "g", "f", "e", "d", "c"]);

    // a new pattern now evicts the tail ("c"); the evicted ones recompile on
    // demand with unchanged results
    let _ = search::all_matches(&vim, &buf, "z");
    let memo = vim.search.compiled_memo();
    let patterns: Vec<&str> = memo.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(patterns, vec!["z", "h", "j", "i", "g", "f", "e", "d"]);
    assert_eq!(search::all_matches(&vim, &buf, "a").len(), 1);
    assert_eq!(search::all_matches(&vim, &buf, "c").len(), 1);
}

/// Cloning the search state COPIES the memo rather than sharing it: two states
/// allowed to diverge must not write through one cache.
#[test]
fn cloned_search_state_carries_its_own_memo() {
    let buf = BufferView::from_text("foo Foo\n");
    let mut vim = VimState::new();
    assert_eq!(search::all_matches(&vim, &buf, "foo").len(), 2);

    let copy = vim.search.clone();
    vim.options.ignorecase = false;
    assert_eq!(
        search::all_matches(&vim, &buf, "foo").len(),
        1,
        "the original switched mode"
    );
    assert_eq!(
        copy.compiled_memo(),
        vec![("foo".into(), true)],
        "the copy kept the memo it was given, not a live handle to it"
    );
}

/// `compiled_with` keys the same memo on the CALLER's case mode, which is how a
/// `:s` with an `i`/`I` flag shares the cache with `/` searches of the same text.
/// A hit must answer with the automaton of ITS OWN mode, and the option-driven
/// path must stay a separate key even when the flag happens to agree.
#[test]
fn explicit_case_mode_shares_the_memo_without_crossing_keys() {
    let buf = BufferView::from_text("foo Foo\nbar foo\n");
    let mut vim = VimState::new();

    // an explicit sensitive build, while the options would say insensitive
    let text = buf.slice(0..buf.len());
    assert_eq!(
        search::compiled_with(&vim, "foo", false)
            .unwrap()
            .find_iter(&text)
            .count(),
        2
    );
    assert_eq!(vim.search.compiled_memo(), vec![("foo".into(), false)]);

    search::all_matches(&vim, &buf, "foo");
    assert_eq!(
        vim.search.compiled_memo(),
        vec![("foo".into(), true), ("foo".into(), false)],
        "the option-driven mode is its own entry"
    );

    // a memo hit must not be served from the other mode's automaton
    assert_eq!(
        search::compiled_with(&vim, "foo", false)
            .unwrap()
            .find_iter(&text)
            .count(),
        2
    );
    assert_eq!(
        vim.search.compiled_memo(),
        vec![("foo".into(), false), ("foo".into(), true)]
    );

    // an invalid pattern fails the same way through the explicit entry, and
    // leaves nothing cached behind
    vim.options.ignorecase = false;
    for _ in 0..2 {
        assert!(search::compiled_with(&vim, "(", true).is_err());
    }
    assert_eq!(
        vim.search.compiled_memo(),
        vec![("foo".into(), false), ("foo".into(), true)]
    );
    // ... and the option-driven path still reports the same failure
    assert!(search::all_matches(&vim, &buf, "(").is_empty());
}

/// The scan runs over ONE whole-buffer slice, so the empty-match rules are
/// properties of that slice: zero-width matches are real search positions (vim
/// finds `^$` on an empty line) except the phantom position after the buffer's
/// final newline, which is no line at all.
#[test]
fn empty_matches_survive_the_whole_buffer_scan() {
    let buf = BufferView::from_text("abc\n");
    let vim = VimState::new();
    assert_eq!(
        search::all_matches(&vim, &buf, "b*"),
        vec![0..0, 1..2, 3..3]
    );

    let buf = BufferView::from_text("a\n\nb\n");
    assert_eq!(search::all_matches(&vim, &buf, "^$"), vec![2..2]);

    // the same pattern on a buffer WITHOUT the trailing newline has no phantom
    let buf = BufferView::from_text("abc");
    assert_eq!(
        search::all_matches(&vim, &buf, "b*"),
        vec![0..0, 1..2, 3..3]
    );
}
