//! Search case flags: vim's inline `\c` / `\C` (`:h /string`).
//!
//! Every expectation here is a `/usr/bin/vim` 9.1.1752 measurement
//! (`-Nu NONE -N -i NONE -n`, typeahead keystream, buffer `Alpha\nbeta\n`,
//! `'ignorecase'`/`'smartcase'` pinned with `:set` first because the engine
//! diverges on both defaults — NOTES divergence #2/#3). The probe dump used
//! `:redir` + `mode()`/`line('.')`/`col('.')`/`@/` to separate "matched" from
//! "E486 with the cursor parked".
//!
//! Source: vim src/regexp_nfa.c `nfa_regmatch` escape arm (`case Magic('c'):
//! regflags |= RF_ICASE`, `case Magic('C'): regflags |= RF_NOICASE`) plus the
//! matcher's override ("If pattern contains \c or \C: overrule value of
//! rex.reg_ic"). Before this round the engine had no `\c` handling at all:
//! RE2 rejects the escape, so `/foo\c` never compiled and every search using
//! one reported E486 — a silent wrong answer, not an error.

mod common;

use common::{ex, Fixture};
use vimcore::buffer::VimBuffer;

/// Search `pattern` from line 2 and report the buffer plus the last message.
fn search(set: &str, pattern: &str) -> (String, String) {
    let mut f = Fixture::new("Alpha\nbeta\n");
    ex(&mut f, "set nosmartcase");
    ex(&mut f, set);
    let mut keys: Vec<String> = vec!["j".into(), "/".into()];
    keys.extend(pattern.chars().map(|c| c.to_string()));
    keys.push("<CR>".into());
    f.feed(keys);
    (
        f.text(),
        f.host.statuses.last().cloned().unwrap_or_default(),
    )
}

/// `\c` forces case-INsensitive even with `'noignorecase'`.
/// Oracle: `:set noic` + `/ALPHA` → E486 (cursor stays 2:1);
/// `:set noic` + `/ALPHA\c` → match, cursor 1:1.
#[test]
fn inline_lowercase_c_forces_case_insensitive() {
    let (text, status) = search("set noic", "ALPHA");
    assert_eq!(status, "E486: Pattern not found: ALPHA");
    assert_eq!(text, "Alpha\nbeta\n", "the control search missed");

    let (text, status) = search("set noic", "ALPHA\\c");
    assert!(
        !status.contains("E486"),
        "\\c search reported a miss: {status}"
    );
    assert_eq!(text, "Alpha\nbeta\n");
}

/// `\C` is the mirror: it forces case-SENSITIVE even with `'ignorecase'`.
/// Oracle: `:set ic` + `/ALPHA` → match; `:set ic` + `/ALPHA\C` → E486.
#[test]
fn inline_uppercase_c_forces_case_sensitive() {
    let (_, status) = search("set ic", "ALPHA");
    assert!(!status.contains("E486"), "control: ic matches");

    let (_, status) = search("set ic", "ALPHA\\C");
    assert_eq!(status, "E486: Pattern not found: ALPHA\\C");
}

/// Both spellings of the SAME pattern, one flag apart, must disagree — this
/// is the pair that used to be indistinguishable (both E486).
#[test]
fn the_flag_overrides_the_option_in_both_directions() {
    let (_, insensitive) = search("set noic", "alpha\\c");
    let (_, sensitive) = search("set noic", "alpha");
    assert!(
        !insensitive.contains("E486"),
        "lowercase pattern + \\c must match ALPHA: {insensitive}"
    );
    assert_eq!(sensitive, "E486: Pattern not found: alpha");
}

/// A flag anywhere in the pattern applies to the WHOLE pattern (the regflags
/// are set during the walk and applied once per match, not positionally).
/// Oracle: `:set noic` + `/a\clPHA` matches "Alpha".
#[test]
fn a_flag_midpattern_applies_to_the_whole_pattern() {
    let (_, status) = search("set noic", "a\\clPHA");
    assert!(
        !status.contains("E486"),
        "oracle: /a\\clPHA matches Alpha, got {status}"
    );
}

