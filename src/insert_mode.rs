//! Insert-mode key handling.
//!
//! Printable characters intentionally return [`crate::KeyResult::Unknown`] (unless an
//! insert-mode mapping wants them): the host's IME path owns text input, so
//! composition (Chinese/Japanese input, accents, ...) keeps working. Text
//! arrives back through [`VimState::insert_text_at_cursor`].

use crate::key::{Key, KeyKind};
use crate::mode::Mode;
use crate::motions::Motion;
use crate::state::{Ctx, ProcessOutcome, QuotePending, VimState};
use crate::word;

impl VimState {
    pub(crate) fn insert_key(&mut self, ctx: &mut Ctx, key: Key) -> ProcessOutcome {
        // finish a pending <C-r>{register}
        if self.insert_register_pending {
            // i_CTRL-R CTRL-R / CTRL-O / CTRL-P literal forms (edit.c ins_reg):
            // the ctrl key is followed by ANOTHER key that names the register,
            // and the register is inserted literally. Keep waiting for the
            // register name and remember the literal spelling.
            if self.insert_register_literal.is_none()
                && (key == Key::ctrl_char('r')
                    || key == Key::ctrl_char('o')
                    || key == Key::ctrl_char('p'))
            {
                self.insert_register_literal = match key.kind {
                    KeyKind::Char(c) => Some(c),
                    _ => Some('r'),
                };
                return ProcessOutcome::Consumed;
            }
            let literal = self.insert_register_literal.take();
            self.insert_register_pending = false;
            if let Some(name) = key.printable_char() {
                if name == crate::registers::EXPRESSION {
                    // i<C-r>= opens the expression prompt; the result is
                    // inserted at the cursor and typing continues (audit
                    // C9 — the old miss typed the expression LITERALLY
                    // into the buffer)
                    self.expr_prompt_insert_origin = true;
                    self.begin_cmdline('=');
                    return ProcessOutcome::Consumed;
                }
                let pasted = self.regs().get_for_paste(name, ctx.host);
                if let Some(data) = pasted {
                    // `".` stores REAL BACKSPACES (\x08, audit D7c) — the
                    // replay must EXECUTE them, not paste the marker byte.
                    // The LITERAL forms (C-r C-r/C-o/C-p) insert the raw text
                    // instead (edit.c insert_reg's `literally`).
                    if name == crate::registers::LAST_INSERT && literal.is_none() {
                        self.insert_replay_text(ctx, &data.text);
                    } else {
                        self.insert_text_at_cursor(ctx, &data.text);
                    }
                }
            }
            return ProcessOutcome::Consumed;
        }

        // i_CTRL-V / i_CTRL-K pendings must run BEFORE the <Esc> exit:
        // inside a quote the Esc is the QUOTED byte; inside a digraph it
        // just cancels the digraph (`:h i_CTRL-K`; audit H1)
        if self.insert_quote.is_none()
            && self.insert_digraph_first.is_none()
            && key == Key::ctrl_char('v')
        {
            self.insert_quote = Some(QuotePending::Single);
            return ProcessOutcome::Consumed;
        }
        if self.insert_quote.is_none()
            && self.insert_digraph_first.is_none()
            && key == Key::ctrl_char('k')
        {
            self.insert_digraph_first = Some('\0');
            return ProcessOutcome::Consumed;
        }
        if let Some(state) = self.insert_quote.take() {
            // Single + a numeric prefix letter starts the code collector;
            // the prefix letter itself is CONSUMED (it is not a digit of
            // the code — re-feeding it emitted a NUL, audit H2)
            return match state {
                QuotePending::Single => {
                    if let Some(c) = key.printable_char() {
                        match c {
                            'u' => {
                                self.insert_quote = Some(QuotePending::Hex {
                                    max_digits: 4,
                                    buffer: String::new(),
                                });
                                return ProcessOutcome::Consumed;
                            }
                            'U' => {
                                self.insert_quote = Some(QuotePending::Hex {
                                    max_digits: 8,
                                    buffer: String::new(),
                                });
                                return ProcessOutcome::Consumed;
                            }
                            'x' | 'X' => {
                                self.insert_quote = Some(QuotePending::Hex {
                                    max_digits: 2,
                                    buffer: String::new(),
                                });
                                return ProcessOutcome::Consumed;
                            }
                            'o' | 'O' => {
                                self.insert_quote = Some(QuotePending::Radix {
                                    base: 8,
                                    max_digits: 3,
                                    buffer: String::new(),
                                });
                                return ProcessOutcome::Consumed;
                            }
                            d if d.is_ascii_digit() => {
                                self.insert_quote = Some(QuotePending::Radix {
                                    base: 10,
                                    max_digits: 3,
                                    buffer: d.to_string(),
                                });
                                return ProcessOutcome::Consumed;
                            }
                            _ => {}
                        }
                    }
                    self.insert_quote_step(ctx, state, key)
                }
                state => self.insert_quote_step(ctx, state, key),
            };
        }
        if self.insert_digraph_first.is_some() {
            let Some(c) = key.printable_char() else {
                // any non-printable cancels the digraph, like vim's <Esc>
                self.insert_digraph_first = None;
                return ProcessOutcome::Consumed;
            };
            let first = self.insert_digraph_first.take().unwrap();
            if first == '\0' {
                self.insert_digraph_first = Some(c);
                return ProcessOutcome::Consumed;
            }
            let text = crate::ops::digraph(first, c);
            self.insert_text_at_cursor(ctx, &text);
            return ProcessOutcome::Consumed;
        }

        // exit insert: <Esc>, <C-[>, <C-c>
        if key == Key::escape() || key == Key::ctrl_char('[') || key == Key::ctrl_char('c') {
            self.exit_insert(ctx);
            return ProcessOutcome::Consumed;
        }

        // <C-h> = Backspace (vim binds them identically in insert). Only the
        // RAW `\x08` byte reached the backspace path before; gpui-style hosts
        // deliver the normalized chord and it fell through as Unknown —
        // swallowed, nothing deleted.
        if key == Key::ctrl_char('h') {
            self.insert_backspace(ctx);
            return ProcessOutcome::Consumed;
        }

        if key.modifiers.is_plain() {
            if let KeyKind::Named(name) = &key.kind {
                match name.as_str() {
                    "enter" => {
                        // a newline mid-session moves the cursor to another
                        // row, desyncing the block session's replica offsets
                        // the same way a vertical move would (locked above)
                        if self.in_block_insert() {
                            ctx.host.bell();
                            return ProcessOutcome::Consumed;
                        }
                        self.insert_text_at_cursor(ctx, "\n");
                        return ProcessOutcome::Consumed;
                    }
                    "backspace" => {
                        self.insert_backspace(ctx);
                        return ProcessOutcome::Consumed;
                    }
                    "tab" => {
                        self.insert_tab(ctx);
                        return ProcessOutcome::Consumed;
                    }
                    "delete" => {
                        let at = self.cursor.offset;
                        // delete the whole GRAPHEME cluster ahead (the twin of
                        // the BS path's cluster rule, vim delcombine=off: a
                        // single-char delete on `e\u{0301}` left the bare mark
                        // behind, re-attaching it to the previous char)
                        if let Some(end) = crate::buffer::next_grapheme_offset(ctx.buf, at) {
                            let c = ctx.buf.char_at(at);
                            // deleting the newline would merge the typing row
                            // into its neighbor — same corruption as a
                            // vertical move (block session invariants)
                            if c == Some('\n') && self.in_block_insert() {
                                ctx.host.bell();
                                return ProcessOutcome::Consumed;
                            }
                            self.begin_edit();
                            self.edit_delete(ctx, at..end);
                            // every other edit path republishes the hlsearch
                            // scan; skipping it here left `last_matches`
                            // pointing mid-character (fuzz round 10) — the
                            // stale cache is what `cancel_cmdline` republishes
                            self.republish_search(ctx);
                            ctx.host.changed();
                        }
                        return ProcessOutcome::Consumed;
                    }
                    "up" | "down" => {
                        // vertical moves are locked out mid-block-insert: the
                        // row replication assumes all typing landed on the
                        // session's typing row, and a page motion would point
                        // it at another row (drifting the replica offsets).
                        // vim allows vertical moves here (extending the
                        // block), which this engine does not model.
                        if self.in_block_insert() {
                            ctx.host.bell();
                            return ProcessOutcome::Consumed;
                        }
                        let motion = if name == "up" {
                            Motion::Up
                        } else {
                            Motion::Down
                        };
                        // the new line owns no typed text yet: its C-w/C-u
                        // floor re-arms at the first typed byte there
                        self.insert_typed_start = None;
                        self.goto_motion(ctx, motion, 1);
                        return ProcessOutcome::Consumed;
                    }
                    "left" | "right" => {
                        let motion = if name == "left" {
                            Motion::Left
                        } else {
                            Motion::Right
                        };
                        self.goto_motion(ctx, motion, 1);
                        return ProcessOutcome::Consumed;
                    }
                    "home" => {
                        self.cursor.offset = ctx
                            .buf
                            .line_start(ctx.buf.offset_to_line(self.cursor.offset));
                        return ProcessOutcome::Consumed;
                    }
                    "end" => {
                        let line = ctx.buf.offset_to_line(self.cursor.offset);
                        self.cursor.offset = ctx.buf.line_end(line);
                        return ProcessOutcome::Consumed;
                    }
                    "pageup" => {
                        if self.in_block_insert() {
                            ctx.host.bell();
                            return ProcessOutcome::Consumed;
                        }
                        self.insert_typed_start = None;
                        self.goto_motion(ctx, Motion::PageUp, 1);
                        return ProcessOutcome::Consumed;
                    }
                    "pagedown" => {
                        if self.in_block_insert() {
                            ctx.host.bell();
                            return ProcessOutcome::Consumed;
                        }
                        self.insert_typed_start = None;
                        self.goto_motion(ctx, Motion::PageDown, 1);
                        return ProcessOutcome::Consumed;
                    }
                    _ => {}
                }
            }
        }

        // Ctrl chords inside insert. Only alt/platform (cmd) disqualify a
        // chord — `is_plain()` additionally excludes control itself, which
        // made this whole block unreachable once.
        if key.modifiers.control && !key.modifiers.alt && !key.modifiers.platform {
            match &key.kind {
                KeyKind::Char('w') | KeyKind::Char('W') => {
                    self.insert_delete_word_before(ctx);
                    return ProcessOutcome::Consumed;
                }
                KeyKind::Char('u') => {
                    self.insert_delete_to_line_start(ctx);
                    return ProcessOutcome::Consumed;
                }
                KeyKind::Char('r') => {
                    self.insert_register_pending = true;
                    return ProcessOutcome::Consumed;
                }
                KeyKind::Char('t') => {
                    self.insert_shift_indent(ctx, 1);
                    return ProcessOutcome::Consumed;
                }
                KeyKind::Char('d') => {
                    self.insert_shift_indent(ctx, -1);
                    return ProcessOutcome::Consumed;
                }
                KeyKind::Char('y') => {
                    self.insert_copy_neighbor_char(ctx, true);
                    return ProcessOutcome::Consumed;
                }
                KeyKind::Char('e') => {
                    self.insert_copy_neighbor_char(ctx, false);
                    return ProcessOutcome::Consumed;
                }
                KeyKind::Char('a') => {
                    let text = self
                        .regs()
                        .get_for_paste(crate::registers::LAST_INSERT, ctx.host)
                        .map(|d| d.text)
                        .unwrap_or_default();
                    self.insert_replay_text(ctx, &text);
                    return ProcessOutcome::Consumed;
                }
                // <C-@> = <C-a> + leave insert (`:h i_CTRL-@`, audit D6)
                KeyKind::Char('@') => {
                    let text = self
                        .regs()
                        .get_for_paste(crate::registers::LAST_INSERT, ctx.host)
                        .map(|d| d.text)
                        .unwrap_or_default();
                    self.insert_replay_text(ctx, &text);
                    self.exit_insert(ctx);
                    return ProcessOutcome::Consumed;
                }
                _ => return ProcessOutcome::Unknown,
            }
        }

        // <S-Tab> in insert: vim 9.1 leaves the line alone (oracle probe:
        // `A<S-Tab>` appends nothing) — the old fall-through delivered the
        // chord as Unknown and somewhere synthesized two spaces (audit K2)
        if key.modifiers.shift
            && !key.modifiers.control
            && !key.modifiers.alt
            && !key.modifiers.platform
            && matches!(&key.kind, KeyKind::Named(n) if n == "tab")
        {
            return ProcessOutcome::Consumed;
        }

        // printable text: let the host/IME decide *unless* an insert mapping
        // is interested (e.g. `jk` -> Esc)
        if let Some(c) = key.printable_char() {
            self.pending_unknown_chars.push(c);
            return ProcessOutcome::Unknown;
        }

        ProcessOutcome::Unknown
    }

