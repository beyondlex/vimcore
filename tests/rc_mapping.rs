//! rc-mapping regressions: a user's `~/.config/pandagit/vimrc`-shaped
//! `<Leader>` chord and a `noremap` RHS that dispatches `:action` to the host.
//!
//! Drives the engine through the shared TCK-conforming harness
//! ([`common::Fixture`]) rather than a hand-rolled buffer host.

mod common;

use common::Fixture;
use vimcore::key::Key;
use vimcore::state::KeyResult;

/// Feed one pre-parsed key per `handle_key` call, returning the engine's
/// verdict (the harness IME channel is not needed: these chords never type
/// text into the buffer).
fn feed_key(f: &mut Fixture, key: Key) -> KeyResult {
    f.feed_raw(key)
}

#[test]
fn user_style_three_key_leader_mapping_fires() {
    // Reproduce the user scenario: `map <Leader>ah :action AcceptLeft<CR>` in
    // ~/.config/pandagit/vimrc (no let mapleader in the file → <Leader> = library-default backslash)
    let text = "map <Leader>ah :action AcceptLeft<CR>\nmap <Leader>al :action AcceptRight<CR>";
    let cfg = vimcore::config::parse(text);
    assert_eq!(cfg.mappings.len(), 4, "two maps × Normal/Visual");

    let mut f = Fixture::new("x\n");
    // the host premise this test was written against
    f.host.viewport = (0, 30);
    f.vim.apply_config(&cfg);
    for k in ["\\", "a", "h"] {
        let key = Key::parse(k);
        feed_key(&mut f, key);
    }
    assert_eq!(
        f.host.actions.as_slice(),
        ["AcceptLeft"],
        "the three-key leader chord should dispatch :action"
    );
}

#[test]
fn leader_mapping_parses_and_fires() {
    let cfg = vimcore::config::parse("noremap <Leader>d :action Foo<CR>");
    eprintln!("mappings={}", cfg.mappings.len());
    for m in &cfg.mappings {
        eprintln!(
            "class={:?} lhs={:?} rhs={:?} noremap={}",
            m.class, m.lhs, m.rhs, m.noremap
        );
    }
    assert!(!cfg.mappings.is_empty(), "rc mappings should be parsed");

    let mut f = Fixture::new("hello\nworld\n");
    // the host premise this test was written against
    f.host.viewport = (0, 30);
    f.vim.apply_config(&cfg);
    for k in ["\\", "d"] {
        let r = feed_key(&mut f, Key::char(k.chars().next().unwrap()));
        eprintln!(
            "key {k} -> {r:?} mode={:?} cmdline={:?}",
            f.vim.mode(),
            f.vim.cmdline.buffer
        );
    }
    assert_eq!(
        f.host.actions.as_slice(),
        ["Foo"],
        "the :action in the mapping RHS should dispatch to the host"
    );
}
