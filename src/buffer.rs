//! The host-facing text model.
//!
//! The engine never owns the buffer: the host implements [`VimBuffer`] (and
//! [`VimBufferMut`] if it wants the engine to edit). All offsets are **UTF-8
//! byte offsets**; conversion to/from UTF-16 (the gpui `InputHandler`
//! coordinate space) happens once, at the integration boundary.

use std::ops::Range;

/// Read-only text access with line semantics.
///
/// Lines are 0-based. A line's range extends over its terminating `\n` when
/// present. The final line of a buffer typically has no trailing newline.
/// An empty buffer still has exactly one line.
pub trait VimBuffer {
    /// Total length in bytes.
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Number of lines (>= 1).
    fn line_count(&self) -> usize;
    /// The character that starts at byte `offset`, if `offset` is a char
    /// boundary inside the buffer.
    fn char_at(&self, offset: usize) -> Option<char>;
    /// The byte offset of the character that *ends* at `offset`
    /// (i.e. the previous char boundary), if any.
    fn prev_char_offset(&self, offset: usize) -> Option<usize>;
    /// `[start, end)` covering `line` including its newline, if any.
    fn line_range(&self, line: usize) -> Range<usize>;
    /// The 0-based line containing byte `offset`.
    fn offset_to_line(&self, offset: usize) -> usize;
    /// Copy a byte range out of the buffer.
    fn slice(&self, range: Range<usize>) -> String;

    // ---- provided helpers -------------------------------------------------

    fn line_start(&self, line: usize) -> usize {
        self.line_range(line).start
    }

    /// Index of the last line. The TCK guarantees `line_count() >= 1`, but a
    /// conforming host is not the only caller (`VimBuffer` is public), so this
    /// saturates instead of underflowing the way a bare `line_count() - 1`
    /// would on a 0-line buffer.
    fn last_line(&self) -> usize {
        self.line_count().saturating_sub(1)
    }

    /// Offset of the line's end, *before* the newline.
    fn line_end(&self, line: usize) -> usize {
        let range = self.line_range(line);
        if range.end > range.start && self.char_at(range.end - 1) == Some('\n') {
            range.end - '\n'.len_utf8()
        } else {
            range.end
        }
    }

    fn line_content(&self, line: usize) -> String {
        let range = self.line_range(line);
        let end = self.line_end(line);
        self.slice(range.start..end)
    }

    fn next_char_offset(&self, offset: usize) -> Option<usize> {
        let c = self.char_at(offset)?;
        Some(offset + c.len_utf8())
    }

    /// Byte length of the leading indentation of `line`, and whether the line
    /// is blank.
    fn line_indent(&self, line: usize) -> (usize, bool) {
        let start = self.line_start(line);
        let end = self.line_end(line);
        let mut offset = start;
        while offset < end {
            match self.char_at(offset) {
                Some(c @ (' ' | '\t')) => offset += c.len_utf8(),
                _ => return (offset - start, false),
            }
        }
        (offset - start, true)
    }

    /// Offset of the first non-blank character of `line`. On a whitespace
    /// ONLY line there is none — vim parks the cursor on the LAST character
    /// instead (vim 9.1: `^` on `"   "` sits on col 3), never on the newline:
    /// a cursor on the `\n` would make later `dw`/`diw` swallow the line
    /// break. An empty line keeps its start.
    ///
    /// A width-0 char at the landing spot (a leading combining mark —
    /// `"\u{0301}abc"`, or a mark trailing the indent) is skipped: it is a
    /// cluster continuation, invisible, and parking there would let `x`
    /// split the cluster. The first VISIBLE non-blank char is the target.
    fn first_non_blank(&self, line: usize) -> usize {
        let start = self.line_start(line);
        let (indent, _) = self.line_indent(line);
        let end = self.line_end(line);
        let mut at = (start + indent).min(end);
        while at < end && self.char_at(at).is_some_and(is_cluster_continuation) {
            at += self.char_at(at).map_or(1, |c| c.len_utf8());
        }
        if at == end && end > start {
            // whitespace-only line (with or without a final newline): park on
            // the last VISIBLE char — walk back off any trailing continuation
            // run first (a line of spaces + a combining mark ends in a mark;
            // parking there would put the cursor mid-cluster). The noeol
            // final line hits the same rule: vim 9.1 `:2` on "foo\n   "
            // lands on the last space, not one past the buffer end.
            let mut p = end;
            while let Some(prev) = self.prev_char_offset(p) {
                if prev < start {
                    break;
                }
                match self.char_at(prev) {
                    Some(c) if is_cluster_continuation(c) => p = prev,
                    _ => break,
                }
            }
            return self.prev_char_offset(p).unwrap_or(start).max(start);
        }
        at
    }

