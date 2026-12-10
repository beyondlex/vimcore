//! Search: `/` `?` `n` `N` `*` `#`, incremental highlighting.
//!
//! Patterns use Rust `regex` syntax, which covers common vim "magic" patterns
//! (documented divergence: `\bsomething` style lookarounds follow RE2 rules).

use crate::buffer::VimBuffer;
use crate::state::{Ctx, VimState};
use crate::word::{self, is_word_char};
use regex::{Regex, RegexBuilder};
use std::ops::Range;

#[derive(Debug)]
pub struct SearchState {
    pub pattern: Option<String>,
    pub forward: bool,
    /// The active search offset (`/pat/e+2`) — reapplied by `n`/`N` like
    /// vim (`:h search-offset`; audit F3).
    pub offset: Option<SearchOffset>,
    /// The match under the cursor for `n`/`N` stepping.
    pub last_matches: Vec<Range<usize>>,
    /// The range `gn`/`dgn` last selected, for the operator span.
    pub(crate) last_found_match: Option<Range<usize>>,
    /// Buffer edit generation `last_matches` was computed at. Every edit
    /// funnels through `VimState::edit_*` (or engine-driven undo/redo), which
    /// bumps the generation, so consecutive `n`/`N` keystrokes walk the
    /// cached list instead of re-scanning the buffer per keypress. An empty
    /// `last_matches` is never trusted from the cache: `:noh` empties it
    /// without an edit, and `n` must still jump (and re-arm highlights).
    pub matches_generation: Option<u64>,
    /// The pattern `last_matches` was computed for. The cache key is the
    /// PAIR with [`Self::matches_generation`]: an Ex range address
    /// (`:1,/foo/`) swaps `pattern` without an edit, so a generation-only
    /// check would answer `n` from the previous pattern's match list.
    pub matches_pattern: Option<String>,
    /// Memoized forms of [`compile`]: recently compiled patterns with the
    /// effective case-insensitivity each was built with, most recent first.
    ///
    /// WHY: compiling costs 7-700 us while a scan of a normal buffer is
    /// microseconds, and the engine re-derives the SAME pattern on every
    /// incsearch keystroke, every `n`/`N` cache miss and every hlsearch
    /// refresh — pure repeated cost. Several entries (not just the current
    /// pattern) because a prompt edits the pattern in place: typing then
    /// backspacing walks `foo` → `fo` → `foo` again, and `*`/`#` alternates
    /// with the typed pattern. The list is capped at [`MAX_COMPILED`] so a
    /// long session of distinct searches cannot grow the state; the cache is
    /// dropped with the search state, so it never outlives the pattern set it
    /// belongs to.
    ///
    /// The case flag rides IN the key because it is part of `compile()`'s
    /// input: `ignorecase`/`smartcase` (or an inline `\c`/`\C`) can flip for
    /// one and the same pattern text, and reusing a regex compiled under the
    /// other setting would search with the wrong case rules.
    ///
    /// A lock rather than a plain field because [`all_matches`] reaches it
    /// through `&VimState` (a signature its callers depend on), and a
    /// `Mutex` — unlike `RefCell` — keeps the search state `Send + Sync` for
    /// hosts that move the engine between threads. Uncontended it is tens of
    /// nanoseconds against that 7-700 us compile. `Debug` is manual (a derived
    /// one would dump the whole program automaton) and `PartialEq` compares the
    /// visible fields only: the memo is not state.
    compiled: std::sync::Mutex<Vec<CompiledPattern>>,
}

/// How many compiled patterns [`SearchState`] memoizes. Small and fixed: the
/// working set is the current pattern plus the handful a prompt walks through,
/// and every entry pins a compiled automaton.
pub const MAX_COMPILED: usize = 8;

/// [`SearchState::compiled`] entry: a regex paired with the pattern text and
/// case mode it was built from.
#[derive(Clone)]
struct CompiledPattern {
    pattern: String,
    case_insensitive: bool,
    re: Regex,
}

impl std::fmt::Debug for CompiledPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledPattern")
            .field("pattern", &self.pattern)
            .field("case_insensitive", &self.case_insensitive)
            .finish_non_exhaustive()
    }
}

impl PartialEq for SearchState {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
            && self.forward == other.forward
            && self.offset == other.offset
            && self.last_matches == other.last_matches
            && self.last_found_match == other.last_found_match
            && self.matches_generation == other.matches_generation
            && self.matches_pattern == other.matches_pattern
    }
}

impl Clone for SearchState {
    fn clone(&self) -> Self {
        SearchState {
            pattern: self.pattern.clone(),
            forward: self.forward,
            offset: self.offset,
            last_matches: self.last_matches.clone(),
            last_found_match: self.last_found_match.clone(),
            matches_generation: self.matches_generation,
            matches_pattern: self.matches_pattern.clone(),
            // a copy of the memo, not a shared list: two states that are
            // allowed to diverge must not start writing through one cache
            compiled: std::sync::Mutex::new(self.compiled_snapshot()),
        }
    }
}

