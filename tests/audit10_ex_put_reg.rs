//! Round-10 audit probes: the `:put`/`:pu` register argument and the paste
//! TYPE rule. Every assertion was verified against `/usr/bin/vim` 9.1
//! (`-Nu NONE -N -i NONE`), either through the `-es` batch channel or the
//! `-s` typeahead channel (noted per case where the two differ).
//!
//! Source: vim src/ex_docmd.c `find_excommand`/REGSTR parse + src/register.c
//! `valid_yank_reg`, `get_spec_reg`, `do_put`.
//!
//! The rule that ties them together: `:put` consumes the character after the
//! command word as a register when `valid_yank_reg(c, writing=FALSE)` accepts
//! it — the READING set, wider than the WRITING set `:yank`/`:delete` use.
//! Then `ex_put` calls `do_put(..., PUT_LINE)`, which OVERRIDES the register
//! type to linewise.

mod common;

use common::Fixture;

fn ex(f: &mut Fixture, line: &str) {
    let mut keys: Vec<String> = vec![":".to_owned()];
    keys.extend(line.chars().map(|c| c.to_string()));
    keys.push("<CR>".to_owned());
    f.feed(keys);
}

fn last_status(f: &Fixture) -> String {
    f.host.statuses.last().cloned().unwrap_or_default()
}

fn put(text: &str, pre: &[&str], line: &str) -> (String, String) {
    let mut f = Fixture::new(text);
    f.feed(pre.iter().copied());
    ex(&mut f, line);
    (f.text(), last_status(&f))
}

/// `:put /` pastes the last search pattern. vim 9.1 (`/bb` then `:put/`):
/// the pattern lands as its own line. The engine used to E488 the `/` because
/// its inner accept list disagreed with the outer boundary list.
#[test]
fn put_search_register() {
    let (text, status) = put("aaa\nbbb\nccc\n", &["/", "b", "b", "<CR>"], "put /");
    assert_eq!(
        text, "aaa\nbbb\nbb\nccc\n",
        "vim 9.1: :put/ pastes @/ {status}"
    );
    assert!(status.is_empty(), "no error: {status}");
}

/// `:put /` with NO previous search is E35, not E488 and not an empty paste
/// (oracle: `:put/` on a fresh buffer → "E35: No previous regular expression").
#[test]
fn put_search_register_without_search_is_e35() {
    let (text, status) = put("aaa\nbbb\n", &[], "put /");
    assert_eq!(text, "aaa\nbbb\n", "nothing pasted");
    assert!(
        status.starts_with("E35:"),
        "vim 9.1: E35 for an unset search pattern, got {status}"
    );
}

/// `:put %` is the buffer name, read live from the host. The engine used to
/// answer E488. Oracle (`a.txt` holding `aaa/bbb/ccc`, cursor moved to the
/// last line by `G`, then `:put %`) writes back `aaa\nbbb\nccc\na.txt\n`, so
/// the name lands AFTER the cursor line like every other `:put`.
#[test]
fn put_percent_register_is_the_buffer_name() {
    let mut f = Fixture::new("aaa\nbbb\nccc\n");
    f.feed(["G"]);
    ex(&mut f, "put %");
    // tests/common's host names its buffer "test-buffer"
    assert_eq!(
        f.text(),
        "aaa\nbbb\nccc\ntest-buffer\n",
        "vim 9.1: :put% pastes the file name below the cursor line, got {:?}",
        f.text()
    );
}

/// `:put :` with no PREVIOUS command line is E30 — the current `:put :` is
/// recorded only AFTER it runs, so it never pastes itself (ex_docmd.c: "Do
/// this AFTER executing the command to make :@: work"; oracle typeahead
/// `G:put :\rG:put :` → one `put :` line, then a second, never a self-copy of
/// the command that is running).
#[test]
fn put_colon_register_is_the_previous_command_line() {
    let mut f = Fixture::new("aaa\nbbb\n");
    f.feed(["G"]);
    ex(&mut f, "put :");
    assert_eq!(
        f.text(),
        "aaa\nbbb\n",
        "the first :put : has no previous line"
    );
    assert!(
        last_status(&f).starts_with("E30:"),
        "vim 9.1: E30: No previous command line, got {}",
        last_status(&f)
    );
    f.feed(["G"]);
    ex(&mut f, "put :");
    assert_eq!(
        f.text(),
        "aaa\nbbb\nput :\n",
        "the SECOND :put : pastes the PREVIOUS one"
    );
}

