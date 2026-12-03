//! The repeat forms of `:s` and its `r` flag.
//!
//! Source: vim 9.1 `src/ex_cmds.c` `do_sub()`. A substitute starts with
//! `which_pat = RE_SUBST` (the last SUBSTITUTE pattern) unless the command
//! has no pattern delimiter, in which case the `"0123456789cegriIp|\""`
//! tail is read as flags/count over the stored substitute. The `r` flag sets
//! `which_pat = RE_LAST`: the last-USED pattern — after `/foo`, that is
//! `foo`, not the substitute's own `bar`.
//!
//! Every expectation below comes from a `vim -Nu NONE -N -i NONE` PTY probe
//! (the `-es` typeahead channel re-resolved these shapes differently).

mod common;

use common::Fixture;

fn ex(f: &mut Fixture, line: &str) {
    let mut keys = vec![":".to_owned()];
    keys.extend(line.chars().map(|c| c.to_string()));
    keys.push("<CR>".to_owned());
    f.feed(keys);
}

fn last_status(f: &Fixture) -> &str {
    f.host.statuses.last().map(String::as_str).unwrap_or("")
}

/// `:s r` repeats the substitute but uses the last-USED (search) pattern;
/// a following `j`+`:s` on another line is the plain-substitute contrast.
#[test]
fn r_flag_uses_the_last_used_pattern() {
    // oracle: bare `:s` on line 2 → "foo X"; `:s r` on line 2 → "X bar"
    let mut plain = Fixture::new("foo bar\nfoo bar\n");
    ex(&mut plain, "s/bar/X/");
    plain.feed(["/", "f", "o", "o", "<CR>", "j", "0"]);
    ex(&mut plain, "s");
    assert_eq!(
        plain.text(),
        "foo X\nfoo X\n",
        "bare :s uses the substitute pattern"
    );

    let mut with_r = Fixture::new("foo bar\nfoo bar\n");
    ex(&mut with_r, "s/bar/X/");
    with_r.feed(["/", "f", "o", "o", "<CR>", "j", "0"]);
    ex(&mut with_r, "s r");
    assert_eq!(
        with_r.text(),
        "foo X\nX bar\n",
        ":s r uses the search pattern"
    );
}

/// A `:s {flags}` tail repeats with those flags, and a count is accepted.
#[test]
fn flag_and_count_tails_repeat_the_substitute() {
    let mut g = Fixture::new("foo bar\nfoo baz\n");
    ex(&mut g, "s/bar/X/");
    // `:s ge` = repeat globally with `e` (only one match here); the point
    // is that the flag tail is ACCEPTED, not E146
    ex(&mut g, "s ge");
    assert_eq!(g.text(), "foo X\nfoo baz\n");
    assert!(
        !g.host.statuses.iter().any(|s| s.contains("E146")),
        "a flag tail is not a delimiter error; statuses = {:?}",
        g.host.statuses
    );

    // `:s 2` is a count, not a delimiter — accepted like vim (E486 on the
    // stored pattern, never E146)
    let mut h = Fixture::new("foo bar\n");
    ex(&mut h, "s/bar/X/");
    ex(&mut h, "s 2");
    assert!(
        !h.host.statuses.iter().any(|s| s.contains("E146")),
        "a count tail is not a delimiter error; statuses = {:?}",
        h.host.statuses
    );
}

/// A REAL letter after the space (`:s foo`) is still the delimiter error.
#[test]
fn a_letter_tail_is_still_a_delimiter_error() {
    let mut f = Fixture::new("foo bar\n");
    ex(&mut f, "s/bar/X/");
    ex(&mut f, "s foo");
    assert!(
        f.host.statuses.iter().any(|s| s.contains("E146")),
        "`:s foo` is E146 like vim; statuses = {:?}",
        f.host.statuses
    );
}

/// With no previous substitute, every repeat form is E33 (even `:s r`).
#[test]
fn repeat_without_history_is_e33() {
    let mut f = Fixture::new("foo bar\n");
    ex(&mut f, "s r");
    assert_eq!(f.text(), "foo bar\n");
    assert_eq!(
        last_status(&f),
        "E33: No previous substitute regular expression"
    );
}
