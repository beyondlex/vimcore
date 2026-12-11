//! Character classes and word/sentence/paragraph scanning.
//!
//! Shared by motions (`w`, `b`, `e`, ...) and text objects (`iw`, `aw`, ...).
//! A "class run" never spans a newline; blank lines act as boundaries for
//! `w`-family motions, exactly as they do in vim.

use crate::buffer::{is_cluster_continuation, VimBuffer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Blank,
    Word,
    Punct,
}

pub fn char_class(c: char) -> Class {
    // vim's utf_class blanks are ONLY ' ' and '\t': a bare CR (^M inside a
    // line) is punctuation, and `w` must stop on it (audit B8 — the
    // `char::is_whitespace` blanket put it in the Blank class and word
    // motions sailed across)
    if c == ' ' || c == '\t' {
        Class::Blank
    } else if c == '\r' {
        Class::Punct
    } else if c.is_whitespace() {
        Class::Blank
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punct
    }
}

pub fn is_word_char(c: char) -> bool {
    char_class(c) == Class::Word
}

/// Class used by the w/b/e family. With `big` (W/B/E), only blanks separate
/// runs. A newline always ends a run.
///
/// Width-0 chars (combining marks, VS16) and ZWJ are cluster CONTINUATIONS:
/// they inherit the class of the base char they attach to, so a run scan
/// treats `base + marks` as one unit. Classifying a mark on its own (Punct —
/// it is neither alphanumeric nor whitespace) made `w` stop mid-cluster on
/// `"b\u{0301}"` and parked the cursor on the mark. A mark with no base
/// behind it (line start — its base was deleted) is its own degenerate run.
pub fn class_at(buf: &dyn VimBuffer, offset: usize, big: bool) -> Option<Class> {
    let c = buf.char_at(offset)?;
    if c == '\n' {
        return None; // run boundary
    }
    if is_cluster_continuation(c) {
        // walk back over continuation chars to the cluster's base — the walk
        // STOPS at a newline (GB4 hard boundary): a width-0 char at a line
        // start has no base on its own line and is its own degenerate run.
        // Falling through to classify('\n') = Blank glued the mark onto the
        // previous line's blank class instead.
        let mut back = offset;
        while let Some(prev) = buf.prev_char_offset(back) {
            match buf.char_at(prev) {
                Some(pc) if pc != '\n' && is_cluster_continuation(pc) => {
                    back = prev;
                }
                Some('\n') | None => break,
                Some(base) => {
                    return Some(classify(base, big));
                }
            }
        }
        return Some(classify(c, big)); // standalone mark: degenerate run
    }
    Some(classify(c, big))
}

fn classify(c: char, big: bool) -> Class {
    match char_class(c) {
        Class::Blank => Class::Blank,
        _ if big => Class::Word,
        other => other,
    }
}

/// A truly EMPTY line (no characters before the newline). vim's `w`/`b`
/// family parks on empty lines only — a whitespace-only line ("   ") is
/// skipped freely (9.1 probe: `w` over `abc | "   " | def` lands on `d`).
fn is_empty_line(buf: &dyn VimBuffer, line: usize) -> bool {
    matches!(buf.char_at(buf.line_start(line)), None | Some('\n'))
}

/// `%`'s scans compare brackets, which are ASCII, and an ASCII byte is always
/// a character boundary in valid UTF-8 — so a byte-level scan of one buffer
/// slice reads exactly the characters a `char_at`/`next_char_offset` walk
/// visits, in ONE host call instead of a round-trip per character. On a host
/// where `char_at` is a tree lookup that is the difference between one copy
/// and O(buffer) crossings for a whole-buffer `%`.
fn bracket_bytes(ch: char, other: char) -> (u8, u8) {
    (ch as u8, other as u8)
}

/// The forward `%` scan from the opening bracket at `base` to the end of
/// `text`: the closer that brings the depth back to zero. The first character
/// counted IS the opener, so the depth starts empty.
fn scan_forward_to_match(text: &str, base: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 0i32;
    for (i, &b) in text.as_bytes().iter().enumerate() {
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(base + i);
            }
        }
    }
    None
}

/// The backward `%` scan over the text BEFORE the closing bracket under the
/// cursor: the opener whose count exceeds the closers seen so far. `close` is
/// the bracket the cursor sits on, `open` its mate.
fn scan_backward_to_match(text: &str, close: u8, open: u8) -> Option<usize> {
    let mut depth = 0i32;
    for (i, &b) in text.as_bytes().iter().enumerate().rev() {
        if b == close {
            depth += 1;
        } else if b == open {
            depth -= 1;
            if depth < 0 {
                return Some(i);
            }
        }
    }
    None
}

