//! Command-line mode: `/` `?` search prompts and `:` Ex commands, with
//! per-prompt history.

use std::collections::HashMap;
use std::rc::Rc;

use crate::key::{Key, KeyKind};
use crate::keymap::ModeClass;
use crate::mode::Mode;
use crate::search;
use crate::state::{Ctx, KeyResult, VimState};

mod substitute;

/// Platforms may deliver Enter, Backspace and Tab as bare control characters
/// through the text-input path (`"\n"`, `"\x7f"`, `"\t"`). Normalize them so
/// the prompt treats them like their named keys instead of pattern text.
/// C-h folds to Backspace in BOTH delivery forms: the raw `\x08` byte
/// (crossterm-style hosts) and the normalized `Key::ctrl_char('h')` (gpui-
/// style hosts) — vim binds C-h = BS at the prompt, and the old bare-byte
/// arm left the ctrl form falling through to the silent-swallow arm.
fn normalize_control_char(key: Key) -> Key {
    if let Key {
        kind: KeyKind::Char('h'),
        modifiers,
    } = &key
    {
        if modifiers.control {
            return Key::backspace();
        }
    }
    if !key.modifiers.is_plain() {
        return key;
    }
    if let KeyKind::Char(c) = key.kind {
        return match c {
            '\n' | '\r' => Key::enter(),
            '\x7f' => Key::backspace(),
            '\x08' => Key::backspace(),
            '\t' => Key::tab(),
            _ => key,
        };
    }
    key
}

/// vim's Ex abbreviation rule: every unambiguous prefix of the full name is
/// accepted. Hand-rolled static lists (greppable); `:s`/`substitute…` live in
/// [`VimState::ex_substitute`], `:ju[mp]` is deliberately absent (a DIFFERENT
/// vim command — NOTES divergence #26).
const DELETE_SPELLINGS: &[&str] = &["d", "de", "del", "dele", "delet", "delete"];
/// Nesting cap for `execute_ex` (vim's `do_cmdline` `call_depth >= 200`,
/// `src/ex_docmd.c`): `:@a` over a register that holds another `:@a` would
/// otherwise recurse until the stack dies.
const MAX_EX_DEPTH: usize = 200;
const YANK_SPELLINGS: &[&str] = &["y", "ya", "yan", "yank"];
const JOIN_SPELLINGS: &[&str] = &["j", "jo", "joi", "join"];
const SORT_SPELLINGS: &[&str] = &["sor", "sort"];
const PUT_SPELLINGS: &[&str] = &["put", "pu"];
const RETAB_SPELLINGS: &[&str] = &["retab", "reta"];
const DELMARKS_SPELLINGS: &[&str] = &["delmarks", "delmark", "delm"];
/// `:reg` through the full `:registers` — the unambiguous prefixes of
/// `registers` (`re` belongs to `:read`; oracle: vim accepts `:regi`)
const REGISTER_SPELLINGS: &[&str] = &[
    "registers",
    "register",
    "registe",
    "regist",
    "regis",
    "regi",
    "reg",
];
/// `s` and every unambiguous prefix of `substitute` — shared by the dispatch
/// and by [`VimState::ex_command_is_edit`] (both must agree on what counts as
/// a substitute).
pub(super) const SUBSTITUTE_SPELLINGS: &[&str] = &[
    "s",
    "su",
    "sub",
    "subs",
    "subst",
    "substi",
    "substit",
    "substitu",
    "substitut",
    "substitute",
];
/// What a `:set` argument asked to do with `'modifiable'`
/// ([`VimState::parse_modifiable_arg`]).
enum ModifiableArg {
    Query,
    Set(bool),
    Toggle,
    Reset,
}

/// `:ce[nter]` / `:ri[ght]` / `:le[ft]` (audit E2-E4) — shared for the same
/// reason as [`SUBSTITUTE_SPELLINGS`].
const CENTER_SPELLINGS: &[&str] = &["center", "cent", "cen", "ce"];
const RIGHT_SPELLINGS: &[&str] = &["right", "righ", "ri"];
const LEFT_SPELLINGS: &[&str] = &["left", "lef", "le"];

/// The alignment direction of `:ce`/`:ri`/`:le` (audit E2-E4).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Align {
    Center,
    Right,
    Left,
}

/// A parsed `[range]`: the clamped `(first, last)` lines, how many addresses
/// the user actually TYPED (a bare `:5j` is one address and joins with the
/// next line; `:2,2j` typed two equal ones and is a no-op — vim), the
/// command text that follows the range, and the pattern of the LAST search
/// address in the range (if any) — vim runs it through `searchit`, so `@/`
/// and the active search are armed even when the search is just a range
/// bound (`:1,/pat/d`).
type ParsedRange<'a> = (Option<(usize, usize)>, usize, &'a str, Option<String>);

/// Command-line input buffer + per-prompt history.
#[derive(Default)]
pub struct Cmdline {
    pub buffer: String,
    /// Byte offset of the editing cursor inside `buffer` (vim's c_CTRL-B /
    /// c_CTRL-E / `<Left>` / `<Right>` / `<Home>` / `<End>`). Typing inserts AT the
    /// cursor; the old model was append-only and swallowed every movement
    /// key (audit E-A-11). Always floored onto a char boundary by the
    /// helpers below.
    pub cursor: usize,
    /// cmdline `<C-k>` digraph waiting state (c_CTRL-K, audit E-A-12): `Some('\0')`
    /// = waiting for the first char, `Some(c)` = waiting for the second char, `None` = inactive.
    pub digraph_first: Option<char>,
    /// History per prompt: `/` and `?` SHARE the search history (vim), `:`
    /// has its own. Keys are canonicalized through `Self::history_key`.
    pub history: HashMap<char, Vec<String>>,
    /// Position while browsing history with Up/Down; None = typing.
    pub history_pos: Option<usize>,
    /// In-progress input stashed while browsing history.
    pub stash: Option<String>,
    /// Last executed Ex command line (`@:` replays it).
    pub last_command: Option<String>,
    /// The last substitute's RAW replacement template — `~` in the next
    /// replacement inserts it (`:h sub-replace-special`). Set together with
    /// [`Self::last_substitute`].
    pub last_replacement: Option<String>,
    /// cmdline `<C-r>{reg}` waiting state (audit K3).
    pub register_paste_pending: bool,
    /// cmdline `<C-r>=` expression sub-prompt: once opened, keystrokes go into
    /// expr_buffer, `<CR>` evaluates and pastes the result back onto the
    /// command line (c_CTRL-R_=, audit5 A-16 — the old implementation treated
    /// `=` as a plain register name, swallowing the key sequence or pasting a
    /// stale value). Evaluation failure reports E121/E15 and leaves the
    /// command line unchanged.
    pub expr_pending: bool,
    pub expr_buffer: String,
    /// The most recently evaluated expression line of the `=` prompt: an empty
    /// input reuses it (get_expr_register's memory, audit5 C-18).
    pub last_expression: Option<String>,
    /// cmdline `<C-v>` literal-quote waiting state (audit G10).
    pub literal_pending: bool,
    /// The last substitute command line (`s/pat/rep/flags`), for `&` and the
    /// bare `:s` repeat. Stored when the command PARSES (even on E486 — vim
    /// retries the same command and reports the same miss).
    pub last_substitute: Option<String>,
    /// The PATTERN the last substitute actually used, with an empty `:s//`
    /// already resolved against the last search (`@/`). A bare `:s {flags}`
    /// re-run uses THIS, not `@/`: vim's `spats[RE_SUBST]` — a search in
    /// between (`/other`, then `:s g`) must not hijack the substitute
    /// pattern. Set next to [`Self::last_substitute`].
    pub last_substitute_pattern: Option<String>,
    /// Count typed before the `/`/`?` prompt (`3/foo` = 3rd match from the
    /// cursor — vim 9.1 probe). Consumed by the executing Enter; a cancelled
    /// prompt drops it (probe: `2/x<Esc>` then `x` deletes ONE char — the
    /// count must not leak into the next command). 0 = no count.
    pub search_count: usize,
}

impl Cmdline {
    /// `/` and `?` share one search history, like vim.
    fn history_key(prompt: char) -> char {
        if prompt == ':' {
            ':'
        } else {
            '/'
        }
    }

    fn history_for(&mut self, prompt: char) -> &mut Vec<String> {
        self.history.entry(Self::history_key(prompt)).or_default()
    }

    /// Clamp the editing cursor onto the current text (a `String` swap from
    /// history recall or a register paste can leave it stale).
    fn clamp_cursor(&mut self) {
        if self.cursor > self.buffer.len() {
            self.cursor = self.buffer.len();
        }
        while self.cursor > 0 && !self.buffer.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
    }

    /// Insert `s` at the editing cursor, advancing past it.
    fn insert_str(&mut self, s: &str) {
        self.clamp_cursor();
        self.buffer.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    /// Delete the char BEFORE the editing cursor; false when at the start.
    fn backspace(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor == 0 {
            return false;
        }
        let prev = self.buffer[..self.cursor]
            .chars()
            .next_back()
            .map(|c| self.cursor - c.len_utf8())
            .unwrap_or(0);
        self.buffer.replace_range(prev..self.cursor, "");
        self.cursor = prev;
        true
    }

    /// Move the cursor one char left / right.
    fn cursor_left(&mut self) {
        self.clamp_cursor();
        if let Some(c) = self.buffer[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    fn cursor_right(&mut self) {
        self.clamp_cursor();
        if let Some(c) = self.buffer[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }
}

/// The literal byte `<C-v>` inserts for a key (`:h c_CTRL-V` quotes "the
/// next non-digit key literally"): printable chars and space/tab as
/// themselves, the common named keys as their control bytes.
fn literal_char(key: &Key) -> Option<char> {
    if let Some(c) = key.printable_char() {
        return Some(c);
    }
    if let KeyKind::Named(name) = &key.kind {
        return match name.as_str() {
            "escape" => Some('\x1b'),
            "enter" => Some('\r'),
            "backspace" => Some('\x08'),
            _ => None,
        };
    }
    if key.modifiers.control {
        if let KeyKind::Char(c) = key.kind {
            if c.is_ascii_alphabetic() {
                return Some((c.to_ascii_uppercase() as u8 - b'A' + 1) as char);
            }
        }
    }
    None
}

/// Constant-arithmetic evaluator for the `"=` prompt (audit C9). vim
/// evaluates FULL vim script expressions; this engine evaluates the integer
/// subset — decimal literals, `+ - * / %`, unary minus, parentheses,
/// whitespace — a documented divergence. `None` on any syntax slip or
/// division/overflow (vim's E15/E103 surfaces as the engine's E15 text).
pub(crate) fn eval_const_expression(input: &str) -> Option<i64> {
    struct Parser<'a> {
        s: &'a [u8],
        i: usize,
    }
    impl Parser<'_> {
        fn skip_ws(&mut self) {
            while self.i < self.s.len() && (self.s[self.i] == b' ' || self.s[self.i] == b'\t') {
                self.i += 1;
            }
        }
        fn expr(&mut self) -> Option<i64> {
            let mut v = self.term()?;
            loop {
                self.skip_ws();
                match self.s.get(self.i) {
                    Some(b'+') => {
                        self.i += 1;
                        v = v.checked_add(self.term()?)?;
                    }
                    Some(b'-') => {
                        self.i += 1;
                        v = v.checked_sub(self.term()?)?;
                    }
                    _ => return Some(v),
                }
            }
        }
        fn term(&mut self) -> Option<i64> {
            let mut v = self.unary()?;
            loop {
                self.skip_ws();
                match self.s.get(self.i) {
                    Some(b'*') => {
                        self.i += 1;
                        v = v.checked_mul(self.unary()?)?;
                    }
                    Some(b'/') => {
                        self.i += 1;
                        let d = self.unary()?;
                        if d == 0 {
                            return None;
                        }
                        v = v.checked_div(d)?;
                    }
                    Some(b'%') => {
                        self.i += 1;
                        let d = self.unary()?;
                        if d == 0 {
                            return None;
                        }
                        v = v.checked_rem(d)?;
                    }
                    _ => return Some(v),
                }
            }
        }
        fn unary(&mut self) -> Option<i64> {
            self.skip_ws();
            match self.s.get(self.i) {
                Some(b'-') => {
                    self.i += 1;
                    Some(0i64.checked_sub(self.unary()?)?)
                }
                Some(b'+') => {
                    self.i += 1;
                    self.unary()
                }
                Some(b'(') => {
                    self.i += 1;
                    let v = self.expr()?;
                    self.skip_ws();
                    if self.s.get(self.i) == Some(&b')') {
                        self.i += 1;
                        Some(v)
                    } else {
                        None
                    }
                }
                _ => self.number(),
            }
        }
        fn number(&mut self) -> Option<i64> {
            self.skip_ws();
            let start = self.i;
            while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                self.i += 1;
            }
            if start == self.i {
                return None;
            }
            std::str::from_utf8(&self.s[start..self.i])
                .ok()?
                .parse()
                .ok()
        }
    }
    let mut p = Parser {
        s: input.as_bytes(),
        i: 0,
    };
    let v = p.expr()?;
    p.skip_ws();
    (p.i == p.s.len()).then_some(v)
}

impl VimState {
    /// Characters that make up the SIMPLE part of an Ex range prefix (line
    /// numbers, `.`/`$`/`%`, the `,`/`;` separators and the `+`/`-` offsets).
    /// One definition for the range scanner (`parse_range`), the stored-
    /// substitute range stripper and the `:move`/`:copy` destination probe —
    /// the three used to spell this set independently and could drift.
    #[inline]
    pub(super) fn is_range_char(c: char) -> bool {
        c.is_ascii_digit() || matches!(c, '.' | '$' | '%' | ',' | ';' | '+' | '-' | ' ')
    }

    /// Byte length of the shortest prefix of `rest` ending at an UNESCAPED
    /// `term`, including the delimiter itself; `None` when no unescaped
    /// delimiter exists. `\` always quotes the following char, so `a\/b`
    /// scans past the escaped slash. Every Ex address/search scanner —
    /// `parse_range`, `split_address_offsets`, `split_command_bar`,
    /// `split_escaped_fields` and the unterminated-address probe — used to
    /// re-implement this loop (with slightly different edge handling); one
    /// definition keeps them in lockstep with vim's `get_address` scan.
    pub(super) fn scan_unescaped(rest: &str, term: char) -> Option<usize> {
        let mut chars = rest.char_indices();
        while let Some((i, c)) = chars.next() {
            if c == '\\' {
                chars.next();
            } else if c == term {
                return Some(i + term.len_utf8());
            }
        }
        None
    }

    /// Whether the bytes after the opening `/` or `?` of an Ex search
    /// address contain that delimiter UNESCAPED. If they do not, the address
    /// is unterminated and the WHOLE rest of the line is the pattern (vim's
    /// `get_address` scan); `:/a\/b` is therefore the pattern `a\/b`, not a
    /// closed `a\` followed by a bogus `b`.
    fn search_address_is_terminated(rest: &str, term: char) -> bool {
        Self::scan_unescaped(rest, term).is_some()
    }

    pub(crate) fn begin_cmdline(&mut self, prompt: char) {
        self.cmdline.buffer.clear();
        self.cmdline.cursor = 0;
        self.cmdline.digraph_first = None;
        self.cmdline.history_pos = None;
        self.mode = Mode::CommandLine { prompt };
        if prompt == ':' {
            // The `:` key was optimistically recorded by the pipeline before
            // it opened the prompt, and the Ex keys that follow never reach
            // the recording (handle_key's cmdline branch skips them for `:`).
            // Leaving the bare `:` in would make `.` after a mutating Ex
            // re-open this prompt out of nowhere; vim's `.` after `:s`
            // replays the prior NORMAL change instead. Search prompts keep
            // their recording — a `d/pat<CR>` change replays its full key
            // run. Macro capture is unaffected (its own copy is pushed
            // directly in handle_key).
            self.recording.clear();
        }
    }

    /// Execute the current pattern and jump to the first match.
    fn execute_search(&mut self, ctx: &mut Ctx, pattern: String, forward: bool) {
        self.mode = Mode::Normal;
        // the prompt was opened as a MOTION (`d/pat`, `v?pat`): the empty
        // pattern still reuses the last one (the motion re-runs it), and a
        // miss aborts the pending operator / keeps the selection.
        let motion = self.search_motion.take();
        // `/pat/e+2` & co: the offset tail rides AFTER an unescaped
        // terminator in the typed line (`:h search-offset` — audit F3). The
        // split terminator is the prompt's own direction char.
        //
        // Split BEFORE the empty test: vim's `do_search` treats a pattern that
        // STARTS at the delimiter (`//`, `//e`) as "reuse the previous one"
        // (`search.c`: `*pat == search_delim`), so `//` is not an empty regex
        // that matches everything — it repeats and may report E35.
        let term = if forward { '/' } else { '?' };
        let (pattern, offset) = Self::split_search_offset(&pattern, term);
        let pattern = if pattern.is_empty() {
            // empty pattern: re-use the last one, like vim — but in the
            // direction of the CURRENT prompt (`?` + Enter repeats BACKWARD,
            // `/` + Enter forward; verified against vim 9.1)
            match self.search.pattern.clone() {
                Some(last) => last,
                // vim reports E35 instead of a silent no-op (probe:
                // `/<CR>` with no previous search sets v:errmsg to E35)
                None => {
                    // drop the pending count along with everything else —
                    // the count is consumed per executed search, and a
                    // cancelled/failed prompt must not arm it for a later
                    // caller of execute_search (round15: no observable
                    // consumer today, but every new call site would inherit
                    // the stale count silently)
                    self.cmdline.search_count = 0;
                    // a motion-armed prompt aborts its operator with the
                    // search (`d/<CR>` with no previous pattern is a quiet
                    // miss, not a dangling delete)
                    if motion == Some(crate::state::SearchMotion::Operator) {
                        self.reset_pending();
                    }
                    // the incsearch preview must die with the prompt: Enter
                    // on a cleared line (`/ab<C-u><CR>`, round20 fuzz) ran
                    // no search, so the host keeps whatever the LAST TYPED
                    // preview showed unless we re-assert the real state here
                    self.restore_search_highlights(ctx);
                    self.report_error(ctx, "E35: No previous regular expression");
                    return;
                }
            }
        } else {
            // the typed pattern keeps its offset tail (`/pat/e` lands with
            // `e`); a reuse (`//e`) does the same over the last pattern
            pattern
        };
        self.cmdline.history_pos = None;
        self.cmdline.stash = None;
        let parsed = offset.as_deref().and_then(search::parse_search_offset);
        if offset.is_some() && parsed.is_none() {
            // a malformed tail is DISCARDED: the search runs on the bare
            // pattern, like vim (do_search's offset reader only consumes
            // legal offset chars, search.c — `/foo/x` searches "foo"; vim
            // probe: the cursor lands on the next line's foo, not "foo/x")
            self.run_search(ctx, &motion, pattern, forward);
            return;
        }
        self.search.offset = parsed;
        self.run_search(ctx, &motion, pattern, forward);
        if let (Some(off), None) = (self.search.offset, &motion) {
            search::apply_search_offset(self, ctx.buf, &off);
        }
    }