    /// Is `offset` at (or past) the end of its line, before the newline?
    fn at_line_end(&self, offset: usize) -> bool {
        let line = self.offset_to_line(offset);
        offset >= self.line_end(line)
    }

    fn line_is_blank(&self, line: usize) -> bool {
        self.line_indent(line).1
    }
}

/// Mutating text access. Every engine edit funnels through the two write
/// primitives, which keeps the undo transaction boundary visible to the host.
///
/// Both primitives are **optional**: the default refuses (`false`), so a
/// read-only host (a diff viewer, a log pager) joins the engine with an EMPTY
/// impl and lets the engine's `'modifiable'` gate report vim's `E21` instead
/// of having to fake the edit path.
///
/// A host that accepts edits returns `true` and performs the mutation; a
/// `false` return means "nothing happened" and the engine leaves every stored
/// offset (marks, jumplist, changelist) alone.
pub trait VimBufferMut: VimBuffer {
    /// Insert `text` at `offset`; `false` = refused, nothing was written.
    fn insert_text(&mut self, offset: usize, text: &str) -> bool {
        let _ = (offset, text);
        false
    }

    /// Delete `range`; `false` = refused, nothing was removed.
    fn delete_range(&mut self, range: Range<usize>) -> bool {
        let _ = range;
        false
    }

    /// [`VimBufferMut::delete_range`] + [`VimBufferMut::insert_text`]. Hosts
    /// that model edits atomically should override this one: the default is
    /// two separate steps and a refused insert leaves the deletion applied.
    fn replace_range(&mut self, range: Range<usize>, text: &str) -> bool {
        if !self.delete_range(range.clone()) {
            return false;
        }
        self.insert_text(range.start, text)
    }
}

/// The read-only entry point of the pipeline: a `&dyn VimBuffer` dressed up
/// as a [`VimBufferMut`] whose write primitives always refuse.
///
/// This is what lets [`crate::state::VimState::handle_key_ro`] reuse the ONE
/// key pipeline instead of carrying a second 6k-line copy of it: the main
/// pipeline asks for `&mut dyn VimBufferMut`, and this adapter answers with a
/// read-only view. `'modifiable' = off` (enforced by `handle_key_ro`) is the
/// first line of defence; the refusing primitives are the second — any write
/// that slips past the gate still cannot reach the host's text.
pub struct RoBuffer<'a> {
    buf: &'a dyn VimBuffer,
}

impl<'a> RoBuffer<'a> {
    pub fn new(buf: &'a dyn VimBuffer) -> Self {
        RoBuffer { buf }
    }
}

// Forwarding (not just the required methods): a host may override any provided
// helper (`first_non_blank`, `line_indent`, …) with a cheaper implementation,
// and the adapter must not silently fall back to the generic default.
impl VimBuffer for RoBuffer<'_> {
    fn len(&self) -> usize {
        self.buf.len()
    }
    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
    fn line_count(&self) -> usize {
        self.buf.line_count()
    }
    fn char_at(&self, offset: usize) -> Option<char> {
        self.buf.char_at(offset)
    }
    fn prev_char_offset(&self, offset: usize) -> Option<usize> {
        self.buf.prev_char_offset(offset)
    }
    fn line_range(&self, line: usize) -> Range<usize> {
        self.buf.line_range(line)
    }
    fn offset_to_line(&self, offset: usize) -> usize {
        self.buf.offset_to_line(offset)
    }
    fn slice(&self, range: Range<usize>) -> String {
        self.buf.slice(range)
    }
    fn line_start(&self, line: usize) -> usize {
        self.buf.line_start(line)
    }
    fn line_end(&self, line: usize) -> usize {
        self.buf.line_end(line)
    }
    fn line_content(&self, line: usize) -> String {
        self.buf.line_content(line)
    }
    fn next_char_offset(&self, offset: usize) -> Option<usize> {
        self.buf.next_char_offset(offset)
    }
    fn line_indent(&self, line: usize) -> (usize, bool) {
        self.buf.line_indent(line)
    }
    fn first_non_blank(&self, line: usize) -> usize {
        self.buf.first_non_blank(line)
    }
    fn at_line_end(&self, offset: usize) -> bool {
        self.buf.at_line_end(offset)
    }
    fn line_is_blank(&self, line: usize) -> bool {
        self.buf.line_is_blank(line)
    }
}