/// The next class run's start at or after `offset`, crossing lines freely.
fn next_non_blank(buf: &dyn VimBuffer, offset: usize) -> Option<usize> {
    let mut o = offset;
    loop {
        match buf.char_at(o) {
            None => return None,
            Some('\n') => o += 1,
            // classified through char_class like every other scan — the
            // `is_whitespace` blanket counted a bare CR as blank, so `e`
            // sailed across the ^M that `w`/`b` must stop on (audit B8's
            // own rule, violated only here)
            Some(c) if char_class(c) == Class::Blank => o += c.len_utf8(),
            Some(_) => return Some(o),
        }
    }
}

/// `w` / `W`: start of the next word. Stops on blank lines, never lands on a
/// newline.
pub fn next_word_start(buf: &dyn VimBuffer, offset: usize, big: bool) -> usize {
    let mut o = offset;
    // consume the remainder of the current run (if we are on one)
    if let Some(class) = class_at(buf, o, big) {
        if class != Class::Blank {
            while let Some(next) = buf.next_char_offset(o) {
                match class_at(buf, next, big) {
                    Some(c) if c == class => o = next,
                    _ => {
                        o = next;
                        break;
                    }
                }
            }
        }
    }
    // now step over blanks: spaces first, then whole lines. The skip is
    // `is_whitespace` (NOT just ' '/'\t'): a U+3000 ideographic space is
    // Blank to `class_at` and to vim's `w`, and stopping on it would park
    // the cursor ON whitespace — the one place `w` never rests in vim.
    //
    // Continuation chars ride along with the blank they attach to: a mark
    // reached here has a BLANK base (a word base would have ended the skip
    // above — its class would differ), and resting on the mark parks the
    // cursor on an invisible char where `x` splits the cluster. This is the
    // forward mirror of `prev_word_start`'s `is_cont` arm (round 24 fixed
    // `b` but missed `w`: `a \u{0301}bc` parked mid-cluster).
    loop {
        // skip BLANK-class chars on this line (class_at, not the
        // is_whitespace blanket — a bare \r is Punct and `w` must stop on
        // it, audit B8)
        while let Some(c) = buf.char_at(o) {
            if c != '\n'
                && (class_at(buf, o, big) == Some(Class::Blank) || is_cluster_continuation(c))
            {
                o += c.len_utf8();
            } else {
                break;
            }
        }
        match buf.char_at(o) {
            Some('\n') => {
                o += 1;
                let line = buf.offset_to_line(o);
                // stop on EMPTY lines only, otherwise continue skipping indent
                if is_empty_line(buf, line) {
                    return buf.line_start(line);
                }
            }
            None => return o,
            Some(_) => return o,
        }
    }
}

/// Operator-pending `w`/`W` — vim's `fwd_word(count, bigword, eol=TRUE)`
/// (9.1 textobject.c). The LAST count iteration stops one step EARLIER than
/// the bare motion: on the newline when the word scan runs off the line end,
/// and on column 0 when the blank skip crosses a line break. That landing IS
/// the exclusive operator span end — it is why `dw` on the last char of a
/// word deletes exactly one char and why `d2w` on "  ind1\n  ind2" deletes
/// "  ind1" charwise (9.1 oracle matrix, see `span_from_motion`).
/// `None` = the motion fails (started at the last char of the file) and the
/// operator cancels with a bell.
pub fn fwd_word_operator(
    buf: &dyn VimBuffer,
    offset: usize,
    big: bool,
    count: usize,
) -> Option<usize> {
    let mut o = offset;
    // see [`next_paragraph`]: a motion sees one fixed line count, so the last
    // line is resolved once rather than per count iteration
    let last_line = buf.last_line();
    for iter in (0..count.max(1)).rev() {
        let last_iter = iter == 0;
        let sclass = op_class(buf, o, big);
        let started_last_line = buf.offset_to_line(o) >= last_line;
        let (n, code) = op_inc(buf, o);
        o = n;
        match code {
            // vim's `i == -1`: the cursor was already past the last character
            // of the file, so `fwd_word` FAILs WITHOUT moving. `nv_wordcmd`'s
            // `LT_POS` test then fails, `adjust_cursor` never runs, and the
            // operator gets an empty span — nothing deleted.
            Inc::Eof => return None,
            // vim FAILs the same way when the step runs off the END OF THE LINE
            // on the buffer's last line (`i >= 1 && last_line`), but FAIL is
            // not a cancelled operator: the cursor is left ON the line's
            // terminator, `LT_POS` holds, and `adjust_cursor` (src/normal.c)
            // steps back one character and sets `inclusive = TRUE`. So `dw`
            // from the last character of the file deletes exactly that
            // character — oracle (2026-12 pass #4) `dw` on "a\n" -> b"\n"
            // reg "a", and `dw` at 2,2 on "ab\ncd\n" -> b"ab\nc\n" reg "d".
            // Returning None here made every one of those a no-op (F7b).
            // The exclusive landing on the terminator is the engine's encoding
            // of that inclusive last char, so the walk simply stops at `o`.
            Inc::Eol | Inc::Crossed if started_last_line => return Some(o),
            Inc::Eol | Inc::Crossed if last_iter => return Some(o),
            _ => {}
        }
        // past the end of the current run (if we started in one)
        while op_class(buf, o, big) == sclass {
            let (n2, code2) = op_inc(buf, o);
            o = n2;
            if code2 == Inc::Eof || (matches!(code2, Inc::Eol | Inc::Crossed) && last_iter) {
                return Some(o);
            }
        }
        // next non-blank; the run stops on a truly EMPTY line's column 0
        while op_class(buf, o, big) == Class::Blank {
            let line = buf.offset_to_line(o);
            if o == buf.line_start(line) && is_empty_line(buf, line) {
                break;
            }
            let (n2, code2) = op_inc(buf, o);
            o = n2;
            if code2 == Inc::Eof || (matches!(code2, Inc::Eol | Inc::Crossed) && last_iter) {
                return Some(o);
            }
        }
    }
    Some(o)
}

