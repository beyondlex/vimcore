//! `C-a` / `C-x`: the number-at-cursor increment/decrement — the radix
//! handling (`nrformats=bin,octal,hex` defaults: `0b101`+2 → `0b111`,
//! `077`+3 → `0102`, `0x1f`+2 → `0x21`), the float form and the cursor
//! parking on the result's last digit. Extracted from the state module
//! body; the methods are [`VimState`] members exactly as in the monolith
//! and touch only the cursor fields plus the engine's edit funnels.

use crate::state::{Ctx, VimState};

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
        let bytes = text.as_bytes();

        // cursor column (bytes) within the line
        let cur = self.cursor.offset - start;
        // "at or after the cursor": a digit UNDER the cursor means THAT
        // number — walk back to the run's first digit, or `129` with the
        // cursor on `9` would only read the `9` (129+1 turning into 1210).
        // A cursor parked at the line end sits VISUALLY on the last char,
        // so a line ending in a digit counts as "on" it too. A non-digit
        // under the cursor starts the search forward; numbers BEFORE the
        // cursor are ignored (vim reports E18 instead).
        let on_digit = bytes.get(cur).is_some_and(|b| b.is_ascii_digit())
            || (cur >= text.len() && text.ends_with(|c: char| c.is_ascii_digit()));
        let run_start = if on_digit {
            let mut i = cur.min(text.len().saturating_sub(1));
            while i > 0 && bytes[i - 1].is_ascii_digit() {
                i -= 1;
            }
            i
        } else if cur < text.len()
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
            // a radix-prefix LETTER counts as "on the number" (vim 9.1
            // probe: cursor on the `x` of `0x1f` increments the whole
            // literal to `0x20`; treating `x` as plain text grabbed the
            // bare digit run `1` and spliced garbage around it). Anchor
            // the run at the prefix's own `0` — the run=="0" branch below
            // re-detects the radix and covers the full literal.
            cur - 1
        } else {
            // a HEX LETTER under the cursor (the `f` of `0x1f`): walk back
            // over hexdigits — if the run is led by 0x/0X the cursor IS on
            // the literal (the old forward decimal search found nothing and
            // `0x1f` at `f` never incremented — audit B1)
            let hex_tail = bytes.get(cur).is_some_and(|b| b.is_ascii_hexdigit())
                && (cur + 1 >= text.len() || !bytes[cur + 1].is_ascii_alphabetic());
            if hex_tail {
                let mut i = cur;
                while i > 0 && bytes[i - 1].is_ascii_hexdigit() {
                    i -= 1;
                }
                if i >= 2 && matches!(bytes[i - 1], b'x' | b'X') && bytes[i - 2] == b'0' {
                    i
                } else {
                    match (cur..text.len()).find(|&i| bytes[i].is_ascii_digit()) {
                        Some(i) => i,
                        None => return false,
                    }
                }
            } else {
                match (cur..text.len()).find(|&i| bytes[i].is_ascii_digit()) {
                    Some(i) => {
                        // a float token ahead (`1.5` with the cursor on the
                        // `.`): vim finds the WHOLE float and adds delta in
                        // floating point (oracle: `.` of `1.5` + C-a →
                        // `2.5` — audit B2; the old forward scan landed on
                        // the `5` and produced `1.6`)
                        if i >= 2 && bytes[i - 1] == b'.' && bytes[i - 2].is_ascii_digit() {
                            let mut fstart = i - 2;
                            while fstart > 0
                                && (bytes[fstart - 1].is_ascii_digit() || bytes[fstart - 1] == b'.')
                            {
                                fstart -= 1;
                            }
                            let mut fend = i;
                            while fend < text.len() && bytes[fend].is_ascii_digit() {
                                fend += 1;
                            }
                            let float_text = &text[fstart..fend];
                            if let Ok(v) = float_text.parse::<f64>() {
                                let result = v + delta as f64;
                                let formatted = if result == result.trunc() && result.abs() < 1e15 {
                                    format!("{:.1}", result)
                                } else {
                                    format!("{result}")
                                };
                                self.begin_edit();
                                self.edit_replace(ctx, start + fstart..start + fend, &formatted);
                                // the integer path bumps inside the edit group
                                // (replace_number) — the float path used to
                                // skip it, losing the changelist entry, the
                                // `'. mark, host.changed() and the hlsearch
                                // republish for float C-a
                                self.bump(ctx);
                                self.end_edit(ctx);
                                self.land_cursor(ctx.buf, start + fstart + formatted.len() - 1);
                                return true;
                            }
                        }
                        i
                    }
                    None => return false,
                }
            }
        };
        let mut run_end = run_start;
        while run_end < text.len() && bytes[run_end].is_ascii_digit() {
            run_end += 1;
        }
        let run = &text[run_start..run_end];

        // radix detection (see the doc comment): digits may sit AFTER a
        // 0x/0X/0b/0B prefix, or the cursor may be ON the prefix's own `0`
        fn is_hex(b: u8) -> bool {
            b.is_ascii_hexdigit()
        }
        fn is_bin(b: u8) -> bool {
            b == b'0' || b == b'1'
        }
        fn is_oct(b: u8) -> bool {
            (b'0'..=b'7').contains(&b)
        }
        let (radix, prefix_start, digits_start, num_end) = if run_start >= 2 && run_end > run_start
        {
            let prefix = &bytes[run_start - 2..run_start];
            let (r, valid): (u32, fn(u8) -> bool) = match prefix {
                [b'0', b'x' | b'X'] => (16, is_hex),
                [b'0', b'b' | b'B'] => (2, is_bin),
                _ => (10, is_oct),
            };
            if r != 10 && run.bytes().all(valid) {
                // hex digits continue past 0-9: the run scan above only
                // consumed 0-9, so `0x1f` at the `1` stopped before the
                // `f` and incremented as decimal `1` → `0x2f` (audit B1)
                let mut end = run_end;
                if r == 16 {
                    while end < text.len() && bytes[end].is_ascii_hexdigit() {
                        end += 1;
                    }
                }
                (r, run_start - 2, run_start, end)
            } else {
                (10, run_start, run_start, run_end)
            }
        } else {
            (10, run_start, run_start, run_end)
        };
        if radix == 10 && run == "0" {
            if let Some(&p) = bytes.get(run_start + 1) {
                let (r, valid): (u32, fn(u8) -> bool) = match p {
                    b'x' | b'X' => (16, is_hex),
                    b'b' | b'B' => (2, is_bin),
                    _ => (10, is_oct),
                };
                let mut e = run_start + 2;
                while e < text.len() && valid(bytes[e]) {
                    e += 1;
                }
                if r != 10 && e > run_start + 2 {
                    return self.replace_number(
                        ctx,
                        start,
                        text,
                        run_start,
                        run_start,
                        run_start + 2,
                        e,
                        r,
                        delta,
                    );
                }
            }
        }
        // decimal (possibly octal): a leading 0 with only 0-7 digits is octal
        let radix =
            if radix == 10 && run.len() > 1 && run.starts_with('0') && run.bytes().all(is_oct) {
                8
            } else {
                radix
            };
        // a directly attached minus is part of the number (vim: `-99` + 1
        // turns into `-98`, `ab-99` with the cursor before it increments to
        // `-98` as well)
        let tok_start = if prefix_start > 0 && bytes[prefix_start - 1] == b'-' {
            prefix_start - 1
        } else {
            prefix_start
        };
        self.replace_number(
            ctx,
            start,
            text,
            tok_start,
            prefix_start,
            digits_start,
            num_end,
            radix,
            delta,
        )
    }

    /// Rewrite the number token `[tok_start, num_end)` (line-relative) with
    /// `digits[digits_start..num_end]` parsed in `radix`, plus `delta`.
    /// Formats bin/octal/hex with the original prefix and digit case.
    #[allow(clippy::too_many_arguments)]
    fn replace_number(
        &mut self,
        ctx: &mut Ctx,
        line_start: usize,
        text: String,
        tok_start: usize,
        prefix_start: usize,
        digits_start: usize,
        num_end: usize,
        radix: u32,
        delta: i64,
    ) -> bool {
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