impl SearchState {
    /// A snapshot of the memoized regexes, for cloning.
    fn compiled_snapshot(&self) -> Vec<CompiledPattern> {
        self.compiled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The memoized patterns as `(pattern text, effective case-insensitivity)`,
    /// most recently used first.
    ///
    /// Read-only and cheap enough for a keystroke-rate call: it exists so a
    /// caller (or a test) can verify the memo's KEY is that pair rather than the
    /// pattern text alone, and that its size stays bounded by
    /// [`MAX_COMPILED`] — the two properties that make a repeated pattern
    /// compile once without ever answering from a regex built under a different
    /// case mode.
    pub fn compiled_memo(&self) -> Vec<(String, bool)> {
        self.compiled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|e| (e.pattern.clone(), e.case_insensitive))
            .collect()
    }
}

impl Default for SearchState {
    fn default() -> Self {
        SearchState {
            pattern: None,
            forward: true,
            offset: None,
            last_matches: Vec::new(),
            last_found_match: None,
            matches_generation: None,
            matches_pattern: None,
            compiled: std::sync::Mutex::new(Vec::new()),
        }
    }
}

/// Parsed `/pat/{offset}` tail: which match end anchors the cursor, a
/// CHARACTER shift from that anchor and a LINE shift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchOffset {
    pub anchor: OffsetAnchor,
    /// Characters to move from the anchor (`/pat/e2`, `/pat/s-2` — the
    /// count after a letter anchor counts CHARS, audit F5; the bare `e`
    /// parks ON the last char, encoded as -1 from the exclusive end).
    pub char_shift: i64,
    /// Lines to shift from the match line (`/pat/+2`, bare `2` — audit F5;
    /// the old parser folded the letter counts in here).
    pub line_shift: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OffsetAnchor {
    /// `s`/`b`: start of the match
    Start,
    /// `e`: the match's LAST CHARACTER (`m.end - 1` — vim parks the cursor
    /// ON the final char; the exclusive end byte itself is one past it)
    End,
}

/// Parse the offset tail of a search (`:h search-offset`): `e[+-N]`/`s[+-N]`/
/// `b[+-N]` anchor at the match end/start with a CHARACTER shift, a bare
/// `[+-]N`/`N` is a LINE shift from the match line. Returns None on a
/// malformed tail.
pub fn parse_search_offset(spec: &str) -> Option<SearchOffset> {
    let mut anchor: Option<OffsetAnchor> = None;
    let mut rest = spec;
    match spec.chars().next() {
        Some('e') => {
            anchor = Some(OffsetAnchor::End);
            rest = &spec[1..];
        }
        Some('s') | Some('b') => {
            anchor = Some(OffsetAnchor::Start);
            rest = &spec[1..];
        }
        Some(c) if c.is_ascii_digit() || c == '+' || c == '-' => {}
        _ => return None,
    }
    let (sign, digits) = match rest.strip_prefix('-') {
        Some(d) => (-1i64, d),
        None => match rest.strip_prefix('+') {
            Some(d) => (1i64, d),
            None => (1i64, rest),
        },
    };
    let mut char_shift = 0i64;
    let mut line_shift = 0i64;
    match anchor {
        Some(_) => {
            char_shift = if digits.is_empty() {
                if rest.is_empty() {
                    // bare letter: `e` parks ON the match's last char (the
                    // exclusive end byte minus one — the offset_target side
                    // does the -1); `b`/`s` at the start
                    0
                } else {
                    // a bare sign counts one char
                    sign
                }
            } else {
                sign * digits.parse::<i64>().ok()?
            };
        }
        None => {
            line_shift = if digits.is_empty() {
                if rest.is_empty() {
                    0
                } else {
                    sign
                }
            } else {
                sign * digits.parse::<i64>().ok()?
            };
        }
    }
    Some(SearchOffset {
        anchor: anchor.unwrap_or(OffsetAnchor::Start),
        char_shift,
        line_shift,
    })
}

/// The builder recipe with the case mode the options imply — see the private
/// `builder()` for the whole recipe. Never fails to construct; only
/// `.build()` can reject a bad pattern.
///
/// No in-crate caller needs the unbuilt form: every search/`:s` path goes
/// through [`compiled_with`], which applies the same recipe and memoizes the
/// regex. Kept public as the builder-level entry point for hosts that must
/// tweak a flag the memoized key does not cover (an override there would make
/// two different automata share one memo key — see [`compiled_with`]).
pub fn compile(vim: &VimState, pattern: &str) -> RegexBuilder {
    builder(pattern, vim.options.case_insensitive_for(pattern))
}

/// vim's inline case flags (`:h /string`): `\c` makes the WHOLE pattern
/// case-insensitive, `\C` case-sensitive.
///
/// The NFA compiler collects them into `regflags` while walking the pattern
/// (`src/regexp_nfa.c` `nfa_regmatch`'s escape arm — `case Magic('c'):
/// regflags |= RF_ICASE` / `case Magic('C'): regflags |= RF_NOICASE`) and the
/// matcher then OVERRULES the option-derived mode (`regexp_nfa.c` "If pattern
/// contains \c or \C: overrule value of rex.reg_ic"). The two flags are
/// separate bits and `\c` is tested FIRST, so when both appear `\c` wins
/// regardless of order — 9.1 oracle, `:set noic` on `Alpha\nbeta`:
/// `/ALPHA\c` matches, `/ALPHA\C` does not, and both `/ALPHA\c\C` and
/// `/ALPHA\C\c` match.
///
/// Two shapes are NOT flags: a doubled backslash (`a\\c` is literal
/// backslash + `c` — the escape consumes the following backslash, oracle
/// `/a\\c` on `a\cb` does not match `ACB`), and anything inside a bracket set
/// (`[x\c]` behaves exactly like `[xc]`, so it stays case-sensitive).
///
/// Returns `None` when the pattern carries neither flag.
pub fn inline_case_flag(pattern: &str) -> Option<bool> {
    inline_case_pattern(pattern).map(|(_, forced)| forced)
}