/// vim's `cls()` for the operator-pending walk: the line-terminating
/// newline (and past-EOF) reads as BLANK, ending a run.
fn op_class(buf: &dyn VimBuffer, offset: usize, big: bool) -> Class {
    match buf.char_at(offset) {
        Some('\n') | None => Class::Blank,
        _ => class_at(buf, offset, big).unwrap_or(Class::Blank),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Inc {
    /// moved to the next char on the same line
    Within,
    /// moved ONTO the line's newline (vim's i == 2)
    Eol,
    /// crossed the newline, landing on the next line's col 0 (vim's i == 1)
    Crossed,
    /// at the end of the file, no move (vim's i == -1)
    Eof,
}

fn op_inc(buf: &dyn VimBuffer, offset: usize) -> (usize, Inc) {
    match buf.char_at(offset) {
        None => (offset, Inc::Eof),
        Some('\n') => {
            let line = buf.offset_to_line(offset);
            if line + 1 < buf.line_count() {
                (buf.line_start(line + 1), Inc::Crossed)
            } else {
                (offset, Inc::Eof)
            }
        }
        Some(_) => match buf.next_char_offset(offset) {
            Some(n) => (
                n,
                if buf.at_line_end(n) {
                    Inc::Eol
                } else {
                    Inc::Within
                },
            ),
            None => (buf.len(), Inc::Eol),
        },
    }
}

/// vim's `dec()`: back one position. `Within` stays on the line; `Crossed`
/// lands ON the previous line's terminator (vim's `col == len` eol position,
/// which `dec` visits before its last character); `Sof` = already at the
/// first character of the file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dec {
    Within,
    Crossed,
    Sof,
}

fn op_dec(buf: &dyn VimBuffer, offset: usize) -> (usize, Dec) {
    let line = buf.offset_to_line(offset);
    let line_start = buf.line_start(line);
    if offset > line_start {
        match buf.prev_char_offset(offset) {
            Some(p) => (p, Dec::Within),
            None => (offset, Dec::Sof),
        }
    } else if line > 0 {
        (buf.line_end(line - 1), Dec::Crossed)
    } else {
        (offset, Dec::Sof)
    }
}

/// vim's `incl()`: `inc`, but a step ONTO a line's terminator is not a stop —
/// the walk crosses to the next line's column 0 (at the end of the file the
/// cursor stays parked on the terminator, which is where vim leaves it too).
fn op_incl(buf: &dyn VimBuffer, offset: usize) -> (usize, Inc) {
    let (next, code) = op_inc(buf, offset);
    if code == Inc::Eol {
        return op_inc(buf, next);
    }
    (next, code)
}

/// vim's `decl()`: `dec`, but a landing on the previous line's terminator is
/// skipped when that line has content (an EMPTY line is visited at column 0).
fn op_decl(buf: &dyn VimBuffer, offset: usize) -> usize {
    let (next, code) = op_dec(buf, offset);
    if code == Dec::Crossed && next != buf.line_start(buf.offset_to_line(next)) {
        return op_dec(buf, next).0;
    }
    next
}

/// vim's `back_in_line()`: step back to the start of the class run under the
/// cursor, stopping at the line's first column.
fn back_in_line(buf: &dyn VimBuffer, big: bool, pos: &mut usize) {
    let sclass = op_class(buf, *pos, big);
    loop {
        if *pos == buf.line_start(buf.offset_to_line(*pos)) {
            return;
        }
        *pos = op_dec(buf, *pos).0;
        if op_class(buf, *pos, big) != sclass {
            *pos = op_inc(buf, *pos).0;
            return;
        }
    }
}

/// vim's `skip_chars(class, FORWARD)`: walk off a run of `class`, returning
/// the landing position. `None` = the end of the file was reached mid-walk
/// (vim's TRUE, which the callers turn into FAIL).
fn skip_run(buf: &dyn VimBuffer, mut offset: usize, big: bool, class: Class) -> Option<usize> {
    while op_class(buf, offset, big) == class {
        let (next, code) = op_inc(buf, offset);
        if code == Inc::Eof {
            return None;
        }
        offset = next;
    }
    Some(offset)
}

/// vim's `fwd_word(1, bigword, eol = TRUE)` as the text-object walk uses it:
/// one word forward, the last step allowed to stop ON a line's terminator.
/// Returns `(position, completed)` — a walk that hits the last character of
/// the file FAILs but leaves the cursor where it stopped, and `current_word`
/// reads that position either way.
/// `last_line` is the buffer's last line index, read by the caller: a
/// `current_word` count loop repeats this step once per object, and the line
/// count cannot change during it, so a host whose `line_count` walks its line
/// index would otherwise pay a full scan per iteration (see [`next_paragraph`]).
fn fwd_word_step(buf: &dyn VimBuffer, offset: usize, big: bool, last_line: usize) -> (usize, bool) {
    let mut o = offset;
    let sclass = op_class(buf, o, big);
    let started_last_line = buf.offset_to_line(o) >= last_line;
    let (next, code) = op_inc(buf, o);
    o = next;
    if code == Inc::Eof || (matches!(code, Inc::Eol | Inc::Crossed) && started_last_line) {
        return (o, false);
    }
    if matches!(code, Inc::Eol | Inc::Crossed) {
        return (o, true);
    }
    if sclass != Class::Blank {
        while op_class(buf, o, big) == sclass {
            let (next, code) = op_inc(buf, o);
            o = next;
            if code == Inc::Eof || matches!(code, Inc::Eol | Inc::Crossed) {
                return (o, true);
            }
        }
    }
    while op_class(buf, o, big) == Class::Blank {
        let line = buf.offset_to_line(o);
        // the blank run stops on a truly EMPTY line's column 0
        if o == buf.line_start(line) && is_empty_line(buf, line) {
            return (o, true);
        }
        let (next, code) = op_inc(buf, o);
        o = next;
        if code == Inc::Eof || matches!(code, Inc::Eol | Inc::Crossed) {
            return (o, true);
        }
    }
    (o, true)
}

/// vim's `end_word(1, bigword, stop = TRUE, empty = TRUE)`: finish the current
/// run, or cross the blanks to the end of the next one; a blank run that
/// reaches an EMPTY line stops there without stepping back. `None` = FAIL
/// (end of file).
fn end_word_step(buf: &dyn VimBuffer, offset: usize, big: bool) -> Option<usize> {
    let mut o = offset;
    let sclass = op_class(buf, o, big);
    let (next, code) = op_inc(buf, o);
    if code == Inc::Eof {
        return None;
    }
    o = next;
    if op_class(buf, o, big) == sclass && sclass != Class::Blank {
        // started mid-run: finish it
        o = skip_run(buf, o, big, sclass)?;
    } else if sclass == Class::Blank {
        // stop == TRUE: only a blank start crosses over to the next run
        while op_class(buf, o, big) == Class::Blank {
            let line = buf.offset_to_line(o);
            if o == buf.line_start(line) && is_empty_line(buf, line) {
                return Some(o);
            }
            let (next, code) = op_inc(buf, o);
            if code == Inc::Eof {
                return None;
            }
            o = next;
        }
        let class = op_class(buf, o, big);
        o = skip_run(buf, o, big, class)?;
    }
    // overshot by one character — step back
    Some(op_dec(buf, o).0)
}

/// vim's `current_word()`: the `aw`/`iw`/`aW`/`iW` object, walked in vim's
/// position model where a position may sit ON a line's terminator (that is
/// what makes a blank run cross a line break, and why the walk can stop on
/// column 0). `include` selects the outer (`a`) object; `count` extends the
/// selection by further word/blank runs.
///
/// Returns `(start, end, inclusive)`: with `inclusive` the selection ends ON
/// `end`, otherwise `end` is the first character PAST the selection (possibly
/// a line's terminator). `None` = the object fails, which cancels the
/// operator with vim's bell.
pub fn current_word(
    buf: &dyn VimBuffer,
    offset: usize,
    count: usize,
    include: bool,
    big: bool,
) -> Option<(usize, usize, bool)> {
    // a cursor past the last byte (the phantom line a `w` walk can leave) is
    // not a position vim can select from; read it as the line's terminator
    let mut pos = if buf.char_at(offset).is_some() {
        offset
    } else {
        let line = buf.offset_to_line(offset.min(buf.len()));
        buf.line_end(line)
    };
    let mut inclusive = true;
    let mut include_white = false;
    let mut count = count.max(1);
    // see [`next_paragraph`]: one motion sees one fixed line count, so the
    // object's repeated word steps read it once instead of per iteration
    let last_line = buf.last_line();

    back_in_line(buf, big, &mut pos);
    let start_pos = pos;

    if (op_class(buf, pos, big) == Class::Blank) == include {
        // on a blank with `a`, or on a word with `i`: take the run's end
        pos = end_word_step(buf, pos, big)?;
    } else {
        // on a word with `a`, or on a blank with `i`: take the run's start,
        // then step back onto it (a landing on column 0 is a single-character
        // word at the line start — back up to the line's terminator instead)
        pos = fwd_word_step(buf, pos, big, last_line).0;
        pos = if pos == buf.line_start(buf.offset_to_line(pos)) {
            op_decl(buf, pos)
        } else {
            op_dec(buf, pos).0
        };
        if include {
            include_white = true;
        }
    }
    count -= 1;

    while count > 0 {
        inclusive = true;
        let (next, code) = op_incl(buf, pos);
        if code == Inc::Eof {
            return None;
        }
        pos = next;
        if include != (op_class(buf, pos, big) == Class::Blank) {
            let (landed, ok) = fwd_word_step(buf, pos, big, last_line);
            pos = landed;
            if !ok && count > 1 {
                return None;
            }
            // a landing one past a newline must not grab the next line's first
            // character: park on the stop and drop the inclusiveness
            let (back, code) = op_dec(buf, pos);
            if code == Dec::Sof {
                inclusive = false;
            } else {
                pos = back;
            }
        } else {
            pos = end_word_step(buf, pos, big)?;
        }
        count -= 1;
    }

    let mut start = start_pos;
    if include_white
        && (op_class(buf, pos, big) != Class::Blank
            || (pos == buf.line_start(buf.offset_to_line(pos)) && !inclusive))
    {
        // the selection ends on a WORD with no trailing blanks — pull the
        // START back over the blanks in front of it instead (vim's `daw` on a
        // sentence's last word)
        let end_pos = pos;
        pos = start;
        let (back, code) = op_dec(buf, pos);
        if code != Dec::Sof {
            pos = back;
            back_in_line(buf, big, &mut pos);
            if op_class(buf, pos, big) == Class::Blank
                && pos != buf.line_start(buf.offset_to_line(pos))
            {
                start = pos;
            }
        }
        pos = end_pos;
    }
    Some((start, pos, inclusive))
}

/// Step `o` FORWARD while the next char keeps `class` (`class_at` semantics:
/// a `\n` or EOF ends the run, so neither is ever consumed). vim's
/// `skip_chars()` in the forward direction.
///
/// Distinct from [`skip_run`], which walks the text-object classes via
/// `op_class` (a `\n` there is Blank and gets crossed) — the `w`/`b`/`e`
/// motions must stop AT the line break instead.
fn advance_over_run(buf: &dyn VimBuffer, mut o: usize, big: bool, class: Class) -> usize {
    while let Some(next) = buf.next_char_offset(o) {
        if class_at(buf, next, big) != Some(class) {
            break;
        }
        o = next;
    }
    o
}

/// [`advance_over_run`] backwards: step `o` while the PREVIOUS char keeps
/// `class`, walking back to the run's start.
fn retreat_over_run(buf: &dyn VimBuffer, mut o: usize, big: bool, class: Class) -> usize {
    while let Some(prev) = buf.prev_char_offset(o) {
        if class_at(buf, prev, big) != Some(class) {
            break;
        }
        o = prev;
    }
    o
}

/// `e` / `E`: end of the current word, or of the next one when already at a
/// run end. Returns the offset *of the last character* (inclusive motion) —
/// the last GRAPHEME start: a run ending on a continuation char (a mark
/// glued to the base before it) reports the base, never the mark itself.
pub fn next_word_end(buf: &dyn VimBuffer, offset: usize, big: bool) -> usize {
    let mut o = offset;
    // finish the current run first
    if let Some(class) = class_at(buf, o, big) {
        if class != Class::Blank {
            o = advance_over_run(buf, o, big, class);
            if o != offset {
                return pull_off_continuation(buf, o, offset);
            }
        }
    }
    // on a run end / blank: jump to the end of the next run. On the last
    // word's end the FIXED POINT (returning `offset` unchanged) is correct
    // vim behavior, NOT a failure: `ye`/`de` there yank/delete exactly the
    // cursor character (9.1 probe: `ye` at the end of the last word yanks
    // just that char; the inclusive-span pipeline treats the unchanged
    // landing as a 1-char span). Returning `buf.len()` instead made them
    // swallow the trailing newline. Callers that repeat with a count guard
    // the fixed point themselves (motions.rs WordEnd).
    let Some(start) = next_non_blank(buf, buf.next_char_offset(offset).unwrap_or(offset)) else {
        return offset;
    };
    // a mark right after the whitespace belongs to the blank cluster (its
    // base IS the blank) — the next real run starts at the next cluster
    let start = skip_continuation(buf, start);
    let class = class_at(buf, start, big).unwrap_or(Class::Word);
    let o = advance_over_run(buf, start, big, class);
    pull_off_continuation(buf, o, offset)
}

/// Walk `o` back off any trailing continuation chars onto the cluster's
/// base — `e`'s landing spot must be a cluster START (width ≥ 1), or the
/// inclusive span / cursor would sit mid-cluster. Stops at `floor` (the
/// original offset): a degenerate run that IS a lone mark keeps its spot.
fn pull_off_continuation(buf: &dyn VimBuffer, mut o: usize, floor: usize) -> usize {
    while o > floor {
        match buf.char_at(o) {
            Some(c) if is_cluster_continuation(c) => match buf.prev_char_offset(o) {
                Some(p) => o = p,
                None => break,
            },
            _ => break,
        }
    }
    o
}

/// Step `o` forward over continuation chars onto the next cluster start.
fn skip_continuation(buf: &dyn VimBuffer, mut o: usize) -> usize {
    while let Some(c) = buf.char_at(o) {
        if c != '\n' && is_cluster_continuation(c) {
            o += c.len_utf8();
        } else {
            break;
        }
    }
    o
}

/// `b` / `B`: start of the current or previous word.
pub fn prev_word_start(buf: &dyn VimBuffer, offset: usize, big: bool) -> usize {
    let mut o = offset;
    // if mid-run, walk back to its start
    if let Some(class) = class_at(buf, o, big) {
        if class != Class::Blank {
            o = retreat_over_run(buf, o, big, class);
            if o != offset {
                return o;
            }
        }
    }
    // on a run start / blank: walk back over blanks, then to the previous
    // run's start. A continuation char reached here rides on a BLANK base
    // (a word base would have been consumed by the run walk above) — skip
    // it with the blank cluster, like the blank itself.
    loop {
        let Some(prev) = buf.prev_char_offset(o) else {
            return o;
        };
        match buf.char_at(prev) {
            Some('\n') => {
                // crossing a line upwards: EMPTY lines are parked on,
                // whitespace-only ones are skipped freely (mirror of `w`)
                let line = buf.offset_to_line(prev);
                o = prev;
                if is_empty_line(buf, line) {
                    return buf.line_start(line);
                }
            }
            Some(c) if c.is_whitespace() || is_cluster_continuation(c) => o = prev,
            _ => {
                o = prev;
                // walk to the start of this run
                if let Some(class) = class_at(buf, o, big) {
                    o = retreat_over_run(buf, o, big, class);
                }
                return o;
            }
        }
    }
}

/// `ge` / `gE`: end of the previous word (inclusive).
///
/// A word-end position is a non-blank char whose following char starts a
/// different run (or the buffer end). We search backwards for the largest
/// such position before `offset`; when none exists the offset is unchanged.
pub fn prev_word_end(buf: &dyn VimBuffer, offset: usize, big: bool) -> usize {
    let mut o = offset;
    while let Some(prev) = buf.prev_char_offset(o) {
        o = prev;
        let Some(c) = buf.char_at(o) else { return o };
        if char_class(c) == Class::Blank || is_cluster_continuation(c) {
            // blanks AND continuation chars are never run ends: a mark
            // glued to the base before it would otherwise report itself
            // as `ge`'s landing spot (mid-cluster parking). The Blank test
            // goes through the CLASS, not `is_whitespace`: a bare CR is
            // Punct and `ge` must land on it (9.1 oracle on `ab\rcd`).
            continue;
        }
        let at_run_end = match buf.next_char_offset(o) {
            Some(next) => class_at(buf, next, big) != class_at(buf, o, big),
            None => true,
        };
        if at_run_end {
            return o;
        }
    }
    o
}

/// `f`/`t`/`F`/`T` helpers: find `target` on the current line. The `till`
/// forms stop one char BEFORE/AFTER the hit — that stop position must still
/// be on the SAME line, or the motion fails (vim: `tx` with the only `x` at
/// column 0 beeps instead of parking the cursor on the previous line's `\n`).
pub fn find_char_forward(
    buf: &dyn VimBuffer,
    offset: usize,
    target: char,
    till: bool,
) -> Option<usize> {
    let line = buf.offset_to_line(offset);
    let line_start = buf.line_start(line);
    let end = buf.line_end(line);
    // The scan is strictly ahead of the cursor and stops at the line's
    // terminator, so one line slice replaces a `char_at` +
    // `next_char_offset` round-trip per character (`char_indices` yields the
    // boundary it just read — a naive host charged two traversals per step).
    // The first character examined is the one AFTER the cursor; no such
    // character (or no line left to search) is the same failure the character
    // walk reported, and it also keeps the slice start on a char boundary.
    let from = buf.next_char_offset(offset)?;
    if from >= end {
        return None;
    }
    let text = buf.slice(from..end);
    let hit = find_char_byte(&text, target).map(|i| from + i)?;
    if !till {
        return Some(hit);
    }
    match crate::buffer::prev_grapheme_offset(buf, hit) {
        Some(prev) if prev >= line_start => Some(prev),
        // hit is the first char of the line: no room to stop
        _ => None,
    }
}

/// The byte index of the first `target` character in `text`, scanning forward.
fn find_char_byte(text: &str, target: char) -> Option<usize> {
    if target.is_ascii() {
        // a one-byte encoding that cannot occur inside a multi-byte character
        return text.as_bytes().iter().position(|&b| b == target as u8);
    }
    text.char_indices()
        .find(|(_, c)| *c == target)
        .map(|(i, _)| i)
}

pub fn find_char_backward(
    buf: &dyn VimBuffer,
    offset: usize,
    target: char,
    till: bool,
) -> Option<usize> {
    let line = buf.offset_to_line(offset);
    let start = buf.line_start(line);
    let line_end = buf.line_end(line);
    if offset <= start {
        return None;
    }
    // one line slice instead of a `prev_char_offset` + `char_at` pair per step
    // (see [`find_char_forward`]); the range is the text strictly BEFORE the
    // cursor, scanned from its end backwards. The first step back decides the
    // failure case exactly as the character walk's `break` did, and keeps the
    // slice's end on a char boundary.
    buf.prev_char_offset(offset)?;
    let text = buf.slice(start..offset);
    let hit = rfind_char_byte(&text, target).map(|i| start + i)?;
    if !till {
        return Some(hit);
    }
    match crate::buffer::next_grapheme_offset(buf, hit) {
        // the stop char must be ON the line (hit can't be the
        // last content char — there'd be nothing to stop on);
        // grapheme-aware: the stop never lands on a trailing
        // combining mark of the hit's own cluster
        Some(next) if next < line_end => Some(next),
        _ => None,
    }
}

/// The byte index of the LAST `target` character in `text`, scanning backward.
fn rfind_char_byte(text: &str, target: char) -> Option<usize> {
    if target.is_ascii() {
        return text.as_bytes().iter().rposition(|&b| b == target as u8);
    }
    text.char_indices()
        .rfind(|(_, c)| *c == target)
        .map(|(i, _)| i)
}

const OPENERS: &[(char, char)] = &[('(', ')'), ('[', ']'), ('{', '}')];

fn bracket_pair(c: char) -> Option<(char, char, bool)> {
    // (char, other, is_opener)
    for (open, close) in OPENERS {
        if c == *open {
            return Some((c, *close, true));
        }
        if c == *close {
            return Some((c, *open, false));
        }
    }
    None
}

/// `%`: find the match of the bracket under the cursor, scanning the whole
/// buffer with nesting. Falls back to the next bracket on the line.
pub fn match_bracket(buf: &dyn VimBuffer, offset: usize) -> Option<usize> {
    // locate a bracket at or after the cursor (same line first, like vim). A
    // cursor sitting INSIDE a character reads as no character at all, and the
    // character walk that decided this broke out immediately on it — the slice
    // path needs the same guard, both to preserve that failure and because a
    // byte index only maps back to a buffer offset from a char boundary.
    let line = buf.offset_to_line(offset);
    let line_end = buf.line_end(line);
    let start = if offset > line_end || buf.char_at(offset).is_none() {
        None
    } else {
        // the character AT `line_end` is the newline (or nothing at all on the
        // last line) and is never a bracket, so the line's content is the whole
        // search range
        first_bracket_in(&buf.slice(offset..line_end), offset)
    };
    let start = start?;

    let (this, mate, is_opener) = bracket_pair(buf.char_at(start)?)?;
    let (this, mate) = bracket_bytes(this, mate);
    if is_opener {
        // the opener at `start` is re-counted by the scan (the depth starts
        // empty and its first character is the opener), exactly as the
        // character walk visited the cursor's own character first
        scan_forward_to_match(&buf.slice(start..buf.len()), start, this, mate)
    } else {
        // `start` is the closer under the cursor: the backward scan counts
        // `mate` (the opener) down from zero, so `this` is the closer byte
        scan_backward_to_match(&buf.slice(0..start), this, mate)
    }
}

/// The first bracket in `text` (searched from its start), reported as a buffer
/// offset given that `text` begins at buffer byte `base`.
fn first_bracket_in(text: &str, base: usize) -> Option<usize> {
    // the brackets are ASCII, so a byte scan cannot land inside a multi-byte
    // character; a wide bracket (`（`) is a different character vim does not
    // match either (no 'matchpairs' entry for it by default)
    text.as_bytes()
        .iter()
        .position(|&b| is_bracket_byte(b))
        .map(|i| base + i)
}

fn is_bracket_byte(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'[' | b']' | b'{' | b'}')
}

