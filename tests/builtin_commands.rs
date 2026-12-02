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