/// The single scan behind both [`inline_case_flag`] and the stripped pattern
/// handed to RE2: walk the pattern once, removing the `\c`/`\C` escapes that
/// sit outside a bracket set and remembering the case mode they force.
///
/// Escapes are consumed as a unit, so `\[` is a literal bracket (it must not
/// open a set, or a later `\c` would look "inside" and survive into RE2,
/// which rejects it) and `\\c` is a literal backslash plus `c`. Inside a set
/// the flag bytes are left alone — RE2 then reports its own escape error,
/// the documented search-dialect divergence.
///
/// Returns `None` when neither flag appears (callers skip the allocation).
fn inline_case_pattern(pattern: &str) -> Option<(String, bool)> {
    let mut in_class = false;
    // a `]` (or `^` before it) directly after `[` is a literal class member,
    // not the terminator: `[]]` is a class containing `]`
    let mut class_first = false;
    let mut insensitive = false;
    let mut sensitive = false;
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                None => out.push('\\'),
                Some(next) => match next {
                    'c' if !in_class => insensitive = true,
                    'C' if !in_class => sensitive = true,
                    _ => {
                        out.push('\\');
                        out.push(next);
                    }
                },
            }
            class_first = false;
            continue;
        }
        if !in_class {
            if c == '[' {
                in_class = true;
                class_first = true;
            }
        } else if class_first && (c == '^' || c == ']') {
            // a leading `^` keeps the "literal `]` may follow" state; a
            // leading `]` IS a literal member (`[]]` closes at the second)
            class_first = c == '^';
        } else {
            class_first = false;
            if c == ']' {
                in_class = false;
            }
        }
        out.push(c);
    }
    if insensitive {
        Some((out, true))
    } else if sensitive {
        Some((out, false))
    } else {
        None
    }
}

/// The whole builder recipe: a pattern plus the case mode is all that varies, so
/// both [`compile`] and the memo go through here and a cached regex is, by
/// construction, the same automaton a fresh compile would yield.
///
/// This is also where the inline `\c`/`\C` flags are applied, so that ONE
/// place serves every caller (prompt search, `n`/`N`, hlsearch, `:g`, `:s`):
/// the flag is stripped from the text RE2 sees — RE2 rejects `\c` outright, so
/// an unstripped pattern used to fail to compile and report a search miss —
/// and it overrides the caller's case mode. Stripping keeps the derived mode a
/// pure function of the raw pattern text, which is what makes the
/// [`compiled_with`] memo key sound: the same raw pattern always yields the
/// same automaton.
///
/// Inside a bracket set the flag bytes are left ALONE, so RE2 reports its own
/// "unrecognized escape" error there where vim would read a literal `c`
/// (documented divergence: the engine's RE2 search dialect).
fn builder(pattern: &str, case_insensitive: bool) -> RegexBuilder {
    let stripped;
    let (text, case_insensitive) = match inline_case_pattern(pattern) {
        None => (pattern, case_insensitive),
        Some((text, forced)) => {
            stripped = text;
            (stripped.as_str(), forced)
        }
    };
    let mut builder = RegexBuilder::new(text);
    builder.case_insensitive(case_insensitive).multi_line(true);
    builder
}

/// [`compile`]'s builder plus `.build()`, using the case mode the options imply.
fn compiled(vim: &VimState, pattern: &str) -> Result<Regex, regex::Error> {
    compiled_with(vim, pattern, vim.options.case_insensitive_for(pattern))
}

/// The memoized form of [`compile`] with the case mode supplied by the caller
/// instead of read from the options.
///
/// This is the memo's real key: the pattern text plus the one flag
/// [`compile`] varies by. It is public because `:s` derives that flag from its
/// own `i`/`I` flags rather than from `ignorecase`/`smartcase`, so it needs the
/// same cache under a different key. A caller may use it only where [`compile`]
/// is the whole builder recipe — any further per-call builder override would
/// make two different regexes share one key and answer a scan with the wrong
/// automaton.
///
/// An entry is reused only when BOTH the pattern text and the case mode match,
/// and a hit moves to the front of the list so the working set survives. A
/// pattern that fails to compile is never cached, so an invalid pattern reports
/// the same error as before the cache existed (callers see `Err`, and
/// [`all_matches`] still yields an empty list).
pub fn compiled_with(
    vim: &VimState,
    pattern: &str,
    case_insensitive: bool,
) -> Result<Regex, regex::Error> {
    // A poisoned lock still guards a valid list: the only way to poison it is
    // a panic on another thread mid-assignment, and silently losing the memo
    // beats panicking inside a keystroke handler.
    let mut memo = vim
        .search
        .compiled
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(i) = memo
        .iter()
        .position(|e| e.pattern == pattern && e.case_insensitive == case_insensitive)
    {
        if i > 0 {
            let hit = memo.remove(i);
            let re = hit.re.clone();
            memo.insert(0, hit);
            return Ok(re);
        }
        // hand out a clone rather than a guard: the whole-buffer scan that
        // follows must not hold the lock, since a host may re-enter the engine
        // from a callback while it is held
        return Ok(memo[0].re.clone());
    }
    // built from the caller's flag rather than from `compile`, so an explicit
    // case mode cannot be quietly replaced by the option-driven one
    let re = builder(pattern, case_insensitive).build()?;
    memo.insert(
        0,
        CompiledPattern {
            pattern: pattern.to_owned(),
            case_insensitive,
            re: re.clone(),
        },
    );
    memo.truncate(MAX_COMPILED);
    Ok(re)
}