    /// One key inside a pending `i_CTRL-V`. Mirrors vim's `get_literal`
    /// (edit.c): a numeric code ends at a non-digit terminator, which is
    /// then UNGETC'd and processed normally (the code's value is still
    /// inserted first). The i==0 case ("no number entered") inserts the
    /// terminator character itself, and a completed code (max digits)
    /// consumes the last digit.
    fn insert_quote_step(
        &mut self,
        ctx: &mut Ctx,
        state: QuotePending,
        key: Key,
    ) -> ProcessOutcome {
        match state {
            QuotePending::Single => {
                let c = self.quote_key_char(key);
                self.insert_text_at_cursor(ctx, &c);
                ProcessOutcome::Consumed
            }
            QuotePending::Radix {
                base,
                max_digits,
                mut buffer,
            } => {
                let terminator = key.printable_char();
                if let Some(d) = terminator.filter(|c| c.is_digit(base)) {
                    buffer.push(d);
                    if buffer.chars().count() < max_digits {
                        self.insert_quote = Some(QuotePending::Radix {
                            base,
                            max_digits,
                            buffer,
                        });
                        return ProcessOutcome::Consumed;
                    }
                    let mut value = u32::from_str_radix(&buffer, base).unwrap_or(0);
                    // get_literal clamps a non-unicode value to 0-255
                    // (`C-v 300` inserts 255); a 0 value is the NUL byte.
                    if value > 255 {
                        value = 255;
                    }
                    let c = char::from_u32(value).unwrap_or('\0');
                    self.insert_text_at_cursor(ctx, &c.to_string());
                    return ProcessOutcome::Consumed;
                }
                if buffer.is_empty() {
                    // i == 0: "the character is dealt with in the normal way"
                    // — insert the terminator itself (`C-v x g` → 'g';
                    // `C-v x <Esc>` → a literal ESC byte, get_literal's
                    // `cc = nc` arm).
                    let text = self.quote_key_char(key);
                    self.insert_text_at_cursor(ctx, &text);
                    return ProcessOutcome::Consumed;
                }
                let mut value = u32::from_str_radix(&buffer, base).unwrap_or(0);
                if value > 255 {
                    value = 255;
                }
                let c = char::from_u32(value).unwrap_or('\0');
                self.insert_text_at_cursor(ctx, &c.to_string());
                self.finish_quote_terminator(ctx, key)
            }
            QuotePending::Hex {
                max_digits,
                mut buffer,
            } => {
                let terminator = key.printable_char();
                if let Some(d) = terminator.filter(|c| c.is_ascii_hexdigit()) {
                    buffer.push(d);
                    if buffer.chars().count() < max_digits {
                        self.insert_quote = Some(QuotePending::Hex { max_digits, buffer });
                        return ProcessOutcome::Consumed;
                    }
                    let value = u32::from_str_radix(&buffer, 16).unwrap_or(0);
                    let c = char::from_u32(value).unwrap_or('\0');
                    self.insert_text_at_cursor(ctx, &c.to_string());
                    return ProcessOutcome::Consumed;
                }
                if buffer.is_empty() {
                    // i == 0: the terminator is inserted as-is (`C-v x g`
                    // → 'g'; `C-v x <Esc>` → a literal ESC byte)
                    let text = self.quote_key_char(key);
                    self.insert_text_at_cursor(ctx, &text);
                    return ProcessOutcome::Consumed;
                }
                // hex (max 2 digits) tops out at 255; unicode (u/U, 4/8
                // digits) is unclamped. A 0 value is the NUL byte.
                let value = u32::from_str_radix(&buffer, 16).unwrap_or(0);
                let c = char::from_u32(value).unwrap_or('\0');
                self.insert_text_at_cursor(ctx, &c.to_string());
                self.finish_quote_terminator(ctx, key)
            }
        }
    }

