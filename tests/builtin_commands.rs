//! Builtin-command regressions: `gi` / `ZZ` / `ZQ` and count+`gg` with the
//! builtin `g` chord table (a user mapping with the same prefix shadows
//! builtin chords — mappings go through the Waiting path; builtins share one
//! trie and never conflict).
//!
//! Drives the engine through the shared TCK-conforming harness
//! ([`common::Fixture`]) rather than a hand-rolled buffer host.

mod common;

use common::Fixture;
use vimcore::key::Key;
use vimcore::mode::Mode;
use vimcore::state::KeyResult;

/// Feed keys one `handle_key` call per keystroke and place insert-mode
/// printables the way the harness IME channel does: the engine declines a
/// printable in Insert mode (`KeyResult::Unknown`) and the host puts the text
/// at the cursor ([`Fixture::type_text`], i.e. `record_typed_text` +
/// `insert_text_at_cursor`).
fn feed(f: &mut Fixture, keys: &[&str]) {
    for k in keys {
        let key = Key::parse(k);
        let result = f.feed_raw(key.clone());
        if result == KeyResult::Unknown && matches!(f.vim.mode(), Mode::Insert) {
            if let Some(c) = key.printable_char() {
                f.type_text(&c.to_string());
            }
        }
    }
}

/// 120 lines, no trailing newline (the `50gg` count has to land past the
/// viewport to be observable).
fn fixture() -> Fixture {
    let mut f = Fixture::new(
        &(1..=120)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    // the host premise these tests were written against
    f.host.viewport = (0, 30);
    f
}

#[test]
fn count_gg_moves_through_builtin_g_chord_table() {
    let mut f = fixture();
    feed(&mut f, &["5", "0", "g", "g"]);
    assert_ne!(f.cursor(), 0, "50gg should move the cursor");
}

#[test]
fn gi_inserts_at_last_insert_exit() {
    let mut f = Fixture::new("hello\nworld\n");
    // A append at line end → esc → gg; gi should return to line 0 end in insert
    feed(&mut f, &["A", "X", "escape", "g", "g"]);
    assert_eq!(f.cursor(), 0);
    feed(&mut f, &["g", "i"]);
    assert!(matches!(f.vim.mode(), Mode::Insert), "gi enters insert");
    // `^`/gi stops ONE PAST the last inserted char (vim 9.1 oracle, audit E9:
    // the old pin stopping on 'X' itself was wrong)
    assert_eq!(f.cursor(), 6, "gi at last insert exit");
}

#[test]
fn zz_saves_and_quits_zq_quits() {
    let mut f = fixture();
    feed(&mut f, &["Z", "Z"]);
    assert!(
        f.host.saved >= 1 && f.host.close_requested,
        "ZZ = save + close"
    );

    let mut f = fixture();
    feed(&mut f, &["Z", "Q"]);
    assert!(
        f.host.saved == 0 && f.host.close_requested,
        "ZQ = close without saving"
    );
}

/// `:b` / `:b1` re-select the current buffer quietly; `:b2` is E86 and
/// `:b0` E939. vim 9.1 probes: `:b`/`:b1` print nothing, `:b2` →
/// "E86: Buffer 2 does not exist", `:b0` → "E939: Positive count required".
/// A non-numeric `:b{word}` stays the generic unknown-command E492 (the
/// history walk's `:bb` probe).
#[test]
fn colon_b_addresses_the_current_buffer() {
    for (cmd, expected) in [
        ("b", None),
        ("b1", None),
        ("b2", Some("E86")),
        ("b0", Some("E939")),
        ("bb", Some("E492")),
    ] {
        let mut f = fixture();
        f.feed([":"])
            .feed(cmd.chars().map(|c| c.to_string()))
            .feed(["<CR>"]);
        let got = f.host.statuses.iter().find(|s| s.starts_with('E'));
        match expected {
            None => assert!(got.is_none(), ":{cmd} is quiet, got {got:?}"),
            Some(code) => assert!(
                got.is_some_and(|s| s.starts_with(code)),
                ":{cmd} reports {code}, got {:?}",
                f.host.statuses
            ),
        }
    }
}

/// `:n`/`:N` with no other buffer is vim's E163. The default host reports
/// that it has nothing to switch to.
#[test]
fn colon_next_without_another_buffer_is_e163() {
    for cmd in ["n", "N"] {
        let mut f = fixture();
        f.feed([":"])
            .feed(cmd.chars().map(|c| c.to_string()))
            .feed(["<CR>"]);
        assert!(
            f.host.statuses.iter().any(|s| s.contains("E163")),
            ":{cmd} → E163, got {:?}",
            f.host.statuses
        );
    }
}