/// Re-scan the whole buffer into `last_matches` unless the cache already
/// covers the current edit generation.
///
/// The generation check is what makes a run of `n`/`N` keystrokes O(1) instead
/// of O(buffer) on large files: every edit bumps `edit_generation` (the
/// `VimState::edit_*` funnels), so the scan reruns exactly once after a change.
/// An empty result IS a valid cache entry at the current generation — `:noh`
/// clears both the list and the generation rather than leaving a stale empty
/// list (see [`SearchState::matches_generation`]).
///
/// Callers borrow `vim.search.last_matches` afterwards, so this refreshes in
/// place instead of returning the list (a returned Vec would clone every match
/// on every keypress).
fn ensure_cached_matches(vim: &mut VimState, buf: &dyn VimBuffer, pattern: &str) {
    if vim.search.matches_generation == Some(vim.edit_generation)
        && vim.search.matches_pattern.as_deref() == Some(pattern)
    {
        return;
    }
    let matches = all_matches(vim, buf, pattern);
    vim.search.matches_generation = Some(vim.edit_generation);
    vim.search.matches_pattern = Some(pattern.to_owned());
    vim.search.last_matches = matches;
}

/// How many match ranges are handed to the host for rendering. A pathological
/// pattern (`/a` on a huge file) can match millions of times; highlighting is
/// cosmetic past a few thousand, so the published set is capped. NAVIGATION is
/// NOT capped: `n`/`N`/`gn` and the `*` word search index into the full list,
/// and a cap there made them wrap early on buffers with more matches than the
/// cap.
pub const MAX_PUBLISHED_HIGHLIGHTS: usize = 10_000;

/// Find all matches of `pattern` (unbounded — see
/// [`MAX_PUBLISHED_HIGHLIGHTS`] for the render-side cap).
pub fn all_matches(vim: &VimState, buf: &dyn VimBuffer, pattern: &str) -> Vec<Range<usize>> {
    let Ok(re) = compiled(vim, pattern) else {
        return Vec::new();
    };

    // NOTE: scanning per-line through the VimBuffer trait was measured at
    // ~20,000x SLOWER than one whole-buffer slice + scan (20k line_range
    // trait calls + allocations dwarf one contiguous memcpy), so the
    // whole-buffer scan stays. For per-edit cost control on huge files,
    // hosts use set_hlsearch_live_update(false) + refresh_highlights.
    let text = buf.slice(0..buf.len());
    let ends_with_newline = text.ends_with('\n');
    let len = text.len();
    re.find_iter(&text)
        .filter(|m| {
            // zero-width matches are real positions for search (`/^$` finds
            // empty lines — vim 9.1), EXCEPT the phantom position after the
            // final newline, which is no line at all
            !(m.is_empty() && ends_with_newline && m.start() == len)
        })
        .map(|m| m.start()..m.end())
        .collect()
}

/// The prefixes of `matches` to publish for rendering, capped at
/// [`MAX_PUBLISHED_HIGHLIGHTS`]. When `current` is past the cap its range is
/// swapped INTO the published slice so the host can still mark it — otherwise
/// a wrapping `n` onto a far match would publish a set that excludes the
/// cursor's own highlight.
pub fn published_highlights<'a>(
    matches: &'a [Range<usize>],
    current: Option<&Range<usize>>,
) -> std::borrow::Cow<'a, [Range<usize>]> {
    if matches.len() <= MAX_PUBLISHED_HIGHLIGHTS {
        return std::borrow::Cow::Borrowed(matches);
    }
    let mut shown = matches[..MAX_PUBLISHED_HIGHLIGHTS].to_vec();
    if let Some(cur) = current {
        if !shown.contains(cur) {
            shown[MAX_PUBLISHED_HIGHLIGHTS - 1] = cur.clone();
        }
    }
    std::borrow::Cow::Owned(shown)
}

/// Record a pattern (from the command line or `*`) and publish highlights.
pub fn set_pattern(vim: &mut VimState, ctx: &mut Ctx, pattern: String, forward: bool) {
    set_pattern_inner(vim, ctx.buf, ctx.host, pattern, forward);
}

/// [`set_pattern`] with split borrows, for callers that already hold `buf`.
pub(crate) fn set_pattern_inner(
    vim: &mut VimState,
    buf: &dyn VimBuffer,
    host: &mut dyn crate::host::VimHost,
    pattern: String,
    forward: bool,
) {
    let matches = all_matches(vim, buf, &pattern);
    vim.search.pattern = Some(pattern.clone());
    vim.search.forward = forward;
    vim.search.last_matches = matches;
    vim.search.matches_generation = Some(vim.edit_generation);
    vim.search.matches_pattern = Some(pattern.clone());
    // vim mirrors every search into `@/` (`<C-r>/` in insert, `:reg`)
    vim.regs().store_search(pattern);
    if vim.options.hlsearch {
        host.set_search_highlights(&published_highlights(&vim.search.last_matches, None), None);
    } else {
        host.set_search_highlights(&[], None);
    }
}