    /// The terminator of a completed `i_CTRL-V` numeric code: vim `ungetc()`s
    /// it and processes it as a normal insert-mode key (`get_literal`'s
    /// `vungetc(c)`), so `<C-h>` still backspaces and `<CR>` still breaks the
    /// line. The pending state was already taken before dispatch, so
    /// re-dispatching through `insert_key` IS that unget.
    fn finish_quote_terminator(&mut self, ctx: &mut Ctx, key: Key) -> ProcessOutcome {
        self.insert_key(ctx, key)
    }

    /// The literal char a quoted key produces: control chords map to their
    /// control byte (C-a → 0x01), Esc/Tab/CR to the raw bytes, named keys
    /// produce nothing (vim inserts their termcap sequence; the engine has
    /// no terminal model).
    fn quote_key_char(&self, key: Key) -> String {
        if let Some(c) = key.printable_char() {
            return c.to_string();
        }
        if key.modifiers.control && !key.modifiers.alt && !key.modifiers.platform {
            if let KeyKind::Char(c) = key.kind {
                let upper = c.to_ascii_uppercase();
                if upper.is_ascii_alphabetic() {
                    return char::from_u32(upper as u32 - 'A' as u32 + 1)
                        .map(|b| b.to_string())
                        .unwrap_or_default();
                }
                if c == '@' {
                    return '\0'.to_string();
                }
            }
        }
        match &key.kind {
            KeyKind::Named(name) => match name.as_str() {
                "escape" => '\u{1b}'.to_string(),
                "tab" => '\t'.to_string(),
                "enter" => '\r'.to_string(),
                _ => String::new(),
            },
            _ => String::new(),
        }
    }

