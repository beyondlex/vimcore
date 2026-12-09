//! The `:s` (substitute) command family: the range repeat helpers, the
//! replacement-side special characters (`&`, `~`, `\u`/`\l`/`\U`/`\L`/`\E`,
//! `\0`-`\9`, `\r`/`\n`, `\=`), the per-line execution and the flag/field
//! parsers. Extracted from the cmdline module body — the prompt state
//! machine, search execution and history stay in [`super`].
//!
//! The methods are [`VimState`] members exactly as they were in the monolith;
//! the sibling [`super`] module and the state module call them through the
//! usual associated-function paths.

use crate::search;
use crate::state::{Ctx, VimState};

impl VimState {
    /// vim's `get_flags` (ex_docmd.c: a leading run of `l`/`p`/`#` print
    /// flags, space-separated runs included, is stripped BEFORE the count or
    /// register parse — `:1j l` joins with the list flag, `:1j 2 l` reads a
    /// count of 2 and E488s the leftover). Only the EX_FLAGS commands see
    /// this (`:j`/`:p`/`:l`/`:nu`/`:#`/`:<`/`:>` in the engine's subset);
    /// `:d`/`:y` are REGSTR commands without EX_FLAGS, so their `l`/`p`
    /// arguments stay register names.
    pub(super) fn strip_print_flags(args: &str) -> (&str, String) {
        let mut flags = String::new();
        let mut rest = args.trim_start();
        while let Some(c @ ('l' | 'p' | '#')) = rest.chars().next() {
            flags.push(c);
            rest = rest[c.len_utf8()..].trim_start();
        }
        (rest, flags)
    }

    /// [`Self::substitute_without_flags`] for callers outside this module
    /// (the `&` command lives in state/mod.rs).
    pub(crate) fn strip_substitute_flags_for_repeat(cmd: &str) -> String {
        Self::substitute_without_flags(cmd)
    }

    /// `&` and bare `:s` repeat the last substitute WITHOUT its flags (vim
    /// 9.1 probe: after `s/a/B/g`, both on "xaxax" replace only the first
    /// match — the `g` is dropped; `:h :&` calls this out explicitly).
    /// The STORED RANGE is dropped too: vim's `&` defaults to the CURRENT
    /// line — `:1s/a/B/` + `+` + `&` substituted on line 2, not on the
    /// stored line 1 (9.1 probe); a range typed on the REPEAT itself
    /// (`:3,4s<CR>`) still applies through the range parameter. The stored
    /// range used to ride along, so `&` re-ran absolute line numbers (and
    /// a bare `:s` after a ranged store fell through to E492 — the `s`
    /// prefix strip never saw past "1,2").
    /// Rebuild `s{sep}pat{sep}rep{sep}` from the stored command line,
    /// leaving a missing-replacement form (`s/pat`) as-is.
    ///
    /// The fields are re-split with escape awareness (the same rule the
    /// parser uses): a naive `split(sep)` would cut at an escaped separator
    /// and truncate the replacement — `s/a/b\/c/` then `&` must re-run with
    /// replacement `b/c`, not the mangled prefix `b\`. Only pattern and
    /// replacement survive; anything after the third field is dropped along
    /// with the flags.
    /// The wrapper needed by `g&` on the state/mod.rs side (audit E10).
    pub(crate) fn substitute_dropping_range_pub(cmd: &str) -> String {
        Self::substitute_dropping_range(cmd)
    }

    /// Replay an `s{sep}pat{sep}rep{sep}{flags}` line with an explicit range (used by `g&`).
    pub(crate) fn execute_substitute_ranged(
        &mut self,
        ctx: &mut Ctx,
        line: &str,
        range: (usize, usize),
    ) {
        self.ex_substitute(ctx, line, range);
    }

