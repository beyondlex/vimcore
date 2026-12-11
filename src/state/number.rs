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
    // cursor sat on the marker's `0`): re-scan past it.
    if radix == 10 && run == b"0" {
        if let Some(&p) = bytes.get(run_start + 1) {
            let (r, valid): (u32, fn(u8) -> bool) = match p {
                b'x' | b'X' => (16, is_hex),
                b'b' | b'B' => (2, is_bin),
                _ => (10, is_oct),
            };
            let mut e = run_start + 2;
            while e < bytes.len() && valid(bytes[e]) {
                e += 1;
            }
            let e = e.min(finish);
            if r != 10 && e > run_start + 2 {
                return Some(NumberToken {
                    tok_start: run_start,
                    prefix_start: run_start,
                    digits_start: run_start + 2,
                    num_end: e,
                    radix: r,
                });
            }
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
    let tok_start = if prefix_start > 0
        && bytes[prefix_start - 1] == b'-'
        && (!visual || prefix_start - 1 >= cur)
    {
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
        self.replace_number(ctx, start, text, token, delta)
    }

    /// One visual `C-a`/`C-x` step: pick the covered lines from the live
    /// selection (linewise covers whole lines; char-wise and block modes
    /// restrict the FIRST and LAST line to the selection's own byte window),
    /// run the increment without touching `.`'s record, then leave visual
    /// mode. The callers fold this into one undo group.
    pub(super) fn visual_increment(&mut self, ctx: &mut Ctx, delta: i64) {
        let Some((anchor, cursor, kind)) = self.visual_selection() else {
            return;
        };
        let linewise = matches!(kind, crate::mode::VisualKind::Line);
        let block = matches!(kind, crate::mode::VisualKind::Block);
        let (lo, hi) = (anchor.min(cursor), anchor.max(cursor));
        let first_line = ctx.buf.offset_to_line(lo);
        let last_line = ctx.buf.offset_to_line(hi);
        let count = self.take_total_count().max(1) as i64;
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
        // other covered lines vim searches from the line start (see
        // `increment_visual_selection`)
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
                count * delta,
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
    /// case. `prefix_end` is where the token's original digits ended, used to
    /// keep the written width.
    fn replace_number(
        &mut self,
        ctx: &mut Ctx,
        line_start: usize,
        text: String,
        token: NumberToken,
        delta: i64,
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
            // unrepresentable literals saturate (vim errors instead;
            // saturation at least keeps the sign from flipping through wrap)
            let magnitude = i128::from_str_radix(digits, radix)
                .ok()
                .and_then(|v| i64::try_from(v).ok())
                .unwrap_or(i64::MAX);
            let new_value = if negative {
                (-magnitude).saturating_add(delta)
            } else {
                magnitude.saturating_add(delta)
            };
            if new_value < 0 {
                ("-", new_value.unsigned_abs())
            } else {
                ("", new_value.unsigned_abs())
            }
        } else {
            // overflow: vim leaves the literal alone
            let Ok(magnitude) = u64::from_str_radix(digits, radix) else {
                return false;
            };
            (
                if negative { "-" } else { "" },
                magnitude.wrapping_add_signed(delta),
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