    fn insert_backspace(&mut self, ctx: &mut Ctx) {
        let at = self.cursor.offset;
        let line_start = ctx.buf.line_start(ctx.buf.offset_to_line(at));

        // A block session's replica offsets assume every line of the block
        // stays a separate line: a BS that JOINS the typing row with its
        // neighbor invalidates `typing_line`/`rows` (fuzz round 8: the
        // replication then inserts past the buffer end). Bell like the
        // locked vertical moves.
        if self.in_block_insert() && at <= line_start && at > 0 {
            ctx.host.bell();
            return;
        }
        // Block session BS deletes only the LAST TYPED char at the typed end
        // (shrinking the replica with it — vim 9.1 probes: `ab<BS>` gives
        // "a" + replica "a"; after `<Left>` the BS is a NO-OP, it never eats
        // into the row's own content: `ab<Left><BS>` keeps "ab" everywhere).
        // Mid-row BS would delete pre-existing text the replica can't model —
        // the exit-side delta guard then skips replication entirely, so make
        // the keypress match vim instead and simply refuse it.
        if self.in_block_insert() && self.block_typed_end() != Some(at) {
            ctx.host.bell();
            return;
        }

        // Replace mode: BS restores the overwritten character and steps
        // back — but ONLY when the top stack entry IS the position being
        // backspaced. The vim 9.1 probe matrix (round 14) is exact:
        //   `Rab<BS>`     → restores `x` (straight back over typing);
        //   `Rabc<Left><BS>` / `Rab<Left><BS>` → text UNCHANGED, BS is a
        //   total no-op (the top entry belongs to a later position; vim
        //   neither restores nor moves).
        // So the raw LIFO is gone: entries carry their offsets and a
        // mismatch makes the whole keypress inert. `None` entries were
        // APPENDED past the line end — matched, they plain-delete.
        if self.mode == Mode::Replace && at > 0 {
            if at > line_start {
                let Some(prev) = ctx.buf.prev_char_offset(at) else {
                    return;
                };
                match self.replace_overwritten.last() {
                    Some((pos, _)) if *pos == prev => {
                        let (_, orig) = self.replace_overwritten.pop().unwrap();
                        self.begin_edit();
                        match orig {
                            Some(c) => self.edit_replace(ctx, prev..at, &c.to_string()),
                            None => self.edit_delete(ctx, prev..at),
                        }
                        self.republish_search(ctx);
                        self.cursor.offset = prev;
                        // the repeat's net text loses its last char, so
                        // `3Rab<BS>` repeats "a" three times (audit D5 —
                        // vim's BS never cancels a count repeat)
                        self.count_insert_backspace();
                        ctx.host.changed();
                    }
                    // position mismatch (or empty stack): vim leaves
                    // everything alone — no restore, no cursor move
                    _ => {}
                }
                return;
            }
            // crossed the line start: join with the previous line (the
            // Replace-stack discard happens inside the shared helper)
            self.insert_join_previous_line(ctx, false);
            return;
        }

        // autoindent: BS at the end of an untouched whitespace-only line
        // deletes the WHOLE autoindent in one stroke, not one char (vim 9.1
        // probe S5: `o<BS>` leaves the line empty). Only fires while the
        // line's indent is pure autoindent (`insert_did_ai`) — typing
        // anything disarms it and BS degrades to per-char deletes.
        if self.insert_did_ai && at > line_start {
            let le = ctx.buf.line_end(ctx.buf.offset_to_line(at));
            if at == le
                && ctx
                    .buf
                    .slice(line_start..le)
                    .chars()
                    .all(char::is_whitespace)
            {
                self.begin_edit();
                self.edit_delete(ctx, line_start..at);
                self.cursor.offset = line_start;
                self.republish_search(ctx);
                ctx.host.changed();
                return;
            }
        }

        if at > line_start {
            // delete the whole GRAPHEME cluster behind the cursor (vim's
            // default delcombine=off: BS removes the composed char, not just
            // its combining tail)
            if let Some(prev) = crate::buffer::prev_grapheme_offset(ctx.buf, at) {
                self.begin_edit();
                self.edit_delete(ctx, prev..at);
                self.cursor.offset = prev;
                // a block-insert session replicates block.text onto the other
                // rows on exit: a backspace that undoes typed text must
                // shrink it too, or the replicas carry the deleted char
                self.block_backspace_undo(at);
                // the deletion is part of the `".` account as a REPLAYABLE
                // backspace (audit D7c — `iabc<BS><Esc>` leaves "abc<80>kb"
                // in vim's `".`; the engine stores the raw \x08), and the
                // count-repeat text loses its last char so `3ifo<BS><Esc>`
                // repeats the NET text "f" — vim's BS never cancels the
                // repeat (audit D12; arrow keys still do, via the invariant)
                self.insert_session_text.push('\u{8}');
                self.count_insert_backspace();
                self.republish_search(ctx);
                ctx.host.changed();
            }
        } else if at > 0 {
            // join with the previous line
            self.insert_join_previous_line(ctx, true);
        }
    }