/// `}`: start of the next paragraph boundary, buffer end. vim's paragraph
/// boundary is a truly EMPTY line only — a whitespace-only line does NOT
/// stop `}` (9.1 probe: `}` over `aaa | "   " | bbb` lands at buffer end;
/// the old `line_is_blank` check parked on the whitespace line instead).
pub fn next_paragraph(buf: &dyn VimBuffer, offset: usize) -> usize {
    let line = buf.offset_to_line(offset);
    let mut line = line + 1;
    // the line count cannot change during a motion (edits funnel through
    // `VimState::edit_*`, never through a scanner), so it is read once instead
    // of once per step — a host whose `line_count` walks its line index pays
    // that per line otherwise
    let total = buf.line_count();
    while line < total {
        if is_empty_line(buf, line) {
            return buf.line_start(line);
        }
        line += 1;
    }
    buf.len()
}

/// `{`: start of the previous paragraph boundary (see [`next_paragraph`]).
pub fn prev_paragraph(buf: &dyn VimBuffer, offset: usize) -> usize {
    let line = buf.offset_to_line(offset);
    let mut line = line.saturating_sub(1);
    while line > 0 {
        if is_empty_line(buf, line) {
            return buf.line_start(line);
        }
        line -= 1;
    }
    buf.line_start(0)
}