/// `:put .` with no insert yet is E29 (oracle), not the generic E353.
#[test]
fn put_last_insert_register_without_insert_is_e29() {
    let (text, status) = put("aaa\nbbb\n", &[], "put .");
    assert_eq!(text, "aaa\nbbb\n", "nothing pasted");
    assert!(
        status.starts_with("E29:"),
        "vim 9.1: E29: No inserted text yet, got {status}"
    );
}

/// `:put _` — the blackhole reads as an EMPTY register, and PUT_LINE turns
/// that into one empty line (oracle `:put _` on `a\nb\nc\n` → `a\nb\nc\n\n`).
/// The same register through plain `p` inserts nothing at all.
#[test]
fn put_blackhole_lands_one_empty_line() {
    let (text, status) = put("aaa\nbbb\n", &["G"], "put _");
    assert_eq!(text, "aaa\nbbb\n\n", "vim 9.1: :put_ adds an empty line");
    assert!(status.is_empty(), "no error: {status}");

    let mut f = Fixture::new("aaa\nbbb\n");
    f.feed(["G", "\"", "_", "p"]);
    assert_eq!(f.text(), "aaa\nbbb\n", "p of the blackhole inserts nothing");
}

/// `:put =1+2` — for the `=` register vim takes the REST OF THE LINE as an
/// expression (ex_docmd.c set_expr_line), so the digits are not trailing
/// junk. The value lands as a line; the engine used to E492 the whole command.
#[test]
fn put_expression_register_evaluates_the_rest_of_the_line() {
    let (text, status) = put("aaa\nbbb\nccc\n", &["G"], "put =1+2");
    assert_eq!(text, "aaa\nbbb\nccc\n3\n", "vim 9.1: :put =1+2 pastes 3");
    assert!(status.is_empty(), "no error: {status}");

    // an empty expression is SILENT (get_expr_line returns NULL, do_put
    // returns before reporting) — oracle `:put =` changes nothing
    let (text, status) = put("aaa\nbbb\n", &["G"], "put =");
    assert_eq!(text, "aaa\nbbb\n");
    assert!(
        status.is_empty(),
        "no error for an empty expression: {status}"
    );
}

/// A bad expression is E15/E121 and the command does not run (oracle
/// `:put =bogus` → "E121: Undefined variable: bogus"; the engine's expression
/// subset reports E15 for anything it cannot evaluate).
#[test]
fn put_expression_error() {
    let (text, status) = put("aaa\nbbb\n", &["G"], "put =bogus");
    assert_eq!(text, "aaa\nbbb\n", "nothing pasted");
    assert!(
        status.starts_with("E15:") || status.starts_with("E121:"),
        "vim 9.1: an expression error, got {status}"
    );
}

/// Registers outside vim's set are E488 "Trailing characters" naming the tail
/// — including `` ` `` and `'`, which are NORMAL-mode motion prefixes but not
/// yank registers at all (`:put`` oracle: "E488: Trailing characters: `").
#[test]
fn put_rejects_non_register_characters_as_trailing() {
    for (cmd, tail) in [
        ("put `", "`"),
        ("put '", "'"),
        ("put ~", "~"),
        ("put ,", ","),
    ] {
        let (text, status) = put("aaa\nbbb\n", &["G"], cmd);
        assert_eq!(text, "aaa\nbbb\n", "{cmd} must not paste");
        assert!(
            status.contains("E488") && status.ends_with(tail),
            "vim 9.1: E488 naming {tail:?}, got {status}"
        );
    }
}

/// `:putx` is E492 (the LETTER extends the command word, so the name itself is
/// unknown) while `:put'` is E488 (a non-letter starts the argument). The
/// engine used to answer E492 for both.
#[test]
fn put_letter_suffix_is_unknown_command_not_trailing() {
    let (text, status) = put("aaa\nbbb\n", &["G"], "putx");
    assert_eq!(text, "aaa\nbbb\n");
    assert!(
        status.starts_with("E492:"),
        "vim 9.1: :putx is not a command, got {status}"
    );
}

