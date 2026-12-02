//! audit7_diff: differential fuzz runner for domain B of the sixth independent
//! audit round (motions/operators/visual × random key sequences vs `/usr/bin/vim`
//! measured output). Formerly `tests/audit7_b.rs`, an `#[ignore]`d test target;
//! moved out of `tests/` because an ignored target is dead weight in the test
//! tree (it costs a compile slot in every suite run and never runs). It is a
//! bug-discovery tool, not a regression gate: shapes it catches get converted
//! into targeted assertions in separate files (e.g. `tests/audit8_a.rs`).
//!
//! Like the old `#[ignore]`d test, `main` reports mismatches on stderr and
//! always exits 0 — a fuzz run is triage material, not a pass/fail assertion.
//!
//! # Running it
//!
//! Standalone, against the rlib `cargo build` already produced (no Cargo.toml
//! change needed; run from the repo root):
//!
//! ```sh
//! cargo build                              # refreshes target/debug/deps
//! RLIB=$(ls -t target/debug/deps/libvimcore-*.rlib | head -1)
//! rustc --edition 2021 -O -o /tmp/audit7_diff tools/audit7_diff.rs \
//!     --extern vimcore="$RLIB" -L target/debug/deps
//! /tmp/audit7_diff
//! ```
//!
//! Or wire it up as an example (needs the `[[example]]` stanza below in
//! Cargo.toml, then `cargo run --release --example audit7_diff`):
//!
//! ```toml
//! [[example]]
//! name = "audit7_diff"
//! path = "tools/audit7_diff.rs"
//! ```
//!
//! The runner shells out to `/usr/bin/vim` (the behavioral oracle) and writes
//! per-case scratch files under `/tmp`; a single pass spawns up to 200 vims, so
//! the `-O` build above is worth it. vim's screen output lands on this
//! process's stdout (the oracle command does not capture it), so redirect it:
//!
//! ```sh
//! /tmp/audit7_diff >/dev/null 2>/tmp/audit7_diff.txt   # mismatches are on stderr
//! ```
//!
//! Each case costs the watchdog's 8s join even when vim exits early, so a full
//! pass is slow by design — same as the `#[ignore]`d test it came from.
//!
//! Sampling discipline aligned on both sides: the vim side runs fully through
//! typeahead (`:set binary` → `:w!` → `writefile(line2byte+col-1)` → `:qa!`,
//! startup commands excluded, an 8s watchdog catches blocking), **control keys
//! always as raw bytes** (`-s` does not expand `\<C-v>` notation, see
//! [`vim_keys`]), arrow keys are never generated (that channel needs expect
//! PTY); on the engine side options are pinned to vim factory values
//! (`ts=8 sw=8 noet`), and tokens enter the key pipeline **character by
//! character** (see [`engine_tokens`]; feeding a multi-char token whole into
//! `Key::parse` turns it into an unknown key that gets swallowed). Key
//! sequences do not type inside insert mode (they exit insert with `<Esc>`),
//! to avoid losing characters through the "host text channel" and producing
//! false positives.

// The shared harness lives in the test tree; reach it by path so this file can
// be compiled outside Cargo (see "Running it" above).
#[path = "../tests/common/mod.rs"]
mod common;

use common::Fixture;

// ---------------------------------------------------------------------------
// Differential fuzz (for discovering new bugs, not run by default)
// ---------------------------------------------------------------------------

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

thread_local! {
    static SEED: RefCell<u64> = const { RefCell::new(0x1234_5678) };
}

fn rng() -> u64 {
    SEED.with(|s| {
        let mut x = *s.borrow();
        // xorshift64
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *s.borrow_mut() = x;
        x
    })
}

fn pick<T: Clone>(v: &[T]) -> T {
    v[(rng() as usize) % v.len()].clone()
}

fn chance(p: u32) -> bool {
    (rng() % 100) < p as u64
}

// a "motion" is a token sequence
fn gen_motion() -> Vec<String> {
    let pick: String = pick(&[
        "w", "b", "e", "ge", "W", "B", "E", "h", "l", "j", "k", "0", "^", "$", "G", "gg", "{", "}",
        "(", ")", "%", "iw", "aw", "is", "as", "ip", "ap", "iW", "aW",
    ])
    .to_string();
    match pick.as_str() {
        "f" | "F" | "t" | "T" => {
            let c = (b'a' + (rng() as u8 % 26)) as char;
            vec![pick, c.to_string()]
        }
        "iw" | "aw" | "is" | "as" | "ip" | "ap" | "iW" | "aW" | "it" | "at" | "ib" | "ab" => {
            vec![pick]
        }
        _ => {
            // sometimes a count before the motion
            if chance(20) {
                let n = (rng() % 9 + 1) as u8;
                vec![n.to_string(), pick]
            } else {
                vec![pick]
            }
        }
    }
}