/// Clear highlights (`:noh`).
pub fn clear_highlights(vim: &mut VimState, ctx: &mut Ctx) {
    vim.search.last_matches.clear();
    vim.search.matches_generation = None;
    vim.search.matches_pattern = None;
    ctx.host.set_search_highlights(&[], None);
}

/// Re-publish the hlsearch match set with the match at `start` marked as the
/// CURRENT one — the shared tail of `n`/`N` (which re-arms highlights after a
/// `:noh`) and the prompt-executed jumps. With 'hlsearch' off the host gets
/// the empty set (nothing to mark).
pub fn publish_current_match(vim: &VimState, host: &mut dyn crate::host::VimHost, start: usize) {
    if vim.options.hlsearch {
        let current = vim
            .search
            .last_matches
            .iter()
            .find(|m| m.start == start)
            .cloned();
        host.set_search_highlights(
            &published_highlights(&vim.search.last_matches, current.as_ref()),
            current,
        );
    } else {
        host.set_search_highlights(&[], None);
    }
}

/// The result of a search jump: the landing byte plus whether the accepted
/// scan WRAPPED (`search hit BOTTOM, continuing at TOP`) — the wrap feedback
/// rides with the landing so every caller (`n`/`N`, `*`/`#`, the `/`/`?`
/// prompts) reports it the way vim's do_search does (PTY probe n1: a wrapping
/// `n` shows the message AND beeps).
pub struct SearchLanding {
    pub offset: usize,
    pub wrapped: bool,
}

/// `n` / `N`: move to the next match in `forward` direction (already flipped
/// by the caller for `N`). Also used after `*` and the `/`/`?` prompts.
///
/// vim's acceptance rule (9.1 oracle matrix, 2026-10-08): candidates are
/// scanned in the search direction starting at the match CONTAINING the
/// cursor; a candidate is accepted only when its offset-applied landing
/// strictly ADVANCES the cursor (`/foo` from a match start skips to the
/// next match — landing == origin doesn't count; `/foo/e` accepts the
/// cursor's own match because the `e` anchor moves it to the match end).
/// The scan wraps (`wrapscan`) — an accepted wrap is the one case a landing
/// may sit at/behind the origin, and it beeps like vim (probes n1/F3) —
/// and `count` counts accepted landings.
pub fn jump_to_match(
    vim: &mut VimState,
    buf: &dyn VimBuffer,
    forward: bool,
    count: usize,
) -> Option<SearchLanding> {
    let pattern = vim.search.pattern.clone()?;
    ensure_cached_matches(vim, buf, &pattern);
    let matches = &vim.search.last_matches;
    if matches.is_empty() {
        return None;
    }

    let mut origin = vim.cursor.offset;
    let len = matches.len();
    // first candidate: the match containing the origin (its end past it),
    // else the next match in the direction; when NO match lies ahead the
    // scan WRAPS to the far end ('wrapscan') and that first candidate is
    // already a wrap step
    let (start_idx, first_is_wrap) = if forward {
        match matches.iter().position(|m| m.end > origin) {
            Some(i) => (i, false),
            None => (0, true),
        }
    } else {
        match matches.iter().rposition(|m| m.start <= origin) {
            Some(i) => (i, false),
            None => (len - 1, true),
        }
    };
    let offset = vim.search.offset;
    // The candidate loop below re-derives the offset landing for every match
    // it tests, so the buffer's last line — fixed for the whole jump — is read
    // once here rather than once per candidate.
    let last_line = if offset.is_some_and(|o| o.line_shift != 0) {
        buf.line_count() as i64 - 1
    } else {
        0
    };
    // A huge count degenerates into a bounded number of sequential passes:
    // the acceptance walk is deterministic per pass, so the landing stays
    // defined (and the arithmetic bounded) however large the typed count is
    // (the u64-overflow contract of the round-24 probe).
    //
    // `len * 8 + 8` is the step budget that matters: past the first wrap
    // every remaining candidate is ACCEPTED (the walk's only rejection rule,
    // `!advances && !wrapped`, dies once `wrapped` is true), so `count`
    // effective hops cost at most `len` (first wrap) + count; dividing the
    // budget by `len` converts it into pass count, and `+ 1` covers the
    // partial first pass before any acceptance. Anything beyond the budget
    // re-lands on the same candidate, which is exactly the bounded landing
    // this formula promises.
    let passes = count.max(1).saturating_mul(len.max(1)).min(len * 8 + 8) / len.max(1) + 1;
    let want = count.max(1);
    let mut accepted = 0usize;
    let mut last_accepted: Option<usize> = None;
    let mut any_wrap = false;
    // one full wrap is enough: a second pass re-tests the same candidates
    for pass in 0..passes {
        let step_base = pass * len;
        for step in step_base..step_base + len {
            let (idx, wrapped_raw) = if forward {
                let raw = start_idx + step;
                let i = raw % len;
                (i, raw >= len)
            } else {
                // walk downward with wraparound past index 0
                let off = step % len;
                if off <= start_idx {
                    (start_idx - off, step > start_idx)
                } else {
                    (start_idx + len - off, true)
                }
            };
            let wrapped = wrapped_raw || (step == 0 && first_is_wrap && pass == 0);
            let m = &matches[idx];
            // the offset landing decides acceptance; a match whose landing does
            // not advance (plain search from its own start) is passed over —
            // EXCEPT once the scan has WRAPPED: vim's 'wrapscan' takes the
            // origin match itself when the scan comes around (`n` from the last
            // match lands on the first whatever the direction)
            vim.search.last_found_match = Some(m.clone());
            let landing = offset
                .and_then(|off| offset_target_at(vim, buf, &off, last_line))
                .unwrap_or(m.start);
            let advances = if forward {
                landing > origin
            } else {
                landing < origin
            };
            if !advances && !wrapped {
                continue;
            }
            accepted += 1;
            any_wrap |= wrapped;
            last_accepted = Some(m.start);
            if accepted >= want {
                return Some(SearchLanding {
                    offset: m.start,
                    wrapped: any_wrap,
                });
            }
            // count repeats are SEQUENTIAL searches: the next acceptance is
            // measured from the landing just accepted
            origin = landing;
        }
    }
    last_accepted.map(|offset| SearchLanding {
        offset,
        wrapped: any_wrap,
    })
}