    /// The repeat forms of `:s`: bare `:s` and the `:s {flags}` /
    /// `:s {count}{flags}` tail (`ex_cmds.c` do_sub's `old_sub` path).
    ///
    /// vim replays the LAST SUBSTITUTE PATTERN and replacement, keeps only
    /// the flags typed on the repeat, and — once ANY substitution has run —
    /// treats the re-run as its own substitute (`pat_save == RE_SUBST`). So
    /// the pattern is [`Cmdline::last_substitute_pattern`], not the live
    /// search slot: `/other` between two `:s` commands must not change what
    /// the second one matches (`:s//` with an explicit delimiter is the
    /// different, `RE_LAST` case, handled inline in `ex_substitute`).
    fn repeat_substitute(&mut self, ctx: &mut Ctx, tail: &str, range: (usize, usize)) -> bool {
        // `r` = RE_LAST: the last-USED pattern (the search slot after a
        // `/pat`, which `:s` also mirrors into) rather than the stored
        // substitute pattern. `s//` with an explicit delimiter is always
        // RE_LAST and does not reach here.
        let use_last_used = tail.contains('r');
        let fallback_pattern = if use_last_used {
            self.search.pattern.clone()
        } else {
            self.cmdline.last_substitute_pattern.clone()
        };
        let saved = match (self.cmdline.last_substitute.clone(), fallback_pattern) {
            (Some(last), Some(pattern)) => (last, pattern),
            _ => {
                // vim: E33 "No previous substitute regular expression" —
                // even for `:s r`, the replacement string still comes from a
                // previous substitute (oracle: `/foo` then `:s r` → E33)
                self.report_error(ctx, "E33: No previous substitute regular expression");
                return true;
            }
        };
        let (last, pattern) = saved;
        let replacement = self.cmdline.last_replacement.clone().unwrap_or_default();
        let sep = '/';
        // Only the PATTERN is a regex source that needs its separator
        // escaped; the replacement is spliced in as raw template text.
        let replay = format!(
            "s{sep}{}{sep}{replacement}{sep}{tail}",
            Self::escape_unescaped_separators(&pattern, sep)
        );
        // keep the stored line as-is: the replay must not overwrite it with
        // the resolved pattern (a later `/x` + `:s g` still uses the
        // ORIGINAL substitute pattern, exactly like vim's spats[RE_SUBST])
        self.ex_substitute(ctx, &replay, range);
        self.cmdline.last_substitute = Some(last);
        self.cmdline.last_substitute_pattern = Some(pattern);
        true
    }