    fn insert_tab(&mut self, ctx: &mut Ctx) {
        if self.options.expandtab {
            // align by DISPLAY column (wide chars cover two cells): vim pads
            // to the next multiple of 'tabstop' of the virtual column (9.1
            // probe: '中文' + Tab at display col 4, ts=4 → four spaces; the
            // old BYTE-column math (6 % 4) gave two and broke the grid).
            // The column itself must EXPAND TABS by 'tabstop' too (vim's
            // get_nolist_virtcol): a leading TAB counts ts cells — the old
            // ts=1 read made `\tfoo` + Tab pad four spaces where vim pads
            // one (oracle: file bytes `0966 6f6f 200a`)
            let ts = self.options.tabstop.max(1);
            let col = crate::buffer::display_column_with(ctx.buf, self.cursor.offset, ts);
            let spaces = ts - (col % ts);
            self.insert_text_at_cursor(ctx, &" ".repeat(spaces));
        } else {
            self.insert_text_at_cursor(ctx, "\t");
        }
    }

    /// `<C-w>`: delete the word before the cursor, like typing `b` then
    /// deleting. Word classes follow normal mode (`(`, `bar`, `)` are three
    /// separate words). Whitespace between the line start and the cursor
    /// goes in ONE stroke (the autoindent wipe). At the line start the
    /// stroke takes the shared ins_bs branch and JOINS the row with the one
    /// above ([`Self::insert_join_previous_line`] — the round-30 no-join
    /// probes sat on line 1, where ins_bs unconditionally refuses; NOTES
    /// divergence #11 revised on the 2026-11 re-probe).
    ///
    /// The deletion never backs over the line's TYPING START
    /// ([`VimState::insert_typed_start`]) — vim deletes newly entered
    /// characters only (9.1 probes, round 30: insert mid-word, type `X`,
    /// `<C-w>` leaves the pre-existing word alone; a second `<C-w>` with the
    /// cursor back at the anchor is a no-op). With nothing typed on this
    /// line the floor is the line start (the `backspace=start` shape most
    /// hosts configure). Replace mode restores overwritten characters across
    /// the deleted span.
    fn insert_delete_word_before(&mut self, ctx: &mut Ctx) {
        let at = self.cursor.offset;
        let line_start = ctx.buf.line_start(ctx.buf.offset_to_line(at));
        // nothing before the cursor on this line → the ins_bs join (line 1
        // has nothing above and stays refused by the `at > 0` guard)
        if at == line_start && at > 0 {
            if self.insert_at_line_end_past_text {
                self.insert_clear_line_instead_of_join(ctx, at);
                return;
            }
            if self.in_block_insert() {
                // a block session can't model a join (the replica is
                // per-row); vim's block insert beeps here like BS does
                ctx.host.bell();
                return;
            }
            self.insert_join_previous_line(ctx, false);
            return;
        }
        // whitespace between the line start and the cursor goes in ONE
        // stroke (vim 9.1 probes: `i<C-w>` from c2/c3 of `  y` wipes the run
        // back to col 1 — the autoindent wipe; the old code fell through to
        // the JOIN branch because prev_word_start crosses the line, and then
        // peeled exactly one byte per press). The wipe floors at the
        // typing start like every other stroke, so pre-existing indent
        // behind the session's first typed character survives.
        if at > line_start
            && ctx
                .buf
                .slice(line_start..at)
                .chars()
                .all(char::is_whitespace)
        {
            // floor the anchor defensively: a host text swap can land it
            // mid-character without passing through the edit funnels
            let floor = self
                .insert_typed_start
                .map(|t| crate::buffer::floor_to_char_boundary(ctx.buf, t))
                .unwrap_or(line_start)
                .max(line_start);
            if at > floor {
                self.insert_delete_typed_span(ctx, floor..at);
                self.cursor.offset = floor;
            }
            // one stroke clears the line text: the next one joins upward
            self.insert_at_line_end_past_text = false;
            return;
        }
        let floor = self
            .insert_typed_start
            .map(|t| crate::buffer::floor_to_char_boundary(ctx.buf, t))
            .unwrap_or(line_start)
            .max(line_start);
        let target = word::prev_word_start(ctx.buf, at, false).max(floor);
        if target < at {
            // words/indent on THIS row only — the row survives as a row, so
            // block sessions are unaffected. `target` can never cross the
            // line start (the floor is line-start-clamped), so the deleted
            // span is always within this line.
            self.insert_delete_typed_span(ctx, target..at);
            self.cursor.offset = target;
            self.insert_at_line_end_past_text = false;
        }
    }