/// vim's wrap feedback for a search jump: the message plus the wrap bell
/// (PTY probes n1/F3: a wrapping `n`/`*` shows "search hit BOTTOM,
/// continuing at TOP" AND beeps).
pub fn report_wrap(host: &mut dyn crate::host::VimHost, forward: bool) {
    if forward {
        host.status_message("search hit BOTTOM, continuing at TOP");
    } else {
        host.status_message("search hit TOP, continuing at BOTTOM");
    }
    host.bell();
}

/// Compute where a search offset lands: anchor at the match start/end, add
/// the CHARACTER shift, then shift LINES from the match line — the line form
/// lands in COLUMN 1 of the shifted line (vim 9.1 probe, audit F6; the old
/// code kept the match column and counted letter anchors as whole lines).
pub fn offset_target(vim: &VimState, buf: &dyn VimBuffer, offset: &SearchOffset) -> Option<usize> {
    // only the LINE form needs the buffer's line count; the character form
    // never consults it, so it is not read for one
    let last_line = if offset.line_shift != 0 {
        buf.line_count() as i64 - 1
    } else {
        0
    };
    offset_target_at(vim, buf, offset, last_line)
}

/// [`offset_target`] with the buffer's LAST LINE supplied by the caller, for
/// the search walk, which tests many candidates with one and the same offset.
/// The line count cannot change during that walk (edits funnel through
/// `VimState::edit_*`, never through a scanner), so a host whose `line_count`
/// walks its line index pays it once per jump instead of once per candidate.
fn offset_target_at(
    vim: &VimState,
    buf: &dyn VimBuffer,
    offset: &SearchOffset,
    last_line: i64,
) -> Option<usize> {
    let m = vim.search.last_found_match.clone()?;
    let anchor = match offset.anchor {
        OffsetAnchor::Start => m.start,
        // `e` anchors on the match's LAST character, not the exclusive end
        // byte — `:h search-offset` "e" = cursor on the final char (`search.c`
        // decrements the column and backs up off a multibyte trail byte), and
        // the `e±N` arithmetic counts characters from there. `m.end - 1` is
        // the last BYTE, which is mid-character on a 3-byte CJK char; back up to the char
        // that ends the match instead.
        OffsetAnchor::End => {
            if m.end > m.start {
                buf.prev_char_offset(m.end).unwrap_or(m.start)
            } else {
                m.start
            }
        }
    };
    if offset.line_shift != 0 {
        let line = buf.offset_to_line(m.start) as i64 + offset.line_shift;
        let line = line.clamp(0, last_line) as usize;
        return Some(buf.line_start(line));
    }
    // A character shift must stay ON a character: the anchor is a byte
    // offset, so `e+1` on a 3-byte CJK match used to add a byte and land INSIDE
    // the character (then floor back onto it — the shift had no effect).
    // Walk vim's `incl()`/`decl()` instead. The clamp is the vim subtlety:
    // crossing a line lands on the end-of-line "NUL" position, which the
    // model represents as the target line's START (a forward `incl` into the
    // next line) or the previous line's END (a backward `decl` past column
    // 1), and normal mode then rests on the last character before it.
    let shifted = shift_chars(buf, anchor, offset.char_shift);
    Some(crate::buffer::clamp_cursor(buf, shifted))
}

/// Move `shift` characters from `anchor`, crossing line breaks: forward skips
/// the `\n` of a non-empty line (vim `incl`), backward steps to the previous
/// line's end-of-line position (vim `decl`). Both saturate at the edges.
fn shift_chars(buf: &dyn VimBuffer, anchor: usize, shift: i64) -> usize {
    let mut o = anchor;
    if shift > 0 {
        for _ in 0..shift {
            match forward_char(buf, o) {
                Some(next) => o = next,
                None => return buf.len(),
            }
        }
    } else {
        for _ in shift..0 {
            match backward_char(buf, o) {
                Some(prev) => o = prev,
                None => return 0,
            }
        }
    }
    o
}

/// One vim `incl()` step: the next character, skipping a line's terminating
/// `\n` — the step lands on the model offset for "column 1" of the next line
/// (the line's start), which the cursor clamp later resolves. `None` at the
/// end of the buffer.
fn forward_char(buf: &dyn VimBuffer, offset: usize) -> Option<usize> {
    if buf.char_at(offset) == Some('\n') {
        // vim's col sits on the line's NUL, then `incl` bumps it to the next
        // line — modeled as the next line's start.
        return buf.next_char_offset(offset);
    }
    let next = buf.next_char_offset(offset)?;
    let end = buf.line_end(buf.offset_to_line(offset));
    if next >= end {
        // stepped ONTO the NUL at the line's end: `incl` immediately takes the
        // second `inc` that crosses the newline, so one shift crosses the line
        // instead of stopping on it.
        return buf.next_char_offset(next);
    }
    Some(next)
}