/// When BOTH flags appear, `\c` wins regardless of order: the bits are
/// separate and the matcher tests `RF_ICASE` first (`else if RF_NOICASE`).
/// Oracle (`:set noic` on `Alpha\nbeta`): `/ALPHA\c\C` and `/ALPHA\C\c` BOTH
/// match (CUR=1:1, no E486) — under `noic` a sensitive reading would miss, so
/// the match is the proof that \c won; `/ALPHA\c\C` also matches with `:set ic`.
#[test]
fn lowercase_c_beats_uppercase_c_whatever_the_order() {
    for pattern in ["ALPHA\\c\\C", "ALPHA\\C\\c"] {
        let (_, status) = search("set noic", pattern);
        assert!(
            !status.contains("E486"),
            "oracle: {pattern} matches via \\c precedence, got {status}"
        );
    }
}

/// `\\c` is a LITERAL backslash plus `c`, not a flag: the escape pair consumes
/// the second backslash before the flag scan can see `c`.
/// Oracle (`:set noic` on `A\CB\nzz`): `/a\\c` reports E486 (the literal
/// `a\c` is sensitive, and the row spells `A\CB`), while `/a\c` matches the
/// same row because the real flag forces insensitive.
#[test]
fn a_doubled_backslash_is_not_a_case_flag() {
    let mut f = Fixture::new("A\\CB\nzz\n");
    ex(&mut f, "set noic");
    let mut keys: Vec<String> = vec!["/".into()];
    keys.extend("a\\\\c".chars().map(|c| c.to_string()));
    keys.push("<CR>".into());
    f.feed(keys);
    assert!(
        f.host.statuses.last().is_some_and(|s| s.contains("E486")),
        "oracle: /a\\\\c is literal backslash+c, sensitive — must not match A\\CB, got {:?}",
        f.host.statuses.last()
    );

    // the single-backslash form IS the flag and does match the same buffer
    let mut g = Fixture::new("A\\CB\nzz\n");
    ex(&mut g, "set noic");
    let mut keys: Vec<String> = vec!["/".into()];
    keys.extend("a\\c".chars().map(|c| c.to_string()));
    keys.push("<CR>".into());
    g.feed(keys);
    assert!(
        !g.host.statuses.last().is_some_and(|s| s.contains("E486")),
        "oracle: /a\\c forces insensitive, got {:?}",
        g.host.statuses.last()
    );
}

/// Inside a bracket set `\c` is NOT a flag either (`Magic()` is not consulted
/// the same way inside `[…]`; oracle `[x\c]` behaves like the literal class
/// and stays case-sensitive). The engine's RE2 dialect rejects the escape
/// inside a class instead — recorded as part of the search-dialect divergence.
#[test]
fn a_case_flag_inside_a_bracket_set_is_not_an_override() {
    let mut f = Fixture::new("aXb\nbeta\n");
    ex(&mut f, "set noic");
    let mut keys: Vec<String> = vec!["/".into()];
    keys.extend("[x\\cb]eta".chars().map(|c| c.to_string()));
    keys.push("<CR>".into());
    f.feed(keys);
    assert!(
        f.host
            .statuses
            .last()
            .is_some_and(|s| s.contains("E486") || s.contains("Invalid pattern")),
        "the class must not turn into a whole-pattern override, got {:?}",
        f.host.statuses.last()
    );
}

/// An ESCAPED bracket is a literal `[`, so it never opens a set and a later
/// `\c` is a real flag. Oracle (`:set noic` on `x [FOO`): `/\[foo\c` jumps to
/// the `[` (col 3); treating the escape as a set opener left `\c` in the
/// automaton, RE2 rejected it and the search reported E486.
#[test]
fn an_escaped_bracket_does_not_swallow_a_case_flag() {
    let mut f = Fixture::new("x [FOO\nx [foo\n");
    ex(&mut f, "set noic");
    let mut keys: Vec<String> = vec!["/".into()];
    keys.extend("\\[foo\\c".chars().map(|c| c.to_string()));
    keys.push("<CR>".into());
    f.feed(keys);
    assert_eq!(f.cursor(), 2, "the uppercase row matched at its `[`");
    assert!(
        !f.host.statuses.iter().any(|s| s.contains("E486")),
        "the flag must be stripped, statuses {:?}",
        f.host.statuses
    );
}