fn gen_command() -> Vec<String> {
    let op: String = pick(&[
        "d", "y", "c", "gU", "gu", "g~", "x", "s", "C", "S", "R", "J", "~", "p", "P", "u", "o",
        "O", "A", "I",
    ])
    .to_string();
    match op.as_str() {
        "d" | "y" | "gU" | "gu" | "g~" => {
            let mut v: Vec<String> = Vec::new();
            if op.len() == 1 {
                v.push(op);
            } else {
                v.push("g".to_string());
                v.push(op[1..].to_string());
            }
            v.extend(gen_motion());
            v
        }
        "c" | "s" => {
            let mut v = if op == "c" {
                let mut v = gen_motion();
                v.insert(0, "c".to_string());
                v
            } else {
                vec!["s".to_string()]
            };
            v.push("<Esc>".to_string());
            v
        }
        "x" | "C" | "S" | "R" | "J" | "~" | "p" | "P" | "u" | "o" | "O" | "A" | "I" | "i" | "a" => {
            // insert-entering ops must be followed by <Esc> so vim doesn't
            // block waiting for input
            let mut v: Vec<String> = if chance(25) {
                vec![(rng() % 9 + 1).to_string()]
            } else {
                vec![]
            };
            v.push(op);
            v.push("<Esc>".to_string());
            v
        }
        _ => vec![op],
    }
}

fn gen_visual() -> Vec<String> {
    let vk: String = pick(&["v", "V", "<C-v>"]).to_string();
    let mut v: Vec<String> = vec![vk];
    v.extend(gen_motion());
    // op
    let op: String = pick(&["d", "y", "x", "c", "gU", "gu"]).to_string();
    if op == "c" {
        v.push("c".to_string());
        v.push("<Esc>".to_string());
    } else if op.len() == 2 {
        v.push("g".to_string());
        v.push(op[1..].to_string());
    } else {
        v.push(op);
    }
    v
}

fn gen_seq() -> Vec<String> {
    let mut v = Vec::new();
    let n = 1 + (rng() % 4);
    for _ in 0..n {
        let r = rng() % 10;
        if r < 5 {
            v.extend(gen_command());
        } else if r < 8 {
            // a plain motion
            v.extend(gen_motion());
        } else {
            v.extend(gen_visual());
        }
    }
    v
}

/// Named keys → **raw control bytes**. `-s {scriptin}` reads a raw keystream;
/// vim's `\<C-v>` notation is **not expanded** here: the old implementation fed
/// `\<C-v>` as text, so the oracle side received the six characters `\`, `<`,
/// `C`, `-`, `v`, `>` (blockwise visual never started and the buffer got messed
/// up by normal keys like `\`/`<`) — a whole batch of "engine errors" was
/// actually false positives. Arrow keys likewise cannot use this channel
/// (on record across many NOTES rounds: must go through expect PTY), so the
/// generator never produces them.
fn vim_keys(tokens: &[String]) -> String {
    let mut s = String::new();
    for t in tokens {
        s.push_str(match t.as_str() {
            "<Esc>" => "\u{1b}",
            "<C-a>" => "\u{01}",
            "<C-b>" => "\u{02}",
            "<C-d>" => "\u{04}",
            "<C-e>" => "\u{05}",
            "<C-f>" => "\u{06}",
            "<C-g>" => "\u{07}",
            "<C-n>" => "\u{0e}",
            "<C-o>" => "\u{0f}",
            "<C-p>" => "\u{10}",
            "<C-r>" => "\u{12}",
            "<C-t>" => "\u{14}",
            "<C-u>" => "\u{15}",
            "<C-v>" => "\u{16}",
            "<C-w>" => "\u{17}",
            "<C-x>" => "\u{18}",
            "<C-y>" => "\u{19}",
            "<BS>" => "\u{08}",
            "<Space>" => " ",
            "<CR>" => "\r",
            other => other,
        });
    }
    s
}