    /// `<C-u>`: delete the newly typed characters on this line — vim's
    /// "all entered characters before the cursor" rule (round-30 probes:
    /// pre-existing text before the typing start survives). For a session
    /// that has not typed on this line the stroke falls back to the line
    /// start (`backspace=start` shape; P7 probe: cursor col 2 of "hello
    /// world", `i<C-u>` → "o world"). At the line start the stroke takes
    /// the shared ins_bs branch and JOINS the row with the one above
    /// ([`Self::insert_join_previous_line`] — same re-probe as C-w).
    /// Replace mode restores the overwritten characters inside the deleted
    /// span.
    fn insert_delete_to_line_start(&mut self, ctx: &mut Ctx) {
        let at = self.cursor.offset;
        let line_start = ctx.buf.line_start(ctx.buf.offset_to_line(at));
        // nothing before the cursor on this line → the ins_bs join (the
        // `at > 0` guard keeps line 1's refusal)
        if at == line_start && at > 0 {
            if self.insert_at_line_end_past_text {
                self.insert_clear_line_instead_of_join(ctx, at);
                return;
            }
            if self.in_block_insert() {
                ctx.host.bell();
                return;
            }
            self.insert_join_previous_line(ctx, false);
            return;
        }
        let floor = match self.insert_typed_start {
            Some(t) if t < at => crate::buffer::floor_to_char_boundary(ctx.buf, t).max(line_start),
            _ => line_start,
        };
        if at > floor {
            self.insert_delete_typed_span(ctx, floor..at);
            self.cursor.offset = floor;
            // an `A`-family session that just had its line text cleared is
            // now at column 0: the NEXT stroke joins upward like any other
            self.insert_at_line_end_past_text = false;
        }
    }

    /// The `<BS>`-family join: the cursor sits at column 0 of a line with at
    ///
    /// `A`-family entry (`insert_at_line_end_past_text`): a first `<C-u>` or
    /// `<C-w>` clears the line's TEXT and keeps the line (the cursor now sits
    /// at column 0); a second press sees the flag cleared and joins upward.
    /// This is vim's "the cursor was after the text, not at column 0" rule —
    /// `A<C-w>X` on "hello world" replaces the line with "X", two presses
    /// join it onto the row above (9.1 oracle).
    fn insert_clear_line_instead_of_join(&mut self, ctx: &mut Ctx, at: usize) {
        let line = ctx.buf.offset_to_line(at);
        let line_start = ctx.buf.line_start(line);
        let line_end = ctx.buf.line_end(line);
        if line_end > line_start {
            self.insert_delete_typed_span(ctx, line_start..line_end);
        }
        self.cursor.offset = line_start;
        self.insert_at_line_end_past_text = false;
    }

    /// The `<BS>`-family join: the cursor sits at column 0 of a line with at
    /// least one line above — delete the line break and pull the row up
    /// (vim's ins_bs "Delete newline!" branch; the 9.1 `'backspace'` default
    /// `indent,eol,start` contains `eol`, so the join fires on every key
    /// that routes through ins_bs — `<BS>`, `<C-w>`, `<C-u>` — oracle D
    /// probes: `2G0i<C-u><Esc>` on ['aaaa','bbbb'] → ['aaaabbbb']). Only
    /// LINE 1 refuses (`ins_bs` beeps when `lnum == 1 && col == 0`), which
    /// is where the round-30 no-join probes sat.
    ///
    /// `record` mirrors the two BS shapes: plain insert BS is a replayable
    /// backspace in the `".` account (`iabc<BS><Esc>` → "abc<80>kb") and
    /// shrinks the count-repeat text; the Replace-mode restore join and the
    /// C-w/C-u joins consume no typed text, so they stay out of the account.
    fn insert_join_previous_line(&mut self, ctx: &mut Ctx, record: bool) {
        let at = self.cursor.offset;
        // a Replace session's overwrite stack carries positions at/after the
        // join point; the top entry is discarded to keep the rest
        // position-consistent (same treatment the Replace BS join has)
        if self.mode == Mode::Replace {
            self.replace_overwritten.pop();
        }
        self.begin_edit();
        self.edit_delete(ctx, at - 1..at);
        self.cursor.offset = at - 1;
        if record {
            self.insert_session_text.push('\u{8}');
            self.count_insert_backspace();
        }
        self.republish_search(ctx);
        ctx.host.changed();
    }