// No methods on purpose: both write primitives keep their refusing default.
impl VimBufferMut for RoBuffer<'_> {}

// Clamp helpers: engine offsets are always char boundaries that stay inside
// their line — every offset arriving from OUTSIDE the engine (a host click,
// a stored mark after a length-preserving replace, a stale jumplist entry)
// passes through these before the cursor or `offset_to_line` sees it.

/// Never park the cursor inside the `\n`.
pub fn clamp_to_line_end(buf: &dyn VimBuffer, offset: usize) -> usize {
    let line = buf.offset_to_line(offset);
    offset.min(buf.line_end(line))
}

/// Floor `offset` to the nearest char boundary at or below it. Equal-length
/// replacements can move inner byte boundaries, leaving stored offsets
/// (marks, changelist, jumplist) pointing mid-character.
///
/// `offset == buf.len()` is always a boundary (the buffer end) and returns
/// unchanged — `char_at(len)` is `None` only because no char STARTS there,
/// not because the offset is mid-char. Flooring it to the last char's start
/// silently SHRANK host-supplied replace ranges that end at the buffer end
/// (`replace_range(5..7, …)` on a 7-byte buffer edited only 5..6, leaving
/// the last char behind — the IME commit-at-EOF corruption this guard
/// fixed).
pub fn floor_to_char_boundary(buf: &dyn VimBuffer, offset: usize) -> usize {
    let mut offset = offset.min(buf.len());
    if offset == buf.len() {
        return offset;
    }
    while offset > 0 && buf.char_at(offset).is_none() {
        offset -= 1;
    }
    offset
}

/// Floor both ends of a byte pair and normalize them to `(lo, hi)`.
///
/// Every range captured BEFORE an edit is replayed onto the post-edit text
/// (marks, `'<`/`'>`, visual bounds): the bytes may have shifted mid-char,
/// and a host-supplied pair can arrive reversed. One helper keeps the floor
/// and the min/max in the same order everywhere.
pub fn clamped_pair(buf: &dyn VimBuffer, a: usize, b: usize) -> (usize, usize) {
    let a = floor_to_char_boundary(buf, a);
    let b = floor_to_char_boundary(buf, b);
    (a.min(b), a.max(b))
}

/// The start of the grapheme cluster CONTAINING byte `offset` (`offset`
/// itself when it sits on a visible starter). A width-0 char at `offset`
/// walks back to its base — except across a `\n` (GB4): a mark at a line
/// start is its own cluster and stays put. This is the right landing rule
/// for a cursor parked on a byte that an edit just turned into a
/// continuation char (a pasted leading mark glues onto the char before it).
pub fn grapheme_cluster_start(buf: &dyn VimBuffer, offset: usize) -> usize {
    let mut s = offset;
    while let Some(c) = buf.char_at(s) {
        if is_cluster_continuation(c) {
            match buf.prev_char_offset(s) {
                Some(p) if buf.char_at(p) != Some('\n') => s = p,
                _ => break,
            }
        } else {
            break;
        }
    }
    s
}

/// Clamp for CURSOR placement (normal/visual): like [`clamp_to_line_end`],
/// but when the result sits past the line's last character it steps back ONTO
/// that character. Vim's normal-mode cursor never rests past the last char —
/// neither on the `\n` of a non-empty line (where later `dw`/`diw` would
/// swallow the line break) nor on a final line's phantom end (`w` at the
/// buffer end must leave the cursor ON the last character, vim probe: `wx`
/// after a single-word line deletes it). Empty lines keep their start — there
/// is no character to sit on, the start IS the newline position.
///
/// The result is additionally snapped onto a GRAPHEME START: an edit can land
/// a width-0 continuation char exactly on the clamped offset (a visual-block
/// `p` pasting a leading combining mark glues it onto the char before it, a
/// `gJ` seam can expose a mark mid-line) — resting there would let `x` split
/// the cluster, so the cursor rests on the cluster's base instead (fuzz
/// round 25).
pub fn clamp_cursor(buf: &dyn VimBuffer, offset: usize) -> usize {
    let offset = clamp_to_line_end(buf, offset);
    let line = buf.offset_to_line(offset);
    let end = buf.line_end(line);
    let offset = if offset >= end && end > buf.line_start(line) {
        // step back onto the last GRAPHEME start, not the last char: on a
        // line ending in a cluster (`"e\u{0301}"`, ZWJ families) the last
        // CHAR is a continuation — a cursor parked there lets `x` split the
        // cluster (deleting only the mark, leaving a bare base)
        prev_grapheme_offset(buf, end).unwrap_or(end)
    } else {
        offset
    };
    // mid-line snap: the char AT the offset may itself be a continuation
    if matches!(
        buf.char_at(offset),
        Some(c) if is_cluster_continuation(c)
    ) {
        grapheme_cluster_start(buf, offset)
    } else {
        offset
    }
}