/// The generator's multi-char tokens (`gg`/`ge`/`aw`/`iW`…) are a **char-by-char**
/// keystream on the vim side, so the engine side must also feed them char by char
/// into `Key::parse`: `Key::parse("aw")` falls into `KeyKind::Named("aw")` (an
/// unknown key, swallowed directly), so the whole text object/motion **never
/// happened** on the engine side while vim executed it normally — that granularity
/// mismatch mass-produced the old runner's batch of "diffs" (`<...>` and single
/// chars were already aligned).
fn engine_tokens(tokens: &[String]) -> Vec<String> {
    let mut v = Vec::with_capacity(tokens.len());
    for t in tokens {
        if t.starts_with('<') || t.chars().count() == 1 {
            v.push(t.clone());
        } else {
            v.extend(t.chars().map(|c| c.to_string()));
        }
    }
    v
}

fn oracle(initial: &str, tokens: &[String]) -> Option<(String, usize)> {
    use std::io::Write;
    let id = {
        let mut h = DefaultHasher::new();
        initial.hash(&mut h);
        tokens.hash(&mut h);
        h.finish()
    };
    let vin = format!("/tmp/ora_{id:x}.in");
    let vout = format!("/tmp/ora_{id:x}.out");
    let vcur = format!("/tmp/ora_{id:x}.cur");
    let vkeys = format!("/tmp/ora_{id:x}.keys");
    {
        let mut f = std::fs::File::create(&vin).ok()?;
        f.write_all(initial.as_bytes()).ok()?;
    }
    let keys = format!(
        ":set binary\r{}:w! {}\r:call writefile([string(line2byte(line(\".\"))+col(\".\")-1)],\"{}\")\r:qa!\r",
        vim_keys(tokens), vout, vcur
    );
    {
        let mut f = std::fs::File::create(&vkeys).ok()?;
        f.write_all(keys.as_bytes()).ok()?;
    }
    let mut child = std::process::Command::new("/usr/bin/vim")
        .args(["-Nu", "NONE", "-N", "-i", "NONE", "-n", "-s", &vkeys, &vin])
        .spawn()
        .ok()?;
    let pid = child.id();
    let watchdog = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(8));
        let _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status();
    });
    let status = child.wait().ok()?;
    let _ = watchdog.join();
    if !status.success() {
        return None;
    }
    let text = std::fs::read_to_string(&vout).unwrap_or_default();
    let cur = std::fs::read_to_string(&vcur)
        .ok()?
        .trim()
        .parse::<usize>()
        .ok()
        .map(|c| c.saturating_sub(1));
    let _ = std::fs::remove_file(&vin);
    let _ = std::fs::remove_file(&vkeys);
    let _ = std::fs::remove_file(&vout);
    let _ = std::fs::remove_file(&vcur);
    cur.map(|c| (text, c))
}

fn engine_run(initial: &str, tokens: &[String]) -> (String, usize) {
    let mut f = Fixture::new(initial);
    // align options with vim defaults to reduce false positives
    f.feed([
        ":", "s", "e", "t", " ", "t", "s", "=", "8", " ", "s", "w", "=", "8", " ", "n", "o", "e",
        "t", "<CR>",
    ]);
    f.feed(engine_tokens(tokens).iter().map(|s| s.as_str()));
    (f.text(), f.cursor())
}

fn main() {
    let samples: Vec<&str> = vec![
        "abc def ghi\njkl mno\n",
        "abc def\n\nghi jkl\n",
        "a b c d e\n",
        "hello world\nfoo bar baz\n",
        "one\ntwo\nthree\nfour\n",
        "  indented line\nno indent\n",
        "tab\tsplit\nhere\n",
        "x\ny\nz\n",
        "the quick brown fox\njumps over\n",
        "",
        "a",
        "中文测试 hello\nworld 世界\n",
        "foo(bar)baz(qux)\n",
        "aaa\nbbb\nccc\n",
        "word1 word2 word3\n",
    ];
    let mut mismatches = 0;
    let n = 200;
    for i in 0..n {
        SEED.with(|s| *s.borrow_mut() = 0x1234_5678 + i as u64 * 2654435761);
        let initial = pick(&samples);
        let seq = gen_seq();
        let Some((otext, ocur)) = oracle(initial, &seq) else {
            continue;
        };
        let (etext, ecur) = engine_run(initial, &seq);
        if etext != otext {
            mismatches += 1;
            eprintln!(
                "TEXT MISMATCH #{i} init={initial:?} seq={seq:?}\n  engine={etext:?}\n  vim    ={otext:?}"
            );
        } else if ecur != ocur {
            // cursor-only diff; report sparsely
            if mismatches < 30 {
                eprintln!(
                    "CUR MISMATCH #{i} init={initial:?} seq={seq:?}\n  engine={ecur} vim={ocur}"
                );
            }
        }
        if mismatches >= 60 {
            break;
        }
    }
    eprintln!("total text mismatches: {mismatches}");
}