/// The flag survives as TYPED in the search register and in the stored pattern
/// (`@/`, `<C-r>/`, and a later `n` must re-derive the same automaton).
/// Oracle: `:set noic` on `Alpha\nbeta\nALPHA\n`, `j/alpha\c<CR>` → cursor 3:1
/// (the uppercase row matches), `n` → wraps to 1:1; `getreg('/')` stays the
/// raw `"alpha\c"` — vim keeps the flag bytes in the pattern, it does not
/// normalize them away.
#[test]
fn the_pattern_keeps_the_flag_bytes_and_n_reapplies_them() {
    let mut f = Fixture::new("Alpha\nbeta\nALPHA\n");
    ex(&mut f, "set noic");
    let mut keys: Vec<String> = vec!["j".into(), "/".into()];
    keys.extend("alpha\\c".chars().map(|c| c.to_string()));
    keys.push("<CR>".into());
    f.feed(keys);
    assert_eq!(
        f.vim
            .registers
            .lock()
            .unwrap()
            .get('/')
            .map(|r| r.text.clone()),
        Some("alpha\\c".to_owned()),
        "vim keeps the raw pattern in @/"
    );
    let third_line = f.buf.line_range(2).start;
    assert_eq!(
        f.cursor(),
        third_line,
        "the uppercase row matched, cursor={}",
        f.cursor()
    );
    f.feed(["n"]);
    assert_eq!(
        f.cursor(),
        0,
        "n wraps to the first row (oracle CUR=1:1), cursor={}",
        f.cursor()
    );
}

/// `:s` reads the same flags (the pattern goes through the one builder).
/// Oracle: `:set noic` + `:%s/ALPHA\c/Z/` → `Z\nbeta`; `:%s/ALPHA\C/Z/` → E486.
#[test]
fn substitute_honours_the_same_flags() {
    let mut f = Fixture::new("Alpha\nbeta\n");
    ex(&mut f, "set noic");
    ex(&mut f, "%s/ALPHA\\c/Z/");
    assert_eq!(f.text(), "Z\nbeta\n", "oracle: \\c forces insensitive");

    let mut g = Fixture::new("Alpha\nbeta\n");
    ex(&mut g, "set noic");
    ex(&mut g, "%s/ALPHA\\C/Z/");
    assert_eq!(g.text(), "Alpha\nbeta\n", "oracle: \\C keeps it sensitive");
}

/// `//` is not an empty regex that matches everywhere: vim's `do_search`
/// reuses the previous pattern when the pattern STARTS at the delimiter
/// (`search.c`: `*pat == search_delim`). With no previous pattern it is E35.
#[test]
fn a_bare_double_slash_repeats_the_last_search() {
    // `/two<CR>` lands on the first "two" (1:5); `//<CR>` must CONTINUE to the
    // next one (2:6), exactly like `/two<CR>` twice — a search for the empty
    // pattern would match at offset 1 instead.
    let mut f = Fixture::new("one two three\nfour two five\n");
    f.feed(["/", "t", "w", "o", "<CR>"]);
    assert_eq!(f.cursor(), 4, "first /two lands on 1:5");
    f.feed(["/", "/", "<CR>"]);
    assert_eq!(
        f.cursor(),
        19,
        "oracle POS=2x6: // repeats the pattern from the cursor"
    );

    // With no history, `//` reports E35 and leaves the cursor alone (oracle:
    // ERR=E35, cursor unmoved at 1:1).
    let mut g = Fixture::new("one two three\n");
    g.feed(["/", "/", "<CR>"]);
    assert_eq!(g.cursor(), 0, "oracle: // with no history is E35, no jump");
    assert!(
        g.host.statuses.iter().any(|s| s.starts_with("E35")),
        "expected E35, got {:?}",
        g.host.statuses
    );
}
