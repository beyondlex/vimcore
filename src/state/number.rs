//! `C-a` / `C-x`: the number-at-cursor increment/decrement — the radix
//! handling (`nrformats=bin,octal,hex` defaults: `0b101`+2 → `0b111`,
//! `077`+3 → `0102`, `0x1f`+2 → `0x21`) and the cursor parking on the
//! result's last digit. Extracted from the state module body; the methods
//! are [`VimState`] members exactly as in the monolith and touch only the
//! cursor fields plus the engine's edit funnels.

use crate::state::{Ctx, VimState};

/// A number literal found on one line: which bytes to rewrite and in what
/// radix. `tok_start`/`prefix_start`/`digits_start`/`num_end` are
/// line-relative byte offsets (`tok_start` also covers an attached `-`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NumberToken {
    pub tok_start: usize,
    pub prefix_start: usize,
    pub digits_start: usize,
    pub num_end: usize,
    pub radix: u32,
}

/// A `C-a`/`C-x` amount and direction.
///
/// vim's count is a `linenr_T` capped at 999999999 (`normal.c`), and
/// `do_addsub` adds it as an unsigned value. The count is therefore kept
/// unsigned here: a huge count cannot reach the arithmetic as a signed
/// overflow first. `sign` is the key direction (`C-a` positive, `C-x`
/// negative), not the sign of the number being edited.
#[derive(Clone, Copy, Debug)]
pub(super) struct NumberDelta {
    magnitude: u64,
    sign: i8,
}

impl NumberDelta {
    pub(super) fn new(positive: bool, count: u64) -> Self {
        NumberDelta {
            // vim caps the typed count at 999999999 (`normal.c`).
            magnitude: count.min(999_999_999),
            sign: if positive { 1 } else { -1 },
        }
    }

    /// Build the signed `i64` delta the state layer passes for one increment
    /// step. The sequential `g C-a` multiplies the (already capped) count per
    /// row, so `magnitude` may legitimately exceed 999999999 there; only the
    /// count cap inside the decimal arithmetic uses `cap`.
    pub(super) fn signed(self, negative: bool) -> i64 {
        let magnitude = self.magnitude.min(i64::MAX as u64) as i64;
        if negative {
            -magnitude
        } else {
            magnitude
        }
    }

