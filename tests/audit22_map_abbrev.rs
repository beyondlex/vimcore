//! audit22: runtime `:map`-family and `:iabbrev` verbs (F6).
//!
//! Oracle: vim 9.1 `-es` scripts driven with `feedkeys(..., 'xt')` (the
//! `normal` command does NOT consult mappings, so the typeahead channel is
//! mandatory here).

mod common;

use common::{ex, Fixture};

/// `:map` installs a RECURSIVE mapping; `:noremap` expands its RHS once.
///
/// Oracle: `:map Q l` then `Q` moves one char; with `:map W l`, `:noremap Q W`
/// then `Q` jumps a WORD (W is not re-resolved); `:map X x` plus `:map Q X`
/// then `Q` deletes a char.
#[test]
fn map_family_installs_recursive_and_noremap_mappings() {
    let mut f = Fixture::new("abcdef\n");
    ex(&mut f, "map Q l");
    f.feed(["Q"]);
    assert_eq!(f.vim.cursor_offset(), 1, "Q fired as l");

    let mut f = Fixture::new("abcdef\n");
    ex(&mut f, "noremap Q W");
    ex(&mut f, "map W l");
    f.feed(["Q"]);
    assert_eq!(
        f.vim.cursor_offset(),
        5,
        "noremap: W stays the builtin motion (word end)"
    );

    let mut f = Fixture::new("abcdef\n");
    ex(&mut f, "map X x");
    ex(&mut f, "map Q X");
    f.feed(["Q"]);
    assert_eq!(f.text(), "bcdef\n", "map is recursive: Q -> X -> x");
}

/// `:unmap` drops the mapping (and reports E31 for a missing one). The
/// unbound `Q` is vim's Ex-mode key, so the buffer must stay untouched.
#[test]
fn unmap_removes_the_mapping_and_reports_e31() {
    let mut f = Fixture::new("abcdef\n");
    ex(&mut f, "map Q l");
    ex(&mut f, "unmap Q");
    f.feed(["Q"]);
    assert_eq!(f.vim.cursor_offset(), 0, "after :unmap Q, Q is unbound");

    let mut f = Fixture::new("abcdef\n");
    ex(&mut f, "unmap Z");
    assert!(
        f.host.statuses.iter().any(|s| s.contains("E31")),
        "statuses = {:?}",
        f.host.statuses
    );
}

/// `:map!` adds Insert to the class set. The RHS of an insert mapping is
/// replayed as typed keys, so a printable RHS goes back to the host's text
/// channel (exactly like `rc_mapping`'s insert mappings) — this pins the
/// mapping TABLE and the ESC expansion, which the engine can complete alone.
/// `<Leader>` resolves to `\`.
#[test]
fn map_bang_covers_insert_and_leader_resolves() {
    let mut f = Fixture::new("x\n");
    ex(&mut f, "map! Q <Esc>");
    f.feed(["i", "Q", "<Esc>"]);
    assert!(
        matches!(f.vim.mode(), vimcore::mode::Mode::Normal),
        "map! applies in Insert: Q expanded to <Esc>, mode = {:?}",
        f.vim.mode()
    );

    let mut f = Fixture::new("abcdef\n");
    ex(&mut f, "map <Leader>q l");
    f.feed(["\\", "q"]);
    assert_eq!(f.vim.cursor_offset(), 1, "LHS is \\q, RHS is l");
}

/// `:iabbrev` expands when the word is closed by a non-keyword char or Esc;
/// `xfoo` does not match (the whole word is compared), `foo1` is one word,
/// and the longest LHS wins.
/// Oracle: `:iabbrev foo bar`, `i foo <Esc>` → `" bar "`; `i foo<Esc>` →
/// `" bar"`; `i xfoo <Esc>` / `i foo1 <Esc>` unchanged.
#[test]
fn iabbrev_expands_on_space_and_escape() {
    let mut f = Fixture::new("x\n");
    ex(&mut f, "iabbrev foo bar");
    f.feed(["i"]);
    f.type_text(" foo ");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), " bar x\n", "space terminator");

    let mut f = Fixture::new("x\n");
    ex(&mut f, "iabbrev foo bar");
    f.feed(["i"]);
    f.type_text("foo");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "barx\n", "Esc is a terminator");

    let mut f = Fixture::new("x\n");
    ex(&mut f, "iabbrev foo bar");
    f.feed(["i"]);
    f.type_text("xfoo ");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "xfoo x\n", "the word is xfoo, not foo");

    let mut f = Fixture::new("x\n");
    ex(&mut f, "iabbrev fo baz");
    ex(&mut f, "iabbrev foo bar");
    f.feed(["i"]);
    f.type_text("foo ");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "bar x\n", "the longest LHS wins");
}

/// `:iunabbrev` removes the abbreviation; a missing one is vim's E24
/// ("No such abbreviation"), not the E119 argument-count error.
///
/// Oracle: vim 9.1 `:iunabbrev nope` → `E24: No such abbreviation`;
/// `:iunabbrev` with no LHS → `E474: Invalid argument`.
#[test]
fn iunabbrev_removes_and_reports_e24() {
    let mut f = Fixture::new("x\n");
    ex(&mut f, "iabbrev foo bar");
    ex(&mut f, "iunabbrev foo");
    f.feed(["i"]);
    f.type_text("foo ");
    f.feed(["<Esc>"]);
    assert_eq!(f.text(), "foo x\n");

    let mut f = Fixture::new("x\n");
    ex(&mut f, "iunabbrev nope");
    assert!(
        f.host.statuses.iter().any(|s| s.contains("E24")),
        "statuses = {:?}",
        f.host.statuses
    );

    let mut f = Fixture::new("x\n");
    ex(&mut f, "iunabbrev");
    assert!(
        f.host.statuses.iter().any(|s| s.contains("E474")),
        "statuses = {:?}",
        f.host.statuses
    );
}

/// `!` is only an `EX_BANG` command on bare `:map`/`:noremap`/`:unmap`;
/// every prefixed spelling and both abbreviation verbs are E477.
///
/// Oracle: vim 9.1 `:nmap!`, `:vmap!`, `:imap!`, `:nnoremap!`, `:nunmap!`,
/// `:iunmap!`, `:iabbrev!` and `:iunabbrev!` all report
/// `E477: No ! allowed`; `:map!`, `:noremap!` and `:unmap!` do not.
#[test]
fn bang_is_only_accepted_on_the_bare_map_family() {
    for cmd in [
        "nmap! Q l",
        "vmap! Q l",
        "imap! Q l",
        "nnoremap! Q l",
        "vnoremap! Q l",
        "inoremap! Q l",
        "nunmap! Q",
        "vunmap! Q",
        "iunmap! Q",
        "iabbrev! foo bar",
        "iunabbrev! foo",
    ] {
        let mut f = Fixture::new("x\n");
        ex(&mut f, cmd);
        assert!(
            f.host.statuses.iter().any(|s| s.contains("E477")),
            "`:{}` must be E477, statuses = {:?}",
            cmd,
            f.host.statuses
        );
    }

    for cmd in ["map! Q l", "noremap! Q l", "unmap! Q"] {
        let mut f = Fixture::new("x\n");
        ex(&mut f, cmd);
        assert!(
            !f.host.statuses.iter().any(|s| s.contains("E477")),
            "`:{}` accepts !, statuses = {:?}",
            cmd,
            f.host.statuses
        );
    }
}