    /// Escape `sep` only when it is not already backslash-escaped — the
    /// pattern is raw regex source where `\/` must survive unchanged rather
    /// than become `\\/`.
    fn escape_unescaped_separators(text: &str, sep: char) -> String {
        let mut escaped = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                escaped.push(c);
                if let Some(&n) = chars.peek() {
                    escaped.push(n);
                    chars.next();
                }
            } else if c == sep {
                escaped.push('\\');
                escaped.push(c);
            } else {
                escaped.push(c);
            }
        }
        escaped
    }

    /// Drop a leading [range] the same way parse_range's scanner reads one:
    /// digits, `. $ % , ; + -` space and `'x` mark specs. Shared by
    /// [`Self::substitute_dropping_range`] and [`Self::substitute_without_flags`].
    pub(super) fn strip_leading_range(cmd: &str) -> &str {
        let mut end = 0usize;
        let mut i = 0usize;
        while i < cmd.len() {
            let c = cmd[i..].chars().next().unwrap();
            if c == '\'' {
                i += 1 + cmd[i + 1..].chars().next().map_or(0, char::len_utf8);
                end = i.min(cmd.len());
                continue;
            }
            if Self::is_range_char(c) {
                i += 1;
                end = i;
                continue;
            }
            break;
        }
        &cmd[end..]
    }

    /// Drop a leading [range] from a stored substitute line, KEEPING the
    /// fields and flags — `:&&`/`g&` replay with the remembered flags over
    /// the freshly given (or default) range (audit E7/E10).
    pub(super) fn substitute_dropping_range(cmd: &str) -> String {
        Self::strip_leading_range(cmd).to_owned()
    }

    pub(super) fn substitute_without_flags(cmd: &str) -> String {
        let stripped = Self::strip_leading_range(cmd);
        let Some(after_s) = stripped.strip_prefix('s') else {
            return stripped.to_owned();
        };
        let Some(sep) = after_s.chars().next() else {
            return stripped.to_owned();
        };
        if sep.is_alphanumeric() {
            return stripped.to_owned();
        }
        let fields = Self::split_escaped_fields(&after_s[sep.len_utf8()..], sep);
        match fields.as_slice() {
            [] => stripped.to_owned(),
            [pattern] => format!("s{sep}{pattern}"),
            [pattern, rep] => format!("s{sep}{pattern}{sep}{rep}{sep}"),
            [pattern, rep, ..] => format!("s{sep}{pattern}{sep}{rep}{sep}"),
        }
    }

    /// `:~` replay shape (`:h :~` — "same substitute string but with last
    /// used search pattern", and 9.1 probes: remembered flags are NOT
    /// carried): rebuild `s{sep}{pattern}{sep}{rep}{sep}` from the CURRENT
    /// search pattern and the stored replacement. A search pattern
    /// containing the separator gets escaped so the field split survives.
    /// Without any search yet, the substitute's own pattern stands in (vim
    /// would E35; after a plain `:s` the two are identical anyway, since
    /// `:s` mirrors its pattern into the search state).
    pub(super) fn substitute_with_last_pattern(&self, cmd: &str) -> String {
        let no_flags = Self::substitute_without_flags(cmd);
        let Some(pattern) = self.search.pattern.clone() else {
            return no_flags;
        };
        let after_s = match no_flags.strip_prefix('s') {
            Some(rest) => rest,
            None => return no_flags,
        };
        let Some(sep) = after_s.chars().next() else {
            return no_flags;
        };
        if sep.is_alphanumeric() {
            return no_flags;
        }
        let fields = Self::split_escaped_fields(&after_s[sep.len_utf8()..], sep);
        let [_, rep, ..] = fields.as_slice() else {
            return no_flags;
        };
        // escape only UNESCAPED separators — the stored pattern is raw regex
        // source where `\/` already travels escaped; re-escaping the
        // backslash would turn `a\/b` into `a\\/b` (a literal backslash)
        let mut escaped = String::with_capacity(pattern.len());
        let mut chars = pattern.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                escaped.push(c);
                if let Some(&n) = chars.peek() {
                    escaped.push(n);
                    chars.next();
                }
            } else if c == sep {
                escaped.push('\\');
                escaped.push(c);
            } else {
                escaped.push(c);
            }
        }
        format!("s{sep}{escaped}{sep}{rep}{sep}")
    }

    /// Split on unescaped separators (same rule as the substitute parser):
    /// `\` + any char travels verbatim inside its piece, so `a\/b` never
    /// splits at the escaped slash.
    fn split_escaped_fields(rest: &str, sep: char) -> Vec<&str> {
        let mut pieces = Vec::new();
        let mut start = 0usize;
        let mut chars = rest.char_indices();
        while let Some((i, c)) = chars.next() {
            if c == '\\' {
                // the escape AND the next char stay verbatim in the piece
                chars.next();
                continue;
            }
            if c == sep {
                pieces.push(&rest[start..i]);
                start = i + sep.len_utf8();
            }
        }
        pieces.push(&rest[start..]);
        pieces
    }

    /// Expand a vim `:s` replacement template against ONE match
    /// (`:h sub-replace-special`): `&` / `\0`-`\9` are backrefs, `~` the
    /// previous replacement, `\u \l \U \L` case modifiers ended by
    /// `\E`/`\e`, `\r` a line split (the `:%s/,/,\r/g` idiom), `\n` a NUL
    /// byte, `\t` a tab, and `\\`/`\{sep}` literals. An unknown `\x` is kept
    /// verbatim, like vim. A plain `$` is an ORDINARY character — vim's
    /// backrefs are `\1`-style, and the old `$1`-to-regex-crate
    /// pass-through silently ate literal `$1` text (audit C1-C4).
    fn expand_vim_replacement(
        template: &str,
        sep: char,
        caps: &regex::Captures,
        last_replacement: Option<&str>,
    ) -> String {
        #[derive(Clone, Copy)]
        enum Case {
            Upper,
            Lower,
        }
        fn apply_case(c: char, case: Case) -> String {
            match case {
                Case::Upper => c.to_uppercase().collect(),
                Case::Lower => c.to_lowercase().collect(),
            }
        }
        // push `text` under the active case modifiers: `\u`/`\l` cover the
        // NEXT character only (then the standing `\U`/`\L` resumes);
        // `\U`/`\L` cover everything up to `\E`.
        fn push_text(
            out: &mut String,
            text: &str,
            range_case: &mut Option<Case>,
            one_case: &mut Option<Case>,
        ) {
            for c in text.chars() {
                if let Some(one) = one_case.take() {
                    out.push_str(&apply_case(c, one));
                } else if let Some(range) = *range_case {
                    out.push_str(&apply_case(c, range));
                } else {
                    out.push(c);
                }
            }
        }
        fn group_text<'a>(caps: &'a regex::Captures, n: usize) -> &'a str {
            caps.get(n).map(|m| m.as_str()).unwrap_or("")
        }

        let mut out = String::with_capacity(template.len());
        let mut range_case: Option<Case> = None;
        let mut one_case: Option<Case> = None;
        let mut chars = template.chars();
        while let Some(c) = chars.next() {
            match c {
                // `&` is the whole match; `\&` the literal ampersand
                '&' => push_text(
                    &mut out,
                    caps.get(0).map(|m| m.as_str()).unwrap_or(""),
                    &mut range_case,
                    &mut one_case,
                ),
                // `~` inserts the previous replacement verbatim (no
                // re-expansion — the stored template's specials stay
                // literal, matching vim's "previous replace string")
                '~' => {
                    // no previous substitute: `~` is the EMPTY string
                    // (audit A14 — the engine wrote a literal ~)
                    let prev = last_replacement.unwrap_or("");
                    push_text(&mut out, prev, &mut range_case, &mut one_case);
                }
                '\\' => match chars.next() {
                    None => out.push('\\'),
                    Some(e) if e == sep => {
                        push_text(&mut out, &e.to_string(), &mut range_case, &mut one_case)
                    }
                    Some('\\') => out.push('\\'),
                    Some('&') => out.push('&'),
                    Some('~') => out.push('~'),
                    Some('r') => push_text(&mut out, "\n", &mut range_case, &mut one_case),
                    Some('n') => push_text(&mut out, "\u{0}", &mut range_case, &mut one_case),
                    Some('t') => push_text(&mut out, "\t", &mut range_case, &mut one_case),
                    Some('b') => push_text(&mut out, "\u{8}", &mut range_case, &mut one_case),
                    Some('u') => one_case = Some(Case::Upper),
                    Some('l') => one_case = Some(Case::Lower),
                    Some('U') => range_case = Some(Case::Upper),
                    Some('L') => range_case = Some(Case::Lower),
                    Some('E') | Some('e') => {
                        range_case = None;
                        one_case = None;
                    }
                    Some(d @ '0'..='9') => {
                        let n = d as usize - '0' as usize;
                        push_text(
                            &mut out,
                            group_text(caps, n),
                            &mut range_case,
                            &mut one_case,
                        );
                    }
                    // unknown escape: keep it verbatim (vim errors; the
                    // engine stays permissive like the old unescaper)
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                },
                plain => push_text(&mut out, &plain.to_string(), &mut range_case, &mut one_case),
            }
        }
        out
    }

    /// The regex `:s` runs with, memoized through the search cache.
    ///
    /// vim's `:s` flags override `'ignorecase'`/`'smartcase'` for one command:
    /// `i` forces case-insensitive, `I` forces case-sensitive, and when BOTH
    /// appear the LAST occurrence wins (`:s/a/b/iI` is sensitive — vim's
    /// `get_flags` keeps overwriting one variable, audit A8). With neither
    /// flag the option-driven mode stands (audit8 A-5: an unconditional
    /// `true` used to make `:set noic` + `:s/a/X/` match anyway).
    ///
    /// Going through [`search::compiled_with`] rather than a fresh
    /// [`search::compile`] builder is what makes `:s` hit the memo: the
    /// pattern text plus this one flag is exactly the memo's key, and no
    /// other per-call builder override exists on the substitute path.
    fn substitute_regex(&self, pattern: &str, flags: &str) -> Result<regex::Regex, regex::Error> {
        let case_insensitive = match (flags.rfind('i'), flags.rfind('I')) {
            (Some(a), Some(b)) => a > b,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => self.options.case_insensitive_for(pattern),
        };
        search::compiled_with(self, pattern, case_insensitive)
    }

    /// `:[%]s{sep}pattern{sep}replacement{sep}[flags]` — over the current
    /// line, or every line with `%`. `g` replaces all matches per line
    /// (default: first match per line). Replacement follows Rust regex
    /// expansion (`$1`, documented divergence from vim's `\1`). The bare
    /// `:s` repeats the last substitute (vim; same on the current line).
    /// `:[range]s[ubstitute]` — the full spelling normalizes to the `s`
    /// spelling (vim's one-word alias). Returns false when `line` is not a
    /// substitute command at all.
    pub(super) fn ex_substitute(
        &mut self,
        ctx: &mut Ctx,
        line: &str,
        range: (usize, usize),
    ) -> bool {
        // `s` + rest below; `substitute` and every unambiguous prefix
        // (`:su`, `:sub`, …) are accepted spellings of `s` (vim's
        // abbreviation rule)
        const SUBST_ABBREVS: &[&str] = super::SUBSTITUTE_SPELLINGS;
        let normalized;
        let line = if let Some((rest, _spelling)) = SUBST_ABBREVS.iter().find_map(|sp| {
            line.strip_prefix(sp)
                .filter(|r| r.is_empty() || !r.chars().next().is_some_and(char::is_alphanumeric))
                .map(|r| (r, sp))
        }) {
            normalized = format!("s{rest}");
            &normalized
        } else {
            line
        };
        let Some(after_s) = line.strip_prefix('s') else {
            return false;
        };
        if after_s.is_empty() {
            return self.repeat_substitute(ctx, "", range);
        }
        let Some(sep) = after_s.chars().next() else {
            ctx.host.bell();
            return true;
        };
        if sep.is_whitespace() {
            // vim's `do_sub` recognizes a flag/count tail after `s` (the
            // `"0123456789cegriIp|\""` set): `:s r` / `:s g` / `:s 3` repeat
            // the previous substitute with those flags. Only characters
            // OUTSIDE that set (a letter like the `f` of `:s foo`) are a
            // delimiter error — the old blanket E146 rejected the legal
            // forms too.
            let tail = after_s.trim_start();
            let consts = "0123456789cegriIp|\"";
            let valid = tail
                .chars()
                .all(|c| consts.contains(c) || c.is_whitespace());
            if valid {
                return self.repeat_substitute(ctx, tail, range);
            }
        }
        if sep == '\\' {
            // vim rejects the backslash delimiter up front: E10 "\ should be
            // followed by /, ? or &" (do_sub's check_regexp_delim; audit5
            // A-15 — the engine used to parse `\` as the separator)
            self.report_error(ctx, "E10: \\ should be followed by /, ? or &");
            return true;
        }
        if sep.is_whitespace() {
            // whitespace can't delimit: E146 "Regular expressions can't be
            // delimited by letters" (audit5 A-9 — the engine treated the
            // space as a separator and REALLY substituted). Only reached for
            // a tail with a non-flag character (see the branch above).
            self.report_error(
                ctx,
                "E146: Regular expressions can't be delimited by letters",
            );
            return true;
        }
        if sep.is_alphanumeric() {
            // words starting with `s` that are not commands of this engine
            // (`:sort` is handled before this parser) get the standard
            // unknown-command report instead of a bare bell
            return false;
        }
        // Split on UNESCAPED separators: `:s/a\/b/x/` matches the literal
        // `a/b` (probe 9.1) — the naive `split(sep)` chopped the pattern at
        // the escaped slash and the command never worked. The backslash
        // stays in the piece (the regex crate reads `\/` as an escaped
        // literal slash); the REPLACEMENT gets its escapes folded by
        // [`Self::unescape_replacement`] below.
        let parts = &mut Self::split_escaped_fields(&after_s[sep.len_utf8()..], sep).into_iter();
        let Some(pattern) = parts.next() else {
            ctx.host.bell();
            return true;
        };
        // a MISSING replacement (`:s/foo`, nothing after the pattern) is an
        // EMPTY one — vim deletes the match (9.1 probe), it does not reuse
        // the last command's replacement. The template stays RAW here: the
        // vim specials (`&` `~` `\u` `\1` …) are expanded per-match by
        // [`Self::expand_vim_replacement`] below.
        let replacement_raw = parts.next().unwrap_or("").to_owned();
        let flags_raw = parts.next().unwrap_or("");
        if let Some(extra) = parts.next() {
            // a 4th segment is vim's E488 quoting it with its separator
            // (audit A10 — the engine only rang the bell)
            self.report_trailing(ctx, &format!("{sep}{extra}"));
            return true;
        }
        // A trailing COUNT (`:s/a/X/ 3`, `:s/a/X/3`, `:s/a/X/g2`) adjusts the
        // range to {count} lines ending count-1 lines BELOW the range's last
        // line (vim 9.1 probes: `:s/a/X/ 3` from line 1 replaces lines 1-3,
        // `:1,2s/a/X/2` replaces lines 2-3). vim's grammar: the flag run sits
        // IMMEDIATELY after the third delimiter — a leading space before the
        // flags is E488 (`:s/a/b/ e` → "E488: Trailing characters: e"; the
        // engine used to accept it and substitute, audit8 A-3) — then
        // optional whitespace and a decimal count; anything left over is
        // E488 quoting the offending tail (`:s/a/b/2g` → "g").
        // `p`/`l`/`#` PRINT the last substituted line (implemented below, vim
        // do_sub's print flags). `&` is NOT accepted: vim uses it to repeat
        // the previous flags, the engine has no flag memory — refusing loudly
        // beats silently doing nothing (NOTES divergence ledger).
        const VALID_FLAGS: &str = "giIncelp#r";
        let (flags, count_tail) = if flags_raw.len() != flags_raw.trim_start().len() {
            // leading whitespace: the whole tail must be a bare count
            ("", flags_raw)
        } else {
            let flag_len = flags_raw
                .find(|c: char| !VALID_FLAGS.contains(c))
                .unwrap_or(flags_raw.len());
            flags_raw.split_at(flag_len)
        };
        let rest = count_tail.trim_start();
        let digits_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let (digits, trailing) = rest.split_at(digits_end);
        if !trailing.is_empty() {
            self.report_trailing(ctx, trailing);
            return true;
        }
        let count = if digits.is_empty() {
            None
        } else {
            // vim clamps an over-range count to i64::MAX and reports E1510
            // with the clamped value (9.1 probe: `:s/a/b/999…` → "E1510:
            // Value too large: 9223372036854775807"); a count at/over
            // i32::MAX is E1510, count 0 is E939 (audit5 A-5/A-12)
            let n: i64 = digits.parse().unwrap_or(i64::MAX);
            if n == 0 {
                self.report_error(ctx, "E939: Positive count required");
                return true;
            }
            if n >= i32::MAX as i64 {
                self.report_error(ctx, &format!("E1510: Value too large: {n}"));
                return true;
            }
            Some(n as usize)
        };
        // `r` = "use the last USED regexp" (`which_pat = RE_LAST`). With an
        // EXPLICIT delimiter (`s//rep/`, `s//rep/r`) vim's search_regcomp
        // takes the last-used pattern either way, and the engine's single
        // search slot IS that pattern, so `r` needs no special handling here
        // (`s//` and `s//r` match the same text — oracle re-checked). The
        // bare `:s {flags}` form, where the flag DOES matter, goes through
        // `repeat_substitute` above.
        // a trailing count re-anchors at the range's LAST line and extends
        // DOWN (`reanchor_range`; probe 9.1: `:5s/a/X/20` on ten lines
        // replaces 5-10, `:1,3s/a/X/2` replaces 3-4)
        let range = match count {
            Some(n) if n >= 1 => Self::reanchor_range(ctx.buf, range, n),
            _ => range,
        };

        // An empty pattern takes the last-used search pattern (`RE_LAST`),
        // which is the search slot after `/pat` and — because every `:s`
        // mirrors its pattern back into that slot — the previous substitute
        // pattern too. (`:s//` with a delimiter is this path per vim.)
        let pattern = if pattern.is_empty() {
            match self.search.pattern.clone() {
                Some(p) => p,
                None => {
                    // same message channel as the `n` miss: a bare bell hid
                    // WHY nothing happened
                    self.report_error(ctx, "E35: No previous regular expression");
                    return true;
                }
            }
        } else {
            pattern.to_owned()
        };
        // A pattern that is EXACTLY `\n` matches the line BREAKS, which the
        // line-at-a-time loop below can never see. vim's do_sub joins the
        // range's lines and splices the replacement in at every break
        // (`test_substitute Test_substitute_join`), and the LAST line gets a
        // replaced terminator too: buffers are virtual-text based and every
        // line ends in a newline internally, even a `noeol` last one — so a
        // one-line range replaces its single terminator, `%s/\n//` still
        // leaves one (the final line's), and a noeol last line gains the
        // replacement after its text (9.1 oracle: `a\nb` → `aXbX`).
        // (Replacement vim-specials `&`/`~`/`\u` ride along raw here — the
        // join path never had a per-match expansion.)
        if pattern == "\\n" {
            let (first_line, last_line) = range;
            let mut joined = String::new();
            for line_no in first_line..=last_line {
                joined.push_str(&ctx.buf.line_content(line_no));
                joined.push('\n');
            }
            // the trailing newline closes the final line; replace the
            // replacement there too unless the range ends in a real
            // terminator and the substitution is a plain delete
            joined = joined.replace("\n", &replacement_raw);
            // the edit range is the range's lines plus their trailing break:
            // `line_end` stops BEFORE that byte, so take the newline too
            let start = ctx.buf.line_start(first_line);
            let end = (ctx.buf.line_end(last_line) + 1).min(ctx.buf.len());
            let removed = last_line - first_line;
            self.cmdline.last_substitute = Some(line.to_owned());
            self.cmdline.last_substitute_pattern = Some(pattern.clone());
            self.cmdline.last_replacement = Some(replacement_raw.clone());
            self.begin_edit();
            self.edit_replace(ctx, start..end, &joined);
            self.end_edit(ctx);
            self.cursor.offset = ctx.buf.first_non_blank(first_line);
            self.cursor.desired_col = None;
            if removed > 0 {
                ctx.host
                    .status_message(&format!("{removed} fewer lines"));
            }
            self.bump(ctx);
            ctx.host.changed();
            self.commit_change_record();
            return true;
        }
        // the `n` flag reports the match count WITHOUT substituting (vim:
        // `:%s/foo//n` → "2 matches on 2 lines", buffer untouched — probe
        // 9.1; the engine used to ignore the flag and DELET everything the
        // pattern matched, a data-loss surprise). The interactive-confirm
        // `c` flag stays a documented divergence (no host UI for it).
        if flags.contains('n') {
            let (first_line, last_line) = range;
            let Ok(re) = self.substitute_regex(&pattern, flags) else {
                ctx.host.bell();
                return true;
            };
            // `n` counts matches the way the substitute WOULD replace them:
            // one per line unless `g` is present (vim 9.1 probe: `:s/a/X/n`
            // on "aa" → "1 match on 1 line"; `:s/a/X/gn` → "2 matches on 1
            // line" — the old code always counted every occurrence, audit8
            // A-4)
            let global = flags.matches('g').count() % 2 == 1;
            let mut total = 0usize;
            let mut lines_with = 0usize;
            for line_no in first_line..=last_line {
                let ls = ctx.buf.line_start(line_no);
                let le = ctx.buf.line_end(line_no);
                let hits = if global {
                    re.find_iter(&ctx.buf.slice(ls..le)).count()
                } else {
                    usize::from(re.is_match(&ctx.buf.slice(ls..le)))
                };
                if hits > 0 {
                    total += hits;
                    lines_with += 1;
                }
            }
            if total == 0 {
                // the `e` flag is vim's "no error message for a failed
                // substitute" — a silent return, not a miss report
                if !flags.contains('e') {
                    self.report_error(ctx, &format!("E486: Pattern not found: {pattern}"));
                }
                return true;
            }
            // vim: "%ld match%s on %ld line%s" — the plural rides the COUNT,
            // the line noun rides the line count
            let msg = format!(
                "{total} match{} on {lines_with} line{}",
                if total == 1 { "" } else { "es" },
                if lines_with == 1 { "" } else { "s" },
            );
            ctx.host.status_message(&msg);
            return true;
        }
        let Ok(re) = self.substitute_regex(&pattern, flags) else {
            // the pattern never compiled — "not found" would lie (vim's
            // legacy regex accepts `[` unclosed and reports E486 instead;
            // the RE2 dialect here reports the compile error itself)
            ctx.host
                .status_message(&format!("Invalid pattern: {pattern}"));
            ctx.host.bell();
            return true;
        };
        // the PREVIOUS replacement (for `~`) must be captured BEFORE this
        // command overwrites it — the old order read the field after the
        // store, so `~` expanded to the CURRENT template (audit C2)
        let last_replacement = self.cmdline.last_replacement.clone();
        // remember for `&` / bare `:s` — only after the pattern COMPILED, or
        // `&` would re-run a command that never worked (and even on a later
        // E486, vim retries the same command and reports the same miss). The
        // raw replacement rides along for `~` in the NEXT substitute.
        self.cmdline.last_substitute = Some(line.to_owned());
        self.cmdline.last_substitute_pattern = Some(pattern.clone());
        self.cmdline.last_replacement = Some(replacement_raw.clone());
        // `g` toggles per occurrence: `gg` cancels the global flag (audit5
        // A-11 — `contains` made any number of g's global; vim's
        // Test_substitute_gdefault: `s/foo/FOO/gg` replaces only the first)
        let global = flags.matches('g').count() % 2 == 1;

        let (first_line, last_line) = range;

        let range_start = ctx.buf.line_start(first_line);
        let range_end = ctx.buf.line_end(last_line);
        let mut joined: Vec<String> = Vec::new();
        let mut total = 0usize;
        let mut lines_with = 0usize;
        // the cursor lands on the LAST SUBSTITUTED line, at its first
        // non-blank (vim 9.1 probes: `%s` over lines where the tail has no
        // matches ends on the last line that changed). Line numbers are
        // stable — replacements can never introduce newlines.
        let mut last_sub_line: Option<usize> = None;
        for line_no in first_line..=last_line {
            let ls = ctx.buf.line_start(line_no);
            let le = ctx.buf.line_end(line_no);
            let text = ctx.buf.slice(ls..le);
            let mut hits = 0usize;
            // one counting replacer serves both modes: `replace` stops after
            // the first match, `replace_all` runs to the end of the line.
            // Zero-width matches (`` :s/^/x/ ``, `` :s/$/x/ ``, `a*` on
            // "bbb") count and expand like any other — vim substitutes at
            // them (row-prefix/suffix insertion idiom); treating them as
            // no-ops made those commands falsely report E486. The regex
            // crate advances past empty matches itself, so replace_all
            // cannot loop on them.
            let count_replacements = |caps: &regex::Captures| -> String {
                hits += 1;
                Self::expand_vim_replacement(
                    &replacement_raw,
                    sep,
                    caps,
                    last_replacement.as_deref(),
                )
            };
            let replaced = if global {
                re.replace_all(&text, count_replacements)
            } else {
                re.replace(&text, count_replacements)
            }
            .to_string();
            if hits > 0 {
                total += hits;
                lines_with += 1;
                last_sub_line = Some(line_no);
            }
            joined.push(replaced);
        }

        if total == 0 {
            // `e` (no error message) takes the miss report out too
            if !flags.contains('e') {
                self.report_error(ctx, &format!("E486: Pattern not found: {pattern}"));
            }
            return true;
        }

        self.begin_edit();
        let new_text = joined.join("\n");
        self.edit_replace(ctx, range_start..range_end, &new_text);
        self.end_edit(ctx);
        // the substitute pattern enters the search state (vim: after
        // `:s/x/Y/`, `@/` is `x`, `n` finds the next one and hlsearch
        // highlights it — 9.1 probes; the engine kept the OLD pattern).
        // After the edit, so the published matches sit on the new text.
        search::set_pattern(self, ctx, pattern.clone(), true);
        // cursor BEFORE the bump: the changelist / `.` mark must record the
        // LAST SUBSTITUTED line (vim probe: `:4s` then g; lands on line 4),
        // not wherever the cursor happened to sit before the command. A
        // splitting replacement (`\r`) shifts the substituted line DOWN by
        // the newlines inserted above/inside it — vim parks on the
        // substituted line's POST-SPLIT position (9.1: `%s/a/\r/` on
        // "aaa\nbbb" → cursor line 2 of ["", "aa", "bbb"], `%s/a/\r/g` →
        // line 4 of ["","","","","bbb"]).
        if let Some(line_no) = last_sub_line {
            let slot = line_no - first_line;
            let splits: usize = joined[..=slot]
                .iter()
                .map(|s| s.matches('\n').count())
                .sum();
            let line = (line_no + splits).min(ctx.buf.last_line());
            self.cursor.offset =
                crate::buffer::clamp_to_line_end(ctx.buf, ctx.buf.first_non_blank(line));
            self.cursor.desired_col = None;
            // the p/l/# print flags show the LAST substituted line (post
            // split) once, in the flag's form (vim do_sub's print handling)
            if flags.contains('p') || flags.contains('l') || flags.contains('#') {
                let text = Self::render_print_line(
                    &ctx.buf.line_content(line),
                    line,
                    flags.contains('#'),
                    flags.contains('l'),
                );
                ctx.host.status_message(&text);
            }
        }
        self.bump(ctx);
        // vim's report: only when the substitution count exceeds 'report'
        // (default 2) — 1 or 2 substitutions stay silent, 3+ read
        // "{n} substitutions on {m} lines" (ex_cmds.c do_sub_msg:
        // sub_nsubs > p_report; audit E-A-16)
        if total > 2 {
            let msg = if lines_with == 1 {
                format!("{total} substitutions on 1 line")
            } else {
                format!("{total} substitutions on {lines_with} lines")
            };
            ctx.host.status_message(&msg);
        }
        // `.` repeats the substitution at the cursor's line
        self.commit_change_record();
        true
    }
}