    /// The shared C-w/C-u deletion stroke. Replace mode RESTORES: characters
    /// inside `range` that replaced existing text come back as their
    /// originals (9.1 round-30 probes: `RXX<C-w>` on "one two" → "one two"
    /// with the cursor at the typing start; `Rab cd<C-u>Z` → "Zbcdefg" —
    /// C-u restored `abcde` and Z overwrote `a`). Text appended past the
    /// line end (`None` entries) deletes plainly. Insert mode plain-deletes.
    fn insert_delete_typed_span(&mut self, ctx: &mut Ctx, range: std::ops::Range<usize>) {
        if range.start >= range.end {
            return;
        }
        // the deleted characters come OUT of the pending `".` account too
        // (audit D7b — vim 9.1: `ifo<C-w><Esc>` leaves `".` empty; the
        // engine's session text only accumulated). Backspace markers count
        // as one unit like any char.
        let removed_units = ctx.buf.slice(range.clone()).chars().count();
        if self.mode == Mode::Replace {
            // rebuild the span with the stashed originals substituted back
            // in — one edit, because restoring multi-byte originals shifts
            // everything after the first substitution
            let span = ctx.buf.slice(range.clone());
            let mut out = String::new();
            for (i, c) in span.char_indices() {
                let pos = range.start + i;
                match self.replace_overwritten.iter().find(|(p, _)| *p == pos) {
                    Some((_, Some(orig))) => out.push(*orig),
                    _ => out.push(c),
                }
            }
            let delta = out.len() as isize - (range.end - range.start) as isize;
            self.begin_edit();
            self.edit_replace(ctx, range.clone(), &out);
            // entries inside the span are consumed (their originals are back
            // in the buffer); entries past it shift by the length delta
            self.replace_overwritten.retain(|(p, _)| !range.contains(p));
            for (p, _) in &mut self.replace_overwritten {
                if *p >= range.end {
                    *p = (*p as isize + delta).max(0) as usize;
                }
            }
        } else {
            let removed = range.end - range.start;
            let append_end = range.end;
            // trim the pending `".` account by what actually left the line
            for _ in 0..removed_units {
                if self.insert_session_text.pop().is_none() {
                    break;
                }
            }
            self.begin_edit();
            self.edit_delete(ctx, range);
            // a block session's replica mirrors the typed text: a deletion
            // that shaves a suffix off the session's append (the common
            // C-w/C-u right after typing) must shave the replica too, or the
            // exit-side delta guard sees a divergence and silently skips
            // replication. Non-suffix strokes (after an arrow move) leave
            // the replica alone — the guard skips replication for them.
            self.block_shave_typed_suffix(append_end, removed);
        }
        self.republish_search(ctx);
        ctx.host.changed();
    }

    /// `<C-t>` / `<C-d>`: shift the current line's indent to a `'shiftwidth'`
    /// multiple (`:h i_CTRL-T`; audit D1/D2 — both were unbound). vim ROUNDS
    /// the indent (`get_new_sw_indent` with `round=TRUE`): `^T` goes to the
    /// NEXT multiple up, `^D` to the PREVIOUS one down. The cursor keeps its
    /// screen column. `0<C-d>` (the `0` typed first on this line, not yet
    /// more text) removes ALL indent and un-types the `0`.
    fn insert_shift_indent(&mut self, ctx: &mut Ctx, dir: i64) {
        // `0<C-d>` / `^<C-d>`: the typed "0" or "^" comes out of the line
        // first (it is a command character, not text — vim 9.1 oracle
        // `i0<C-d><Esc>` leaves "abc" on "        abc", audit D2b), and the
        // indent is SET to 0 (vim ins_shift's INDENT_SET branch — edit.c
        // ins_shift accepts `lastc == '0' || lastc == '^'`; oracle: `i0<C-d>`
        // on an 8-space indent leaves "foo", not the 4 the old `old-sw`
        // produced)
        let at = self.cursor.offset;
        let line = ctx.buf.offset_to_line(at);
        let typed_zero = self.insert_typed_start.is_some_and(|t| {
            // a host text swap can leave the typing anchor PAST the cursor
            // (whole line deleted under the session): only a `0`/`^` strictly
            // before the cursor qualifies, and the slice needs the guard
            // anyway (fuzz round 7: slice(22..0) panic)
            if t < at && ctx.buf.offset_to_line(t) == line {
                let typed = ctx.buf.slice(t..at);
                typed == "0" || typed == "^"
            } else {
                false
            }
        });
        let mut force_zero = false;
        if dir < 0 && typed_zero {
            self.insert_delete_typed_span(ctx, at - 1..at);
            self.cursor.offset = at - 1;
            force_zero = true;
        }
        let at = self.cursor.offset;
        let line = ctx.buf.offset_to_line(at);
        let ls = ctx.buf.line_start(line);
        let old_bytes = self.current_line_indent(ctx);
        // the indent's WIDTH is in SCREEN columns (`get_indent()`/`set_indent()`
        // speak vcols), so a TAB indent counts per `'tabstop'` — with the plain
        // char_display_width a `\t\t` indent read as 2 cells and `<C-t>` shifted
        // to 4 instead of vim's 12 (audit8: 9.1 `\t\tfoo` + `0i<C-t>X`)
        let ts = self.options.tabstop;
        let mut old_width = 0usize;
        for c in ctx.buf.slice(ls..ls + old_bytes).chars() {
            old_width += crate::buffer::char_display_width_at(c, old_width, ts);
        }
        let sw = self.shiftwidth();
        // ROUND to a 'shiftwidth' multiple (vim get_new_sw_indent, round).
        // Oracle (ts=sw=4, et): `i<C-t>` on 2/0/4/6-space indents →
        // 4/4/8/8; `i<C-d>` on 2/6/4/8 → 0/4/0/4.
        let new_width = if force_zero {
            0
        } else if dir > 0 {
            (old_width / sw + 1) * sw
        } else {
            let q = old_width / sw;
            if !old_width.is_multiple_of(sw) {
                q * sw
            } else {
                q.saturating_sub(1) * sw
            }
        };
        let new_indent = self.indent_string_for_width(ctx, new_width);
        if new_indent == ctx.buf.slice(ls..ls + old_bytes) {
            return;
        }
        // the cursor's screen column BEFORE the edit (vim change_indent keeps
        // the cursor on the same character: a cursor INSIDE the indent rides
        // the indent's COLUMN delta, clamped to the line start; oracle
        // `i<C-t>X` on a 2-space indent at col 0/1 → cursor 2/3)
        let cur_col = self.display_column_ts(ctx.buf, at);
        let delta = new_width as isize - old_width as isize;
        self.begin_edit();
        self.edit_replace(ctx, ls..ls + old_bytes, &new_indent);
        self.republish_search(ctx);
        // a cursor at/after the indent shifts by the byte delta (equal to the
        // column delta under the default 'expandtab'); one INSIDE the indent
        // re-derives its byte offset from the shifted screen column
        self.cursor.offset = if at >= ls + old_bytes {
            (at as isize + (new_indent.len() as isize - old_bytes as isize)).max(ls as isize)
                as usize
        } else {
            let new_col = (cur_col as isize + delta).max(0) as usize;
            crate::buffer::offset_for_display_column_with(
                ctx.buf,
                line,
                new_col,
                self.options.tabstop,
            )
            .max(ls)
        };
        // the indent bytes are part of what the session landed: the count-
        // repeat's cursor invariant must cover them
        self.count_insert_indent(&new_indent);
        ctx.host.changed();
    }