/// Bytes a sentence scan copies out of the buffer at a time.
///
/// A motion's terminator is normally within one sentence of the cursor, and one
/// sentence costs far less to copy than the buffer: a whole-prefix copy per
/// keystroke is what a host whose `slice` allocates charges for a long file.
/// When a window finds nothing the scan widens geometrically, so a terminator
/// far away (or absent) still resolves, at a small multiple of one full copy.
const SENTENCE_WINDOW: usize = 512;

/// How fast [`SENTENCE_WINDOW`] widens after a miss: steep enough that even a
/// whole buffer takes a handful of windows.
const SENTENCE_GROWTH: usize = 8;

/// vim's sentence terminators under the default `'cpoptions'`: `.`, `!`, `?`.
/// They are ASCII, and an ASCII byte is always a character boundary in valid
/// UTF-8, so a byte scan of a buffer slice visits exactly the characters a
/// `char_at` walk visits — in ONE host call instead of a round-trip per
/// character (see [`find_char_forward`]).
fn is_sentence_term(b: u8) -> bool {
    matches!(b, b'.' | b'!' | b'?')
}

/// The index just past the whitespace run beginning at `from`: the first
/// non-whitespace character, or `text.len()` when only whitespace is left.
/// `char::is_whitespace` (not the `w`-family Blank class) is vim's sentence
/// rule here, newlines included.
fn past_ws_run(text: &str, from: usize) -> usize {
    match text[from..]
        .char_indices()
        .find(|(_, c)| !c.is_whitespace())
    {
        Some((i, _)) => from + i,
        None => text.len(),
    }
}