    /// Unsigned add/subtract for the radix-prefixed literals, where the sign
    /// is already carried in the replacement text (vim's `do_unsigned`-free
    /// prefixed path keeps `-` as ordinary text and wraps the magnitude).
    fn apply(self, magnitude: u64) -> u64 {
        if self.sign < 0 {
            magnitude.wrapping_sub(self.magnitude)
        } else {
            magnitude.wrapping_add(self.magnitude)
        }
    }
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn is_bin(b: u8) -> bool {
    b == b'0' || b == b'1'
}

fn is_oct(b: u8) -> bool {
    (b'0'..=b'7').contains(&b)
}

/// Locate the literal `C-a` increments when the cursor sits at `cur`: a digit
/// under the cursor anchors on its own run; otherwise the next digit run to
/// the right (vim's `do_addsub`). `finish` is where the run scan stops — the
/// line end for a plain `C-a`, the selection window for visual mode.
///
/// With `visual`, `cur` is the window's LEFT edge and vim's visual branch of
/// `do_addsub` applies: the scan never walks back before the edge, the run
/// ends at `finish`, and a `0x`/`0b`/`0` prefix only counts when the window
/// opens on the marker itself (`v` on the `1` of `0x1f` increments a decimal
/// `1` → `0x2f`, while `v$` gives `0x20`; 9.1 oracles).
fn find_number(bytes: &[u8], cur: usize, finish: usize, visual: bool) -> Option<NumberToken> {
    let len = bytes.len();
    let finish = finish.min(len);
    // "at or after the cursor": a digit UNDER the cursor means THAT number —
    // walk back to the run's first digit, or `129` with the cursor on `9`
    // would only read the `9` (129+1 turning into 1210). A cursor parked at
    // the line end sits VISUALLY on the last char, so a line ending in a
    // digit counts as "on" it too. A non-digit under the cursor starts the
    // search forward; numbers BEFORE the cursor are ignored (E18).
    let on_digit = bytes.get(cur).is_some_and(|b| b.is_ascii_digit())
        || (cur >= len && bytes.last().is_some_and(|b| b.is_ascii_digit()));
    let run_start = if visual {
        // never walk back across the window edge
        (cur..finish).find(|&i| bytes[i].is_ascii_digit())?
    } else if on_digit {
        let mut i = cur.min(len.saturating_sub(1));
        while i > 0 && bytes[i - 1].is_ascii_digit() {
            i -= 1;
        }
        i
    } else if cur < len
        && matches!(bytes[cur], b'x' | b'X' | b'b' | b'B')
        && cur > 0
        && bytes[cur - 1] == b'0'
        && bytes.get(cur + 1).is_some_and(|&b| match bytes[cur] {
            // the prefix only counts when a valid first digit follows
            // (vim 9.1: cursor on the `b` of `0backup` finds NO number)
            b'b' | b'B' => b == b'0' || b == b'1',
            _ => b.is_ascii_hexdigit(),
        })
    {
        // a radix-prefix LETTER counts as "on the number" (vim 9.1 probe:
        // cursor on the `x` of `0x1f` increments the whole literal to
        // `0x20`). Anchor the run at the prefix's own `0` — the run=="0"
        // branch below re-detects the radix and covers the full literal.
        cur - 1
    } else {
        // a HEX LETTER under the cursor (the `f` of `0x1f`): walk back over
        // hexdigits — if the run is led by 0x/0X the cursor IS on the
        // literal (the old forward decimal search found nothing and `0x1f`
        // at `f` never incremented — audit B1)
        let hex_tail = bytes.get(cur).is_some_and(|b| b.is_ascii_hexdigit())
            && (cur + 1 >= len || !bytes[cur + 1].is_ascii_alphabetic());
        if hex_tail {
            let mut i = cur;
            while i > 0 && bytes[i - 1].is_ascii_hexdigit() {
                i -= 1;
            }
            if i >= 2 && matches!(bytes[i - 1], b'x' | b'X') && bytes[i - 2] == b'0' {
                i
            } else {
                (cur..len).find(|&i| bytes[i].is_ascii_digit())?
            }
        } else {
            // vim's do_addsub() (src/ops.c) only understands integer
            // literals: from a non-digit position it moves to the NEXT digit
            // run and adds there. A `.` in front of that run does not turn
            // the token into a float (`1.5` with the cursor on the `.`
            // increments the `5` to `1.6`; 9.1 probe).
            (cur..len).find(|&i| bytes[i].is_ascii_digit())?
        }
    };
    // the run must start before the window ends: a digit at (or past) the
    // selection is outside it
    if run_start >= finish {
        return None;
    }
    let mut run_end = run_start;
    while run_end < bytes.len() && bytes[run_end].is_ascii_digit() {
        run_end += 1;
    }
    let run = &bytes[run_start..run_end];

    // radix detection: digits may sit AFTER a 0x/0X/0b/0B prefix, or the
    // cursor may be ON the prefix's own `0`.
    let (radix, prefix_start, digits_start, num_end) =
        if run_start >= 2 && !run.is_empty() && (!visual || run_start - 2 >= cur) {
            let (r, valid): (u32, fn(u8) -> bool) = match &bytes[run_start - 2..run_start] {
                [b'0', b'x' | b'X'] => (16, is_hex),
                [b'0', b'b' | b'B'] => (2, is_bin),
                _ => (10, is_oct),
            };
            if r != 10 && run.iter().all(|&b| valid(b)) {
                // hex digits continue past 0-9: the run scan above only consumed
                // 0-9, so `0x1f` at the `1` stopped before the `f` (audit B1)
                let mut end = run_end;
                if r == 16 {
                    while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                        end += 1;
                    }
                }
                let end = end.min(finish);
                (r, run_start - 2, run_start, end)
            } else {
                (10, run_start, run_start, run_end)
            }
        } else {
            (10, run_start, run_start, run_end)
        };
    // A lone `0` followed by a radix marker was found before the digits (the
    // cursor sat on the marker's `0`): re-scan past it. The marker only
    // counts when a valid digit follows, so a malformed `0x` / `0b` is the
    // plain decimal `0` (vim's do_addsub: `0b2` + C-a → `1b2`, not `0b3`;
    // `0x` + C-a → `1x`).
    if radix == 10 && run == b"0" {
        if let Some(token) = radix_marker_token(bytes, run_start, finish) {
            return Some(token);
        }
    }
    // decimal (possibly octal): a leading 0 with only 0-7 digits is octal
    let radix = if radix == 10 && run.len() > 1 && run[0] == b'0' && run.iter().all(|&b| is_oct(b))
    {
        8
    } else {
        radix
    };
    // a directly attached minus is part of the number (vim: `-99` + 1 turns
    // into `-98`; `ab-99` with the cursor before it increments to `-98`)
    let tok_start =
        if prefix_start > 0 && bytes[prefix_start - 1] == b'-' && (!visual || prefix_start > cur) {
            prefix_start - 1
        } else {
            prefix_start
        };
    Some(NumberToken {
        tok_start,
        prefix_start,
        digits_start,
        num_end,
        radix,
    })
}