/// One vim `decl()` step: the previous character; stepping back over the
/// column-1 position crosses to the previous line's end-of-line position (its
/// `\n`, or the buffer end) — an empty previous line keeps its start.
fn backward_char(buf: &dyn VimBuffer, offset: usize) -> Option<usize> {
    let line = buf.offset_to_line(offset);
    let line_start = buf.line_start(line);
    if offset == line_start && line > 0 {
        // `decl` crosses to the previous line's NUL and then takes the second
        // `dec` that lands on that line's last character; an EMPTY previous
        // line keeps its start (its NUL column is column 1).
        let prev_start = buf.line_start(line - 1);
        let prev_end = buf.line_end(line - 1);
        return Some(if prev_end == prev_start {
            prev_start
        } else {
            crate::buffer::prev_grapheme_offset(buf, prev_end).unwrap_or(prev_start)
        });
    }
    buf.prev_char_offset(offset)
}

/// Apply a search offset to the last-found match (audit F3/F5/F6).
pub fn apply_search_offset(vim: &mut VimState, buf: &dyn VimBuffer, offset: &SearchOffset) {
    if let Some(target) = offset_target(vim, buf, offset) {
        vim.cursor.offset = target;
        vim.cursor.desired_col = None;
    }
}

/// `*` / `#`: search for the text at the cursor. Vim's ident probe
/// (find_ident_at_pos, `:h cpo-#`-independent two-pass shape, 9.1 probed):
/// pass 1 takes the WORD under the cursor, or — when the cursor is on
/// punctuation — the first word AHEAD on the line (`*` on the `!` of
/// `foo !!! bar` searches `\<bar\>`, jumping to bar). Pass 2, only when the
/// line offers no word ahead, takes the run of NON-BLANK text from the
/// first non-blank (`foo !!!` searches `!!!`, not the single `!` — the old
/// single-char literal read round 14's `foo !` probe, where run and char
/// coincide, and missed the run shapes). Returns false when the line offers
/// nothing (whitespace only) — the caller must not jump with a stale
/// pattern.
///
/// `whole_word` selects between `*` (`\bword\b`) and `g*` (`g#`: the same
/// word as a SUBSTRING pattern — `:h g*`, audit F2; the old keys degraded
/// to plain `*`/`#`).
pub fn search_word_under_cursor(
    vim: &mut VimState,
    buf: &dyn VimBuffer,
    host: &mut dyn crate::host::VimHost,
    forward: bool,
    whole_word: bool,
) -> bool {
    let offset = vim.cursor.offset;
    // `*`/`#` is a NEW search command: the old offset dies with it (vim's
    // do_search zeroes spats[].off on every entry, search.c:1394) — `/aa/e`
    // then `*` must not carry the `e` anchor into the next `n` (9.1 probe:
    // after `*`, `n` lands on the match START). The `/` prompt path
    // re-assigns the offset itself, so only this entry point clears it.
    vim.search.offset = None;
    let line_end = buf.line_end(buf.offset_to_line(offset));
    // pass 1: the word at the cursor, else the first word char ahead on the
    // line. Continuation chars (combining marks) never start the probe —
    // they are invisible cluster tails and searching for one parks the
    // cursor mid-cluster
    let mut probe = None;
    if matches!(buf.char_at(offset), Some(c) if is_word_char(c)) {
        probe = Some(offset);
    } else {
        let mut o = offset;
        while o < line_end {
            if matches!(buf.char_at(o), Some(c) if is_word_char(c)) {
                probe = Some(o);
                break;
            }
            o += buf.char_at(o).map(|c| c.len_utf8()).unwrap_or(1);
        }
    }
    if let Some(o) = probe {
        if let Some((start, end)) = word_bounds_at(buf, o) {
            let literal = buf.slice(start..end);
            if !literal.is_empty() {
                let escaped = regex::escape(&literal);
                let pattern = if whole_word {
                    format!(r"\b{escaped}\b")
                } else {
                    escaped
                };
                set_pattern_inner(vim, buf, host, pattern, forward);
                return true;
            }
        }
    }
    // pass 2: no word anywhere ahead — the first non-blank run on the line,
    // taken LITERALLY (no word boundaries; `!!!` searches as a whole).
    // The run starts at the head of the PUNCTUATION run: vim's
    // find_ident_at_pos step 2 backs up while the previous char is
    // non-blank and not a word char (`i == 1` arm), so `*` on the last `!`
    // of `a!!!` searches `!!!`, not the single `!` (9.1 oracle:
    // `a!!!`/col3 and `!!!`/col2 both give `@/` = `!!!`).
    let mut o = offset;
    while o < line_end
        && matches!(buf.char_at(o), Some(c) if c.is_whitespace() || crate::buffer::is_cluster_continuation(c))
    {
        o += buf.char_at(o).map(|c| c.len_utf8()).unwrap_or(1);
    }
    let line_start = buf.line_start(buf.offset_to_line(offset));
    while o > line_start {
        let Some(prev) = buf.prev_char_offset(o) else {
            break;
        };
        if prev < line_start {
            break;
        }
        match buf.char_at(prev) {
            Some(c) if !c.is_whitespace() && !is_word_char(c) => o = prev,
            _ => break,
        }
    }
    if o >= line_end {
        return false;
    }
    let run_end = {
        let mut e = o;
        while e < line_end && matches!(buf.char_at(e), Some(c) if !c.is_whitespace()) {
            e += buf.char_at(e).map(|c| c.len_utf8()).unwrap_or(1);
        }
        e
    };
    let literal = buf.slice(o..run_end);
    if literal.is_empty() {
        return false;
    }
    let pattern = regex::escape(&literal);
    set_pattern_inner(vim, buf, host, pattern, forward);
    true
}