/// The sentence start that the text before the cursor ENDS, searched backwards;
/// `None` = this window offers none, so the caller widens it.
///
/// A window always ends at the cursor, so a terminator's whitespace run is fully
/// visible inside it, and a run that reaches the window's end reaches the cursor
/// too — vim's failed `after < offset` test, which skips that terminator and
/// keeps looking further back.
fn prev_sentence_in(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    for i in (0..bytes.len()).rev() {
        if !is_sentence_term(bytes[i]) {
            continue;
        }
        let after = past_ws_run(text, i + 1);
        if after < text.len() {
            return Some(after);
        }
    }
    None
}

/// `(`: beginning of the current or previous sentence.
pub fn prev_sentence(buf: &dyn VimBuffer, offset: usize) -> usize {
    // The walk starts at the character BEFORE the cursor; no such character
    // (buffer start, or a cursor that is not on a char boundary) is vim's
    // immediate failure, and it is also what keeps the slice's end on a
    // boundary the scanned indices map back to.
    if buf.prev_char_offset(offset).is_none() {
        return 0;
    }
    let mut window = SENTENCE_WINDOW;
    loop {
        let from = crate::buffer::floor_to_char_boundary(buf, offset.saturating_sub(window));
        let text = buf.slice(from..offset);
        if let Some(after) = prev_sentence_in(&text) {
            return from + after;
        }
        if from == 0 {
            return 0;
        }
        window = window.saturating_mul(SENTENCE_GROWTH);
    }
}