/// The `0x`/`0b` literal starting at `start`, if the marker is followed by at
/// least one valid digit. A bare marker is not a literal: `vim_str2nr` only
/// commits to a radix when `ptr[2]` is a valid digit (`charset.c`).
fn radix_marker_token(bytes: &[u8], start: usize, finish: usize) -> Option<NumberToken> {
    let &marker = bytes.get(start + 1)?;
    let (radix, valid): (u32, fn(u8) -> bool) = match marker {
        b'x' | b'X' => (16, is_hex),
        b'b' | b'B' => (2, is_bin),
        _ => return None,
    };
    let digits_start = start + 2;
    let mut end = digits_start;
    while end < bytes.len().min(finish) && valid(bytes[end]) {
        end += 1;
    }
    (end > digits_start).then_some(NumberToken {
        tok_start: start,
        prefix_start: start,
        digits_start,
        num_end: end,
        radix,
    })
}

impl VimState {
    /// `C-a`/`C-x`: find the number at or after the cursor on this line and
    /// add `delta` to it, cursor on the last digit of the result. Returns
    /// false when no number is found.
    ///
    /// Radix handling follows vim's default `nrformats=bin,octal,hex`:
    /// `0b101`+2 → `0b111`, `077`+3 → `0102` (octal), `0x1f`+2 → `0x21`,
    /// `0XAB`+1 → `0XAC` (prefix and digit case preserved). Decimal literals
    /// with leading zeros are NOT zero-padded (`0099`+2 → `101`, vim same);
    /// a `0`-prefixed run containing 8/9 is decimal, not octal.
    pub(super) fn increment_number_at_cursor(&mut self, ctx: &mut Ctx, delta: i64) -> bool {
        let line = ctx.buf.offset_to_line(self.cursor.offset);
        let start = ctx.buf.line_start(line);
        let end = ctx.buf.line_end(line);
        let text = ctx.buf.slice(start..end);
        let cur = self.cursor.offset - start;
        let Some(token) = find_number(text.as_bytes(), cur, text.len(), false) else {
            return false;
        };
        let delta = NumberDelta {
            magnitude: delta.unsigned_abs(),
            sign: if delta < 0 { -1 } else { 1 },
        };
        self.replace_number(ctx, start, text, token, delta)
    }