    /// The engine's effective `'shiftwidth'` in display columns (`sw=0`
    /// means "use `'tabstop'`" — round 31 I2).
    fn shiftwidth(&self) -> usize {
        if self.options.shiftwidth == 0 {
            self.options.tabstop.max(1)
        } else {
            self.options.shiftwidth
        }
    }

    /// Whitespace whose display width is `width` cells, composed per
    /// `'expandtab'`/`'tabstop'` (TABs to the next tabstop boundary, then
    /// spaces) — the same shape `:le`/`:ce` padding uses.
    fn indent_string_for_width(&self, ctx: &Ctx, width: usize) -> String {
        if self.options.expandtab {
            return " ".repeat(width);
        }
        let _ = ctx;
        let ts = self.options.tabstop.max(1);
        let mut out = String::new();
        let mut col = 0usize;
        while col + ts - col % ts <= width {
            out.push('\t');
            col += ts - col % ts;
        }
        out.push_str(&" ".repeat(width - col));
        out
    }

    /// `<C-y>` / `<C-e>`: insert the character from the line above/below at
    /// the cursor's display column (`:h i_CTRL-Y`, audit D3/D4 — unbound).
    /// A short neighbor line (or no neighbor) is a silent no-op.
    fn insert_copy_neighbor_char(&mut self, ctx: &mut Ctx, above: bool) {
        let line = ctx.buf.offset_to_line(self.cursor.offset) as i64;
        let src = line + if above { -1 } else { 1 };
        if src < 0 || src >= ctx.buf.line_count() as i64 {
            return;
        }
        let src = src as usize;
        let col = self.display_column_ts(ctx.buf, self.cursor.offset);
        let ls = ctx.buf.line_start(src);
        let end = ctx.buf.line_end(src);
        // the source column must EXIST: offset_for_display_column clamps
        // past-the-end onto the last char (`|` semantics), which made C-e
        // re-copy the neighbor's last char forever
        let mut width = 0usize;
        let mut o = ls;
        while o < end {
            let Some(c) = ctx.buf.char_at(o) else { break };
            width += crate::buffer::char_display_width_at(c, width, self.options.tabstop);
            o += c.len_utf8();
        }
        if col >= width {
            return;
        }
        let o =
            crate::buffer::offset_for_display_column_with(ctx.buf, src, col, self.options.tabstop);
        if o >= end {
            return;
        }
        if let Some(c) = ctx.buf.char_at(o) {
            self.insert_text_at_cursor(ctx, &c.to_string());
        }
    }

    /// Insert previously-recorded insert text (`<C-a>`, `<C-@>`, `<C-r>.`):
    /// the `".` register stores REAL BACKSPACES as `\x08` (audit D7c — vim
    /// keeps `<80>kb` inside `".` and the replay re-executes them), so the
    /// replay walks the text and turns each marker into an actual backspace.
    pub(crate) fn insert_replay_text(&mut self, ctx: &mut Ctx, text: &str) {
        let segments: Vec<&str> = text.split('\u{8}').collect();
        for (i, seg) in segments.iter().enumerate() {
            if !seg.is_empty() {
                self.insert_text_at_cursor(ctx, seg);
            }
            if i + 1 < segments.len() {
                self.insert_backspace(ctx);
            }
        }
    }
}