// ---- display columns & graphemes (wide-char aware) ---------------------------
//
// The engine's cursor and columns are BYTE offsets, but "column" semantics
// (j/k preservation, `|`) are DISPLAY columns: CJK chars are 2 cells,
// combining marks are 0. Grapheme boundaries keep multi-char clusters
// (emoji families, accents) atomic under h/l/x/r/~.

/// Display width of a char: 0 for combining marks, 2 for East Asian
/// wide/fullwidth, 1 otherwise. Control chars count as 1 for bookkeeping.
pub fn char_display_width(c: char) -> usize {
    unicode_width::UnicodeWidthChar::width(c).unwrap_or(1)
}

/// Display width of a char at display column `col`, honoring `'tabstop'`:
/// a TAB expands to the next multiple of `ts` (audit A1/A2 — the plain
/// [`char_display_width`] counts a TAB as one cell, which made `|`, `j`/`k`
/// and the scroll family drift on tabbed lines).
pub fn char_display_width_at(c: char, col: usize, ts: usize) -> usize {
    if c == '\t' {
        ts.max(1) - col % ts.max(1)
    } else {
        char_display_width(c)
    }
}

/// Display width of `text` starting at column 0, expanding TABs per
/// `'tabstop'`. The width-of-a-string companion to [`char_display_width_at`]:
/// indent arithmetic (`]p`/`[p`, `gq` indents) must not count a TAB as one
/// cell, or a tabbed indent is re-expressed at the wrong column.
pub fn display_width_with(text: &str, ts: usize) -> usize {
    let mut col = 0;
    for c in text.chars() {
        col += char_display_width_at(c, col, ts);
    }
    col
}

/// Leading whitespace spanning `width` display cells: all spaces under
/// `'expandtab'`, otherwise whole TABs at `'tabstop'` boundaries plus a space
/// remainder (vim's `set_indent`). The single spelling every indent synthesis
/// (`>>`/`<<`, `<C-t>`/`<C-d>`, `:le`/`:ce`/`:ri` padding) goes through.
pub fn indent_whitespace(width: usize, expandtab: bool, ts: usize) -> String {
    if expandtab {
        return " ".repeat(width);
    }
    let ts = ts.max(1);
    let tabs = width / ts;
    let mut out = "\t".repeat(tabs);
    out.push_str(&" ".repeat(width - tabs * ts));
    out
}

/// Is `c` a grapheme-cluster CONTINUATION (combining mark, variation
/// selector, ZWJ, tag char)? Continuations are invisible: they ride on the
/// starter before them, so a cursor must never land between a base and its
/// marks (`x` there would split the cluster) and a word run must not end at
/// one. Every such char has display width 0 — ZWJ (U+200D) included, so the
/// width test alone is the whole rule (an older spelling of this predicate
/// carried a redundant `c == '\u{200D}' ||` arm). A newline has width 1 and
/// is therefore never a continuation, which is what makes the UAX #29 GB4
/// hard boundary fall out of this test for free.
pub fn is_cluster_continuation(c: char) -> bool {
    char_display_width(c) == 0
}

/// The display column of `offset` within its line.
pub fn display_column(buf: &dyn VimBuffer, offset: usize) -> usize {
    display_column_with(buf, offset, 1)
}

/// [`display_column`] with TAB expansion per `'tabstop'`.
pub fn display_column_with(buf: &dyn VimBuffer, offset: usize, ts: usize) -> usize {
    let start = buf.line_start(buf.offset_to_line(offset));
    let mut column = 0;
    let mut o = start;
    while o < offset {
        match buf.char_at(o) {
            Some(c) => {
                column += char_display_width_at(c, column, ts);
                o += c.len_utf8();
            }
            None => break,
        }
    }
    column
}

/// The byte offset of the char covering display column `col` in `line`
/// (the line end when `col` is at or past the last char).
pub fn offset_for_display_column(buf: &dyn VimBuffer, line: usize, col: usize) -> usize {
    offset_for_display_column_with(buf, line, col, 1)
}