    /// One visual `C-a`/`C-x` step: pick the covered lines from the live
    /// selection (linewise covers whole lines; char-wise and block modes
    /// restrict the FIRST and LAST line to the selection's own byte window),
    /// run the increment without touching `.`'s record, then leave visual
    /// mode. The callers fold this into one undo group.
    pub(super) fn visual_increment(&mut self, ctx: &mut Ctx, positive: bool) {
        // Consume the count FIRST: the per-row span below is derived from the
        // live selection, and a count still armed would be folded into the
        // digits typed after the `g` prefix.
        let delta = NumberDelta::new(positive, self.take_total_count().max(1) as u64);
        let Some((anchor, cursor, kind)) = self.visual_selection() else {
            return;
        };
        let linewise = matches!(kind, crate::mode::VisualKind::Line);
        let block = matches!(kind, crate::mode::VisualKind::Block);
        let (lo, hi) = (anchor.min(cursor), anchor.max(cursor));
        let first_line = ctx.buf.offset_to_line(lo);
        let last_line = ctx.buf.offset_to_line(hi);
        // Snapshot every row's window BEFORE the first edit: each rewrite can
        // shift the later lines, and re-deriving a block row from the (now
        // adjusted) anchor/cursor offsets misses the digit (ts=4 probe: the
        // tab row after a one-byte-wider first line stayed at "9").
        let block_rows: Vec<Option<std::ops::Range<usize>>> = if block {
            match crate::ops::span_from_visual_block(self, ctx.buf) {
                Some(bs) => (first_line..=last_line)
                    .map(|line| {
                        bs.rows.get(line.saturating_sub(bs.first_line)).map(|r| {
                            let ls = ctx.buf.line_start(line);
                            r.start.saturating_sub(ls)..r.end.saturating_sub(ls)
                        })
                    })
                    .collect(),
                None => return,
            }
        } else {
            Vec::new()
        };
        // the cursor only drives the search on the line it rests on; on the
        // other covered lines vim searches from the line start
        self.cursor.offset = lo;
        let mut changed = false;
        for (i, line) in (first_line..=last_line).enumerate() {
            // a block restricts BOTH edges to its columns on every row
            let (win_lo, win_hi) = if block {
                match block_rows.get(i).and_then(|r| r.clone()) {
                    Some(r) => (r.start, r.end),
                    None => continue,
                }
            } else if linewise {
                (0, ctx.buf.line_end(line) - ctx.buf.line_start(line))
            } else if line == first_line || line == last_line {
                let win_lo = if line == first_line {
                    lo - ctx.buf.line_start(line)
                } else {
                    0
                };
                let win_hi = if line == last_line {
                    hi + ctx.buf.char_at(hi).map(|c| c.len_utf8()).unwrap_or(0)
                        - ctx.buf.line_start(line)
                } else {
                    ctx.buf.line_end(line) - ctx.buf.line_start(line)
                };
                (win_lo, win_hi)
            } else {
                (0, ctx.buf.line_end(line) - ctx.buf.line_start(line))
            };
            let start = ctx.buf.line_start(line);
            let end = ctx.buf.line_end(line);
            let text = ctx.buf.slice(start..end);
            let Some(token) = find_number(text.as_bytes(), win_lo, win_hi, true) else {
                continue;
            };
            let digits_start = token.digits_start.max(win_lo);
            let num_end = token.num_end.min(win_hi);
            if digits_start >= num_end {
                continue;
            }
            if self.replace_number(
                ctx,
                start,
                text,
                NumberToken {
                    digits_start,
                    num_end,
                    ..token
                },
                delta,
            ) {
                changed = true;
            }
        }
        if !changed {
            // vim redraws to clear the selection and leaves the cursor HOME
            self.cursor.offset = crate::buffer::clamp_cursor(ctx.buf, lo);
            self.finish_visual_op(ctx);
            return;
        }
        // vim parks the cursor on the FIRST line of the selection
        self.cursor.offset = crate::buffer::clamp_cursor(ctx.buf, lo);
        self.finish_visual_op(ctx);
    }