/// `:put #` is E23 "No alternate file" (oracle) — vim distinguishes the
/// missing ALTERNATE from a plain empty register.
#[test]
fn put_alternate_file_register_error() {
    let (text, status) = put("aaa\nbbb\n", &["G"], "put #");
    assert_eq!(text, "aaa\nbbb\n");
    assert!(
        status.starts_with("E23:"),
        "vim 9.1: E23: No alternate file, got {status}"
    );
}

/// `:put` is FORCED LINWISE while `p` keeps the stored type: the same
/// charwise register `@c = "xy"` gives a new LINE through `:put c` and an
/// in-line splice through `c`+`p` (oracle: `:let @c="xy"` `G` `:put c` →
/// `...\nxy\n`; the engine used to paste charwise for both).
#[test]
fn put_forces_linewise_but_p_keeps_the_type() {
    let mut f = Fixture::new("aaa\nbbb\nccc\n");
    f.vim.registers.lock().unwrap().store(
        'c',
        "xy".to_owned(),
        vimcore::registers::RegisterKind::Charwise,
    );
    f.feed(["G"]);
    ex(&mut f, "put c");
    assert_eq!(
        f.text(),
        "aaa\nbbb\nccc\nxy\n",
        "vim 9.1: :put c lands a line (PUT_LINE), got {:?}",
        f.text()
    );

    // `p` keeps the charwise type: G puts the cursor on the first non-blank
    // of the last line, and charwise put inserts AFTER that char, so `ccc`
    // becomes `cxycc` (oracle `:normal! G"cp` on aaa/bbb/ccc).
    let mut g = Fixture::new("aaa\nbbb\nccc\n");
    g.vim.registers.lock().unwrap().store(
        'c',
        "xy".to_owned(),
        vimcore::registers::RegisterKind::Charwise,
    );
    g.feed(["G", "\"", "c", "p"]);
    assert_eq!(g.text(), "aaa\nbbb\ncxycc\n", "p keeps the charwise type");
}

/// The WIDER reading set is specific to `:put`: `:yank /` and `:delete /`
/// ask for WRITABLE registers and vim rejects `/` there with E488 (oracle
/// `:yank /` → "E488"). The engine must keep them strict.
#[test]
fn yank_and_delete_stay_strict_about_read_only_registers() {
    for cmd in ["yank /", "yank %", "delete /", "delete %", "delete :"] {
        let (text, status) = put("aaa\nbbb\nccc\n", &["G"], cmd);
        assert_eq!(text, "aaa\nbbb\nccc\n", "{cmd} must not run");
        assert!(
            status.starts_with("E488"),
            "vim 9.1: E488 for {cmd}, got {status}"
        );
    }
}

/// The writable specials still pack for `:yank`/`:delete` (oracle `d#`, `d_`,
/// `d"`, `d-`, `d*`, `d+` all delete the line).
#[test]
fn delete_still_accepts_the_writable_specials() {
    for cmd in ["d _", "d -", "d #", "d +", "d *", "d \""] {
        let (text, status) = put("aaa\nbbb\nccc\n", &["G"], cmd);
        assert_eq!(text, "aaa\nbbb\n", "{cmd} deletes the line, got {text:?}");
        assert!(status.is_empty(), "no error for {cmd}: {status}");
    }
}

/// A packed digit stays a REGISTER, never a count (`:put3` = `"3`), and the
/// tail after it is E488 naming only the tail (oracle `:put3x` →
/// "E488: Trailing characters: x").
#[test]
fn put_digit_packs_as_register_with_strict_tail() {
    let (text, status) = put("aaa\nbbb\n", &["G"], "put3");
    assert_eq!(text, "aaa\nbbb\n");
    assert!(
        status.starts_with("E353") && status.ends_with('3'),
        "vim 9.1: E353 names register 3, got {status}"
    );

    let (text, status) = put("aaa\nbbb\n", &["G"], "put 3x");
    assert_eq!(text, "aaa\nbbb\n");
    assert!(
        status.ends_with('x'),
        "vim 9.1: E488 names only the tail x, got {status}"
    );
}

/// The multibyte head must not panic (a former `&tok[1..]` byte slice):
/// oracle `:put中` → "E488: Trailing characters: 中".
#[test]
fn put_multibyte_head_is_trailing_not_panic() {
    let (text, status) = put("aaa\nbbb\n", &["G"], "put 中");
    assert_eq!(text, "aaa\nbbb\n");
    assert!(
        status.contains("E488") && status.ends_with('中'),
        "vim 9.1: E488 names 中, got {status}"
    );
}