/// Word bounds around `offset` (the run of word chars containing it).
/// Returns `None` when `offset` sits on a non-word char.
///
/// Uses [`word::class_at`] rather than a raw `is_word_char`: a combining mark
/// or ZWJ is a cluster CONTINUATION that inherits its base's class, so the run
/// spans `e` + U+0301 as ONE word. Classifying the mark on its own (Punct)
/// stopped the run at the mark, so `*`/`#` on `"e\u{301}x"` searched `e`
/// (or `x`, when the cursor sat on the mark) and missed the real word —
/// while the `w`-family already treated the cluster atomically.
pub fn word_bounds_at(buf: &dyn VimBuffer, offset: usize) -> Option<(usize, usize)> {
    let is_word = |o: usize| word::class_at(buf, o, false) == Some(word::Class::Word);
    if !is_word(offset) {
        return None;
    }
    let mut start = offset;
    while let Some(prev) = buf.prev_char_offset(start) {
        if is_word(prev) {
            start = prev;
        } else {
            break;
        }
    }
    let mut end = start;
    while let Some(next) = buf.next_char_offset(end) {
        if is_word(next) {
            end = next;
        } else {
            break;
        }
    }
    // `end` is the last char OF the word; the bound is exclusive
    Some((
        start,
        end + buf.char_at(end).map(|c| c.len_utf8()).unwrap_or(1),
    ))
}

/// Publish incremental highlights while the user types in the command line.
pub fn publish_incsearch(vim: &mut VimState, ctx: &mut Ctx, pattern: &str) {
    if !vim.options.incsearch {
        return;
    }
    if pattern.is_empty() {
        // the prompt was erased (typing then <BS> to empty): the empty
        // pattern matches zero-width at EVERY byte, so scanning it would
        // publish thousands of `i..i` ranges. vim's preview falls back to
        // the last ACCEPTED search's highlights here — same set
        // `cancel_cmdline` restores.
        if vim.options.hlsearch {
            let matches = vim.search.last_matches.clone();
            ctx.host.set_search_highlights(&matches, None);
        } else {
            ctx.host.set_search_highlights(&[], None);
        }
        return;
    }
    let matches = all_matches(vim, ctx.buf, pattern);
    // the "current" preview is the match vim's incsearch would JUMP to on
    // Enter: forward prompts take the first match at/after the cursor
    // (wrapping to the buffer's first); BACKWARD prompts (`?pat`) take the
    // last match BEFORE the cursor, wrapping to the buffer's last (audit
    // F7 — the old preview always marked the forward-nearest match)
    let backward = matches!(vim.mode, crate::mode::Mode::CommandLine { prompt: '?' });
    let current = if backward {
        matches
            .iter()
            .rev()
            .find(|m| m.start < vim.cursor.offset)
            .cloned()
            .or_else(|| matches.last().cloned())
    } else {
        matches
            .iter()
            .find(|m| m.start >= vim.cursor.offset)
            .cloned()
            .or_else(|| matches.first().cloned())
    };
    ctx.host
        .set_search_highlights(&published_highlights(&matches, current.as_ref()), current);
}

/// The match to select for `gn`/`gN`: the match CONTAINING `offset` if there
/// is one, else the first match starting after it (`backward`: before it) —
/// vim's gn prefers the current match, and `cgn` + `.` relies on "next after
/// the cursor" afterwards. Returns None when there is no pattern or no match
/// (the caller reports E35/E486).
///
/// `strict` skips the "match containing offset" preference: `2gN`'s second
/// step must find the match BEFORE the one just selected — with the
/// containing-preference the backward iteration kept re-selecting the same
/// match (`range.start` is always contained in it).
pub fn find_match_from(
    vim: &mut VimState,
    buf: &dyn VimBuffer,
    offset: usize,
    backward: bool,
    strict: bool,
) -> Option<Range<usize>> {
    let pattern = vim.search.pattern.clone()?;
    ensure_cached_matches(vim, buf, &pattern);
    let matches = &vim.search.last_matches;
    let containing = if strict {
        None
    } else {
        matches.iter().find(|m| m.contains(&offset))
    };
    // past-the-end steps wrap like vim's wrapscan (`2gN` on the FIRST
    // match lands on the last one)
    let found = match containing {
        Some(m) => Some(m.clone()),
        None if backward => matches
            .iter()
            .rev()
            .find(|m| m.end <= offset)
            .cloned()
            .or_else(|| matches.last().cloned()),
        None => matches
            .iter()
            .find(|m| m.start > offset)
            .cloned()
            .or_else(|| matches.first().cloned()),
    };
    found
}