    /// Rewrite the number token (line-relative offsets) parsed in its radix,
    /// plus `delta`. Formats bin/octal/hex with the original prefix and digit
    /// case; `width` is the original digit count, used to keep zero-padding.
    ///
    /// Returns false when a decimal literal does not fit vim's unsigned
    /// 64-bit parse: `do_addsub` reports overflow and leaves the line alone
    /// (it does not saturate).
    fn replace_number(
        &mut self,
        ctx: &mut Ctx,
        line_start: usize,
        text: String,
        token: NumberToken,
        delta: NumberDelta,
    ) -> bool {
        let NumberToken {
            tok_start,
            prefix_start,
            digits_start,
            num_end,
            radix,
        } = token;
        let negative = text[tok_start..].starts_with('-');
        let digits = &text[digits_start..num_end];
        let width = num_end - digits_start;
        // vim's do_addsub strips the '-' from the REPLACED range for a
        // prefixed literal (`0x`/`0b`/octal) and does unsigned arithmetic on
        // the magnitude, leaving the '-' in place as ordinary text — so
        // `-0x0` + C-x wraps to `-0xffffffffffffffff`, not a second minus.
        // Decimal stays signed (`-99` + C-a → `-98`).
        let (sign, magnitude) = if radix == 10 {
            // vim parses the magnitude with vim_str2nr as an UNSIGNED 64-bit
            // value and sets `overflow` when it does not fit; an overflowed
            // literal is left untouched (`18446744073709551616` + C-a).
            let Ok(magnitude) = u64::from_str_radix(digits, radix) else {
                return false;
            };
            // The '-' is folded into the direction, not into the magnitude:
            // vim subtracts unsigned and, when the result wraps past zero,
            // flips the sign and re-reads the distance from zero (`1 + !n`).
            // This reproduces the whole u64 range: `0`+C-x → `-1`,
            // `9223372036854775807`+C-a → `-9223372036854775808`.
            let subtract = (delta.sign < 0) != negative;
            // The amount is whatever the caller chose (count, visual count,
            // or the sequential per-row multiplier); the caller already
            // applied vim's 999999999 typed-count cap.
            let amount = delta.magnitude;
            let (was_negative, result) = if subtract {
                let wrapped = magnitude.wrapping_sub(amount);
                if wrapped > magnitude {
                    (!negative, 1 + !wrapped)
                } else {
                    (negative, wrapped)
                }
            } else {
                let wrapped = magnitude.wrapping_add(amount);
                if wrapped < magnitude {
                    (!negative, !wrapped)
                } else {
                    (negative, wrapped)
                }
            };
            if result == 0 {
                ("", 0)
            } else if was_negative {
                ("-", result)
            } else {
                ("", result)
            }
        } else {
            // prefixed literals wrap unsigned; overflow also leaves it alone
            let Ok(magnitude) = u64::from_str_radix(digits, radix) else {
                return false;
            };
            (
                if negative { "-" } else { "" },
                delta.apply(magnitude),
            )
        };
        // bin/octal/hex results keep the ORIGINAL digit width by zero-padding
        // (`0x10`-1 → `0x0f`, vim probe); decimal never pads (`0099`+2 → `101`)
        let pad = |body: String, width: usize| format!("{body:0>width$}");
        let body = match radix {
            16 => {
                let lower = !text[digits_start..num_end]
                    .bytes()
                    .any(|b| b.is_ascii_uppercase());
                let prefix = &text[prefix_start..prefix_start + 2]; // "0x"/"0X"
                let mut body = prefix.to_owned();
                let digits = pad(format!("{magnitude:x}"), width);
                if lower {
                    body.push_str(&digits);
                } else {
                    body.push_str(&digits.to_uppercase());
                }
                body
            }
            // octal re-adds its marker `0`, padding covers the digits after
            // it (`077`+3 → `0102`, `010`-1 → `007` — vim probes)
            8 => format!("0{}", pad(format!("{magnitude:o}"), width - 1)),
            2 => {
                let prefix = &text[prefix_start..prefix_start + 2]; // "0b"/"0B"
                format!("{prefix}{}", pad(format!("{magnitude:b}"), width))
            }
            _ => magnitude.to_string(),
        };
        let new_text = format!("{sign}{body}");

        self.begin_edit();
        let abs = line_start + tok_start;
        self.edit_replace(ctx, abs..line_start + num_end, &new_text);
        self.bump(ctx);
        // cursor on the last digit of the new number
        self.cursor.offset = (abs + new_text.len() - 1).max(abs);
        self.cursor.desired_col = None;
        self.end_edit(ctx);
        true
    }
}