    /// Split `/pat/e+2` into ("pat", Some("e+2")) at the first UNESCAPED
    /// terminator; escaped `\/` stays in the pattern.
    fn split_search_offset(entry: &str, term: char) -> (String, Option<String>) {
        let mut out = String::with_capacity(entry.len());
        let mut chars = entry.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                out.push(c);
                if let Some(n) = chars.next() {
                    out.push(n);
                }
                continue;
            }
            if c == term {
                // nothing after the terminator → no offset (`/foo/` is just
                // a trailing separator, vim ignores it)
                let rest: String = chars.by_ref().collect();
                if rest.is_empty() {
                    return (out, None);
                }
                return (out, Some(rest));
            }
            out.push(c);
        }
        (out, None)
    }

    /// Shared tail of [`Self::execute_search`]: dispatch a resolved pattern
    /// to the motion variants or the plain jump.
    fn run_search(
        &mut self,
        ctx: &mut Ctx,
        motion: &Option<crate::state::SearchMotion>,
        pattern: String,
        forward: bool,
    ) {
        match motion {
            Some(crate::state::SearchMotion::Operator) => {
                return self.search_motion_operator(ctx, pattern, forward);
            }
            Some(crate::state::SearchMotion::Visual(kind)) => {
                return self.search_motion_visual(ctx, pattern, forward, *kind);
            }
            None => {}
        }
        search::set_pattern(self, ctx, pattern, forward);
        let count = std::mem::take(&mut self.cmdline.search_count).max(1);
        self.jump_to_current_match(ctx, forward, count);
        ctx.host.changed();
    }

    /// `d/pat<CR>` / `c?pat<CR>` — the search prompt as an operator motion:
    /// the operator completes over the exclusive span cursor..match-start
    /// (9.1 probes: `d/bar<CR>` on "foo bar\nbaz" deletes "foo "; a miss
    /// reports E486 and aborts the operator instead of leaving it armed).
    fn search_motion_operator(&mut self, ctx: &mut Ctx, pattern: String, forward: bool) {
        search::set_pattern(self, ctx, pattern, forward);
        let count = std::mem::take(&mut self.cmdline.search_count).max(1);
        let origin = self.cursor.offset;
        match search::jump_to_match(self, ctx.buf, forward, count) {
            // the wrap fallback can land back ON the cursor's own match
            // (`d/foo` on "foo" from (0,0)): the motion did not move — vim
            // aborts with a bell, the operator must not fire with an empty
            // span and it must not linger
            Some(landing) if landing.offset == origin => {
                ctx.host.bell();
                self.reset_pending();
            }
            Some(landing) if self.op.is_some() => {
                let target = landing.offset;
                if landing.wrapped {
                    search::report_wrap(ctx.host, forward);
                }
                // a remembered offset anchors the span (`d/pat/e` deletes
                // THROUGH the match end — the anchored char is eaten, vim
                // 9.1 oracle, audit F4; the old path ignored the offset)
                let end = match self.search.offset {
                    Some(off) => {
                        let anchored = search::offset_target(self, ctx.buf, &off).unwrap_or(target);
                        if matches!(off.anchor, search::OffsetAnchor::End) {
                            anchored + 1
                        } else {
                            anchored
                        }
                    }
                    None => target,
                };
                // vim's exclusive rule: an end landing in COLUMN 1 with the
                // start at/before its line's first non-blank promotes the
                // span to LINEWISE over the covered lines (`:h exclusive` —
                // audit B7; the hand-built span skipped the promotion that
                // span_from_motion applies to every other motion)
                let (lo, hi) = (origin.min(end), origin.max(end));
                let hi_line = ctx.buf.offset_to_line(hi);
                let lo_line = ctx.buf.offset_to_line(lo);
                let promoted = hi_line > lo_line
                    && hi == ctx.buf.line_start(hi_line)
                    && lo <= ctx.buf.first_non_blank(lo_line);
                let span = if promoted {
                    crate::ops::OpSpan {
                        start: ctx.buf.line_start(lo_line),
                        end: ctx.buf.line_range(hi_line - 1).end,
                        linewise: true,
                    }
                } else {
                    crate::ops::OpSpan {
                        start: lo,
                        end: hi,
                        linewise: false,
                    }
                };
                // op_delete's use_reg_one fires here too: `/`/`?` are
                // nv_findpar motions (audit5 C-3 — the span was built before
                // the state/mod.rs hook could see the motion)
                self.use_reg_one = true;
                self.complete_operator_with_span(ctx, span);
            }
            // no operator left (a mapping rebuilt the state mid-prompt):
            // degrade to the plain jump so the pattern is not lost
            Some(landing) => {
                if landing.wrapped {
                    search::report_wrap(ctx.host, forward);
                }
                self.land_cursor(ctx.buf, landing.offset);
                ctx.host
                    .scroll_to_line(ctx.buf.offset_to_line(self.cursor.offset));
            }
            None => {
                // set_pattern already ran, so this quotes the fresh pattern
                self.report_search_miss(ctx);
                self.reset_pending();
            }
        }
        ctx.host.changed();
    }

    /// `v/pat<CR>` — the search prompt inside visual mode: the cursor jumps
    /// to the match start, the selection extends (anchor stays) and visual
    /// mode is KEPT (9.1 probe: `v/bar<CR>` highlights "foo " and the
    /// indicator stays `-- VISUAL --`). A miss keeps the selection intact.
    fn search_motion_visual(
        &mut self,
        ctx: &mut Ctx,
        pattern: String,
        forward: bool,
        kind: crate::mode::VisualKind,
    ) {
        search::set_pattern(self, ctx, pattern, forward);
        let count = std::mem::take(&mut self.cmdline.search_count).max(1);
        match search::jump_to_match(self, ctx.buf, forward, count) {
            Some(landing) => {
                let target = landing.offset;
                if landing.wrapped {
                    search::report_wrap(ctx.host, forward);
                }
                self.mode = Mode::Visual { kind };
                // the offset anchors the landing (`v/pat/e` parks on the
                // match end, audit F4)
                let anchored = self
                    .search
                    .offset
                    .and_then(|off| search::offset_target(self, ctx.buf, &off))
                    .unwrap_or(target);
                self.land_cursor(ctx.buf, anchored);
                // the live `'<`/`'>` range follows the extended selection
                self.sync_visual_range(ctx.buf);
                ctx.host
                    .scroll_to_line(ctx.buf.offset_to_line(self.cursor.offset));
            }
            None => {
                // keep the selection exactly as the prompt found it
                self.mode = Mode::Visual { kind };
                self.report_search_miss(ctx);
            }
        }
        ctx.host.changed();
    }

    /// Move to the nearest match for the active pattern in `forward`.
    fn jump_to_current_match(&mut self, ctx: &mut Ctx, forward: bool, count: usize) {
        let pending_offset = self.search.offset;
        if let Some(landing) = search::jump_to_match(self, ctx.buf, forward, count) {
            let offset = landing.offset;
            if landing.wrapped {
                search::report_wrap(ctx.host, forward);
            }
            let origin = self.cursor.offset;
            // clamp_cursor, not the raw match start: a zero-width pattern
            // (`2/|<CR>` — "|" alternates two empty branches and matches
            // between every byte) lands the cursor on a width-0 continuation
            // char when a cluster straddles the match position (fuzz
            // round 25)
            self.land_cursor(ctx.buf, offset);
            // the remembered `/pat/e` offset re-applies on every n/N, like
            // vim (`:h search-offset` — audit F3)
            if let Some(off) = pending_offset {
                search::apply_search_offset(self, ctx.buf, &off);
            }
            self.record_jump(origin, self.cursor.offset);
            // publish with the current match marked (respecting `hlsearch`).
            // `jump_to_match` returns a `.start` from `last_matches` (it may
            // have re-scanned into it), so no second scan is needed here.
            search::publish_current_match(self, ctx.host, offset);
            ctx.host.scroll_to_line(ctx.buf.offset_to_line(offset));
        } else {
            // vim reports the miss, not just a bell: E35 before any search
            // was entered, E486 with the pattern otherwise
            self.report_search_miss(ctx);
        }
    }

    /// Esc at the prompt: a visual `:` returns to the intact selection
    /// (vim semantics) and a second Esc from there exits visual; a plain
    /// search/ex prompt aborts back to normal mode. Highlights are restored
    /// to the pre-prompt set — incremental highlighting is preview-only and
    /// must not leak as an accepted pattern.
    fn cancel_cmdline(&mut self, ctx: &mut Ctx) {
        // a motion-armed prompt aborts QUIETLY with the prompt: `d/<Esc>`
        // drops the operator (vim's clearop), `v/<Esc>` keeps the selection
        if let Some(crate::state::SearchMotion::Operator) = self.search_motion.take() {
            self.reset_pending();
        }
        if let Some((kind, anchor, _prompt_cursor)) = self.cmdline_visual.take() {
            self.mode = Mode::Visual { kind };
            self.visual_anchor = Some(anchor);
        } else if self.expr_prompt_insert_origin {
            // an `=` prompt opened from insert mode (i<C-r>=) hands control
            // BACK to the suspended insert session on cancel, like vim
            self.expr_prompt_insert_origin = false;
            self.mode = Mode::Insert;
        } else {
            self.mode = Mode::Normal;
        }
        self.discard_change_record();
        self.cmdline.buffer.clear();
        self.cmdline.cursor = 0;
        self.cmdline.digraph_first = None;
        self.cmdline.search_count = 0;
        // restore the previous highlight set — but only when `hlsearch` may
        // show one at all: with hlsearch OFF the pre-prompt set is empty,
        // and republishing `last_matches` here would leave permanent
        // highlights behind an incsearch-only preview (hlsearch=false +
        // incsearch=true: cancel must clear, like vim)
        self.restore_search_highlights(ctx);
        ctx.host.changed();
    }

    /// Re-assert the engine's REAL search state on the host, discarding any
    /// incsearch preview the prompt left behind.
    fn restore_search_highlights(&mut self, ctx: &mut Ctx) {
        if self.options.hlsearch {
            let matches = self.search.last_matches.clone();
            ctx.host
                .set_search_highlights(&crate::search::published_highlights(&matches, None), None);
        } else {
            ctx.host.set_search_highlights(&[], None);
        }
    }

    /// One keystroke at the prompt. Printable chars append to the buffer
    /// (and drive incremental search on `/`/`?`); Enter executes and pushes
    /// to this prompt's history (consecutive duplicates deduped); Up/Down
    /// browse history with an in-progress stash; Esc cancels. Everything
    /// else is swallowed — a cmdline is never `Unknown` to the host.
    /// Re-publish the 'incsearch' preview after the prompt's text changed.
    ///
    /// Only `/` and `?` prompts preview: vim gates the whole thing on
    /// `firstc` being the search delimiter (`ex_getln.c
    /// do_incsearch_highlighting()`), and the `:` prompt only previews through
    /// the `:s`/`:sm` forms, which the engine does not do. The buffer must be
    /// CLONED before the call — `publish_incsearch` takes `&mut VimState`, so
    /// a borrow of `self.cmdline.buffer` would collide with it.
    fn refresh_incsearch(&mut self, ctx: &mut Ctx, prompt: char) {
        if !self.options.incsearch || !matches!(prompt, '/' | '?') {
            return;
        }
        let pattern = self.cmdline.buffer.clone();
        search::publish_incsearch(self, ctx, &pattern);
    }

    pub(crate) fn cmdline_key(&mut self, ctx: &mut Ctx, key: Key) -> KeyResult {
        let Mode::CommandLine { prompt } = self.mode else {
            return KeyResult::Consumed;
        };
        let key = normalize_control_char(key);
        // vim's `lookfor` (ex_getln.c): any key OUTSIDE the history-browse and
        // cursor-movement set clears the remembered browse prefix, so the next
        // <Up>/<Down> re-derives it from the edited line — a <BS> after a
        // recall searches with the edited text, and <C-b>/<Home> jumps make
        // the prefix the text BEFORE the cursor.
        if self.cmdline.stash.is_some() && !Self::key_keeps_history_prefix(&key) {
            self.cmdline.stash = None;
        }
        // <C-c> cancels the prompt (vim's interrupt), not just <Esc>
        if key == Key::ctrl_char('c') {
            self.cancel_cmdline(ctx);
            return KeyResult::Consumed;
        }
        // <C-w>/<C-u> edit the prompt line itself (vim's cmdline window is
        // out of scope, but the two delete chords every rc file trains into
        // muscle memory are not): C-w kills the last word, C-u clears.
        if key == Key::ctrl_char('w') {
            // trim_end() (not trim_end_matches(' ')): any trailing whitespace is
            // zeroed first, then the word backtrack runs. The prompt buffer can
            // in practice only ever hold spaces (the Tab key is swallowed in
            // cmdline_key, and Char('\t') is canonicalized to Named("tab")),
            // but history replay / future input paths no longer rely on that.
            self.cmdline.clamp_cursor();
            let no_tail_ws = self.cmdline.buffer[..self.cmdline.cursor].trim_end();
            // c_CTRL-W deletes ONE [alphanumeric] word: `set ts=4<C-w>` yields
            // `set ts=` ('4' deleted, '=' kept → E521: Number required after =:
            // ts=z, audit5 A-17; the old implementation deleted the whole
            // non-blank run, taking the `=` with it).
            let cut = no_tail_ws
                .char_indices()
                .rev()
                .take_while(|(_, c)| c.is_alphanumeric() || *c == '_')
                .last()
                .map(|(i, _)| i)
                .unwrap_or_else(|| no_tail_ws.len());
            let tail = self.cmdline.buffer[self.cmdline.cursor..].to_owned();
            self.cmdline.buffer.truncate(cut);
            self.cmdline.buffer.push_str(&tail);
            self.cmdline.cursor = cut;
            ctx.host.changed();
            return KeyResult::Consumed;
        }
        if key == Key::ctrl_char('u') {
            // c_CTRL-U clears the part BEFORE the cursor (vim semantics)
            self.cmdline.clamp_cursor();
            let tail = self.cmdline.buffer[self.cmdline.cursor..].to_owned();
            self.cmdline.buffer = tail;
            self.cmdline.cursor = 0;
            ctx.host.changed();
            return KeyResult::Consumed;
        }
        // <C-r>{reg}: insert a register's content into the command line
        // (`:h c_CTRL-R` — audit K3; the old chord fell through and the
        // register name went in as literal text)
        if key == Key::ctrl_char('r') {
            self.cmdline.register_paste_pending = true;
            return KeyResult::Consumed;
        }
        // <C-r>= opens the EXPRESSION sub-prompt (c_CTRL-R_=, audit5 A-16):
        // typed keys gather in expr_buffer until <CR>, the result is pasted
        // into the command line; a failed evaluation reports E121/E15 and
        // leaves the command line untouched.
        if self.cmdline.register_paste_pending {
            // cmdline_insert_reg maps CTRL-R CTRL-O to CTRL-R and reads ONE
            // MORE key, so <C-o>/<C-r> after <C-r> keep the pending state and
            // the register name (or '=') follows (audit5 — the engine typed
            // the name as a plain char instead of pasting it).
            if key == Key::ctrl_char('o') || key == Key::ctrl_char('r') {
                return KeyResult::Consumed;
            }
            self.cmdline.register_paste_pending = false;
            if key == Key::ctrl_char('=') || key.printable_char() == Some('=') {
                self.cmdline.expr_pending = true;
                self.cmdline.expr_buffer.clear();
                return KeyResult::Consumed;
            }
            if let Some(name) = key.printable_char() {
                let pasted = self.regs().get_for_paste(name, ctx.host);
                if let Some(data) = pasted {
                    self.cmdline.insert_str(&data.text);
                    self.refresh_incsearch(ctx, prompt);
                    ctx.host.changed();
                }
            }
            return KeyResult::Consumed;
        }
        if self.cmdline.expr_pending {
            if key == Key::escape() {
                // cancel back to the command line, text untouched (vim keeps
                // the prompt's contents)
                self.cmdline.expr_pending = false;
                return KeyResult::Consumed;
            }
            if key == Key::enter() {
                self.cmdline.expr_pending = false;
                let expr = self.cmdline.expr_buffer.clone();
                match eval_const_expression(&expr) {
                    Some(value) => {
                        self.cmdline.insert_str(&value.to_string());
                    }
                    None => {
                        // vim's message for an unknown name (E121) / bad
                        // expression (E15); nothing is pasted. The oracle
                        // observed the command line reset to empty — it was
                        // empty to begin with in that probe.
                        if expr.is_empty() {
                            ctx.host.status_message("E15: Invalid expression: ''");
                        } else {
                            ctx.host
                                .status_message(&format!("E121: Undefined variable: {expr}"));
                        }
                    }
                }
                ctx.host.changed();
                return KeyResult::Consumed;
            }
            if let Some(c) = key.printable_char() {
                self.cmdline.expr_buffer.push(c);
            }
            return KeyResult::Consumed;
        }
        // <C-p>/<C-n>: recall the previous/next HISTORY entry without any
        // prefix filtering (`:h c_CTRL-P` — audit A5; the chords used to
        // fall into the catch-all and be swallowed, so an empty prompt plus
        // <CR> did nothing). Routed through the same walk as <Up>/<Down>
        // with an always-matching prefix.
        if key == Key::ctrl_char('p') || key == Key::ctrl_char('n') {
            return self.cmdline_history_step(
                ctx,
                prompt,
                /*older=*/ key == Key::ctrl_char('p'),
                /*use_prefix=*/ false,
            );
        }
        // <C-k> digraph (c_CTRL-K, audit E-A-12): `<C-k>ss` inserts 'ß' into
        // the command line. The insert-mode side is already implemented
        // (audit H3); the command line is the same family. Pressing <C-k>
        // again cancels the in-progress digraph (oracle: `<C-k><C-k>ss` yields
        // the literal "ss").
        if key == Key::ctrl_char('k') {
            self.cmdline.digraph_first = if self.cmdline.digraph_first.is_some() {
                None
            } else {
                Some('\0')
            };
            return KeyResult::Consumed;
        }
        if let Some(first) = self.cmdline.digraph_first {
            if let Some(c) = key.printable_char() {
                if first == '\0' {
                    self.cmdline.digraph_first = Some(c);
                } else {
                    self.cmdline.digraph_first = None;
                    let text = crate::ops::digraph(first, c);
                    self.cmdline.insert_str(&text);
                    self.refresh_incsearch(ctx, prompt);
                    ctx.host.changed();
                }
            } else {
                // a non-printable key cancels the digraph (vim's <Esc> rule)
                self.cmdline.digraph_first = None;
            }
            return KeyResult::Consumed;
        }
        // Command-line cursor movement (c_CTRL-B / c_CTRL-E / c_<Left> /
        // c_<Right> / c_<Home> / c_<End>, audit E-A-11): the old model was
        // append-only — these keys were silently swallowed and new input
        // always went to the end of the line.
        if key == Key::ctrl_char('b') {
            self.cmdline.cursor = 0;
            return KeyResult::Consumed;
        }
        if key == Key::ctrl_char('e') {
            self.cmdline.cursor = self.cmdline.buffer.len();
            return KeyResult::Consumed;
        }
        // <C-v> quotes the NEXT key literally into the prompt (`:h
        // c_CTRL-V` — audit G10: `<C-v><Esc>` must land a literal ^[ in the
        // line, not cancel the prompt)
        if key == Key::ctrl_char('v') {
            self.cmdline.literal_pending = true;
            return KeyResult::Consumed;
        }
        if self.cmdline.literal_pending {
            self.cmdline.literal_pending = false;
            if let Some(literal) = literal_char(&key) {
                self.cmdline.insert_str(&literal.to_string());
                self.refresh_incsearch(ctx, prompt);
                ctx.host.changed();
            }
            return KeyResult::Consumed;
        }
        match &key.kind {
            KeyKind::Char(c) if key.modifiers.is_plain() => {
                self.cmdline.insert_str(&c.to_string());
                self.cmdline.history_pos = None;
                // incremental search applies to the search prompts only —
                // a half-typed `:set` line is not a pattern
                self.refresh_incsearch(ctx, prompt);
                ctx.host.changed();
                KeyResult::Consumed
            }
            KeyKind::Named(name) if key.modifiers.is_plain() => match name.as_str() {
                "enter" => {
                    // the `!` prompt runs a shell filter over the span the
                    // `!{motion}` operator parked (audit B3): stdin gets the
                    // span's lines, stdout replaces them — exactly vim's
                    // filter semantics, `sh -c` like vim spawns
                    if prompt == '!' {
                        let command = std::mem::take(&mut self.cmdline.buffer);
                        self.cmdline.history_pos = None;
                        self.cmdline.stash = None;
                        self.mode = Mode::Normal;
                        let span = self.filter_span.take();
                        ctx.host.changed();
                        match span {
                            Some(span) if !command.trim().is_empty() => {
                                self.run_shell_filter(ctx, &span, &command);
                            }
                            _ => ctx.host.bell(),
                        }
                        return KeyResult::Consumed;
                    }
                    // the `=` prompt evaluates the line and either stores the
                    // result into the expression register (a Normal-mode
                    // `"=` prefix) or inserts it at the cursor (an insert
                    // `<C-r>=` origin) — audit C9. No history, no `.`-record
                    // bookkeeping: the prompt is a pure value reader.
                    if prompt == '=' {
                        let mut entry = std::mem::take(&mut self.cmdline.buffer);
                        self.cmdline.history_pos = None;
                        self.cmdline.stash = None;
                        self.mode = Mode::Normal;
                        // an EMPTY expression re-evaluates the LAST one
                        // (get_expr_register returns the remembered
                        // expression line; audit5 C-18 — `"=<CR>p` used to
                        // paste an empty result)
                        if entry.is_empty() {
                            match &self.cmdline.last_expression {
                                Some(last) => entry = last.clone(),
                                None => {
                                    self.report_error(ctx, "E15: Invalid expression: ^@");
                                    return KeyResult::Consumed;
                                }
                            }
                        }
                        self.cmdline.last_expression = Some(entry.clone());
                        match eval_const_expression(&entry) {
                            Some(v) => {
                                let text = v.to_string();
                                if self.expr_prompt_insert_origin {
                                    // back INTO the suspended insert session
                                    // — vim continues typing after the
                                    // prompt (`:h i_CTRL-R`=)
                                    self.mode = Mode::Insert;
                                    self.insert_text_at_cursor(ctx, &text);
                                } else {
                                    self.regs().store_expression(text);
                                    // the `"=` prefix stays SELECTED for the
                                    // next command: the following `p` reads
                                    // the `=` register, like vim
                                    self.register = Some(crate::registers::EXPRESSION);
                                }
                            }
                            None => {
                                self.report_error(
                                    ctx,
                                    &format!("E15: Invalid expression: {entry}"),
                                );
                            }
                        }
                        self.expr_prompt_insert_origin = false;
                        ctx.host.changed();
                        return KeyResult::Consumed;
                    }
                    // record into this prompt's history (dedup consecutive
                    // repeats; an empty entry reuses the previous value)
                    let entry = std::mem::take(&mut self.cmdline.buffer);
                    if !entry.is_empty() {
                        // vim relocates an older duplicate to the end
                        // (`/foo /bar /foo` browses as bar → foo, the older
                        // "foo" is gone)
                        let history = self.cmdline.history_for(prompt);
                        history.retain(|h| h != &entry);
                        history.push(entry.clone());
                    }
                    self.cmdline.history_pos = None;
                    self.cmdline.stash = None;
                    if prompt == ':' {
                        self.mode = Mode::Normal;
                        let gen_before = self.edit_generation;
                        self.execute_ex(ctx, &entry);
                        // vim remembers the typed line for `@:` and the `":`
                        // register AFTER running it (ex_docmd.c: "Do this AFTER
                        // executing the command to make :@: work"), so `:put :`
                        // pastes the PREVIOUS command line, never itself. An
                        // erroring line (`:bogus`) is still remembered — the
                        // store is unconditional on the command's outcome.
                        if !entry.is_empty() {
                            self.cmdline.last_command = Some(entry.clone());
                            self.regs().store_last_command(entry.clone());
                        }
                        // A non-mutating Ex command (`:5`, `:noh`, `:reg`,
                        // E492…) must not glue itself onto the NEXT change's
                        // `.` recording: vim repeats only the change (9.1
                        // probe: `:2` `x` `gg` `.` repeats just the `x` at the
                        // current line, not "jump to line 2 then delete").
                        // Mutating commands (`:s`/`:d`/`:j`/`:sort`) commit
                        // inside execute_ex — their edit generation moved.
                        if self.edit_generation == gen_before {
                            self.discard_change_record();
                        }
                        // executing a visual `:` command ends visual mode
                        // (marks written, anchor cleared), like vim
                        if let Some((kind, anchor, prompt_cursor)) = self.cmdline_visual.take() {
                            self.close_visual_after_cmdline(ctx.buf, kind, anchor, prompt_cursor);
                        }
                    } else {
                        self.execute_search(ctx, entry, prompt == '/');
                    }
                    KeyResult::Consumed
                }
                "escape" => {
                    self.cancel_cmdline(ctx);
                    KeyResult::Consumed
                }
                "backspace" => {
                    // an empty prompt KEEPS cmdline mode on <BS> (vim probe:
                    // mode() stays 'c') — only a real deletion edits text
                    if self.cmdline.backspace() {
                        self.refresh_incsearch(ctx, prompt);
                        ctx.host.changed();
                    }
                    KeyResult::Consumed
                }
                // Command-line cursor movement (c_<Left>/c_<Right>/c_<Home>/c_<End>)
                "left" => {
                    self.cmdline.cursor_left();
                    KeyResult::Consumed
                }
                "right" => {
                    self.cmdline.cursor_right();
                    KeyResult::Consumed
                }
                "home" => {
                    self.cmdline.cursor = 0;
                    KeyResult::Consumed
                }
                "end" => {
                    self.cmdline.cursor = self.cmdline.buffer.len();
                    KeyResult::Consumed
                }
                "up" | "down" => {
                    self.cmdline_history_step(
                        ctx,
                        prompt,
                        /*older=*/ name == "up",
                        /*use_prefix=*/ true,
                    )
                }
                _ => KeyResult::Consumed,
            },
            _ => KeyResult::Consumed,
        }
    }

    /// The keys vim exempts from the `lookfor` clear (ex_getln.c): the
    /// history steps themselves (arrows and <C-p>/<C-n>) and the plain
    /// cursor moves <Left>/<Right>.
    fn key_keeps_history_prefix(key: &Key) -> bool {
        if key == &Key::ctrl_char('p') || key == &Key::ctrl_char('n') {
            return true;
        }
        matches!(
            &key.kind,
            KeyKind::Named(name) if matches!(name.as_str(), "up" | "down" | "left" | "right")
        )
    }

    /// One <Up>/<Down>/<C-p>/<C-n> history step, shared by the arrow keys
    /// (prefix-filtered, `:h c_<Up>`) and the control chords (no prefix,
    /// `:h c_CTRL-P` — audit A5). The browse prefix lives in the stash
    /// while an entry is recalled.
    fn cmdline_history_step(
        &mut self,
        ctx: &mut Ctx,
        prompt: char,
        older: bool,
        use_prefix: bool,
    ) -> KeyResult {
        let name = if older { "up" } else { "down" };
        // vim saves the line TRUNCATED AT THE EDITING CURSOR as the browse
        // prefix (`lookfor[cmdpos] = NUL`), so `:z<C-b><Up>` — cursor moved
        // off the "z" — browses with the EMPTY prefix. An in-progress stash
        // (set by the first step, cleared by any editing key) survives the
        // browse itself.
        self.cmdline.clamp_cursor();
        let derived = self.cmdline.buffer[..self.cmdline.cursor].to_owned();
        let saved_prefix = self.cmdline.stash.clone();
        {
            let prefix = if !use_prefix {
                String::new()
            } else {
                saved_prefix.clone().unwrap_or_else(|| derived.clone())
            };
            let Some(history) = self.cmdline.history.get(&Cmdline::history_key(prompt)) else {
                return KeyResult::Consumed;
            };
            if history.is_empty() {
                return KeyResult::Consumed;
            }
            let matching: Vec<usize> = history
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.starts_with(&prefix))
                .map(|(i, _)| i)
                .collect();
            if matching.is_empty() {
                ctx.host.bell();
                return KeyResult::Consumed;
            }
            // the step took a prefix: remember it (vim sets lookfor on the
            // FIRST browse key, <C-p>/<C-n> included)
            if saved_prefix.is_none() {
                self.cmdline.stash = Some(derived);
            }
            let pos = match self.cmdline.history_pos {
                None => {
                    if name == "down" {
                        return KeyResult::Consumed;
                    }
                    // first Up lands on the NEWEST matching entry
                    *matching.last().unwrap()
                }
                // stored positions are always in range and history
                // only grows, so browsing up is just "one earlier"
                Some(current) => {
                    let idx = matching
                        .iter()
                        .position(|&p| p == current)
                        .unwrap_or(matching.len() - 1);
                    if name == "up" {
                        if idx == 0 {
                            // oldest match: vim's bell
                            ctx.host.bell();
                            return KeyResult::Consumed;
                        }
                        matching[idx - 1]
                    } else if idx + 1 < matching.len() {
                        matching[idx + 1]
                    } else {
                        // past the newest match: back to typing — vim
                        // restores lookfor, i.e. the line as it was when
                        // the browse began, TRUNCATED AT THE CURSOR
                        self.cmdline.history_pos = None;
                        self.cmdline.buffer = self.cmdline.stash.take().unwrap_or_default();
                        self.cmdline.cursor = self.cmdline.buffer.len();
                        ctx.host.changed();
                        return KeyResult::Consumed;
                    }
                }
            };
            self.cmdline.history_pos = Some(pos);
            self.cmdline.buffer = history[pos].clone();
            self.cmdline.cursor = self.cmdline.buffer.len();
            ctx.host.changed();
            KeyResult::Consumed
        }
    }

    /// Close out a visual selection after its `:'<,'>` command ran: write
    /// the `<`/`>` marks from the PROMPT-TIME selection (vim keeps the
    /// executed range — marks written from the post-command cursor would
    /// rewrite `'<`/`'>` wherever the command left the cursor and break a
    /// later `gv`), drop the anchor and return to normal mode. The engine
    /// cursor is NOT moved here — vim lets the executed command decide.
    fn close_visual_after_cmdline(
        &mut self,
        buf: &dyn crate::buffer::VimBuffer,
        kind: crate::mode::VisualKind,
        anchor: usize,
        prompt_cursor: usize,
    ) {
        let cursor = prompt_cursor;
        let (lo, hi) = if anchor <= cursor {
            (anchor, cursor)
        } else {
            (cursor, anchor)
        };
        // the command may have shrunk the buffer: the prompt-time bounds are
        // pre-edit bytes and must be floored/clamped onto the CURRENT text
        // before they become stored marks (the engine's addressability
        // invariant — fuzz caught `last_visual` past the end of an emptied
        // buffer)
        let lo = crate::buffer::floor_to_char_boundary(buf, lo);
        let hi = crate::buffer::floor_to_char_boundary(buf, hi);
        let (lo, hi) = (lo.min(hi), hi.max(lo));
        // `'<`/`'>` resolve through `last_visual` (the single source of
        // truth — `Marks::set` only stores letter marks anyway); the kind
        // rides along so `gv` restores the same selection shape. Stored in
        // (line, col) coordinates on the CURRENT text — the Ex command's
        // own mark adjustment already happened through the byte pair above.
        let end = buf.next_char_offset(hi).unwrap_or(hi);
        // one source of truth (kind included) — `gv` and `'<`/`'>` read it
        self.marks.last_visual = Some((lo, end, kind));
        self.visual_anchor = None;
        self.marks.active_visual = None;
        self.mode = Mode::Normal;
    }

    // ---- `:` Ex commands ---------------------------------------------------

    /// Run one Ex command line. Depth-gated wrapper around
    /// [`VimState::execute_ex_inner`].
    ///
    /// `:@a`, `:g/x/…`, `:normal` and `:h a|b` all re-enter the interpreter,
    /// and a register whose content is another `:@a` (reachable from the
    /// yank/put paths — fuzz round 17) otherwise recurses until the stack
    /// dies. vim's `do_cmdline()` counts its own nesting and stops at 200 with
    /// `E169: Command too recursive` (`src/ex_docmd.c`); vim never risks the
    /// stack because its playback goes through the typeahead buffer instead of
    /// a C call, so the depth counter is the part worth keeping.
    pub(crate) fn execute_ex(&mut self, ctx: &mut Ctx, line: &str) {
        if self.ex_depth >= MAX_EX_DEPTH {
            self.report_error(ctx, "E169: Command too recursive");
            return;
        }
        // A top-level line owns the error flag: the last command's outcome
        // must not leak into the `|` split of the NEXT typed line.
        if self.ex_depth == 0 {
            self.ex_error = false;
        }
        self.ex_depth += 1;
        self.execute_ex_inner(ctx, line);
        self.ex_depth -= 1;
    }

    fn execute_ex_inner(&mut self, ctx: &mut Ctx, line: &str) {
        let line = line.trim();
        // vim skips any run of leading `:` before parsing (ex_docmd.c
        // do_one_cmd: `while (*cmd == ':') cmd = skipwhite(cmd + 1)`); the
        // interactive prompt never produces one, but a register replayed by
        // `:@a` or a host calling `exec_ex(":d")` can. Errors still quote the
        // line as typed.
        let line = line.trim_start_matches(':').trim_start();
        if line.is_empty() {
            return;
        }
        // error messages quote the WHOLE typed line (vim: `E477: No !
        // allowed: 1,2y!`) — the dispatch works on the range-stripped rest.
        // full_line has NO trailing whitespace (trim above), and every
        // `rest.trim()` below is still a SUFFIX of it — the bar-split path
        // reverse-derives the range prefix via the LENGTH DIFFERENCE and
        // depends on both facts holding.
        let full_line = line.to_owned();
        // a leading `"` comments the whole line out (vim: `: " scratch` is a
        // silent no-op, not E492)
        if line.starts_with('"') {
            return;
        }
        // an UNTERMINATED search address (`:/pat`, `:?pat`) consumes the
        // WHOLE rest of the line as its pattern — vim's `:? ,3d` reports
        // `E486: Pattern not found: ,3d` and runs nothing (thirty-third-round
        // audit backlog 5; the old comma-split read the `?` as a broken address and
        // E16'd). A hit parks on the match line's first non-blank, exactly
        // like the closed search address; the empty pattern reuses the last
        // search (oracle: `://` with no history = E35). The terminator test is
        // ESCAPE-AWARE: `:/a\/b` has no closing `/`, so the whole `a\/b` is
        // the pattern (a plain `contains('/')` read it as a closed `a\` plus a
        // bogus `b` and E16'd).
        let unterminated_search = line
            .chars()
            .next()
            .filter(|c| matches!(c, '/' | '?'))
            .is_some_and(|term| !Self::search_address_is_terminated(&line[1..], term));
        if unterminated_search {
            let backward = line.starts_with('?');
            let mut pattern = line[1..].to_owned();
            if pattern.is_empty() {
                match self.search.pattern.clone() {
                    Some(p) => pattern = p,
                    None => {
                        ctx.host
                            .status_message("E35: No previous regular expression");
                        self.note_bell(ctx);
                        return;
                    }
                }
            }
            let matches = crate::search::all_matches(self, ctx.buf, &pattern);
            if matches.is_empty() {
                ctx.host
                    .status_message(&format!("E486: Pattern not found: {pattern}"));
                self.note_bell(ctx);
                return;
            }
            let cursor_line = ctx.buf.offset_to_line(self.cursor.offset);
            let mut lines: Vec<usize> = matches
                .iter()
                .map(|m| ctx.buf.offset_to_line(m.start))
                .collect();
            lines.dedup();
            let target = if backward {
                lines
                    .iter()
                    .rev()
                    .find(|l| **l < cursor_line)
                    .copied()
                    .unwrap_or(*lines.last().unwrap())
            } else {
                lines
                    .iter()
                    .find(|l| **l > cursor_line)
                    .copied()
                    .unwrap_or(*lines.first().unwrap())
            };
            // the search becomes the ACTIVE pattern: a later `n`/`N`
            // continues it, and the highlights publish over the matches
            self.search.pattern = Some(pattern.to_owned());
            self.search.forward = !backward;
            self.search.last_matches = matches.clone();
            self.search.matches_generation = Some(self.edit_generation);
            self.search.matches_pattern = Some(pattern.to_owned());
            // mirror into `@/` like every other search (PROC)
            self.regs().store_search(pattern);
            let first = matches
                .iter()
                .find(|m| ctx.buf.offset_to_line(m.start) == target)
                .cloned();
            self.search.last_found_match = first.clone();
            let shown = crate::search::published_highlights(&matches, first.as_ref()).into_owned();
            ctx.host.set_search_highlights(&shown, first);
            self.cursor.offset = ctx.buf.first_non_blank(target);
            self.cursor.desired_col = None;
            return;
        }
        // the range prefix is parsed off before command dispatch; `None`
        // means "no range typed" — commands then apply their own default
        let (range, addr_count, line, range_search) = match Self::parse_range(self, ctx, line) {
            Ok(parsed) => parsed,
            Err(message) => {
                ctx.host.status_message(&message);
                ctx.host.bell();
                return;
            }
        };
        // vim runs a range search address through `searchit`, so it becomes
        // the active search even when it is only a range bound: `@/` is
        // written and a later `n` continues it (`:1,/pat/d` then `n`).
        if let Some(pattern) = range_search {
            self.search.pattern = Some(pattern.clone());
            // the range ran through this pattern, so the cached match set is
            // for the OLD pattern: a later `n` must rescan (`ensure_cached_matches`
            // keys on the (generation, pattern) pair)
            self.search.matches_generation = None;
            self.search.matches_pattern = None;
            self.regs().store_search(pattern);
        }
        let line = line.trim();
        // `::` (the second colon) and `:5:` (address + second colon): vim treats
        // the second `:` as an empty command — silently a no-op; with an address
        // it parks as a bare address (oracles odc/oac: `::` p=1, `:5:` p=5 1,
        // neither raises E492).
        if line.is_empty() || line == ":" {
            // a range with no command moves the cursor to the range's LAST
            // address (`:5` = line 5, `:2,5` = line 5 — 9.1 probe: the old
            // code jumped to `first`, so `:2,5<CR>` landed on line 1); a
            // plain `:` (no range) is a no-op. Out-of-buffer addresses CLAMP
            // to the last line here — vim parks silently (`:4` on a 3-line
            // file → line 3); only COMMANDS report E16 (below, audit F9).
            if let Some((_, addr)) = range {
                let line_no = addr.min(ctx.buf.last_line());
                self.cursor.offset = ctx.buf.first_non_blank(line_no);
                self.cursor.desired_col = None;
                ctx.host.scroll_to_line(line_no);
            }
            return;
        }
        // an out-of-buffer address with a COMMAND is vim's E16 and nothing
        // runs (`:4d` on 3 lines — 9.1 probe; `:0d` stays legal)
        let buf_last = ctx.buf.last_line();
        if let Some((first, last)) = range {
            if first > buf_last || last > buf_last {
                self.report_error(ctx, "E16: Invalid range");
                return;
            }
        }
        // 'modifiable' off: every buffer-mutating Ex command is vim's E21
        // (9.1 oracle: `:d`, `:j`, `:1m2`, `:pu`, `:retab`, `:ce`, `:t 2`,
        // `:%!…`, `:s/…` all report it; `:y` does not). Checked here — at
        // the top of the command dispatch — so the refusal lands before any
        // range re-anchoring, register write or shell spawn.
        if !self.modifiable && Self::ex_command_is_edit(line, range.is_some()) {
            self.report_error(ctx, crate::state::E21_MODIFIABLE_OFF);
            return;
        }
        // :{range}!{filter} — run the range's lines through a shell command
        // (`:%!jq .`); bare `:!{cmd}` is vim's shell escape (no buffer
        // change, output to the status line). Checked BEFORE the `|` bar
        // split: within `!`, a `|` belongs to the shell command (vim passes
        // it through). The spawn mirrors the `!` prompt filter (same `sh
        // -c` convention, same undo group via run_shell_filter).
        if let Some(command) = line.strip_prefix('!') {
            if command.trim().is_empty() {
                self.report_error(ctx, "E471: Argument required");
                return;
            }
            match range {
                Some(r) => {
                    let (first, last) = Self::clamp_range(ctx.buf, r);
                    let span = crate::ops::OpSpan {
                        start: ctx.buf.line_start(first),
                        end: ctx.buf.line_range(last).end,
                        linewise: true,
                    };
                    self.run_shell_filter(ctx, &span, command.trim());
                }
                None => {
                    let output = std::process::Command::new("sh")
                        .arg("-c")
                        .arg(command)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::null())
                        .output()
                        .ok()
                        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                        .unwrap_or_default();
                    let shown: String = output
                        .lines()
                        .next()
                        .unwrap_or("(no output)")
                        .chars()
                        .take(120)
                        .collect();
                    let extra = if output.lines().count() > 1 {
                        format!(" …(+{} lines)", output.lines().count() - 1)
                    } else {
                        String::new()
                    };
                    ctx.host.status_message(&format!("{shown}{extra}"));
                }
            }
            return;
        }
        // `|` command separator (`:h :bar`; audit5 A-2 — the engine E488'd
        // the whole line and even the FIRST command never ran): run the
        // head, then the tail as its own command line. The head re-enters
        // with its range prefix intact.
        if let Some(bar) = Self::split_command_bar(line) {
            let range_text = &full_line[..full_line.len() - line.len()];
            let head = format!("{}{}", range_text, &line[..bar]);
            self.execute_ex(ctx, &head);
            // vim's do_cmdline runs a `|` tail only when the head succeeded
            // (9.1 probes: `:s/zzz/y/|1d`, `:d 3x|1d`, `:foo|1d` all leave
            // the buffer alone, while `:1d|s/x/y/` runs the tail).
            if !self.ex_error {
                self.execute_ex(ctx, line[bar + 1..].trim());
            }
            return;
        }
        // Host-registered commands run BEFORE the built-in table — an
        // explicit registration is the host claiming that spelling. The
        // range was already parsed (and E16-checked) above; a `false`
        // return fails the command the built-in way (bell + replay abort).
        {
            let hit = self.ex_registry.lookup(line).map(|(entry, taken, bang)| {
                (
                    entry.name.clone(),
                    Rc::clone(&entry.handler),
                    line[taken..].trim_start().to_string(),
                    bang,
                )
            });
            if let Some((name, handler, arg, bang)) = hit {
                let invocation = crate::ex::ExInvocation {
                    name,
                    bang,
                    arg,
                    range,
                    addr_count,
                };
                if !handler(self, ctx, &invocation) {
                    self.fail_replay(ctx);
                }
                return;
            }
        }
        match line {
            // vim's abbreviation rule accepts every unambiguous prefix of
            // `nohlsearch` — the old list stopped at `nohls` and E492'd on
            // the trained-muscle `:nohlse` (round17)
            "noh" | "nohl" | "nohls" | "nohlse" | "nohlsea" | "nohlsear" | "nohlsearc"
            | "nohlsearch" | "noh!" | "nohl!" | "nohls!" | "nohlse!" | "nohlsea!" | "nohlsear!"
            | "nohlsearc!" | "nohlsearch!" => {
                search::clear_highlights(self, ctx);
                return;
            }
            "w" | "write" | "w!" | "write!" => {
                ctx.host.save();
                return;
            }
            "q" | "quit" | "qa" | "qall" => {
                // not forced: the host may refuse (vim E37 on modified)
                ctx.host.request_close_forced(false);
                return;
            }
            "q!" | "quit!" | "qa!" | "qall!" => {
                ctx.host.request_close_forced(true);
                return;
            }
            // `:x` writes even when the buffer is unmodified here; vim only
            // writes when changes were made (`:h :x`). The host's `save` is
            // free to no-op for clean buffers — the engine has no modified
            // flag of its own, so the clean/dirty decision is the host's.
            // `:wqa[ll]`/`:xa`/`:exit` are the same save+close family (audit
            // G6 — every spelling used to E492).
            "wq" | "x" | "xit" | "exit" | "wq!" | "x!" | "xit!" | "exit!" | "wqa" | "wqall"
            | "xa" | "wqa!" | "wqall!" | "xa!" => {
                ctx.host.save();
                ctx.host.request_close_forced(true);
                return;
            }
            // :undo / :redo — the Ex spellings of `u` / `<C-r>` (audit E8/E9).
            // `:u` and `:un` are :undo abbreviations by vim's
            // any-unambiguous-prefix rule (`:un` is not `:unabbreviate`:
            // that family always starts `unab`). `:red` stays :redir's prefix.
            "undo" | "und" | "undo!" | "und!" | "u" | "u!" | "un" | "un!" => {
                if !self.history_step(ctx, true) {
                    ctx.host.bell();
                }
                return;
            }
            "redo" | "redo!" => {
                if !self.history_step(ctx, false) {
                    ctx.host.bell();
                }
                return;
            }
            // :reg[isters] — one status line per populated register;
            // `:reg x y` lists ONLY the named registers (audit E11 — the
            // old exact-match arm E492'd on any argument). Every unambiguous
            // prefix is accepted like the other spelling tables (`:regi`,
            // `:regs` — vim's abbreviation rule).
            line if REGISTER_SPELLINGS.contains(&line) => {
                ctx.host.status_message("Type Name Content");
                for (name, reg) in self.regs().items() {
                    ctx.host.status_message(&Self::register_line(name, &reg));
                }
                return;
            }
            line if REGISTER_SPELLINGS.iter().any(|cmd| {
                line.strip_prefix(cmd)
                    .is_some_and(|rest| rest.starts_with(' '))
            }) =>
            {
                ctx.host.status_message("Type Name Content");
                let names = line.split_once(' ').unwrap().1;
                for name in names.split_whitespace() {
                    for c in name.chars() {
                        if let Some(reg) = self.regs().get(c) {
                            ctx.host.status_message(&Self::register_line(c, reg));
                        }
                    }
                }
                return;
            }
            // :marks — named marks plus the specials, `mark  line  col  text`;
            // `:marks a B` lists ONLY those marks (vim's argument filter —
            // audit G9; the argument used to E492)
            "marks" => {
                let listed = self.marks.items();
                self.list_marks(ctx, &listed, None);
                return;
            }
            line if line
                .strip_prefix("marks")
                .is_some_and(|rest| rest.starts_with(' ')) =>
            {
                let arg = line["marks ".len()..].trim();
                let listed = self.marks.items();
                if arg.is_empty() {
                    self.list_marks(ctx, &listed, None);
                } else {
                    self.list_marks(ctx, &listed, Some(arg));
                }
                return;
            }
            _ => {}
        }
        // `:se[t]` and `:setl[ocal]` — in a single-buffer engine setlocal
        // has no scope to differ, so it IS `:set` (vim accepts both spellings)
        // `:setglobal` is accepted too (single-buffer global model — same
        // as :set; audit A13 — config.rs already accepted the rc spelling,
        // the runtime dispatch E492'd)
        const SET_SPELLINGS: &[&str] = &["setglobal", "setg", "set", "se", "setlocal", "setl"];
        if let Some(rest) = SET_SPELLINGS.iter().find_map(|cmd| {
            line.strip_prefix(cmd)
                .filter(|rest| rest.is_empty() || rest.starts_with(' '))
        }) {
            self.ex_set(ctx, rest.trim_start());
            return;
        }
        // `:map`-family verbs install runtime mappings (the same store the
        // rc file fills). The SPECS table pairs each spelling with the mode
        // classes it covers and whether it is the `noremap` half. `!` is an
        // `EX_BANG` flag in vim's command table and only bare `:map`,
        // `:noremap` and `:unmap` carry it (`:nmap!` is E477); on those it
        // adds Insert to the class set (vim's `get_map_mode`).
        const MAP_SPECS: &[(&str, &[crate::keymap::ModeClass], bool)] = &[
            (
                "noremap",
                &[ModeClass::Normal, ModeClass::Visual, ModeClass::Insert],
                true,
            ),
            ("nnoremap", &[ModeClass::Normal], true),
            ("vnoremap", &[ModeClass::Visual], true),
            ("inoremap", &[ModeClass::Insert], true),
            ("nmap", &[ModeClass::Normal], false),
            ("vmap", &[ModeClass::Visual], false),
            ("imap", &[ModeClass::Insert], false),
            ("map", &[ModeClass::Normal, ModeClass::Visual], false),
            ("nunmap", &[ModeClass::Normal], false),
            ("vunmap", &[ModeClass::Visual], false),
            ("iunmap", &[ModeClass::Insert], false),
            ("unmap", &[ModeClass::Normal, ModeClass::Visual], false),
        ];
        // longest spelling wins so `noremap` is not read as `map` + `oremap`
        if let Some((spec, rest)) = MAP_SPECS
            .iter()
            .find(|(cmd, _, _)| {
                line.strip_prefix(cmd)
                    .is_some_and(|r| r.is_empty() || r.starts_with(' ') || r.starts_with('!'))
            })
            .map(|spec| (*spec, &line[spec.0.len()..]))
        {
            // `!` is only legal on the bare spellings (vim's ex_cmds.h
            // EX_BANG: map, noremap, unmap) — `:nmap!`/`:vunmap!` are E477.
            if rest.starts_with('!') && !matches!(spec.0, "map" | "noremap" | "unmap") {
                self.report_error(ctx, &format!("E477: No ! allowed: {}{}", spec.0, rest));
                return;
            }
            let mut classes: Vec<ModeClass> = spec.1.to_vec();
            if rest.starts_with('!') && !classes.contains(&ModeClass::Insert) {
                classes.push(ModeClass::Insert);
            }
            self.ex_map(ctx, spec.0, &classes, spec.2, rest.trim_start());
            return;
        }
        // `:iabbrev` (+ prefixes) / `:iunabbrev`
        const ABBREV_SPECS: &[(&str, bool)] = &[
            ("iabbrev", false),
            ("iabbre", false),
            ("iabbr", false),
            ("iab", false),
            ("ia", false),
            ("iunabbrev", true),
            ("iunabbre", true),
            ("iunabbr", true),
            ("iunab", true),
            ("iuna", true),
        ];
        if let Some((spelling, rest)) = ABBREV_SPECS
            .iter()
            .find(|(cmd, _)| {
                line.strip_prefix(cmd)
                    .is_some_and(|r| r.is_empty() || r.starts_with(' ') || r.starts_with('!'))
            })
            .map(|spec| (*spec, &line[spec.0.len()..]))
        {
            self.ex_abbrev(ctx, spelling.0, spelling.1, rest.trim_start());
            return;
        }
        // vim's abbreviation rule applies to the whole buffer family:
        // `:bn[ext]`, `:bp[revious]`/`:bN`, `:bf[irst]`/`:brewind`,
        // `:bl[ast]` — every prefix of the full name works (`:bne`, `:bpr`…)
        const BNEXT_SPELLINGS: &[&str] = &["bnext", "bnex", "bne", "bn"];
        const BPREV_SPELLINGS: &[&str] = &[
            "bprevious",
            "bpreviou",
            "bprevio",
            "bprevi",
            "bprev",
            "bpre",
            "bpr",
            "bp",
            "bN",
        ];
        // `:br`/`:bre` stay out on purpose: vim has `:break` (script
        // debugging), so those prefixes are ambiguous there (E464); from
        // `:brew` on the spelling is unambiguous.
        const BFIRST_SPELLINGS: &[&str] = &[
            "bfirst", "bfirs", "bfir", "bfi", "bf", "brewind", "brewin", "brewi", "brew",
        ];
        const BLAST_SPELLINGS: &[&str] = &["blast", "blas", "bla", "bl"];
        if BNEXT_SPELLINGS.contains(&line) {
            // vim's `:bnext` with a single buffer is a QUIET no-op (9.1
            // probe), not a bell; the host decides whether it moved.
            ctx.host.cycle_buffer(true);
            return;
        }
        if BPREV_SPELLINGS.contains(&line) {
            ctx.host.cycle_buffer(false);
            return;
        }
        if BFIRST_SPELLINGS.contains(&line) {
            ctx.host.first_buffer();
            return;
        }
        if BLAST_SPELLINGS.contains(&line) {
            ctx.host.last_buffer();
            return;
        }
        // `:n[ext]` / `:N[ext]` — the "file" family (vim's ex_next/ex_previous).
        // The interaction model is the host's buffer list, so this routes
        // through cycle_buffer; vim reports E163 when nothing else exists.
        if line == "n" || line == "next" {
            if !ctx.host.cycle_buffer(true) {
                self.report_error(ctx, "E163: There is only one file to edit");
            }
            return;
        }
        if line == "N" || line == "Next" || line == "previous" || line == "prev" {
            if !ctx.host.cycle_buffer(false) {
                self.report_error(ctx, "E163: There is only one file to edit");
            }
            return;
        }
        // `:b[uffer]` — no argument re-selects the current buffer; a number
        // names a buffer. The engine owns exactly one buffer, so `1` is this
        // buffer and any other number is vim's E86 (9.1 probes: `:b`/`:b1`
        // are quiet, `:b2` → E86, `:b0` → E939). Named/targeted buffers are
        // the host's list, reached through `:bnext`-family commands above.
        if line == "b" || line == "buffer" {
            return;
        }
        // `buffer` first: `b` is its prefix, so the generic `b` strip would
        // otherwise shadow it.
        if let Some(rest) = line
            .strip_prefix("buffer")
            .or_else(|| line.strip_prefix('b'))
            .filter(|r| !r.is_empty())
        {
            let rest = rest.trim();
            // `+`/`+N`/`-` are line jumps within the current buffer.
            if rest.starts_with(['+', '-']) {
                return;
            }
            // A word that names another buffer-family command (`:bN` is
            // `:bprevious`, `:bn`/`:bp` their own spellings) was already
            // served above; only a whitespace-separated numeric argument
            // here is a buffer selector.
            // A run of digits after `:b` is a buffer number; an alphabetic
            // run (`:bN` = `:bprevious`, `:bb`) is not, and falls through.
            if !rest.starts_with(|c: char| c.is_ascii_alphabetic())
                && rest.bytes().all(|b| b.is_ascii_digit())
            {
                let Ok(n) = rest.parse::<usize>() else {
                    return;
                };
                match n {
                    0 => self.report_error(ctx, "E939: Positive count required"),
                    1 => {}
                    _ => self.report_error(ctx, &format!("E86: Buffer {n} does not exist")),
                }
                return;
            }
            // A NON-numeric `:b{word}` (e.g. `:bb`) is not a buffer
            // selector: fall through to the unknown-command E492 (9.1
            // probe: the history walk's `:bb` → "E492: Not an editor
            // command: bb").
        }
        // IdeaVim's host-action bridge: :action SomeId dispatches the host
        // application action by id (typically the RHS of a :map)
        if let Some(id) = line.strip_prefix("action").filter(|r| r.starts_with(' ')) {
            let id = id.trim();
            if id.is_empty() {
                ctx.host.bell();
            } else {
                // strict = the layer wants misses reported (host-specific
                // rc); lenient = shared-rc misses should pass silently
                ctx.host
                    .dispatch_host_action_hinted(id, !self.lenient_actions);
            }
            return;
        }
        // `:s`/`:d`/`:y`/`:j` without a range default to the current line;
        // `addr_count` is how many addresses the user typed (from the range
        // parse above) and already carries the no-range case as 0
        let raw_range = range;
        let range = range.unwrap_or_else(|| {
            let current = ctx.buf.offset_to_line(self.cursor.offset);
            (current, current)
        });
        // := — print the range's LAST address line number (ex_equal; the
        // bare form defaults to the LAST line via EX_DFLALL, not the cursor
        // line). No cursor movement.
        if line == "=" {
            let n = raw_range.map(|(_, b)| b).unwrap_or(buf_last);
            ctx.host.status_message(&format!("{}", n + 1));
            return;
        }
        // :p[rint] / :l[ist] / :nu[mber] / :# — print the range's lines
        // (plain / list / number form); the cursor parks on the last printed
        // line's first non-blank (ex_print). An optional count extends the
        // default/range END down (`:p 3` prints 3 lines — vim's EX_COUNT).
        if let Some((number, list, count)) = Self::parse_print_cmd(line) {
            match count {
                Err(trailing) => self.report_trailing(ctx, &trailing),
                Ok(0) => {
                    let last = range.1.min(buf_last);
                    let first = range.0.min(last);
                    self.print_range(ctx, first, last, number, list);
                }
                Ok(n) => {
                    if Self::explicit_zero_count(&n.to_string()).is_some() {
                        self.report_error(ctx, "E939: Positive count required");
                        return;
                    }
                    let (first, last) = Self::reanchor_range(ctx.buf, range, n);
                    self.print_range(ctx, first, last, number, list);
                }
            }
            return;
        }
        // :k{mark} / :ma[rk] {mark} — set a mark (ex_mark)
        if let Some(rest) = Self::parse_mark_cmd(line) {
            self.ex_mark(ctx, raw_range, rest, &full_line);
            return;
        }
        // :{range}m{address} / :{range}t{address} — move / copy lines
        if let Some((copy, rest)) = Self::parse_move_copy(line) {
            self.ex_copymove(ctx, range, rest, copy, &full_line);
            return;
        }
        // :{range}>[count] / :{range}<[count] — Ex shift (ex_operators)
        if let Some((right, amount, count_str, flags)) = Self::parse_shift(line) {
            self.ex_shift(
                ctx, raw_range, right, amount, &count_str, &flags, &full_line,
            );
            return;
        }
        // :@{reg} — execute a register's content as Ex command lines
        if let Some(rest) = line.strip_prefix('@') {
            self.ex_at(ctx, raw_range, rest);
            return;
        }
        // :ce[nter]/:ri[ght]/:le[ft] [width] — audit E2-E4
        if let Some(rest) = CENTER_SPELLINGS
            .iter()
            .find_map(|cmd| Self::boundary_cmd(line, cmd))
            .map(|rest| (Align::Center, rest))
            .or_else(|| {
                RIGHT_SPELLINGS
                    .iter()
                    .find_map(|cmd| Self::boundary_cmd(line, cmd))
                    .map(|rest| (Align::Right, rest))
            })
            .or_else(|| {
                LEFT_SPELLINGS
                    .iter()
                    .find_map(|cmd| Self::boundary_cmd(line, cmd))
                    .map(|rest| (Align::Left, rest))
            })
        {
            let (how, rest) = rest;
            let (first, last) = raw_range.unwrap_or_else(|| {
                let cur = ctx.buf.offset_to_line(self.cursor.offset);
                (cur, cur)
            });
            self.ex_align(ctx, (first, last), how, rest.trim());
            return;
        }
        // :pu[t] [x] [!] — paste a register as whole lines.
        // vim splits an Ex command at the END of its ASCII-letter run
        // (ex_docmd.c's command-name scan), so anything non-letter starts the
        // argument: `:put3` packs register 3, `:put'` is command `put` plus
        // junk (E488), and only `:putx` — letters — makes the name itself
        // unknown (E492). The register itself is consumed only when
        // `valid_yank_reg(arg, writing=FALSE)` accepts it, so `:put` sees the
        // READING set (writable names plus the read-only specials), wider than
        // `:yank`/`:delete`, which ask for WRITABLE names and E488 on `/`/`%`.
        if let Some(rest) = PUT_SPELLINGS.iter().find_map(|cmd| {
            line.strip_prefix(cmd)
                .filter(|r| !r.chars().next().is_some_and(|c| c.is_ascii_alphabetic()))
        }) {
            let above = rest.starts_with('!');
            let arg = rest.trim_start_matches('!').trim_start();
            // `:put` has NO count syntax — a digit names the REGISTER
            // (`:pu 3` pastes `"3`; `parse_reg_count` reads a leading digit as
            // a count, so :put keeps its own token parse).
            match arg.chars().next() {
                None => self.ex_put(ctx, raw_range, None, !above),
                Some(c) if !crate::registers::is_read_valid(c) => {
                    self.report_trailing(ctx, arg);
                }
                Some(c) if c == crate::registers::EXPRESSION => {
                    // The `=` register takes the REST of the line as its
                    // expression (ex_docmd.c: `if (ea.arg[-1] == '=' &&
                    // ea.arg[0] != NUL) set_expr_line(...)`), so `:put =1+2`
                    // evaluates instead of E488'ing on `1+2`. An empty one
                    // (`:put =`) leaves expr_line NULL and `do_put` returns
                    // silently — no paste, no message.
                    let expr = arg[c.len_utf8()..].trim_start();
                    if expr.is_empty() {
                        return;
                    }
                    match eval_const_expression(expr) {
                        None => {
                            self.report_error(ctx, &format!("E15: Invalid expression: {expr}"));
                        }
                        // The value is pasted directly: `:put =` READS the
                        // expression, it does not install it in the `=` slot
                        // for a later paste.
                        Some(value) => self.ex_put_text(ctx, raw_range, value.to_string(), !above),
                    }
                }
                Some(c) => {
                    // Anything after the register char is E488 trailing junk
                    // (`:put 3x`, `:put _x` — vim names the tail, not the token)
                    match arg[c.len_utf8()..]
                        .split_whitespace()
                        .next()
                        .filter(|t| !t.is_empty())
                    {
                        Some(junk) => self.report_trailing(ctx, junk),
                        None => self.ex_put(ctx, raw_range, Some(c), !above),
                    }
                }
            }
            return;
        }
        // :retab [n] [!] — audit E6. vim's `:retab` is EX_DFLALL: a bare
        // `:retab` rewrites the WHOLE file (`:h :retab`, oracle: cursor on
        // line 3 still retabs line 1), unlike `:s`/`:d`, which default to
        // the current line.
        if let Some(rest) = RETAB_SPELLINGS
            .iter()
            .find_map(|cmd| Self::boundary_cmd(line, cmd))
        {
            let (first, last) = raw_range.unwrap_or((0, ctx.buf.last_line()));
            self.ex_retab(ctx, (first, last), rest.trim());
            return;
        }
        // :delm[arks] {marks} — audit E12
        if let Some(rest) = DELMARKS_SPELLINGS
            .iter()
            .find_map(|cmd| Self::boundary_cmd(line, cmd))
        {
            self.ex_delete_marks(ctx, rest);
            return;
        }
        // `:&` repeats the last substitute WITHOUT the remembered flags
        // (`:h :&`; 9.1 probe: `:1,1s/a/B/g` then `:2,2&` replaces only the
        // first match on line 2). `:~` repeats it with the CURRENT search
        // pattern, also flag-less (`:h :~`; probe: `/b` re-points it, the
        // `g` is not carried). Both default to the current line like `:s`;
        // no previous substitute → E33 like the bare `:s`.
        // `:&&` repeats the last substitute WITH its remembered flags
        // (`:h :&&`; `:s/a/B/g` + `:&&` re-runs with `g` on the given
        // range — audit E7). The stored command line is replayed verbatim
        // minus its range prefix.
        if line == "&&" {
            return match self.cmdline.last_substitute.clone() {
                Some(last) => {
                    let replay = Self::substitute_dropping_range(&last);
                    self.ex_substitute(ctx, &replay, range);
                }
                None => {
                    self.report_error(ctx, "E33: No previous substitute regular expression");
                }
            };
        }
        if line == "&" || line == "~" {
            return match self.cmdline.last_substitute.clone() {
                Some(last) => {
                    let replay = if line == "&" {
                        Self::substitute_without_flags(&last)
                    } else {
                        self.substitute_with_last_pattern(&last)
                    };
                    self.ex_substitute(ctx, &replay, range);
                }
                None => {
                    self.report_error(ctx, "E33: No previous substitute regular expression");
                }
            };
        }
        if self.ex_substitute(ctx, line, range) {
            return;
        }
        // :{range}d[elete] [x] [count] — delete the range's lines; the first
        // argument may name a REGISTER (`:1,2d a` stores into `"a`, vim) or
        // be a COUNT that re-anchors at the range's LAST line (vim: `:1,2d 3`
        // deletes lines 2-4; an EXPLICIT `:1,2d 1` deletes just line 2 —
        // any given count, even 1, re-anchors)
        // `:dl`/`:dp`/`:dell`/`deletel`… — `:delete` with trailing PRINT
        // flags (`l`/`p`/`#`; test_excmd Test_ex_delete, audit5 A-7 — the
        // spellings table E492'd these and the line never got deleted).
        // The bare forms route through the normal `:d` path below.
        if let Some((rest, print_flags)) = Self::delete_print_form(line) {
            if rest.starts_with('!') {
                self.report_error(ctx, "E477: No ! allowed");
                return;
            }
            if Self::explicit_zero_count(rest.trim()).is_some() {
                self.report_error(ctx, "E939: Positive count required");
                return;
            }
            let (register, count) = match Self::parse_reg_count(rest.trim()) {
                Ok(parsed) => parsed,
                Err(token) => {
                    self.report_trailing(ctx, &token);
                    return;
                }
            };
            let (first, last) = Self::reanchor_range(ctx.buf, range, count);
            // vim's ex_operators deletes (reporting the net line change via
            // msgmore) and only then ex_may_print prints the POST-delete
            // cursor line ONCE in the flag's form (audit E-A-27: the old
            // path printed every deleted line and skipped the report).
            self.ex_delete_lines(ctx, (first, last), register);
            let number = print_flags.contains('#');
            let list = print_flags.contains('l');
            let cur_line = ctx.buf.offset_to_line(self.cursor.offset);
            let text =
                Self::render_print_line(&ctx.buf.line_content(cur_line), cur_line, number, list);
            ctx.host.status_message(&text);
            return;
        }
        if let Some(rest) = DELETE_SPELLINGS
            .iter()
            .find_map(|cmd| Self::boundary_cmd_reg_count(line, cmd))
        {
            // `:d!` is not a thing in vim — E477, nothing deleted (probe 9.1)
            if rest.starts_with('!') {
                self.report_error(ctx, "E477: No ! allowed");
                return;
            }
            // an explicit count of 0 is E939 and nothing runs (audit E-A-23)
            if Self::explicit_zero_count(rest.trim()).is_some() {
                self.report_error(ctx, "E939: Positive count required");
                return;
            }
            let (register, count) = match Self::parse_reg_count(rest.trim()) {
                Ok(parsed) => parsed,
                Err(token) => {
                    self.report_trailing(ctx, &token);
                    return;
                }
            };
            let (first, last) = Self::reanchor_range(ctx.buf, range, count);
            self.ex_delete_lines(ctx, (first, last), register);
            return;
        }
        // :{range}y[ank] [x] [count] — yank the range's lines into a register
        if let Some(rest) = YANK_SPELLINGS
            .iter()
            .find_map(|cmd| Self::boundary_cmd_reg_count(line, cmd))
        {
            // `:y!` is E477 like `:d!` (probe 9.1)
            if rest.starts_with('!') {
                self.report_error(ctx, "E477: No ! allowed");
                return;
            }
            self.ex_yank_lines(ctx, range, rest.trim());
            return;
        }
        // :{range}sor[t] [!] [i] [u] — sort the range's lines (before `s`:
        // `sort` starts with an `s` and would otherwise hit the substitute
        // parser's alphanumeric-separator guard)
        if let Some(rest) = SORT_SPELLINGS
            .iter()
            .find_map(|cmd| Self::boundary_cmd(line, cmd))
        {
            // bare `:sort` sorts the WHOLE file — vim's default here is `%`,
            // unlike `:s`/`:d` which default to the current line (audit E1;
            // the old current-line default hit ex_sort's single-line early
            // return and silently did nothing)
            let range = raw_range.unwrap_or((0, ctx.buf.last_line()));
            self.ex_sort(ctx, range, rest.trim());
            return;
        }
        // :{range}j[oin][!] [count] — join the range's lines; a ONE-ADDRESS
        // range joins with the NEXT line (vim's bare `:j`), `!` removes all
        // whitespace. A trailing COUNT joins count lines starting at the
        // range's LAST line (`:2j 3` joins lines 2-4, vim 9.1 probe — the
        // engine used to ignore it and join only two). `:ju` is NOT here:
        // vim's `:ju[mp]` is a different command (deliberately unsupported —
        // NOTES divergence #26).
        if let Some(rest) = JOIN_SPELLINGS
            .iter()
            .find_map(|cmd| Self::boundary_cmd_count(line, cmd))
        {
            // `:j` is an EX_FLAGS command: a leading l/p/# run is print
            // flags, not junk (9.1 probe: `:1j l` joins and lists the result)
            let (args, print_flags) = Self::strip_print_flags(rest);
            self.ex_join(ctx, range, args.trim(), addr_count, &print_flags);
            return;
        }
        self.report_error(ctx, &format!("E492: Not an editor command: {line}"));
    }

    /// `'modifiable'` is engine state, not an [`crate::options::Options`]
    /// field, so `:set` handles it outside the option tables. Recognizes
    /// `ma`/`modifiable` with vim's `no` / `inv` / `!` / `?` / `&` grammar.
    fn parse_modifiable_arg(arg: &str) -> Option<ModifiableArg> {
        let is_ma = |name: &str| name == "ma" || name == "modifiable";
        // `:set ma&` / `ma&vim` / `ma&vi` — reset to the DEFAULT (on)
        if let Some(base) = arg
            .strip_suffix("&vim")
            .or_else(|| arg.strip_suffix("&vi"))
            .or_else(|| arg.strip_suffix('&'))
        {
            return is_ma(base).then_some(ModifiableArg::Reset);
        }
        if let Some(name) = arg.strip_suffix('?') {
            // `:set noma?` is still a query (vim accepts the negation prefix
            // on a query and answers with the live value)
            return is_ma(name.strip_prefix("no").unwrap_or(name)).then_some(ModifiableArg::Query);
        }
        if let Some(name) = arg.strip_suffix('!') {
            return is_ma(name).then_some(ModifiableArg::Toggle);
        }
        if let Some(name) = arg.strip_prefix("inv") {
            return is_ma(name).then_some(ModifiableArg::Toggle);
        }
        if let Some(name) = arg.strip_prefix("no") {
            return is_ma(name).then_some(ModifiableArg::Set(false));
        }
        is_ma(arg).then_some(ModifiableArg::Set(true))
    }

    /// Whether `line` — one Ex command, range prefix already stripped —
    /// MUTATES the buffer. This is the set `E21` refuses when `'modifiable'`
    /// is off (9.1 oracle: `:d`, `:j`, `:1m2`, `:pu`, `:retab`, `:ce`,
    /// `:t 2`, `:%!…`, `:s/…` all report E21; `:y` does not).
    ///
    /// `has_range` separates the two `!` shapes: `:1,2!sort` pipes the range
    /// through a shell command (an edit), a bare `:!ls` is vim's shell escape
    /// and leaves the buffer alone.
    ///
    /// Only the FIRST verb is inspected: the `|` bar splits before dispatch,
    /// so every later part is re-checked on its way through `execute_ex`.
    /// `:@{reg}` is deliberately NOT here — the register's own lines run
    /// through this same check one by one.
    fn ex_command_is_edit(line: &str, has_range: bool) -> bool {
        if line.starts_with('!') {
            return has_range;
        }
        // `&` / `~` / `&&`: the repeat-substitute family
        if matches!(line, "&" | "~" | "&&") {
            return true;
        }
        // `:marks` / `:k{x}` / `:mark {x}` share their first letter with the
        // move/copy family below but only WRITE A MARK — vim lets them
        // through (oracle: `mA` under `:set nomodifiable` reports no E21).
        // Checked in the dispatcher's own order so the same spelling wins on
        // both sides.
        if line == "marks" || line.starts_with("marks ") || Self::parse_mark_cmd(line).is_some() {
            return false;
        }
        if SUBSTITUTE_SPELLINGS.iter().any(|cmd| {
            line.strip_prefix(cmd).is_some_and(|r| {
                r.is_empty() || !r.chars().next().is_some_and(char::is_alphanumeric)
            })
        }) {
            return true;
        }
        // :undo / :redo — the Ex spellings of `u` / `<C-r>` (both are buffer
        // changes, so vim refuses them too)
        if matches!(
            line.trim_end_matches('!'),
            "u" | "un" | "und" | "undo" | "redo"
        ) {
            return true;
        }
        // the spelling tables the dispatcher itself matches on
        let edit_tables: [&[&str]; 5] = [
            DELETE_SPELLINGS,
            SORT_SPELLINGS,
            JOIN_SPELLINGS,
            PUT_SPELLINGS,
            RETAB_SPELLINGS,
        ];
        if edit_tables.iter().any(|table| {
            table
                .iter()
                .any(|cmd| Self::boundary_cmd_count(line, cmd).is_some())
        }) {
            return true;
        }
        // `:dl`/`:dp`/`:dell`… — `:delete` + print flags
        if Self::delete_print_form(line).is_some() {
            return true;
        }
        if [CENTER_SPELLINGS, RIGHT_SPELLINGS, LEFT_SPELLINGS]
            .iter()
            .any(|table| {
                table
                    .iter()
                    .any(|cmd| Self::boundary_cmd(line, cmd).is_some())
            })
        {
            return true;
        }
        if Self::parse_move_copy(line).is_some() {
            return true;
        }
        // :{range}> / :{range}< — Ex shift
        Self::parse_shift(line).is_some()
    }

    /// The COUNT argument of `:d`/`:y`/`:j`/`:s` (vim `:h :d`): any explicit
    /// count — 1 included — re-anchors the range to `count` lines STARTING
    /// at the range's LAST line (`:1,2y 3` = lines 2-4). Shared by the four
    /// commands; the returned range is clamped to the buffer.
    fn reanchor_range(
        buf: &dyn crate::buffer::VimBuffer,
        (first, last): (usize, usize),
        count: usize,
    ) -> (usize, usize) {
        let buf_last = buf.last_line();
        let last = last.min(buf_last);
        let first = if count >= 1 { last } else { first.min(last) };
        (
            first,
            last.saturating_add(count.saturating_sub(1)).min(buf_last),
        )
    }

    /// A typed range forced back inside the buffer: the END clamps to the last
    /// line and the START follows it, so callers that build offsets from the
    /// pair (`line_start(first)`..`line_range(last).end`) cannot run past the
    /// text. Defensive rather than decisive — the dispatcher already E16s an
    /// out-of-buffer address on a command (9.1 probe `:4d` on 3 lines) and
    /// `parse_range` already rejects a reversed one (vim asks "Backwards range
    /// given, OK to swap?" instead of swapping, so `:5,1d` deletes nothing);
    /// this only absorbs a range that a caller widened after those checks.
    fn clamp_range(
        buf: &dyn crate::buffer::VimBuffer,
        (first, last): (usize, usize),
    ) -> (usize, usize) {
        let last = last.min(buf.last_line());
        (first.min(last), last)
    }

    /// `cmd` at the line start with a command boundary (end, space, `!`).
    fn boundary_cmd<'a>(line: &'a str, cmd: &str) -> Option<&'a str> {
        line.strip_prefix(cmd)
            .filter(|rest| rest.is_empty() || rest.starts_with(' ') || rest.starts_with('!'))
    }

    /// The `:dl`/`:dp`/`:dell`… family: a `:delete` spelling followed by
    /// one or more print-flag chars (`l`/`p`/`#`). Returns the argument
    /// rest after the command word and the flag run, or None when `line`
    /// is not this shape (`:d`/`:delete` without flags fall through to the
    /// spellings table; `:ap`/`:up` style words are not delete bases).
    fn delete_print_form(line: &str) -> Option<(&str, &str)> {
        let word_end = line
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(line.len());
        let word = &line[..word_end];
        let base = word.trim_end_matches(['l', 'p', '#']);
        if base.is_empty() || base.len() == word.len() {
            return None;
        }
        if !DELETE_SPELLINGS.contains(&base) {
            return None;
        }
        Some((&line[word_end..], &word[base.len()..]))
    }

    /// Byte index of a top-level `|` command separator in the command part
    /// (`:h :bar`), or None. The substitute family is special: a `|` is
    /// pattern/replacement text until the THIRD unescaped delimiter closes
    /// (`:s/a|b/x/` searches `a|b`; `:s/a/b/|j` splits). Everything else in
    /// the implemented subset takes EX_TRLBAR semantics — the first
    /// unescaped `|` separates (`\|` escapes). `:normal`/`:g` (not
    /// implemented) see the bar literally in vim and are left alone.
    fn split_command_bar(rest: &str) -> Option<usize> {
        let word_end = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '!')
            .unwrap_or(rest.len());
        let word = &rest[..word_end];
        if word.is_empty() {
            return None;
        }
        // `:g`/`:v` consume the whole rest as their {cmd}, bar included.
        // `:normal`/`:exe` do not: vim splits them (`:normal! dd|1d` runs
        // both, 9.1 probe), so they fall through to the generic `|` scan.
        if matches!(word, "g" | "global" | "v" | "vglobal") {
            return None;
        }
        let substitute = word == "s" || (word.starts_with('s') && "substitute".starts_with(word));
        let after = &rest[word_end..];
        if substitute {
            let mut chars = after.char_indices();
            // the delimiter is the FIRST char after `s` — including `!`:
            // `:s` takes no forceit flag, and vim reads `:s!x!y!` as
            // substitute x→y with `!` delimiting (oracle: on "xaxax" →
            // "yaxax"). The old reader treated `!` as a bang flag and took
            // the NEXT char as the delimiter, disagreeing with
            // ex_substitute and breaking bar-splitting on `:s!x!y!|j`.
            let delim = chars.next().map(|(_, c)| c);
            if let Some(d) = delim {
                // whitespace/letters can't delimit `:s` (E146 path) — a bar
                // here belongs to whatever error the dispatcher reports
                if d.is_alphanumeric() || d.is_whitespace() || d == '\\' {
                    return None;
                }
                let mut count = 0usize;
                let mut i = 0usize;
                while i < after.len() {
                    let c = after[i..].chars().next().unwrap();
                    if c == '\\' {
                        i += 1 + after[i + 1..].chars().next().map_or(0, char::len_utf8);
                        continue;
                    }
                    if c == d {
                        count += 1;
                        if count == 3 {
                            // skip the flag run, then a `|` separates
                            let tail = &after[i + c.len_utf8()..];
                            let flags_end = tail
                                .find(|c: char| {
                                    !(c.is_alphanumeric()
                                        || c.is_whitespace()
                                        || c == '#'
                                        || c == '&')
                                })
                                .unwrap_or(tail.len());
                            let rest2 = &tail[flags_end..];
                            return rest2
                                .starts_with('|')
                                .then_some(word_end + i + c.len_utf8() + flags_end);
                        }
                    }
                    i += c.len_utf8();
                }
            }
            return None;
        }
        let mut i = 0usize;
        while i < after.len() {
            if after[i..].starts_with('\\') {
                i += 1 + after[i + 1..].chars().next().map_or(0, char::len_utf8);
                continue;
            }
            if after[i..].starts_with('|') {
                return Some(word_end + i);
            }
            i += after[i..].chars().next().map_or(1, char::len_utf8);
        }
        None
    }

    /// Split one address into its BASE (`.`, `$`, `%`, digits, `'x`, or a
    /// `/pat/` search) and the offset stream after it. A sign always starts
    /// the offsets; whitespace does too when a digit or sign follows
    /// (`:5 2d` = line 7 — vim 9.1 probe, audit G7). A `/pat/` base is
    /// scanned through its unescaped terminator so a space INSIDE the
    /// pattern never splits it.
    fn split_address_offsets(part: &str) -> (&str, &str) {
        let mut chars = part.char_indices();
        match chars.next() {
            Some((_, '\'')) => {
                // ' + ONE FULL char (`:'中d` must not split mid-char — the
                // round12 panic shape)
                let name_len = part[1..].chars().next().map_or(0, char::len_utf8);
                return part.split_at((1 + name_len).min(part.len()));
            }
            Some((_, c)) if c == '/' || c == '?' => {
                // the closed `/pat/` prefix (or the whole rest when the
                // pattern is unterminated, like vim's open address form)
                let consumed = Self::scan_unescaped(&part[1..], c)
                    .map(|n| 1 + n)
                    .unwrap_or(part.len());
                return part.split_at(consumed);
            }
            _ => {}
        }
        let mut end = part.len();
        for (i, c) in part.char_indices() {
            if c == '+' || c == '-' {
                end = i;
                break;
            }
            if c.is_whitespace() {
                // whitespace ends the base only when an offset actually
                // follows (`:5 2`, `:5 +1`); a bare trailing space stays
                // part of the base (`:5 ` parks on line 5)
                match part[i..].trim_start().chars().next() {
                    Some('+') | Some('-') => end = i,
                    Some(d) if d.is_ascii_digit() => end = i,
                    _ => {}
                }
                break;
            }
        }
        part.split_at(end)
    }
    /// Same, but a DIGIT also ends the command name — vim's ex parser turns
    /// `:d2`/`:j2` into name + count (`:h :d` accepts the packed form; the
    /// engine used to E492 on anything but space/`!`). Only for commands that
    /// actually take a count; `:sort2` stays an unknown-command error.
    /// [`Self::boundary_cmd_count`], plus a packed REGISTER character: vim's
    /// REGSTR parse consumes a valid yank-register directly after the command
    /// word (`:d#` deletes into `"#`, `:y"` into `""` — 9.1 probes), so the
    /// boundary must not E492 those forms. Read-only specials (`%` `.` `:`
    /// `/`) pack too — they fall through to parse_reg_count's E488, the same
    /// error vim reports. Only NON-alpha chars pack: a letter extends the
    /// command word (`:da` is E492 in vim; `:dl`/`:dp` are the delete
    /// print-flag special case, handled earlier by `delete_print_form`).
    fn boundary_cmd_reg_count<'a>(line: &'a str, cmd: &str) -> Option<&'a str> {
        line.strip_prefix(cmd).filter(|rest| {
            rest.is_empty()
                || rest.starts_with(' ')
                || rest.starts_with('!')
                || rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit() || "#\"-_+*/.%:'".contains(c))
        })
    }

    /// `cmd` at the line start with a command boundary (end, space, `!`, or
    /// a packed COUNT — the `:d3` form; the digit is parsed as the count by
    /// the caller's argument parser, not by this check).
    fn boundary_cmd_count<'a>(line: &'a str, cmd: &str) -> Option<&'a str> {
        line.strip_prefix(cmd).filter(|rest| {
            rest.is_empty()
                || rest.starts_with(' ')
                || rest.starts_with('!')
                || rest.chars().next().is_some_and(|c| c.is_ascii_digit())
        })
    }

    /// vim's `:sort n` key: the first decimal number in the line (a leading
    /// `-` counts as the sign); a line without a number compares as 0. Saturating
    /// arithmetic keeps a pathological 40-digit line from wrapping.
    fn numeric_sort_key(text: &str) -> (i64, i64) {
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let (neg, digits_start) = match bytes[i] {
                b'-' => (true, i + 1),
                b'0'..=b'9' => (false, i),
                _ => {
                    i += 1;
                    continue;
                }
            };
            let mut j = digits_start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > digits_start {
                let mut v: i64 = 0;
                for &d in &bytes[digits_start..j] {
                    v = v.saturating_mul(10).saturating_add((d - b'0') as i64);
                }
                // The first key "has digits or not" sorts all digitless lines
                // ahead of the digit lines — vim's :sort n does not mix
                // digitless lines in as 0 (test_sort "Non-numeric lines are
                // ordered before numerical lines", audit5 A-8:
                // `abc/5/-3/7/x` → `abc x -3 5 7`)
                return (1, if neg { -v } else { v });
            }
            i += 1;
        }
        (0, 0)
    }

    /// One `:registers` listing line: `"x  c|l|b  text` with embedded
    /// newlines shown as `^J` (vim's rendering) and the tail elided.
    fn register_line(name: char, reg: &crate::registers::Register) -> String {
        // vim 9.1's `:reg` layout (9.1 oracle, thirty-third-round audit backlog 6):
        // `  l  ""   second line^J` — two spaces, the type char, two spaces,
        // quote+name, THREE spaces, content with the linewise tail shown as
        // ^J. The old layout put the name first.
        const MAX_TEXT: usize = 50;
        let flat = reg.text.replace('\n', "^J");
        let mut shown: String = flat.chars().take(MAX_TEXT).collect();
        if flat.chars().count() > MAX_TEXT {
            shown.push('…');
        }
        let kind = match reg.kind {
            crate::registers::RegisterKind::Charwise => "c",
            crate::registers::RegisterKind::Linewise => "l",
            crate::registers::RegisterKind::Blockwise => "b",
        };
        format!("  {kind}  \"{name}   {shown}")
    }

    /// One `:marks` listing line: `mark  line  col  text`.
    fn mark_line(buf: &dyn crate::buffer::VimBuffer, name: char, offset: usize) -> String {
        // Defensive flooring: upstream has raw byte subtractions like
        // `hi.saturating_sub(1)` that can land inside a multibyte character
        // (fuzz round35 evidence: `vl<Esc>:marks` on a CJK buffer panicked)
        let offset = crate::buffer::floor_to_char_boundary(buf, offset);
        let line = buf.offset_to_line(offset);
        // vim's col column is a **0-based BYTE column** (9.1 oracle: on
        // `ab\tcd` the mark d of `fcmd` shows col 3 — display column 8;
        // `vll<Esc>`'s `>` shows 6), not display column + 1
        let col = offset - buf.line_start(line);
        let text: String = buf
            .line_content(line)
            .chars()
            .take(40)
            .map(|c| match c {
                // line content listed verbatim (the old implementation trimmed
                // the indent), TAB/^M converted to caret notation (same family
                // as :reg's ^J)
                '\t' => "^I".to_owned(),
                '\r' => "^M".to_owned(),
                c => c.to_string(),
            })
            .collect();
        format!(" {name} {:>6} {:>4} {text}", line + 1, col)
    }

    /// Cursor-tracking snapshot for whole-paragraph rewrite Ex commands
    /// (`:retab`, `:ce`/`:ri`/`:le`).
    ///
    /// vim leaves the cursor ON the ORIGINAL character after such commands
    /// (the marks adjust-in-sync semantics); the engine's `edit_replace` does
    /// not move the cursor, so once the byte layout changes across the rewrite
    /// the original offset points at a different char — or even lands inside a
    /// multibyte character (fuzz round35: after IME input of Chinese text,
    /// `:retab` dropped the cursor into the middle of the `文` char). The snapshot
    /// stores "line number + display column relative to the line's content
    /// start (first non-blank)" — retab preserves non-blank chars' display
    /// columns and align shifts the whole content run, so both can be
    /// restored exactly from this pair.
    fn snap_cursor_for_range_rewrite(
        &self,
        ctx: &Ctx,
        first: usize,
        last: usize,
    ) -> Option<(usize, usize)> {
        let line = ctx.buf.offset_to_line(self.cursor.offset);
        if !(first..=last).contains(&line) {
            return None;
        }
        let off = crate::buffer::floor_to_char_boundary(ctx.buf, self.cursor.offset);
        let ts = self.options.tabstop.max(1);
        let col = crate::buffer::display_column_with(ctx.buf, off, ts);
        let content_col =
            crate::buffer::display_column_with(ctx.buf, ctx.buf.first_non_blank(line), ts);
        Some((line, col.saturating_sub(content_col)))
    }

    /// Restore the cursor from the snapshot; when the cursor is outside the
    /// range, shift by the whole block's byte delta (content after the range
    /// moved by delta bytes, and a raw offset would point at the wrong char
    /// too). The tail floor+clamp backstops the addressability invariant.
    fn restore_cursor_after_range_rewrite(
        &mut self,
        ctx: &mut Ctx,
        first: usize,
        snap: Option<(usize, usize)>,
        old_span: usize,
        new_span: usize,
    ) {
        let delta = new_span as isize - old_span as isize;
        if let Some((line, col_in_content)) = snap {
            let ts = self.options.tabstop.max(1);
            let content_off = ctx.buf.first_non_blank(line);
            let content_col = crate::buffer::display_column_with(ctx.buf, content_off, ts);
            let target = crate::buffer::offset_for_display_column_with(
                ctx.buf,
                line,
                content_col + col_in_content,
                ts,
            );
            self.cursor.offset = crate::buffer::clamp_cursor(ctx.buf, target);
        } else if delta != 0 && self.cursor.offset > ctx.buf.line_start(first) {
            self.cursor.offset = (self.cursor.offset as isize + delta).max(0) as usize;
        }
        self.cursor.offset = crate::buffer::floor_to_char_boundary(ctx.buf, self.cursor.offset);
        self.cursor.desired_col = None;
    }

    /// The `:marks` listing: named rows plus the engine-tracked specials,
    /// optionally filtered to argument names (`:marks a` — audit G9). Kept
    /// out of `execute_ex` so the argument form and the bare form share one
    /// row set.
    fn list_marks(&mut self, ctx: &mut Ctx, listed: &[(char, usize)], filter: Option<&str>) {
        // The filter is vim's raw argument, treated as a SET of mark-name
        // characters (`:marks az` asks for `a` and `z`; `vim_strchr(arg, c)`).
        let names: Option<Vec<char>> =
            filter.map(|s| s.split_whitespace().flat_map(|t| t.chars()).collect());
        let wants = |name: char| names.as_ref().is_none_or(|f| f.contains(&name));
        // Collect rows FIRST: vim's show_one_mark prints the title row
        // LAZILY, only once a mark has matched (mark.c). A filter that
        // matches NOTHING is E283 with NO title row (9.1 oracle:
        // `:marks z` → `E283: No marks matching "z"`, no header), and
        // `:marks az` lists just `a` with no error.
        let mut rows: Vec<(char, usize)> = Vec::new();
        for (name, offset) in listed {
            if wants(*name) {
                rows.push((*name, *offset));
            }
        }
        // items() already carries engine-tracked rows for `.`/`^` (a user
        // `m.`/exit_insert's set('^') land in the offsets map) — only append
        // the engine-tracked row when it is not listed yet, or the listing
        // shows two rows for one mark
        if let Some(offset) = self.marks.last_change {
            if !listed.iter().any(|(n, _)| *n == '.') && wants('.') {
                rows.push(('.', offset));
            }
        }
        if let Some(offset) = self.marks.last_insert_exit {
            if !listed.iter().any(|(n, _)| *n == '^') && wants('^') {
                rows.push(('^', offset));
            }
        }
        if let Some((lo, hi, _)) = self.marks.last_visual {
            // vim lists both ends of the last visual selection
            if wants('<') {
                rows.push(('<', lo));
            }
            if wants('>') {
                rows.push(('>', hi.saturating_sub(1)));
            }
        }
        if let Some(offset) = self.marks.last_jump {
            if wants('\'') {
                rows.push(('\'', offset));
            }
        }
        if let Some(f) = filter {
            if rows.is_empty() {
                ctx.host
                    .status_message(&format!("E283: No marks matching \"{f}\""));
                return;
            }
        }
        // the title row (audit E-A-26)
        ctx.host.status_message("mark line  col file/text");
        for (name, offset) in rows {
            ctx.host
                .status_message(&Self::mark_line(ctx.buf, name, offset));
        }
    }

    /// Parse an Ex range prefix: `%`, `.`, `$`, `'`, numbers, each with an
    /// optional `+n`/`-n` offset, joined by `,` or `;`. Returns the resolved
    /// inclusive line range (`None` when no prefix was typed — the command
    /// then decides its own default) and the remainder of the line (the
    /// command), or the vim error text (`E16` syntax, `E20` unset mark —
    /// vim 9.1 probes via `-V1` log: both `:'<,'>d` with no prior visual and
    /// `:2m'q` report the bare `E20: Mark not set`, WITHOUT the mark name).
    /// Note: vim's `;` sets the cursor to each intermediate address; here
    /// `,` and `;` are treated alike (documented divergence).
    fn parse_range<'a>(
        vim: &VimState,
        ctx: &Ctx,
        line: &'a str,
    ) -> Result<ParsedRange<'a>, String> {
        /// A resolved range address: the line plus, when the address part
        /// ended in a search (`/pat/`, `\?`), the pattern it searched for.
        struct Addr {
            line: usize,
            pattern: Option<String>,
        }
        fn base_line(
            spec: &str,
            anchor: Option<usize>,
            vim: &VimState,
            ctx: &Ctx,
        ) -> Result<Addr, String> {
            // One address part folds LEFT TO RIGHT over concatenated
            // segments: vim's get_address loops `while (*cmd=='/'||*cmd=='?')`
            // after a number (ex_docmd.c), so `2/foo/` is TWO addresses in
            // sequence and the search STARTS FROM the previous address
            // ("When search follows another address, start from there";
            // audit5 A-1 — the engine parsed the whole part as one base and
            // E16'd, or searched from the cursor line).
            let cursor_line = ctx.buf.offset_to_line(vim.cursor.offset);
            let buf_last = ctx.buf.last_line();
            let unset_mark = |_name: &str| "E20: Mark not set".to_owned();
            let mark_line = |name: char| -> Result<usize, String> {
                let valid = |name: char| {
                    name.is_ascii_alphanumeric()
                        || matches!(
                            name,
                            '"' | '<'
                                | '>'
                                | '['
                                | ']'
                                | '('
                                | ')'
                                | '{'
                                | '}'
                                | '.'
                                | '^'
                                | '\''
                                | '`'
                        )
                };
                if !valid(name) {
                    return Err("E78: Unknown mark".to_owned());
                }
                vim.marks
                    .resolve(name, ctx.buf)
                    .map(|off| {
                        // `'>` stores the EXCLUSIVE end: the exact `'>` arm
                        // resolves line(off-1); a mangled token reaching the
                        // generic arm must land on the same line
                        let off = if name == '>' {
                            off.saturating_sub(1)
                        } else {
                            off
                        };
                        let off = crate::buffer::floor_to_char_boundary(ctx.buf, off);
                        ctx.buf.offset_to_line(off)
                    })
                    .ok_or_else(|| unset_mark(&format!("'{name}")))
            };
            // One search segment: the first match line strictly AFTER the
            // anchor (BEFORE for `?`), wrapping like vim's searchit; the
            // anchor is the previous segment's line, or the cursor line.
            let search_line =
                |pattern: &str, backward: bool, from: usize| -> Result<usize, String> {
                    let matches = crate::search::all_matches(vim, ctx.buf, pattern);
                    if matches.is_empty() {
                        return Err(format!("E486: Pattern not found: {pattern}"));
                    }
                    let mut lines: Vec<usize> = matches
                        .iter()
                        .map(|m| ctx.buf.offset_to_line(m.start))
                        .collect();
                    lines.dedup();
                    Ok(if backward {
                        lines
                            .iter()
                            .rev()
                            .find(|l| **l < from)
                            .copied()
                            .unwrap_or(*lines.last().unwrap())
                    } else {
                        lines
                            .iter()
                            .find(|l| **l > from)
                            .copied()
                            .unwrap_or(*lines.first().unwrap())
                    })
                };
            let mut rest = spec;
            let mut current: Option<usize> = None;
            let mut pattern: Option<String> = None;
            loop {
                rest = rest.trim_start();
                let Some(c) = rest.chars().next() else { break };
                if c.is_ascii_digit() {
                    let end = rest
                        .find(|c: char| !c.is_ascii_digit())
                        .unwrap_or(rest.len());
                    // an out-of-buffer number stays legal at parse time; the
                    // caller validates against the buffer for COMMANDS
                    let n: usize = rest[..end].parse().unwrap_or(usize::MAX);
                    current = Some(n.saturating_sub(1));
                    rest = &rest[end..];
                    continue;
                }
                if c == '\'' {
                    // `'` + one full char; a BARE `'` is vim's silent no-op
                    // address (no E16, cursor unmoved — audit5 A-19)
                    let name = rest[1..].chars().next();
                    match name {
                        None => {
                            current = Some(cursor_line);
                            rest = &rest[1..];
                            continue;
                        }
                        Some(name) => {
                            let name_len = name.len_utf8();
                            if name == '<' || name == '>' {
                                // the visual ends keep their dedicated
                                // resolution (active_visual first, stored
                                // mark second)
                                current = Some(match name {
                                    '<' => vim
                                        .marks
                                        .active_visual()
                                        .map(|(a, _)| ctx.buf.offset_to_line(a))
                                        .or_else(|| mark_line('<').ok())
                                        .ok_or_else(|| unset_mark("'<"))?,
                                    _ => vim
                                        .marks
                                        .active_visual()
                                        .map(|(_, b)| {
                                            ctx.buf.offset_to_line(
                                                crate::buffer::floor_to_char_boundary(
                                                    ctx.buf,
                                                    b.saturating_sub(1),
                                                ),
                                            )
                                        })
                                        .or_else(|| mark_line('>').ok())
                                        .ok_or_else(|| unset_mark("'>"))?,
                                });
                            } else {
                                current = Some(mark_line(name)?);
                            }
                            rest = &rest[1 + name_len..];
                            continue;
                        }
                    }
                }
                let reuse = c == '\\'
                    && matches!(rest[1..].chars().next(), Some('/') | Some('?') | Some('&'));
                if c == '/' || c == '?' || reuse {
                    let (backward, closed, consumed) = if reuse {
                        let backward = rest[1..].starts_with('?');
                        (backward, true, 2)
                    } else {
                        let backward = c == '?';
                        // `:$/foo\/`'s trailing `\/` is an ESCAPED slash in
                        // the pattern, so Some = a real closing delimiter and
                        // None = the pattern runs to end of line.
                        let closed_at = VimState::scan_unescaped(&rest[1..], c);
                        let closed = closed_at.is_some();
                        let consumed = closed_at.map(|n| 1 + n).unwrap_or(rest.len());
                        (backward, closed, consumed)
                    };
                    let mut inner = if reuse {
                        String::new()
                    } else {
                        rest[1..consumed].to_owned()
                    };
                    if reuse {
                        // `\/`/`\?` reuse the last search pattern (backward
                        // for `\?`); `\&` reuses the last SUBSTITUTE pattern
                        // in vim — the engine's single slot holds the most
                        // recent pattern either way (documented
                        // simplification)
                        match vim.search.pattern.clone() {
                            Some(p) => inner = p,
                            None => return Err("E35: No previous regular expression".to_owned()),
                        }
                    } else if closed && inner.ends_with(c) {
                        // the closing delimiter itself rides at the end of
                        // the scan — strip exactly one
                        inner.truncate(inner.len() - c.len_utf8());
                    }
                    if inner.is_empty() {
                        match vim.search.pattern.clone() {
                            Some(p) => inner = p,
                            None => return Err("E35: No previous regular expression".to_owned()),
                        }
                    }
                    let from = current.or(anchor).unwrap_or(cursor_line);
                    current = Some(search_line(&inner, backward, from)?);
                    pattern = Some(inner.clone());
                    rest = &rest[consumed..];
                    continue;
                }
                if c == '.' {
                    current = Some(cursor_line);
                    rest = &rest[1..];
                    continue;
                }
                if c == '$' {
                    current = Some(buf_last);
                    rest = &rest[1..];
                    continue;
                }
                return Err("E16: Invalid range".to_owned());
            }
            Ok(Addr {
                line: current.or(anchor).unwrap_or(cursor_line),
                pattern,
            })
        }
        fn with_offset(base: usize, spec: &str) -> Result<usize, String> {
            // Offset tokens accumulate after the base. A sign DIRECTLY
            // followed by its count is one token; whitespace ends the token
            // (the bare sign is ±1) and a NUMBER reached through whitespace
            // becomes its own implied-`+` token — vim 9.1 probes: `:5+1`=6,
            // `:5+ 1`=7, `:5 + 2`=8, `:5 2`=7, `:5- 1`=5 (audit G7; the old
            // reader stopped at the space and silently applied a bare +1).
            // Chained signs keep accumulating (`:5+2+1d` = line 8). An
            // offset that overflows usize is NOT a zero offset — vim 9.1
            // reports E1247 for both directions and runs nothing.
            let mut value = base;
            let mut rest = spec;
            loop {
                let ws_len = rest.len() - rest.trim_start().len();
                let after_ws = &rest[ws_len..];
                let (sign, skip) = match after_ws.chars().next() {
                    Some('+') => (true, 1),
                    Some('-') => (false, 1),
                    Some(c) if c.is_ascii_digit() && ws_len > 0 => (true, 0),
                    _ => break,
                };
                let digits = &after_ws[skip..];
                let end = digits
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(digits.len());
                let n: usize = if end == 0 {
                    1
                } else {
                    match digits[..end].parse() {
                        Ok(n) => n,
                        Err(_) => return Err("E1247: Line number out of range".to_owned()),
                    }
                };
                value = if sign {
                    value.saturating_add(n)
                } else {
                    value.saturating_sub(n)
                };
                rest = &digits[end..];
            }
            Ok(value)
        }
        // split off the range part: a command starts at the first letter
        // that is not part of a `'<` / `'>` mark spec. Scan the allowed
        // range alphabet manually, char-by-char so a multi-byte char after
        // `'` (e.g. `:'中d`) can never push `range_end` into the middle of
        // it — that made `line.split_at` panic (round12, user-triggerable).
        let mut range_end = 0usize;
        let mut i = 0usize;
        while i < line.len() {
            let c = line[i..].chars().next().unwrap();
            if c == '\'' {
                // mark spec: ' + one full char
                i += 1 + line[i + 1..].chars().next().map_or(0, char::len_utf8);
                range_end = i.min(line.len());
                continue;
            }
            // `>` is NOT a range character: `'>` arrives through the mark
            // branch above, and letting a bare `>` into the range made
            // `:5>` (the shift command, E492 here) parse as a bogus range
            // and report a misleading E16
            if Self::is_range_char(c) {
                i += 1;
                range_end = i;
                continue;
            }
            // a SEARCH address (`:/pat1/,/pat2/d`): consume through the
            // unescaped terminator (or end of line — vim allows the open
            // form `:/pat d`) — audit F2
            if c == '/' || c == '?' {
                let consumed = Self::scan_unescaped(&line[i + 1..], c)
                    .map(|n| 1 + n)
                    .unwrap_or(line.len() - i);
                i += consumed;
                range_end = i;
                continue;
            }
            // `\` + one char is the REUSE-address family (`\/`, `\?`, `\&` =
            // next match of the last search/substitute pattern, `:h :range`;
            // audit5 A-4 — the engine E492'd the whole command)
            if c == '\\' {
                i += 1;
                if let Some(n) = line[i..].chars().next() {
                    i += n.len_utf8();
                }
                range_end = i.min(line.len());
                continue;
            }
            break;
        }
        let (range_part, rest) = line.split_at(range_end);
        if range_part.is_empty() {
            // no prefix: the command applies its own default
            return Ok((None, 0, line, None));
        }
        if range_part.trim_end() == "%" {
            let last = ctx.buf.last_line();
            return Ok((Some((0, last)), 1, rest.trim_start(), None));
        }
        let last = ctx.buf.last_line();
        let _cursor_line = ctx.buf.offset_to_line(vim.cursor.offset);
        // vim keeps only the LAST TWO addresses of a multi-address range
        // (9.1 probe: `:1,2,3d` on ['a','b','c','d'] deletes lines 2-3).
        let mut addresses: Vec<usize> = Vec::new();
        // the pattern of the LAST search address in the range, reported so
        // the caller can arm `@/` and `n` like vim's range `searchit`
        let mut last_search_pattern: Option<String> = None;
        // `,` and `;` both separate addresses, but only `;` moves the cursor
        // to the first address before the second is evaluated — a search
        // after a COMMA starts from where the cursor was (`:1,/foo/d` on
        // line 3 finds the foo BELOW line 3; 9.1 oracle), while after a
        // SEMICOLON it starts from the previous address (`:1;/foo/d` finds
        // the foo below line 1).
        let mut part_start = 0usize;
        let mut after_semicolon = false;
        loop {
            let (part_end, separator) = match range_part[part_start..].find([',', ';']) {
                Some(i) => (part_start + i, Some(range_part.as_bytes()[part_start + i])),
                None => (range_part.len(), None),
            };
            let part = range_part[part_start..part_end].trim();
            // An EMPTY address defaults to the cursor line, on either side
            // of the comma (`:,3d` = `.,3d`, `:2,d` = `2,.d` — 9.1 probes).
            // A LEADING `+n`/`-n` with no address bases at the CURSOR line
            // (vim's get_address: `:5,+1d` is lines 5..cursor+1 — the old
            // comment claimed previous-address, which would have invited a
            // "fix" of the correct code). Whitespace before the offset
            // (`:5 +2d`) is skipped like vim does.
            let (base_str, off_str) = Self::split_address_offsets(part);
            let base_str = base_str.trim_end();
            // mid-range/leading `%` = `1,$`: both endpoints survive as TWO
            // addresses and absorb any offset stream (`:%+1d` still deletes
            // the whole file — vim 9.1 oracle, audit A2)
            if base_str == "%" {
                addresses.push(0);
                addresses.push(last);
                match separator {
                    Some(b';') => after_semicolon = true,
                    Some(_) => after_semicolon = false,
                    None => break,
                }
                part_start = part_end + 1;
                continue;
            }
            // vim's get_address keeps its running line in a LOCAL: only
            // segments inside ONE address (`:2/pat/`) chain from the previous
            // segment. Across a separator only `;` (which moves the cursor)
            // anchors the next address.
            let anchor = if after_semicolon {
                addresses.last().copied()
            } else {
                None
            };
            let addr = base_line(base_str, anchor, vim, ctx)?;
            if addr.pattern.is_some() {
                last_search_pattern = addr.pattern.clone();
            }
            let value = with_offset(addr.line, off_str)?;
            // An out-of-buffer address is legal at parse time: the BARE
            // address parks on the last line silently (vim 9.1 probes: bare
            // `:4`/`:99999999` on a 3-line file → line 3, no message — the
            // old blanket E16 fired even here, audit F9); COMMANDS validate
            // below.
            addresses.push(value);
            match separator {
                Some(b';') => after_semicolon = true,
                Some(_) => after_semicolon = false,
                None => break,
            }
            part_start = part_end + 1;
        }
        match addresses.as_slice() {
            [] => Err("E16: Invalid range".to_owned()),
            [only] => Ok((
                Some((*only, *only)),
                1usize,
                rest.trim_start(),
                last_search_pattern,
            )),
            _ => {
                let (a, b) = (
                    addresses[addresses.len() - 2],
                    addresses[addresses.len() - 1],
                );
                // A REVERSED range (`:5,1d`) is a typo — vim asks
                // "Backwards range given, OK to swap?" interactively and
                // refuses in script mode with `E493: Backwards range given:
                // 5,1d` (9.1 probe; the message quotes the whole command as
                // typed). The engine used to swap silently, so one
                // transposed digit wiped the whole buffer. Error + no-op.
                if a > b {
                    return Err(format!("E493: Backwards range given: {line}"));
                }
                Ok((
                    Some((a, b)),
                    addresses.len(),
                    rest.trim_start(),
                    last_search_pattern,
                ))
            }
        }
    }

    /// `:{range}j[oin][!] [count]` — join the range's lines into one (single
    /// undo step). Without `!` the J separator logic applies (one space at
    /// the seam); with `!` the lines are concatenated verbatim (vim's `:j!` ≈
    /// `gJ`). A ONE-ADDRESS range joins with the NEXT line, so the bare `:j`
    /// works — but a range with TWO EQUAL addresses (`:2,2j`) does nothing
    /// (vim 9.1, `:h :j`: "If a [range] has equal start and end values, this
    /// command does nothing"). A COUNT re-anchors the range to count lines
    /// starting at its LAST line (`:2j 3` joins lines 2-4).
    fn ex_join(
        &mut self,
        ctx: &mut Ctx,
        (first, last): (usize, usize),
        args: &str,
        addr_count: usize,
        print_flags: &str,
    ) {
        let bang = args.starts_with('!');
        let count_token = args.trim_start_matches('!').trim();
        // an explicit count of 0 is E939 and nothing runs (audit E-A-24)
        if Self::explicit_zero_count(count_token).is_some() {
            self.report_error(ctx, "E939: Positive count required");
            return;
        }
        // a digit run saturates like :d/:y's count (vim accepts
        // `:j 77777777777777777777` and clamps — Test_address_line_overflow;
        // the plain parse used to turn overflow into E488 garbage)
        let count = if count_token.is_empty() {
            0
        } else if count_token.bytes().all(|b| b.is_ascii_digit()) {
            count_token.parse::<usize>().unwrap_or(usize::MAX)
        } else {
            // vim rejects a junk count like any other trailing garbage
            self.report_trailing(ctx, count_token);
            return;
        };
        // an explicit count of 1 means "join ONE line" = nothing to do
        // (audit A7 — the old path fell through and joined one seam)
        if count == 1 {
            return;
        }
        let (first, last) = Self::reanchor_range(ctx.buf, (first, last), count);
        if addr_count >= 2 && first == last {
            // `:2,2j` — vim: nothing happens, not even a seam
            return;
        }
        let lines = last - first + 1;
        // a single-address range still joins one seam (`:5j` = join 5 and 6)
        let joins = if lines < 2 { 1 } else { lines - 1 };
        // join_lines walks from the CURSOR's line — anchor it at the range's
        // first line before the call (the landing below overwrites it)
        self.cursor.offset = ctx.buf.line_start(first);
        let gen = self.edit_generation;
        self.begin_edit();
        crate::ops::join_lines(self, ctx, joins + 1, bang);
        self.end_edit(ctx);
        // a range ending at the buffer's last line has no seam to join —
        // a no-op must not feed the changelist / `.` mark (same no-op
        // discipline as the normal-mode operators). The cursor still
        // lands on the range's address line at its FIRST NON-BLANK, the
        // same parking as the empty-command `:5` (9.1 probe: `:1j` at
        // EOF on "    abc" then `x` deletes the 'a') — the raw line
        // start dropped the indentation landing.
        if self.edit_generation != gen {
            self.cursor.offset = ctx.buf.first_non_blank(first);
            self.cursor.desired_col = None;
            self.bump(ctx);
            ctx.host.changed();
        } else {
            self.cursor.offset = ctx.buf.first_non_blank(first);
            self.cursor.desired_col = None;
            ctx.host.scroll_to_line(first);
        }
        // `:j` is an EX_FLAGS command: the l/p/# run lists/prints/numbers the
        // JOINED line once (vim's ex_join → ex_may_print)
        if !print_flags.is_empty() {
            let number = print_flags.contains('#');
            let list = print_flags.contains('l');
            let text = Self::render_print_line(&ctx.buf.line_content(first), first, number, list);
            ctx.host.status_message(&text);
        }
        self.commit_change_record();
    }

    /// `:{range}sor[t][!] [flags]` — sort the range's lines. Flags: `!`
    /// reverse, `i` ignore case, `u` dedupe AFTER sorting, `n` numeric
    /// (first decimal number in the line is the key). Anything else is
    /// vim's E475 and the command does NOT run — silently mis-sorting a
    /// flag the engine does not know would be worse than refusing (9.1
    /// probe: `:sort z` → "E475: Invalid argument: z", buffer untouched).
    /// The remaining VALID vim spellings this engine does not implement
    /// (`x`/`o`/`b`/`f`/`l`) ride the same rejection — a documented, loud
    /// divergence. `:sort` takes NO count — a digit in the arguments is
    /// vim's E488 (9.1 probe: `:1,3sort 3` leaves the buffer untouched).
    /// `:ce[nter]`/`:ri[ght]`/`:le[ft] [width]` — align each line in the
    /// range within `width` display columns (default `textwidth`; vim 9.1
    /// probes: `:ce` on `中文` pads by DISPLAY width, CJK counting 2 —
    /// audit E2-E4). `:le {indent}` prefixes `indent` spaces.
    fn ex_align(&mut self, ctx: &mut Ctx, (first, last): (usize, usize), how: Align, args: &str) {
        // `'textwidth'` 0 = the 80-column default for `:ce`/`:ri` (audit A4
        // — the `.max(1)` turned tw=0 into a 1-column center that no-op'd)
        let mut width = if self.options.textwidth == 0 {
            80
        } else {
            self.options.textwidth
        };
        let mut indent = 0usize;
        match args.trim().parse::<usize>() {
            Ok(n) if how == Align::Left => indent = n,
            Ok(n) if n > 0 => width = n,
            Ok(_) => {}
            Err(_) if args.trim().is_empty() => {}
            Err(_) => {
                self.report_trailing(ctx, args.trim());
                return;
            }
        }
        let (first, last) = Self::clamp_range(ctx.buf, (first, last));
        let mut lines: Vec<String> = Vec::new();
        for line_no in first..=last {
            let text = ctx.buf.line_content(line_no);
            let trimmed = text.trim_start();
            let text_width: usize = trimmed.chars().map(crate::buffer::char_display_width).sum();
            let new_line = match how {
                // `:le {indent}` prefixes `indent` columns of indent —
                // vim's set_indent re-expresses the run under 'expandtab'/
                // 'tabstop' (noet+ts=4: `:le 8` → two TABs; audit E-A-15,
                // the old path always emitted spaces)
                Align::Left => {
                    format!("{}{}", Self::indent_for_column(indent, self), trimmed)
                }
                Align::Right => {
                    if text_width >= width {
                        trimmed.to_owned()
                    } else {
                        format!(
                            "{}{}",
                            Self::align_padding(width - text_width, self),
                            trimmed
                        )
                    }
                }
                Align::Center => {
                    if text_width >= width {
                        trimmed.to_owned()
                    } else {
                        let pad = (width - text_width) / 2;
                        format!("{}{}", Self::align_padding(pad, self), trimmed)
                    }
                }
            };
            lines.push(new_line);
        }
        if lines.is_empty() {
            return;
        }
        self.rewrite_line_range(ctx, first, last, &lines);
    }

    /// `:{range}pu[t] [x] [!]` — paste a register (default the unnamed one)
    /// as whole lines below (`:pu`) / above (`:pu!`) the anchor line. With a
    /// range the anchor is the range's LAST address and `:0pu` pastes at the
    /// TOP of the file (`:h :pu` — audit G1; the old handler took no range
    /// and always anchored at the cursor). The cursor parks on the first
    /// non-blank of the LAST pasted line (`:h :put` — audit G5; the range
    /// form has its own cursor rule, unlike plain `p`).
    fn ex_put(
        &mut self,
        ctx: &mut Ctx,
        range: Option<(usize, usize)>,
        register: Option<char>,
        below: bool,
    ) {
        let name = register.unwrap_or(crate::registers::UNNAMED);
        let Some(data) = self.regs().get_for_paste(name, ctx.host) else {
            // Each unresolvable register has its OWN vim error (register.c
            // `get_spec_reg`): `"%`/`"#`/`":`/`"/`/`".` report E32/E23/E30/E35/
            // E29 because the missing thing is the underlying state, not the
            // slot. `=` with no remembered expression stays silent.
            if let Some(message) = crate::registers::unset_read_message(name) {
                self.report_error(ctx, &message);
            }
            return;
        };
        self.ex_put_data(ctx, range, data, below);
    }

    /// `:put ={expr}` — the evaluated text pastes through the same body as a
    /// register paste. vim feeds the expression result to `do_put` as a
    /// one-shot fake register that is NOT installed in the `=` slot, so a later
    /// `"=p` does not see it.
    fn ex_put_text(
        &mut self,
        ctx: &mut Ctx,
        range: Option<(usize, usize)>,
        text: String,
        below: bool,
    ) {
        let data = crate::registers::Register {
            text,
            kind: crate::registers::RegisterKind::Charwise,
        };
        self.ex_put_data(ctx, range, data, below);
    }

    /// The shared `:put` body: anchor on the range, paste `data` as WHOLE
    /// lines, park the cursor on the last pasted line.
    fn ex_put_data(
        &mut self,
        ctx: &mut Ctx,
        range: Option<(usize, usize)>,
        data: crate::registers::Register,
        below: bool,
    ) {
        let cur = ctx.buf.offset_to_line(self.cursor.offset);
        // `:0pu` = "below line 0" = above line 1: route it through the P
        // path, which inserts before the cursor line.
        // `:{range}put` anchors on the RANGE, not the cursor — vim lands the
        // text after line {last} (before {first} with `!`). The old
        // `anchor.min(cur)` kept the cursor ON its own line whenever the
        // cursor sat ABOVE the range, so `:10pu` pasted next to the cursor
        // instead of after line 10 (vim 9.1 probe: 15 lines, cursor on line
        // 1, `:10pu a` inserts after line 10) while the exit-cursor math
        // still trusted `anchor`.
        let (anchor, below) = match range {
            Some((first, last)) => (if below { last } else { first }, below && last > 0),
            None => (cur, below),
        };
        let before_lines = ctx.buf.line_count();
        let gen = self.edit_generation;
        self.cursor.offset = ctx.buf.line_start(anchor.min(ctx.buf.last_line()));
        self.begin_edit();
        // reuse the normal-mode put machinery under its forced-linewise form:
        // vim's `ex_put` passes PUT_LINE, which overrides the register TYPE, so
        // `:put {char}` lands whole lines and an empty register lands one empty
        // line (the plain `p`/`P` funnels keep the stored kind)
        crate::ops::put_data(self, ctx, &data, 1, below, false, true);
        self.end_edit(ctx);
        self.bump_if_edited(ctx, gen);
        // `:put` parks the cursor on the LAST pasted line (`:h :put` —
        // audit G5), unlike plain `p` which keeps its first-line rule. An
        // EMPTY charwise register inserts nothing: pasted == 0 and the
        // `anchor + pasted - 1` shape used to underflow (anchor == 0), so
        // the cursor only moves when lines actually landed.
        let pasted = ctx.buf.line_count() - before_lines;
        if pasted > 0 {
            let last_pasted = if below {
                anchor + pasted
            } else {
                (anchor + pasted).saturating_sub(1)
            };
            self.cursor.offset = ctx
                .buf
                .first_non_blank(last_pasted.min(ctx.buf.last_line()));
            self.cursor.desired_col = None;
        }
        // do_put's unconditional msgmore(nr_lines): `:put` reports "N more
        // lines" for ANY register type, since PUT_LINE made it a line paste
        // (vim 9.1: `:put c` with charwise 3-line @c says "3 more lines"). The
        // threshold inside msgmore is what silences a one- or two-line paste.
        self.msgmore(ctx, pasted as isize);
    }

    /// `:retab [n] [!]` — re-express whitespace runs that CONTAIN a tab to
    /// the new tabstop `n` (default: current `'tabstop'`); with `!` pure
    /// space runs are retabbed too (audit E6; `:h :retab`).
    fn ex_retab(&mut self, ctx: &mut Ctx, (first, last): (usize, usize), args: &str) {
        let mut bang = false;
        let mut arg = args.trim();
        if let Some(rest) = arg.strip_prefix('!') {
            bang = true;
            arg = rest.trim();
        }
        let new_ts = if arg.is_empty() {
            self.options.tabstop.max(1)
        } else {
            match arg.parse::<usize>() {
                // `:retab 0` is legal and means "use the current 'tabstop'"
                // (`:h :retab` — audit H3; 0 used to E488)
                Ok(0) => self.options.tabstop.max(1),
                Ok(n) if n >= 1 => n,
                _ => {
                    self.report_trailing(ctx, arg);
                    return;
                }
            }
        };
        let old_ts = self.options.tabstop.max(1);
        let (first, last) = Self::clamp_range(ctx.buf, (first, last));
        let mut any_change = false;
        let mut lines: Vec<String> = Vec::new();
        for line_no in first..=last {
            let text = ctx.buf.line_content(line_no);
            // `'expandtab'` forces the re-expressed runs to spaces; `!`
            // only EXTENDS the retab to pure-space runs (under noet they
            // fold INTO tabs — `:retab! 0` on 8 spaces at ts=8 = `\tab`,
            // 9.1 oracle, audit H3)
            let force_spaces = self.options.expandtab;
            let include_space_runs = bang || force_spaces;
            let mut out = String::with_capacity(text.len());
            let mut run = String::new();
            let mut changed = false;
            // the display column the CURRENT run starts at: a TAB's width
            // depends on where it sits, and the re-expressed run must
            // reproduce the same width from the same origin (audit A1 —
            // runs were measured from column 0, so a mid-line TAB always
            // re-expanded too wide)
            let mut run_start_col = 0usize;
            for c in text.chars() {
                if c == ' ' || c == '\t' {
                    run.push(c);
                    continue;
                }
                if !run.is_empty() {
                    changed |= Self::retab_run(
                        &mut out,
                        &run,
                        old_ts,
                        new_ts,
                        force_spaces,
                        include_space_runs,
                        run_start_col,
                    );
                    run.clear();
                }
                run_start_col += crate::buffer::char_display_width(c);
                out.push(c);
            }
            if !run.is_empty() {
                changed |= Self::retab_run(
                    &mut out,
                    &run,
                    old_ts,
                    new_ts,
                    force_spaces,
                    include_space_runs,
                    run_start_col,
                );
            }
            any_change |= changed;
            lines.push(out);
        }
        if !any_change {
            return;
        }
        self.rewrite_line_range(ctx, first, last, &lines);
    }

    /// Replace the whole `[first, last]` line range with `lines` and keep the
    /// cursor where it was — the shared body of the Ex commands that REWRITE
    /// the range's text as one block (`:retab`, `:ce`/`:ri`/`:le`).
    ///
    /// The order is the point: snapshot the cursor's line+display-column
    /// BEFORE the edit (vim leaves the cursor ON the ORIGINAL character for
    /// these commands — audit A9 for the align family, `:h :retab`'s
    /// marks-adjust semantics for retab), one undo group around the replace,
    /// then restore from the snapshot rather than from the raw byte offset
    /// (fuzz round35: once the byte layout shifts, a stored offset can land
    /// INSIDE a multibyte char).
    fn rewrite_line_range(&mut self, ctx: &mut Ctx, first: usize, last: usize, lines: &[String]) {
        let snap = self.snap_cursor_for_range_rewrite(ctx, first, last);
        self.begin_edit();
        let start = ctx.buf.line_start(first);
        let end = ctx.buf.line_end(last);
        let new_text = lines.join("\n");
        self.edit_replace(ctx, start..end, &new_text);
        self.end_edit(ctx);
        self.restore_cursor_after_range_rewrite(ctx, first, snap, end - start, new_text.len());
        self.bump(ctx);
    }

    /// The leading whitespace that indents a line to display column `col`:
    /// all spaces under 'expandtab', else whole TABs up to 'tabstop'
    /// boundaries plus a space remainder (vim's `set_indent`). Used by
    /// `:le {indent}` (audit E-A-15).
    fn indent_for_column(col: usize, vim: &VimState) -> String {
        crate::buffer::indent_whitespace(col, vim.options.expandtab, vim.options.tabstop)
    }

    /// Padding for `:ce`/`:ri` of the given DISPLAY width. Under
    /// `'noexpandtab'` vim composes TABs up to tabstop boundaries first and
    /// spaces for the remainder (9.1 od probe: 19 columns at ts=8 →
    /// `\t\t   ` — audit G3; all-space padding was the et-only shape).
    fn align_padding(pad: usize, vim: &VimState) -> String {
        crate::buffer::indent_whitespace(pad, vim.options.expandtab, vim.options.tabstop)
    }

    /// One whitespace run of `retab`: returns whether bytes changed. The
    /// run's DISPLAY width under the OLD tabstop is re-expressed under the
    /// NEW one — `'expandtab'` (or `!`) forces all spaces.
    fn retab_run(
        out: &mut String,
        run: &str,
        old_ts: usize,
        new_ts: usize,
        force_spaces: bool,
        include_space_runs: bool,
        start_col: usize,
    ) -> bool {
        let has_tab = run.contains('\t');
        // measure the run's width under the old tabstop FROM ITS OWN START
        // COLUMN (audit A1 — a TAB at column 2 with ts=4 covers 2 cells,
        // not 4)
        let mut width = 0usize;
        let mut col = start_col;
        for c in run.chars() {
            if c == '\t' {
                width += old_ts - col % old_ts;
                col += old_ts - col % old_ts;
            } else {
                width += 1;
                col += 1;
            }
        }
        if !has_tab && !include_space_runs {
            out.push_str(run);
            return false;
        }
        if force_spaces {
            out.push_str(&" ".repeat(width));
            return true;
        }
        // tabs first (composed from the run's start column), remainder in
        // spaces
        let mut tabs = 0usize;
        let mut covered = 0usize;
        let mut cur = start_col;
        while cur + new_ts - cur % new_ts <= start_col + width {
            tabs += 1;
            covered += new_ts - cur % new_ts;
            cur += new_ts - cur % new_ts;
        }
        out.push_str(&"\t".repeat(tabs));
        out.push_str(&" ".repeat(width - covered));
        true
    }

    /// `:delm[arks][!] {marks}` — vim's `ex_delmarks` (mark.c). `rest` is the
    /// raw text after the command word, INCLUDING a leading `!` (the
    /// forceit modifier). vim's grammar:
    ///
    /// * `:delm!` (forceit, no argument) — clear every lowercase mark.
    /// * `:delm! x` (forceit WITH an argument) — E474 (no trailing name).
    /// * `:delm` (no argument) — E471.
    /// * otherwise the argument is walked ONE CHARACTER at a time: letters
    ///   and digits name marks, `x-y` is an inclusive SAME-CLASS ascending
    ///   range, the specials (`^ . [ ] < >`) clear their slots, spaces are
    ///   skipped, and any other byte is E475 quoting the REST of the argument
    ///   from that byte (vim's `semsg(..., p)`). A `"` starts a comment and
    ///   ends the argument (`:delm a " note` deletes only `a`; `:delm "` →
    ///   E471).
    ///
    /// The engine used to whitespace-split tokens and treat a spaced `!` as
    /// forceit, so `:delm !` cleared a-z (vim: E475 "!") and `:delm ab` /
    /// `:delm @` / `:delm! x` were all wrong.
    fn ex_delete_marks(&mut self, ctx: &mut Ctx, rest: &str) {
        let (forceit, arg) = match rest.strip_prefix('!') {
            Some(after) => (true, after),
            None => (false, rest),
        };
        // a `"` begins a comment, so it terminates the argument
        let arg = arg.split('"').next().unwrap_or("").trim();
        if forceit {
            if arg.is_empty() {
                for c in 'a'..='z' {
                    self.marks.remove(c);
                }
            } else {
                // forceit takes no argument (vim E474, no trailing name)
                self.report_error(ctx, "E474: Invalid argument");
            }
            return;
        }
        if arg.is_empty() {
            // vim's E471 (audit A11 — the engine silently did nothing)
            self.report_error(ctx, "E471: Argument required");
            return;
        }
        let chars: Vec<char> = arg.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            let lower = c.is_ascii_lowercase();
            let upper = c.is_ascii_uppercase();
            let digit = c.is_ascii_digit();
            if lower || upper || digit {
                if chars.get(i + 1) == Some(&'-') {
                    // inclusive range; both ends must be the SAME class and
                    // ascending, else E475 (vim mark.c)
                    let to = chars.get(i + 2).copied();
                    let class_ok = match to {
                        Some(t) if lower => t.is_ascii_lowercase(),
                        Some(t) if upper => t.is_ascii_uppercase(),
                        Some(t) if digit => t.is_ascii_digit(),
                        _ => false,
                    };
                    if !class_ok || to.unwrap() < c {
                        let tail: String = chars[i..].iter().copied().collect();
                        self.report_error(ctx, &format!("E475: Invalid argument: {tail}"));
                        return;
                    }
                    for ch in c..=to.unwrap() {
                        self.marks.remove(ch);
                    }
                    i += 3;
                } else {
                    self.marks.remove(c);
                    i += 1;
                }
            } else if c == ' ' {
                i += 1;
            } else if matches!(c, '^' | '.' | '[' | ']' | '<' | '>') {
                // clear the special slot too (the engine tracks `^`/`.`/`<`/`>`
                // outside the offsets map, so a bare `remove` would leave the
                // row in the `:marks` listing)
                self.marks.remove(c);
                match c {
                    '^' => self.marks.last_insert_exit = None,
                    '.' => self.marks.last_change = None,
                    '<' | '>' => self.marks.last_visual = None,
                    _ => {}
                }
                i += 1;
            } else {
                let tail: String = chars[i..].iter().copied().collect();
                self.report_error(ctx, &format!("E475: Invalid argument: {tail}"));
                return;
            }
        }
    }

    /// Run `command` over `span`'s lines (audit B3): the lines go to the
    /// process's stdin, its stdout replaces them (one output line per
    /// stdout line; an empty output leaves one empty line, vim keeps the
    /// line structure). `sh -c`, like vim's own filter spawn.
    fn run_shell_filter(&mut self, ctx: &mut Ctx, span: &crate::ops::OpSpan, command: &str) {
        use std::io::Write;
        let (first_line, last_line) = span.lines(ctx.buf);
        let start = ctx.buf.line_start(first_line);
        let end = ctx.buf.line_range(last_line.min(ctx.buf.last_line())).end;
        let input = ctx.buf.slice(start..end);
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .and_then(|mut child| {
                // Write stdin from a worker thread. A same-thread
                // write-all-then-read deadlocks on large spans: once the
                // child writes more stdout than the pipe buffer (~64KB) it
                // blocks on our read, while we block on our write of stdin
                // that the child hasn't drained (vim sidesteps the same trap
                // by shuffling temp files). Dropping stdin at thread end
                // hands the child its EOF.
                let mut stdin = child.stdin.take().expect("piped stdin");
                let writer = std::thread::spawn(move || {
                    let _ = stdin.write_all(input.as_bytes());
                });
                let out = child.wait_with_output()?;
                let _ = writer.join();
                let exit_code = out.status.code();
                if out.status.success() {
                    Ok((String::from_utf8_lossy(&out.stdout).into_owned(), None))
                } else {
                    // vim reports the filter's exit code ("shell returned N")
                    // but still applies whatever it printed
                    Ok((String::from_utf8_lossy(&out.stdout).into_owned(), exit_code))
                }
            });
        let Ok((output, failed_code)) = output else {
            self.report_error(ctx, "E977: Cannot run filter command");
            return;
        };
        if let Some(code) = failed_code {
            ctx.host.status_message(&format!("shell returned {code}"));
        }
        let mut text = output;
        while text.ends_with('\n') || text.ends_with('\r') {
            text.pop();
        }
        // the replaced range included the last line's newline — keep it
        if ctx.buf.char_at(end.saturating_sub(1)) == Some('\n') {
            text.push('\n');
        }
        let gen = self.edit_generation;
        self.begin_edit();
        self.edit_replace(ctx, start..end, &text);
        self.end_edit(ctx);
        self.land_cursor(ctx.buf, start);
        if self.edit_generation != gen {
            self.bump(ctx);
            ctx.host.changed();
        }
    }

    fn ex_sort(&mut self, ctx: &mut Ctx, (first, last): (usize, usize), flags: &str) {
        if flags.chars().any(|c| c.is_ascii_digit()) {
            self.report_trailing(ctx, flags);
            return;
        }
        if let Some(bad) = flags
            .chars()
            .filter(|c| !c.is_whitespace())
            .find(|c| !matches!(c, '!' | 'i' | 'u' | 'n'))
        {
            self.report_error(ctx, &format!("E475: Invalid argument: {bad}"));
            return;
        }
        let (first, last) = Self::clamp_range(ctx.buf, (first, last));
        let reverse = flags.contains('!');
        let ignore_case = flags.contains('i');
        let unique = flags.contains('u');
        let numeric = flags.contains('n');
        if first == last {
            // a one-line range has nothing to reorder OR dedupe (`:sort u`
            // on a single line can't drop a consecutive duplicate either) —
            // and the replace below must not run: it would announce an undo
            // group for a no-op edit, burning one `u` on unchanged text
            return;
        }
        // decorate-sort-undecorate: the sort key is computed ONCE per line
        // instead of in every comparison (the old `sort_by_key(lower(s))`
        // re-allocated the lowercased copy O(n log n) times)
        let mut lines: Vec<(String, String)> = (first..=last)
            .map(|l| {
                let text = ctx.buf.line_content(l);
                let key = if ignore_case {
                    text.to_lowercase()
                } else {
                    text.clone()
                };
                (key, text)
            })
            .collect();
        if numeric {
            // vim's `n`: the first decimal number in the line is the sort
            // key; a line without one compares as 0; equal numbers keep the
            // original order (stable sort) and dedup together under `u`.
            // The text comparison below is skipped entirely — vim compares
            // numbers only in this mode.
            lines.sort_by_key(|(key, _)| Self::numeric_sort_key(key));
        } else {
            lines.sort_by(|a, b| a.0.cmp(&b.0));
        }
        if unique {
            // case-insensitive dedup folds the variants vim keeps: the
            // stable sort puts the original-first spelling ahead (`%sort iu`
            // on [foo,FOO,bar] → [bar,foo], probe). Case-sensitive dedup
            // compares the same key (it IS the line). Numeric dedup folds
            // lines whose SORT KEYS are equal (vim's uniq shares the sort
            // comparator).
            let before = lines.len();
            if numeric {
                lines.dedup_by_key(|(key, _)| Self::numeric_sort_key(key));
            } else {
                lines.dedup_by(|a, b| a.0 == b.0);
            }
            // vim's report: `:%sort u` on [1,1,2,2,3,3] says "3 fewer lines"
            // (test_sort Test_sort_cmd_report; audit5 A-10) — only when
            // lines were actually removed (`:2,3sort u` on distinct lines
            // stays silent, oracle u21)
            if lines.len() < before {
                ctx.host
                    .status_message(&format!("{} fewer lines", before - lines.len()));
            }
        }
        if reverse {
            lines.reverse();
        }
        let start = ctx.buf.line_start(first);
        let end = ctx.buf.line_range(last).end;
        // the range includes the last line's terminating newline — the join
        // must give it back or `:%sort` shaves the buffer's final newline.
        // char_at reads the single deciding byte; the old slice() cloned the
        // whole sorted span just to ask ends_with('\n')
        let had_trailing_newline = end > start && ctx.buf.char_at(end - 1) == Some('\n');
        let mut new_text = lines
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<&str>>()
            .join("\n");
        if had_trailing_newline {
            new_text.push('\n');
        }
        self.begin_edit();
        self.edit_replace(ctx, start..end, &new_text);
        self.end_edit(ctx);
        // cursor BEFORE bump: the changelist / `.` mark record the sorted
        // range's first line, not the pre-command cursor
        self.cursor.offset = ctx.buf.first_non_blank(first);
        self.cursor.desired_col = None;
        self.bump(ctx);
        ctx.host.changed();
        self.commit_change_record();
    }

    /// Parse the `:d` / `:y` argument list: a lone numeric first argument is
    /// a COUNT (`:2y 3`), an alphabetic one names a REGISTER with an
    /// optional count after it (`:y a 2`, or PACKED as `:y a3` — vim parses
    /// that as register a, count 3, probe 9.1). Special register chars work
    /// too — `:d _` must land in the black hole (not `"1`), `:d +` in the
    /// clipboard (9.1 semantics). Count 0 = absent.
    ///
    /// Anything else is GARBAGE and returns Err(token): vim reports
    /// E488 "Trailing characters" and DOES NOT run the command (probes:
    /// `:1,2d 3x`, `:d a b`, `:1,2d _ x` — the engine used to swallow the
    /// token and delete the range anyway; the comment above the old
    /// `unwrap_or(0)` even documented the vim behavior it wasn't
    /// implementing). The `|` separator falls out of the same rule for the
    /// commands that see it literally (`:h :bar`).
    fn parse_reg_count(args: &str) -> Result<(Option<char>, usize), String> {
        const SPECIALS: &str = "_+\".-:%#*";
        let mut parts = args.split_whitespace();
        let Some(head) = parts.next() else {
            return Ok((None, 0));
        };
        let Some(c) = head.chars().next() else {
            return Ok((None, 0));
        };
        if c.is_ascii_digit() {
            // a digit-LEADING token may be `3` (count), `3x` (count 3 plus
            // trailing junk — vim eats the count and reports `x`, audit
            // A15) or pure junk
            let digits_end = head
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(head.len());
            let (digits, rest) = head.split_at(digits_end);
            // an overflow-sized count saturates instead of erroring: vim
            // accepts `:2y 77777777777777777777` and clamps to the buffer
            // end (test_excmd Test_address_line_overflow; audit5 A-18 —
            // the usize parse overflow turned it into E488 garbage)
            let count = digits.parse::<usize>().unwrap_or(usize::MAX);
            if !rest.is_empty() {
                return Err(rest.to_owned());
            }
            // a count leaves no room for further arguments
            return match parts.next() {
                Some(extra) => Err(extra.to_owned()),
                None => Ok((None, count)),
            };
        }
        if !c.is_ascii_alphanumeric() && !SPECIALS.contains(c) {
            return Err(head.to_owned());
        }
        // `%`/`.`/`:` are READ-ONLY specials: as an Ex delete/yank target
        // vim reports E488 and runs nothing (audit A6 — the old parser
        // accepted them and overwrote the `".`/`"%` slots with deleted
        // lines). `#`/`*`/`-`/`_`/`"`/`+` stay legal.
        if matches!(c, '%' | '.' | ':') {
            return Err(head.to_owned());
        }
        let register = Some(c);
        let tail = &head[c.len_utf8()..];
        if !tail.is_empty() {
            // packed form `a3`: the rest of the token must be pure digits
            return match tail.parse::<usize>() {
                Ok(count) => match parts.next() {
                    Some(extra) => Err(extra.to_owned()),
                    None => Ok((register, count)),
                },
                Err(_) => Err(head.to_owned()),
            };
        }
        // the count may follow as its own token (`:y a 2`)
        match parts.next() {
            None => Ok((register, 0)),
            Some(count_token) => match count_token.parse::<usize>() {
                Ok(count) => match parts.next() {
                    Some(extra) => Err(extra.to_owned()),
                    None => Ok((register, count)),
                },
                Err(_) => Err(count_token.to_owned()),
            },
        }
    }

    /// The `:y`/`:d`/`:j` count argument as vim's generic EX_COUNT: a
    /// digit-leading first token whose value is 0 is the E939 "Positive
    /// count required" error (ex_docmd.c: `n <= 0 && !(argt & EX_ZEROR)`),
    /// and the command does NOT run. Returns the offending token.
    fn explicit_zero_count(args: &str) -> Option<String> {
        let head = args.split_whitespace().next()?;
        if !head.chars().next()?.is_ascii_digit() {
            return None;
        }
        let digits_end = head
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(head.len());
        let digits = &head[..digits_end];
        if digits.parse::<usize>().ok() == Some(0) {
            Some(head.to_owned())
        } else {
            None
        }
    }

    /// Report a rejected `:d`/`:y` argument the way vim does.
    fn report_trailing(&mut self, ctx: &mut Ctx, token: &str) {
        // vim 9.1 quotes ONLY the offending tail (audit A15 — the raw-line
        // suffix came from a misread round-14 oracle). An E488 during a
        // replay is a HARD failure (backlog 4 — error aborts, beep continues).
        self.report_error(ctx, &format!("E488: Trailing characters: {token}"));
    }

    /// `:{range}y[ank] [x] [count]` — yank the range's lines into a register
    /// (default: the unnamed/yank path like `yy`). The second argument is a
    /// COUNT of lines starting at the range's LAST line (`:2y a 3` = three
    /// lines into `"a`, `:1,2y 3` = lines 2-4, vim 9.1 probe — the engine
    /// used to extend the range instead); a lone numeric first argument is a
    /// count (`:2y 3`). The buffer is untouched.
    fn ex_yank_lines(&mut self, ctx: &mut Ctx, (first, last): (usize, usize), args: &str) {
        // an explicit count of 0 is E939 and nothing runs (audit E-A-22)
        if Self::explicit_zero_count(args).is_some() {
            self.report_error(ctx, "E939: Positive count required");
            return;
        }
        let (register, count) = match Self::parse_reg_count(args) {
            Ok(parsed) => parsed,
            Err(token) => {
                self.report_trailing(ctx, &token);
                return;
            }
        };
        // any EXPLICIT count (even 1) re-anchors at the range's last line
        // (vim: `:1,2y 1` yanks just line 2)
        let (first, last) = Self::reanchor_range(ctx.buf, (first, last), count);
        let span = crate::ops::OpSpan {
            start: ctx.buf.line_start(first),
            end: ctx.buf.line_range(last).end,
            linewise: true,
        };
        crate::ops::yank_span(self, ctx, &span, register);
        // `'[`/`']`: op_yank sets b_op_start/b_op_end to the yanked text's
        // first/last char (audit E-A-13 — the Ex `:y` path never wrote them).
        let mark_end = ctx
            .buf
            .prev_char_offset(ctx.buf.line_range(last).end.saturating_sub(1))
            .unwrap_or(span.start);
        self.marks.set('[', span.start);
        self.marks.set(']', mark_end);
        // op_yank's report: linewise yanks of more than 'report' lines say
        // "N lines yanked" (+ ` into "x` for a named register) — audit E-A-19
        let yanklines = last - first + 1;
        if yanklines > 2 {
            let into = match register {
                Some(r) => format!(" into \"{r}"),
                None => String::new(),
            };
            ctx.host
                .status_message(&format!("{yanklines} lines yanked{into}"));
        }
    }

    /// `:{range}d` — delete the lines of the range (single undo step),
    /// storing them into `register` when named (`:1,2d a`, vim 9.1), else
    /// the normal delete registers. Cursor to the first non-blank of the
    /// line that took their place.
    fn ex_delete_lines(
        &mut self,
        ctx: &mut Ctx,
        (first, last): (usize, usize),
        register: Option<char>,
    ) {
        let last = last.min(ctx.buf.last_line());
        let start = ctx.buf.line_start(first);
        let end = ctx.buf.line_range(last).end;
        if start >= end {
            ctx.host.bell();
            return;
        }
        let old_count = ctx.buf.line_count() as isize;
        self.begin_edit();
        // delete_span (not the raw buffer write) routes the deleted lines
        // through the register file — the whole point of `:d a`
        crate::ops::delete_span(
            self,
            ctx,
            &crate::ops::OpSpan {
                start,
                end,
                linewise: true,
            },
            register,
        );
        // cursor BEFORE bump: the changelist / `.` mark record the line that
        // took the deleted lines' place, not the pre-command cursor
        let below = ctx.buf.last_line();
        let line = first.min(below);
        self.cursor.offset = ctx.buf.first_non_blank(line);
        self.cursor.desired_col = None;
        self.bump(ctx);
        ctx.host.changed();
        self.commit_change_record();
        // vim's msgmore: the NET line-count change, reported only when it
        // exceeds 'report' (default 2). `:1,5d` on 5 lines → "4 fewer lines"
        // (the buffer keeps one line), `:1,2d` stays silent (audit E-A-17).
        self.msgmore(ctx, ctx.buf.line_count() as isize - old_count);
    }

    /// vim's `msgmore` (misc1.c): report a net line-count change when its
    /// magnitude exceeds 'report' (default 2). `n > 0` = "N more lines",
    /// `n < 0` = "N fewer lines".
    fn msgmore(&self, ctx: &mut Ctx, n: isize) {
        const REPORT: isize = 2;
        let mag = n.abs();
        if mag > REPORT {
            if n > 0 {
                ctx.host.status_message(&format!("{mag} more lines"));
            } else {
                ctx.host.status_message(&format!("{mag} fewer lines"));
            }
        }
    }

    /// `:p[rint]` / `:l[ist]` / `:nu[mber]` / `:#` spelling + argument. The
    /// argument is vim's EX_FLAGS + EX_COUNT grammar: a leading l/p/# flag
    /// run (space-separated runs included — `:p l #`), then an optional
    /// decimal count (`:p 3` prints 3 lines). Returns `(number, list,
    /// count_or_trailing)` — `Err(text)` means the shape IS this command but
    /// has trailing junk (`:p 3 x` → E488), so the caller still reports it;
    /// `None` means the line is not a print command at all.
    fn parse_print_cmd(line: &str) -> Option<(bool, bool, Result<usize, String>)> {
        const PRINT: &[&str] = &["print", "prin", "pri", "pr", "p"];
        const LIST: &[&str] = &["list", "lis", "li", "l"];
        const NUMBER: &[&str] = &["number", "numbe", "numb", "num", "nu"];
        // Only a NON-letter base can follow the command name: vim's parser
        // reads the leading alphabetic run as the command, so `:pl`/`:printl`
        // are unknown commands (E492) — and `:put3` must fall through to the
        // :put branch, not E488 as `p` + junk. A digit or flag char after the
        // word IS this command (`:p3` prints 3 lines, `:p#` numbers).
        let starts_alpha = |rest: &str| {
            rest.chars()
                .next()
                .is_some_and(|c: char| c.is_ascii_alphabetic())
        };
        let (base_number, base_list, rest) = {
            if let Some(rest) = line.strip_prefix('#') {
                (!starts_alpha(rest), false, rest)
            } else if let Some(rest) = PRINT.iter().find_map(|sp| line.strip_prefix(sp)) {
                if starts_alpha(rest) {
                    return None;
                }
                (false, false, rest)
            } else if let Some(rest) = LIST.iter().find_map(|sp| line.strip_prefix(sp)) {
                if starts_alpha(rest) {
                    return None;
                }
                (false, true, rest)
            } else if let Some(rest) = NUMBER.iter().find_map(|sp| line.strip_prefix(sp)) {
                if starts_alpha(rest) {
                    return None;
                }
                (true, false, rest)
            } else {
                return None;
            }
        };
        let (tail, flags) = Self::strip_print_flags(rest);
        let number = base_number || flags.contains('#');
        let list = base_list || flags.contains('l');
        // `p` is vim's default PRINT flag — no rendering change here
        // optional count after the flags (`:p 3` — vim's EX_COUNT, defaults
        // the range to one line and extends it DOWN by count-1)
        let rest = tail.trim_start();
        let digits_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let (digits, trailing) = rest.split_at(digits_end);
        let count = if !trailing.is_empty() {
            Err(trailing.to_owned())
        } else if digits.is_empty() {
            Ok(0)
        } else {
            // an overflow-sized count saturates like :d/:y's (vim clamps)
            Ok(digits.parse::<usize>().unwrap_or(usize::MAX))
        };
        Some((number, list, count))
    }

    /// Print one line in vim's `print_line` rendering: optional number
    /// prefix (`" %*ld "`, width = numberwidth-1 = 3) and/or list form
    /// (control chars as `^X`, trailing `$`).
    fn render_print_line(content: &str, line_no: usize, number: bool, list: bool) -> String {
        let mut out = String::new();
        if number {
            out.push_str(&format!("{:>3} ", line_no + 1));
        }
        if list {
            for c in content.chars() {
                if c == '\t' {
                    out.push_str("^I");
                } else if (c as u32) < 0x20 {
                    out.push('^');
                    out.push((b'@' + c as u8) as char);
                } else {
                    out.push(c);
                }
            }
            out.push('$');
        } else {
            out.push_str(content);
        }
        out
    }

    /// `:[range]p`/`l`/`nu`/`#` — print the range's lines; cursor to the last
    /// printed line's first non-blank (ex_print).
    fn print_range(&mut self, ctx: &mut Ctx, first: usize, last: usize, number: bool, list: bool) {
        for line_no in first..=last {
            let text =
                Self::render_print_line(&ctx.buf.line_content(line_no), line_no, number, list);
            ctx.host.status_message(&text);
        }
        self.cursor.offset = ctx.buf.first_non_blank(last);
        self.cursor.desired_col = None;
        ctx.host.scroll_to_line(last);
    }

    /// `:k{mark}` / `:ma[rk] {mark}` — return the mark-name argument, or
    /// `None` when the line is not this command. `:k`/`:mark` with no
    /// argument still match (the caller reports E471).
    fn parse_mark_cmd(line: &str) -> Option<&str> {
        if let Some(rest) = line.strip_prefix('k') {
            // `:k{mark}` takes the name with no separator (`:ka`), `:k {mark}`
            // too; `:k` alone still matches so the caller can report E471
            return Some(rest.trim_start());
        }
        if let Some(rest) = line.strip_prefix("mark") {
            if rest.is_empty() || rest.starts_with(' ') {
                return Some(rest.trim_start());
            }
        }
        None
    }

    /// `:{range}m[ove]{address}` / `:{range}co[py]{address}` / `:{range}t{address}`
    /// → `(copy, address_text)`.
    ///
    /// The abbreviations need a command boundary: any remainder that is not a
    /// valid address start (empty, space, digit, `.` `$` `+` `-` `'` `/` `?`)
    /// means this is a DIFFERENT word sharing the same head (`:match`,
    /// `:tag`) — vim picks commands by word, so it must fall through to E492,
    /// not parse `"ove 2"` as a destination address (`:move 2` used to fail
    /// with E16). The full spellings are matched before their prefixes so
    /// `move`/`copy` don't rely on the fallback path.
    fn parse_move_copy(line: &str) -> Option<(bool, &str)> {
        const SPECS: [(&str, bool); 6] = [
            ("move", false),
            ("mo", false),
            ("m", false),
            ("copy", true),
            ("co", true),
            ("t", true),
        ];
        for (cmd, copy) in SPECS {
            if let Some(rest) = line.strip_prefix(cmd) {
                let ok = rest.is_empty()
                    || rest.starts_with(' ')
                    || rest
                        .chars()
                        .next()
                        .is_some_and(|c| Self::is_range_char(c) || matches!(c, '\'' | '/' | '?'));
                if ok {
                    return Some((copy, rest));
                }
            }
        }
        None
    }

    /// `:{range}>{count}` / `:{range}<{count}` → `(right, amount, count,
    /// flags)`. `amount` counts the repeated `>`/`<` characters; `count` is
    /// the numeric EX_COUNT (re-anchors the range); `flags` is the trailing
    /// `l`/`p`/`#` print flags.
    fn parse_shift(line: &str) -> Option<(bool, usize, String, String)> {
        let (right, ch) = match line.chars().next() {
            Some('>') => (true, '>'),
            Some('<') => (false, '<'),
            _ => return None,
        };
        let mut amount = 1usize;
        let mut rest = &line[1..];
        while let Some(r) = rest.strip_prefix(ch) {
            amount += 1;
            rest = r;
        }
        rest = rest.trim_start();
        let digits_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let (digits, after) = rest.split_at(digits_end);
        let after = after.trim_start();
        if !after.chars().all(|c| matches!(c, 'l' | 'p' | '#')) {
            return None;
        }
        Some((right, amount, digits.to_owned(), after.to_owned()))
    }

    /// `:k{mark}` / `:ma[rk] {mark}` — set a mark at the range's last line,
    /// first non-blank (ex_mark). The cursor is left where it was.
    fn ex_mark(&mut self, ctx: &mut Ctx, range: Option<(usize, usize)>, arg: &str, _line: &str) {
        let arg = arg.trim();
        if arg.is_empty() {
            self.report_error(ctx, "E471: Argument required");
            return;
        }
        let mut chars = arg.chars();
        let name = chars.next().unwrap();
        if chars.next().is_some() {
            self.report_error(ctx, &format!("E488: Trailing characters: {arg}"));
            return;
        }
        if !(name.is_ascii_alphabetic() || matches!(name, '^' | '.' | '[' | ']')) {
            self.report_error(
                ctx,
                "E191: Argument must be a letter or forward/backward quote",
            );
            return;
        }
        let line_no = range
            .map(|(_, b)| b)
            .unwrap_or_else(|| ctx.buf.offset_to_line(self.cursor.offset))
            .min(ctx.buf.last_line());
        let off = ctx.buf.first_non_blank(line_no);
        self.marks.set(name, off);
    }

    /// `:@{reg}` — execute a register's content as Ex command lines (ex_at).
    /// The register name is the char after `@`. A bare `:@` reads the never-
    /// written `'@'` slot and just bells — vim's "repeat the last `:@`
    /// register" (execreg_lastc) is not tracked here (documented gap, not
    /// an oracle match); `:@:` (the last Ex command via `":`) does work.
    fn ex_at(&mut self, ctx: &mut Ctx, range: Option<(usize, usize)>, rest: &str) {
        let name = rest.chars().next().unwrap_or('@');
        let content = match self.regs().get(name) {
            Some(r) if !r.text.is_empty() => r.text.clone(),
            _ => {
                ctx.host.bell();
                return;
            }
        };
        // vim parks the cursor on the range's last line before running
        let line_no = range
            .map(|(_, b)| b)
            .unwrap_or_else(|| ctx.buf.offset_to_line(self.cursor.offset))
            .min(ctx.buf.last_line());
        self.cursor.offset = ctx.buf.first_non_blank(line_no);
        self.cursor.desired_col = None;
        for raw in content.split('\n') {
            let cmd = raw.trim_end_matches('\r');
            if cmd.trim().is_empty() {
                continue;
            }
            self.execute_ex(ctx, cmd);
            // vim's do_cmdline aborts the remaining register lines on the
            // first error (9.1 probe: `@a` holding "foo\n1d\n" leaves the
            // buffer intact). The old loop ran every line regardless.
            if self.ex_error {
                break;
            }
        }
    }

    /// Parse an `:m`/`:t` destination address into a 0-based count of lines
    /// to keep above the insertion point (`0` = the very top, `line_count` =
    /// the very bottom). Supports `$`, `.`, `'x`, `/pat/`, `?pat?`, decimal
    /// numbers, and `+`/`-` offsets. The error carries vim's message (E16
    /// syntax/out-of-range, E20 unset mark, E78 unknown mark, E35 no previous
    /// search, E486 search miss).
    fn parse_dest_address(&self, ctx: &Ctx, s: &str) -> Result<usize, String> {
        const E16: &str = "E16: Invalid range";
        // an EMPTY destination is vim's E16 (`:2m` with no address — probe)
        if s.trim().is_empty() {
            return Err(E16.to_owned());
        }
        let count = ctx.buf.line_count();
        let cursor_line = ctx.buf.offset_to_line(self.cursor.offset);
        let mut chars = s.trim().chars().peekable();
        let mut base: Option<isize> = None;
        match chars.peek().copied() {
            Some('$') => {
                chars.next();
                base = Some(count as isize);
            }
            Some('.') => {
                chars.next();
                base = Some((cursor_line + 1) as isize);
            }
            Some('\'') => {
                chars.next();
                let name = chars.next().ok_or_else(|| E16.to_owned())?;
                // a mark NAME is a letter/digit or one of vim's specials;
                // anything else is E78, and a valid-but-unset name is E20
                // (9.1 probes: `:2m'@` → E78, `:2m'a`/`'9`/`'Z` → E20)
                let valid = name.is_ascii_alphanumeric()
                    || matches!(
                        name,
                        '"' | '<'
                            | '>'
                            | '['
                            | ']'
                            | '('
                            | ')'
                            | '{'
                            | '}'
                            | '.'
                            | '^'
                            | '\''
                            | '`'
                    );
                if !valid {
                    return Err("E78: Unknown mark".to_owned());
                }
                let off = self
                    .marks
                    .resolve(name, ctx.buf)
                    .ok_or_else(|| "E20: Mark not set".to_owned())?;
                base = Some((ctx.buf.offset_to_line(off) + 1) as isize);
            }
            // `/pat/` / `?pat?` — a SEARCH address for the destination line
            // (vim's get_address): scan from the cursor, wrapping like
            // 'wrapscan' (9.1 probe: `:2m/c` on [a,b,c,d,e] moves line 2
            // below line 3). An empty pattern reuses the last search.
            Some('/') | Some('?') => {
                let forward = chars.peek() == Some(&'/');
                chars.next();
                let delim = if forward { '/' } else { '?' };
                let mut pat = String::new();
                // the closing delimiter is OPTIONAL at end of line (like a
                // `/pat` search: `:2m/c` == `:2m/c/`); a delimiter stops the
                // pattern so a trailing `+N`/`-N` offset can follow
                for c in chars.by_ref() {
                    if c == delim {
                        break;
                    }
                    pat.push(c);
                }
                let pattern = if pat.is_empty() {
                    self.search
                        .pattern
                        .clone()
                        .ok_or_else(|| "E35: No previous regular expression".to_owned())?
                } else {
                    pat
                };
                let matches = crate::search::all_matches(self, ctx.buf, &pattern);
                let cur = self.cursor.offset;
                let found = if forward {
                    matches
                        .iter()
                        .find(|m| m.start >= cur)
                        .or_else(|| matches.first())
                } else {
                    matches
                        .iter()
                        .rev()
                        .find(|m| m.start < cur)
                        .or_else(|| matches.last())
                };
                let m = found.ok_or_else(|| format!("E486: Pattern not found: {pattern}"))?;
                base = Some((ctx.buf.offset_to_line(m.start) + 1) as isize);
            }
            Some(c) if c.is_ascii_digit() => {
                let mut n: isize = 0;
                while let Some(&c) = chars.peek() {
                    if let Some(d) = c.to_digit(10) {
                        n = n.saturating_mul(10).saturating_add(d as isize);
                        chars.next();
                    } else {
                        break;
                    }
                }
                base = Some(n);
            }
            _ => {}
        }
        let mut value = base.unwrap_or((cursor_line + 1) as isize);
        loop {
            match chars.peek().copied() {
                Some('+') => {
                    chars.next();
                    let mut n: isize = 0;
                    let mut any = false;
                    while let Some(&c) = chars.peek() {
                        if let Some(d) = c.to_digit(10) {
                            n = n.saturating_mul(10).saturating_add(d as isize);
                            chars.next();
                            any = true;
                        } else {
                            break;
                        }
                    }
                    value = value.saturating_add(if any { n } else { 1 });
                }
                Some('-') => {
                    chars.next();
                    let mut n: isize = 0;
                    let mut any = false;
                    while let Some(&c) = chars.peek() {
                        if let Some(d) = c.to_digit(10) {
                            n = n.saturating_mul(10).saturating_add(d as isize);
                            chars.next();
                            any = true;
                        } else {
                            break;
                        }
                    }
                    value = value.saturating_sub(if any { n } else { 1 });
                }
                _ => break,
            }
        }
        if chars.next().is_some() {
            return Err(E16.to_owned());
        }
        if value < 0 {
            return Err(E16.to_owned());
        }
        Ok(value as usize)
    }

    /// `:{range}m{address}` / `:{range}t{address}` — move / copy the range's
    /// lines to below the destination line (ex_copymove / do_move /
    /// ex_copy). The cursor lands on the last moved / copied line, first
    /// non-blank.
    fn ex_copymove(
        &mut self,
        ctx: &mut Ctx,
        (first, last): (usize, usize),
        dest_str: &str,
        copy: bool,
        _line: &str,
    ) {
        let count = ctx.buf.line_count();
        let last = last.min(count.saturating_sub(1));
        let first = first.min(last);
        let dest0 = match self.parse_dest_address(ctx, dest_str) {
            Ok(d) if d <= count => d,
            // an in-range-looking address past the buffer is E16 too
            Ok(_) => {
                self.report_error(ctx, "E16: Invalid range");
                return;
            }
            Err(msg) => {
                self.report_error(ctx, &msg);
                return;
            }
        };
        let line1 = first + 1;
        let line2 = last + 1;
        let block_len = last - first + 1;
        if !copy {
            if dest0 >= line1 && dest0 < line2 {
                self.report_error(ctx, "E134: Cannot move a range of lines into itself");
                return;
            }
            if dest0 == line1 - 1 || dest0 == line2 {
                // nothing moves — vim still parks the cursor as if it did
                let target = if dest0 >= line1 {
                    dest0
                } else {
                    dest0 + block_len
                };
                let line = target.saturating_sub(1).min(ctx.buf.last_line());
                self.cursor.offset = ctx.buf.first_non_blank(line);
                self.cursor.desired_col = None;
                return;
            }
        }
        // Byte surgery over the AFFECTED REGION only: the block plus the
        // insertion-point neighborhood. The old path cloned EVERY line and
        // `edit_replace(0..buf.len())`'d the whole buffer — moving 3 lines in
        // a 100k-line buffer rewrote all of it (and dragged every stored
        // offset through the adjust path). Outside the region nothing
        // changes, so the replace span shrinks to
        // `[line_start(a) .. line_range(b).end]`. The insertion point is
        // BEFORE 0-based line `dest0` (`dest0 == count` = the very bottom).
        let a = first.min(dest0);
        let b = last.max(dest0.saturating_sub(1)).min(count - 1);
        let region_start = ctx.buf.line_start(a);
        let region_end = ctx.buf.line_range(b).end;
        // does the region's LAST line carry its newline? (a line before the
        // buffer end always does; the buffer's final line only when the text
        // ends with one)
        let had_nl = if b < count - 1 {
            true
        } else {
            region_end > region_start && ctx.buf.char_at(region_end - 1) == Some('\n')
        };
        let mut region_lines: Vec<String> = (a..=b).map(|l| ctx.buf.line_content(l)).collect();
        let block: Vec<String> = region_lines[first - a..=last - a].to_vec();
        if copy {
            let at = (dest0 - a).min(region_lines.len());
            for (i, bl) in block.into_iter().enumerate() {
                region_lines.insert(at + i, bl);
            }
        } else {
            region_lines.drain(first - a..=last - a);
            let idx = if dest0 <= first {
                dest0 - a
            } else {
                dest0 - a - block_len
            };
            let idx = idx.min(region_lines.len());
            for (i, bl) in block.into_iter().enumerate() {
                region_lines.insert(idx + i, bl);
            }
        }
        let mut new_text = region_lines.join("\n");
        if had_nl {
            new_text.push('\n');
        }
        self.begin_edit();
        self.edit_replace(ctx, region_start..region_end, &new_text);
        self.end_edit(ctx);
        let target = if copy {
            dest0 + block_len
        } else if dest0 >= line1 {
            dest0
        } else {
            dest0 + block_len
        };
        let line = target.saturating_sub(1).min(ctx.buf.last_line());
        self.cursor.offset = ctx.buf.first_non_blank(line);
        self.cursor.desired_col = None;
        self.bump(ctx);
        ctx.host.changed();
        self.commit_change_record();
        if copy {
            self.msgmore(ctx, block_len as isize);
        } else if block_len > 2 {
            ctx.host.status_message(&format!("{block_len} lines moved"));
        }
    }

    /// `:{range}>[count]` / `:{range}<[count]` — shift the range's lines
    /// right / left by one `'shiftwidth'` each (repeated `>`/`<` chars = the
    /// shift AMOUNT, a numeric count re-anchors the range like `:d`). The
    /// cursor lands on the last shifted line's first non-blank.
    // range + shift direction + shift amount + count + line flags are all
    // distinct parse results; bundling them into a struct would only move
    // the same fields to another definition.
    #[allow(clippy::too_many_arguments)]
    fn ex_shift(
        &mut self,
        ctx: &mut Ctx,
        raw_range: Option<(usize, usize)>,
        right: bool,
        amount: usize,
        count_str: &str,
        flags: &str,
        _line: &str,
    ) {
        let count = if count_str.is_empty() {
            0usize
        } else {
            match count_str.parse::<usize>() {
                Ok(0) => {
                    self.report_error(ctx, "E939: Positive count required");
                    return;
                }
                Ok(n) => n,
                Err(_) => usize::MAX,
            }
        };
        let base = raw_range.unwrap_or_else(|| {
            let c = ctx.buf.offset_to_line(self.cursor.offset);
            (c, c)
        });
        let (first, last) = Self::reanchor_range(ctx.buf, base, count);
        let (first, last) = Self::clamp_range(ctx.buf, (first, last));
        self.begin_edit();
        for line in first..=last {
            for _ in 0..amount {
                crate::ops::shift_line(self, ctx, line, right);
            }
        }
        self.end_edit(ctx);
        self.cursor.offset = ctx.buf.first_non_blank(last);
        self.cursor.desired_col = None;
        self.bump(ctx);
        ctx.host.changed();
        self.commit_change_record();
        if !flags.is_empty() {
            let number = flags.contains('#');
            let list = flags.contains('l');
            let text = Self::render_print_line(&ctx.buf.line_content(last), last, number, list);
            ctx.host.status_message(&text);
        }
    }

    /// `:set` with space-separated items: `name`, `noname`, `name!`,
    /// `name=value`, `name?` (report the current value on the status
    /// channel). Stops at the first unknown item (bell).
    /// `:set {arg}...` — booleans (`name`/`no{name}`/`inv{name}`/`name!`),
    /// numerics (`name=value` with vim_str2nr literals, `name+=v`/`-=`/`^=`
    /// arithmetic), queries (`name?`) and resets (`name&`).
    fn ex_set(&mut self, ctx: &mut Ctx, args: &str) {
        // `:set all` lists every option like the bare `:set` (audit A12 —
        // the old path read "all" as an unknown option name and E518'd);
        // `:set all&` RESETS every option to its default (vim 9.1 probe,
        // audit8 A-2 — the engine used to LIST here too)
        if args.trim() == "all&" {
            self.options.reset_all();
            self.search.matches_generation = None;
            self.search.matches_pattern = None;
            return;
        }
        if args.trim() == "all" {
            for text in self.options.describe_all() {
                ctx.host.status_message(&text);
            }
            return;
        }
        if args.is_empty() {
            // vim lists all options here — report ours line by line
            for line in self.options.describe_all() {
                ctx.host.status_message(&line);
            }
            return;
        }
        let mut applied = false;
        let mut search_rules_changed = false;
        // vim reads the question mark with or WITHOUT whitespace before it
        // (`:set ts?` and `:set ts ?` both query — probe 9.1) and shows a
        // bare numeric name's value (`:set ts` → `tabstop=4`). Fold the
        // spaced form onto the name up front so one query path serves all
        // three spellings; the old parser belled on `ts ?` and dropped the
        // rest of the line.
        let tokens = Self::fold_set_query_words(args);
        for arg in &tokens {
            let arg = arg.as_str();
            // a `"` starts a comment to end of line (vim: `:set ts=4 " note`
            // sets quietly); stop parsing so the words after it don't error
            if arg.starts_with('"') {
                break;
            }
            // 'modifiable' lives on the engine (it gates the whole edit path,
            // not just one code path) rather than in `Options`, so it cannot
            // ride the generic table below — serve `ma`/`noma`/`invma`/`ma?`
            // here and let everything else fall through.
            if let Some(what) = Self::parse_modifiable_arg(arg) {
                self.apply_modifiable_arg(ctx, what);
                applied = true;
                continue;
            }
            // `name?` is a query: report and move on, values untouched. An
            // unknown name gets vim's E518 like every other misspelling.
            if let Some(stem) = arg.strip_suffix('?') {
                // a `?` query does not count as "applied" (vim keeps the
                // previous 'hlsearch' preview for a pure listing)
                self.report_set_query(ctx, stem, arg);
                if self.ex_error {
                    break;
                }
                continue;
            }
            match self.apply_set_token(ctx, arg) {
                Ok(None) => {}
                Ok(Some(changed_search_rule)) => {
                    applied = true;
                    search_rules_changed |= changed_search_rule;
                }
                // An error stops the REST of the line but must not skip the
                // bookkeeping for the tokens that DID apply: vim's
                // `:set noic wrap` leaves 'ignorecase' off and re-renders
                // hlsearch before reporting E518 for `wrap` (a `return`
                // here skipped both — the ledger's "`:set` partly
                // succeeding" open item).
                Err(()) => break,
            }
        }
        // search options (ic/isd/…) change how the next scan must run: drop
        // the cached match list so `n` re-scans under the new options — and
        // re-publish the LIVE highlights under the new rules (vim: `:set
        // noic` immediately re-renders the hlsearch match set)
        if applied {
            self.search.matches_generation = None;
            self.search.matches_pattern = None;
        }
        if search_rules_changed {
            if let Some(pattern) = self.search.pattern.clone() {
                let matches = search::all_matches(self, ctx.buf, &pattern);
                self.search.last_matches = matches.clone();
                self.search.matches_generation = Some(self.edit_generation);
                self.search.matches_pattern = Some(pattern);
                if self.options.hlsearch {
                    ctx.host.set_search_highlights(
                        &crate::search::published_highlights(&matches, None),
                        None,
                    );
                } else {
                    ctx.host.set_search_highlights(&[], None);
                }
            }
        }
    }

    /// `:map`-family verb body. `spelling` is the matched command word,
    /// `classes` the modes it covers, `noremap` the `:noremap` half.
    ///
    /// Two forms: `lhs rhs` installs (angle notation and `<Leader>` both
    /// parse), bare `:map` is vim's LISTING ("No mapping found" — the engine
    /// keeps no listing text, and a silent no-op would hide typos).
    /// `:unmap` takes only the LHS; a missing mapping is vim's E31.
    fn ex_map(
        &mut self,
        ctx: &mut Ctx,
        spelling: &str,
        classes: &[ModeClass],
        noremap: bool,
        rest: &str,
    ) {
        let unmap = spelling.ends_with("unmap");
        let mut arg = rest;
        if let Some(after) = arg.strip_prefix('!') {
            arg = after.trim_start();
        }
        if arg.trim().is_empty() {
            if unmap {
                self.report_error(ctx, "E471: Argument required");
            } else {
                ctx.host.status_message("No mapping found");
            }
            return;
        }
        // the LHS ends at the first space/TAB; the rest (trimmed) is the RHS
        let (lhs, rhs) = match arg.find([' ', '\t']) {
            Some(i) => (&arg[..i], arg[i + 1..].trim_start()),
            None => (arg, ""),
        };
        let lhs = Self::resolve_leader(lhs);
        if lhs.trim().is_empty() {
            self.report_error(ctx, "E474: Invalid argument");
            return;
        }
        if unmap {
            let mut found = false;
            for &class in classes {
                found |= self.keymaps.unmap_str(class, &lhs);
            }
            if !found {
                self.report_error(ctx, &format!("E31: No such mapping: {lhs}"));
            }
            return;
        }
        if rhs.is_empty() {
            self.report_error(ctx, "E471: Argument required");
            return;
        }
        let rhs = Self::resolve_leader(rhs);
        for &class in classes {
            self.keymaps.map_str_noremap(class, &lhs, &rhs, noremap);
        }
    }

    /// `:iabbrev [lhs rhs]` / `:iunabbrev lhs` (+ the `:ia`/`:iuna`
    /// prefixes vim accepts). Abbreviation commands carry no `EX_BANG`, so a
    /// `!` is E477; bare `:iabbrev` lists nothing (same rule as
    /// [`Self::ex_map`]).
    fn ex_abbrev(&mut self, ctx: &mut Ctx, spelling: &str, unmap: bool, rest: &str) {
        if rest.starts_with('!') {
            self.report_error(ctx, &format!("E477: No ! allowed: {spelling}{rest}"));
            return;
        }
        let arg = rest;
        if arg.trim().is_empty() {
            if unmap {
                self.report_error(ctx, "E474: Invalid argument");
            } else {
                ctx.host.status_message("No abbreviation found");
            }
            return;
        }
        let (lhs, rhs) = match arg.find([' ', '\t']) {
            Some(i) => (&arg[..i], arg[i + 1..].trim_start()),
            None => (arg, ""),
        };
        if unmap {
            if !self.remove_abbrev(lhs) {
                self.report_error(ctx, &format!("E24: No such abbreviation: {lhs}"));
            }
            return;
        }
        if rhs.is_empty() {
            self.report_error(ctx, "E471: Argument required");
            return;
        }
        self.define_abbrev(lhs.to_owned(), rhs.to_owned());
    }

    /// Resolve `<Leader>`/`<LocalLeader>` in a mapping side. The rc parser
    /// (`config.rs::parse_with_leader`) substitutes from `let mapleader`;
    /// the runtime verbs have no such variable, so both take vim's default
    /// `\`.
    fn resolve_leader(seq: &str) -> String {
        let leader = Key::char('\\');
        crate::key::parse_key_sequence(seq)
            .into_iter()
            .map(|k| match &k.kind {
                KeyKind::Named(n) if n == "leader" || n == "localleader" => leader.clone(),
                _ => k,
            })
            .map(|k| k.notation())
            .collect()
    }

    /// `:set` argument tokenizing: split on whitespace, but fold a spaced
    /// question mark onto the preceding name (`:set ts ?` reads as `ts?`,
    /// like vim — 9.1 probe). A stray `?` with no name before it stays its
    /// own token so the unknown-option path reports it.
    fn fold_set_query_words(args: &str) -> Vec<String> {
        let mut tokens: Vec<String> = Vec::new();
        for tok in args.split_whitespace() {
            if tok == "?" {
                match tokens.last_mut() {
                    Some(prev) if !prev.ends_with('?') => prev.push('?'),
                    _ => tokens.push(tok.to_owned()),
                }
            } else {
                tokens.push(tok.to_owned());
            }
        }
        tokens
    }

    /// One `:set` token. `Ok(None)` = handled (query or reset) without
    /// changing an option; `Ok(Some(changed))` = applied (and whether the
    /// search-matching rules changed); `Err(())` = an error was already
    /// reported and the rest of the line must not run.
    fn apply_set_token(&mut self, ctx: &mut Ctx, arg: &str) -> Result<Option<bool>, ()> {
        // both negation spellings ride the search-rule cache drop (`:set
        // invic` must re-render highlights like `:set noic`). Only vim's
        // real spellings count; the old list had a phantom `isc` and missed
        // `scs`, so `:set scs` changed the matching rule silently.
        let name = arg
            .trim_end_matches(['!', '?', '='])
            .split('=')
            .next()
            .unwrap_or(arg);
        let name = name
            .strip_prefix("no")
            .or_else(|| name.strip_prefix("inv"))
            .unwrap_or(name);
        let search_rule = matches!(
            name,
            "ic" | "ignorecase" | "scs" | "smartcase" | "hls" | "hlsearch"
        );
        if let Some(name) = arg.strip_suffix('!') {
            return match self.options.bool_option(name) {
                Some(current) if self.options.set_boolean(name, !current) => Ok(Some(search_rule)),
                // `:set ts!` / `:set foo!`: not a toggleable boolean →
                // vim's E518, quoting the typed token
                _ => {
                    self.unknown_set_option(ctx, arg)?;
                    unreachable!("unknown_set_option always fails")
                }
            };
        }
        if let Some(name) = arg.strip_prefix("inv") {
            // `:set inv{name}` is the toggle's prefix spelling (`:h :set
            // inv`). Only a REAL boolean answers: `invts` stays unknown, so
            // the prefix is probed through bool_option, not stripped blindly.
            return match self.options.bool_option(name) {
                Some(current) if self.options.set_boolean(name, !current) => Ok(Some(search_rule)),
                _ => self.unknown_set_option(ctx, arg),
            };
        }
        if let Some(name) = arg.strip_prefix("no") {
            return if self.options.set_boolean(name, false) {
                Ok(Some(search_rule))
            } else {
                self.unknown_set_option(ctx, arg)
            };
        }
        if let Some((name, op, operand)) = crate::options::split_set_operator(arg) {
            // `ts+=4` / `ts-=2` / `ts^=8` — option.c do_set's operator forms;
            // the rc parser routes the same shapes into
            // [`crate::config::Setting::Arithmetic`]. An unknown name falls
            // to the shared E518 below with the FULL arg quoted.
            if self.options.is_value_option(name) || self.options.bool_option(name).is_some() {
                return match self.options.apply_set_operator(name, op, operand, arg) {
                    Ok(()) => Ok(Some(search_rule)),
                    Err(message) => {
                        self.report_error(ctx, &message);
                        Err(())
                    }
                };
            }
            return self.unknown_set_option(ctx, arg);
        }
        if let Some((name, value)) = arg.split_once('=') {
            // A KNOWN numeric option with a bad value reports vim's
            // option-specific error (E521 bad syntax / E487 negative or zero
            // / E474 past the ceiling) from `set_value`; E518 stays reserved
            // for unknown names. `set_value` owns the whole grammar (sign +
            // digits, whole string).
            if self.options.is_value_option(name) {
                return match self.options.set_value(name, value) {
                    Ok(()) => Ok(Some(search_rule)),
                    Err(message) => {
                        self.report_error(ctx, &message);
                        Err(())
                    }
                };
            }
            return self.unknown_set_option(ctx, arg);
        }
        if let Some(name) = arg
            .strip_suffix("&vim")
            .or_else(|| arg.strip_suffix("&vi"))
            .or_else(|| arg.strip_suffix('&'))
        {
            // `:set ts&` (and `ts&vim`/`ts&vi`) resets to the option's
            // default; booleans reset through their own defaults (`:set ic&`
            // used to E518).
            return Ok(
                (self.options.reset_value(name) || self.options.reset_boolean(name))
                    .then_some(search_rule),
            );
        }
        if self.options.is_value_option(arg) {
            // `:set ts` (no value, no `?`) QUERIES a numeric option in vim.
            self.report_set_query(ctx, arg, arg);
            return Ok(None);
        }
        if self.options.set_boolean(arg, true) {
            return Ok(Some(search_rule));
        }
        self.unknown_set_option(ctx, arg)
    }

    /// `:set {name}?` — report the live value, or E518 quoting `typed` for an
    /// unknown name. `name` is the stem `describe` resolves (`noic?` queries
    /// as `noic`).
    fn report_set_query(&mut self, ctx: &mut Ctx, name: &str, typed: &str) {
        // `describe` resolves the `no`/`?` prefixes itself; the unknown arm
        // quotes the WHOLE typed token like vim (`E518: Unknown option:
        // nofoo?`, not the stripped `nofoo`).
        match self.options.describe(name) {
            Some(text) => ctx.host.status_message(&text),
            None => {
                let _ = self.unknown_set_option(ctx, typed);
            }
        }
    }

    /// vim's `E518: Unknown option: {arg}`, reported on the message channel
    /// so the rest of the `:set` line does not run. Returns the `Err(())`
    /// the option parsers propagate.
    fn unknown_set_option(&mut self, ctx: &mut Ctx, arg: &str) -> Result<Option<bool>, ()> {
        self.report_error(ctx, &format!("E518: Unknown option: {arg}"));
        Err(())
    }

    /// `'modifiable'` lives on the engine, not in [`crate::options::Options`],
    /// so `:set` serves its `ma`/`noma`/`invma`/`ma?`/`ma&` grammar here.
    fn apply_modifiable_arg(&mut self, ctx: &mut Ctx, what: ModifiableArg) {
        match what {
            ModifiableArg::Query => ctx.host.status_message(if self.modifiable {
                "modifiable"
            } else {
                "nomodifiable"
            }),
            ModifiableArg::Set(on) => self.set_modifiable(on),
            ModifiableArg::Toggle => self.set_modifiable(!self.modifiable),
            ModifiableArg::Reset => self.set_modifiable(true),
        }
    }
}

#[cfg(test)]
mod scan_unescaped_tests {
    use super::VimState;

    #[test]
    fn reports_the_shortest_unescaped_terminator_including_it() {
        assert_eq!(VimState::scan_unescaped("ab/cd", '/'), Some(3));
        // a backslash quotes the next char, so `\/` is not a terminator
        assert_eq!(VimState::scan_unescaped("a\\/b/c", '/'), Some(5));
        // a trailing escape quotes nothing, and there is no terminator left
        assert_eq!(VimState::scan_unescaped("a\\/", '/'), None);
        assert_eq!(VimState::scan_unescaped("", '/'), None);
        // multibyte before the delimiter: the length is in BYTES
        assert_eq!(VimState::scan_unescaped("中/尾", '/'), Some(4));
        assert_eq!(VimState::scan_unescaped("a?b", '?'), Some(2));
    }
}