/// [`offset_for_display_column`] with TAB expansion per `'tabstop'` (audit
/// A1/A2). A column INSIDE a TAB's expansion lands ON the TAB — vim's
/// `4|` on "ab\tc" parks on the tab itself, and `x` then deletes it.
pub fn offset_for_display_column_with(
    buf: &dyn VimBuffer,
    line: usize,
    col: usize,
    ts: usize,
) -> usize {
    let start = buf.line_start(line);
    let end = buf.line_end(line);
    let mut covered = 0usize;
    let mut o = start;
    while o < end {
        match buf.char_at(o) {
            Some(c) => {
                let w = char_display_width_at(c, covered, ts);
                if covered + w > col {
                    break;
                }
                covered += w;
                o += c.len_utf8();
            }
            None => break,
        }
    }
    if o >= end && end > start {
        // past the last char: vim clamps `j`/`|` onto the last character —
        // the last GRAPHEME start (see clamp_cursor: a continuation char is
        // not a valid resting spot)
        return prev_grapheme_offset(buf, end).unwrap_or(start);
    }
    o
}

/// Byte offset of the char whose display-column span covers `col` in `line`
/// (TABs expand by `ts`). `None` when the line ends before `col`.
///
/// Unlike [`offset_for_display_column_with`], which CLAMPS an over-column
/// query onto the last char (the `j`/`|` landing semantics), this is the
/// strict "is there a character in this cell" test — vim's `ins_copychar`
/// (used by `<C-e>`/`<C-y>` in both Insert and `r` mode).
pub fn char_offset_covering_column(
    buf: &dyn VimBuffer,
    line: usize,
    col: usize,
    ts: usize,
) -> Option<usize> {
    let start = buf.line_start(line);
    let end = buf.line_end(line);
    let mut covered = 0usize;
    let mut o = start;
    while o < end {
        let c = buf.char_at(o)?;
        let w = char_display_width_at(c, covered, ts);
        if covered <= col && col < covered + w {
            return Some(o);
        }
        covered += w;
        o += c.len_utf8();
    }
    None
}

/// Next grapheme boundary: trailing width-0 chars (combining marks,
/// variation selectors) attach to the base char, and a ZWJ glues the next
/// char into the same cluster (emoji families). A width-0 char whose LEFT
/// neighbor is `\n` is NOT glued — the newline is a hard boundary (UAX #29
/// GB4) and the mark forms its own cluster (mirror of
/// [`prev_grapheme_offset`]).
pub fn next_grapheme_offset(buf: &dyn VimBuffer, offset: usize) -> Option<usize> {
    let mut o = buf.next_char_offset(offset)?;
    while let Some(c) = buf.char_at(o) {
        if c == '\u{200D}' {
            // skip the ZWJ *and* the character it joins, then keep scanning:
            // a family emoji is base-ZWJ-base-ZWJ-base. A newline is a hard
            // boundary on BOTH sides (UAX #29 GB4/GB5 outrank the ZWJ rules):
            // a ZWJ at a line start stands alone, and "…base ZWJ \n" ends
            // the cluster at the ZWJ (the joined char must not be the `\n`)
            if buf.prev_char_offset(o).and_then(|p| buf.char_at(p)) == Some('\n') {
                break;
            }
            let Some(after) = buf.next_char_offset(o) else {
                break;
            };
            if buf.char_at(after) == Some('\n') {
                o = after;
                break;
            }
            let Some(joined_end) = buf.next_char_offset(after) else {
                break;
            };
            o = joined_end;
        } else if is_cluster_continuation(c) {
            // a mark right after a newline stands alone (GB4)
            match buf.prev_char_offset(o) {
                Some(p) if buf.char_at(p) == Some('\n') => break,
                _ => o += c.len_utf8(),
            }
        } else {
            break;
        }
    }
    Some(o)
}

/// Number of grapheme clusters in `range` — clusters, not chars: a base
/// plus its combining marks is ONE unit (vim's visual `r` fills composed
/// characters, so `#`+VS16 takes one replacement char, not two).
pub fn grapheme_count(buf: &dyn VimBuffer, range: Range<usize>) -> usize {
    let mut n = 0usize;
    let mut o = range.start;
    while o < range.end {
        match next_grapheme_offset(buf, o) {
            Some(next) if next <= range.end => {
                n += 1;
                o = next;
            }
            _ => break,
        }
    }
    n
}