/// The next sentence's start inside `text`, searched forwards; `None` = this
/// window offers none.
///
/// Only the FIRST terminator decides, as in vim's forward walk, so a whitespace
/// run that reaches the window's end is a `None` rather than a move to a later
/// terminator: either the buffer ended there (vim finds no character after the
/// run and reports the buffer end) or the window cut the run short and has to
/// widen.
fn next_sentence_in(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    for (i, &byte) in bytes.iter().enumerate() {
        if !is_sentence_term(byte) {
            continue;
        }
        let after = past_ws_run(text, i + 1);
        return if after < text.len() {
            Some(after)
        } else {
            None
        };
    }
    None
}

/// `)`: beginning of the next sentence.
pub fn next_sentence(buf: &dyn VimBuffer, offset: usize) -> usize {
    let len = buf.len();
    // a cursor that is not on a character (or is past the last byte) has
    // nothing ahead of it: vim's walk never runs and reports the buffer end
    if buf.char_at(offset).is_none() {
        return len;
    }
    // the cursor is on a char boundary here, so every slice starts on one
    let mut window = SENTENCE_WINDOW;
    loop {
        let text = buf.slice(offset..offset.saturating_add(window).min(len));
        if let Some(after) = next_sentence_in(&text) {
            return offset + after;
        }
        if offset + text.len() >= len {
            return len;
        }
        window = window.saturating_mul(SENTENCE_GROWTH);
    }
}