/// Start of the last grapheme cluster in `s` (`None` when empty) — the
/// `&str` mirror of [`prev_grapheme_offset`], for byte records kept outside
/// a buffer (the block-insert session's typed text) that must shrink by the
/// same span a cluster-aware backspace removed from the buffer.
pub fn last_grapheme_start(s: &str) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut start = 0usize;
    let mut o = 0usize;
    let mut prev_zwj = false;
    // the ZWJ we just passed was itself glued to the cluster behind it —
    // false right after a newline/buffer start, where it stands alone (GB4)
    let mut prev_zwj_glued = false;
    let mut prev_char: Option<char> = None;
    for c in s.chars() {
        let at = o;
        o += c.len_utf8();
        let prev = prev_char;
        prev_char = Some(c);
        if is_cluster_continuation(c) {
            // continuation char: the cluster keeps its current start — but a
            // newline behind it is a hard boundary (GB4): the mark stands
            // alone and starts its own cluster (mirror of
            // [`prev_grapheme_offset`])
            if prev == Some('\n') {
                start = at;
            }
            prev_zwj = c == '\u{200D}';
            prev_zwj_glued = prev_zwj && prev.is_some_and(|p| p != '\n');
            continue;
        }
        // a starter glued by a preceding ZWJ belongs to the cluster behind —
        // a newline is never glued (GB4/GB5, mirror of
        // [`prev_grapheme_offset`]), and a ZWJ that itself stands alone
        // (line start / buffer start) does not glue the starter either
        if !prev_zwj || c == '\n' || !prev_zwj_glued {
            start = at;
        }
        prev_zwj = false;
        prev_zwj_glued = false;
    }
    Some(start)
}

/// Previous grapheme boundary (the mirror of [`next_grapheme_offset`]).
///
/// The scan must decide whether the candidate `s` (a char start) is a cluster
/// START or a cluster CONTINUATION. The char AT `s` answers that: a width-0
/// char (combining mark / variation selector) or a ZWJ attaches backward, so
/// the cluster starts further left. A starter whose immediately preceding
/// char is a ZWJ is glued to the cluster behind it (emoji families:
/// base-ZWJ-base-ZWJ-base resolves back to the first base).
///
/// The backward walk STOPS at a `\n`: a newline is a hard grapheme boundary
/// (UAX #29 GB4/GB5), so a width-0 char at a line start is its OWN cluster —
/// gluing it onto the previous line's `\n` made [`clamp_cursor`] and
/// `Motion::LineEnd` walk the cursor onto the PREVIOUS line's newline
/// (`"x\n\u{0301}"` + `w` to the buffer end parked at the `\n`, where `x`
/// joined the lines). Callers may still clamp to their own line with
/// `.max(line_start)`, but the function itself now never crosses one.
///
/// Checking the char BEFORE `s` instead (the original implementation) missed
/// trailing zero-width chars entirely: on `"e\u{0301}"` it returned the
/// mark's own offset — parking the cursor mid-cluster after `<Esc>` at line
/// end, where `x` then split the cluster (deleting only the mark).
pub fn prev_grapheme_offset(buf: &dyn VimBuffer, offset: usize) -> Option<usize> {
    let mut s = buf.prev_char_offset(offset)?;
    while let Some(c) = buf.char_at(s) {
        if is_cluster_continuation(c) {
            // s sits on a continuation char: the cluster starts further left
            // — unless that left neighbor is the newline (hard boundary):
            // the mark stands alone and s IS the cluster start
            match buf.prev_char_offset(s) {
                Some(p) if buf.char_at(p) != Some('\n') => s = p,
                _ => break,
            }
            continue;
        }
        // s is a starter; a ZWJ immediately before it glues it to the
        // cluster behind (mirror of the forward ZWJ handling) — but a
        // newline is never glued (GB4/GB5: the hard boundary outranks the
        // ZWJ join)
        match buf.prev_char_offset(s) {
            Some(p) if c != '\n' && buf.char_at(p) == Some('\u{200D}') => {
                // the ZWJ itself only drags the starter into the cluster
                // behind it when the ZWJ is glued there too. A ZWJ at a line
                // start (or buffer start) STANDS ALONE in the forward scan —
                // gluing the starter onto it anyway made the backward scan
                // claim a cluster ("ZWJ base") the forward scan splits in
                // two, so `$` parked the cursor on the invisible ZWJ where
                // `x` deleted just the joiner and left a bare base
                match buf.prev_char_offset(p) {
                    Some(pp) if buf.char_at(pp) != Some('\n') => s = p,
                    _ => break,
                }
            }
            _ => break,
        }
    }
    Some(s)
}
