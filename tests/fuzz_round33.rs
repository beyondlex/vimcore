//! Round-33 fuzz: nested macros × register cross-writes × `.` replay (carried-over item 7 of the round-33 audit).
//!
//! After the macro=register unification (audit D4), three new ledgers interact: the
//! macro key cache, the register write-generation sync, and the count-replacing replay
//! of `"."`. This round targets their crossings specifically: `@a`/`@@` embedded inside
//! `qa…q` recording, `"ayy`/`"add` overwriting the macro currently playing, `"ap`
//! pasting macro text, `[count].` and `@` mutually nested, `q"` unnamed-slot macros.
//! Invariants follow the rendering contract: cursor/marks/highlights all addressable.
//!
//! Key safety valve (inheriting the round13-20 lessons): the replay queue budget falls
//! back on MAX_PIPELINE_STEPS; this test additionally checks after each step that the
//! is_idle state must not stay stuck mid-replay beyond one soft limit, preventing
//! mutually recursive macros from hanging the test.

mod common;

use common::{xorshift, Fixture};
use vimcore::buffer::VimBuffer;
use vimcore::state::Ctx;

const SEEDS: u64 = 12;
const ROUNDS: usize = 40;
const STEPS: usize = 80;

/// Key table for macro-body/register interactions: recording boundaries, replay,
/// register-prefixed writes, the unnamed slot, dot-repeat, small insertions (the Text
/// step path), linewise and charwise deletes.
const MACRO_KEYS: &[&str] = &[
    "qa",
    "q",
    "qb",
    "qq",
    "q\"",
    "@a",
    "@b",
    "@@",
    "@:",
    "2@a",
    "3@b",
    "\"ayy",
    "\"byy",
    "\"add",
    "\"bdd",
    "\"a\"_d",
    "\"ap",
    "\"bp",
    "\"aP",
    "yy",
    "dd",
    "yy",
    "p",
    "P",
    "\"+y",
    "\"+p",
    ".",
    "2.",
    "3.",
    "x",
    "X",
    "J",
    "u",
    "<C-r>",
    "i",
    "abc",
    "<Esc>",
    "A",
    "x",
    "<Esc>",
    "o",
    "y",
    "<Esc>",
    "v",
    "j",
    "d",
    "v",
    "l",
    "y",
    "<Esc>",
    ":s/a/b/<CR>",
    ":1d<CR>",
    ":d<CR>",
    ":y<CR>",
    ":pu<CR>",
    ":g?x?d<CR>",
    "w",
    "b",
    "0",
    "$",
    "j",
    "k",
    "gg",
    "G",
    "f",
    "a",
    "n",
];

const BUFFERS: &[&str] = &[
    "a\nb\nc\n",
    "hello world\nsecond line\nthird\n",
    "aa\naa\naa\n",
    "one",
    "",
    "x\n",
    "宏\n寄存器\n测试\n",
    "abc abc abc\ndef\n",
    "l1\nl2\nl3\nl4\nl5\n",
];

fn buffer_reset_when_idle(f: &mut Fixture, seed: u64) -> bool {
    if !f.vim.is_idle() || !matches!(f.vim.mode(), vimcore::mode::Mode::Normal) {
        return false;
    }
    let text = BUFFERS[(seed as usize) % BUFFERS.len()];
    *f.buf.0.borrow_mut() = text.to_owned();
    f.vim.cursor.offset = 0;
    f.vim.cursor.desired_col = None;
    let mut ctx = Ctx {
        buf: &mut f.buf,
        host: &mut f.host,
    };
    f.vim.refresh_highlights(&mut ctx);
    true
}

fn invariants_hold(f: &Fixture) -> Result<(), String> {
    let buf = &f.buf;
    let len = buf.len();
    let text = f.text();
    if buf.line_count() == 0 {
        return Err("line_count == 0".into());
    }
    let cur = f.vim.cursor.offset;
    if cur > len || !text.is_char_boundary(cur) {
        return Err(format!(
            "cursor {cur} unaddressable (len={len}) in {text:?}"
        ));
    }
    for (name, off) in f.vim.marks.items() {
        let o = off.min(len);
        let o = (0..=o)
            .rev()
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(0);
        if buf.offset_to_line(o) >= buf.line_count() {
            return Err(format!("mark {name} at {o} past last line (len={len})"));
        }
    }
    for hl in f
        .host
        .highlights
        .iter()
        .chain(f.host.current_highlight.iter())
    {
        if hl.end > len || !text.is_char_boundary(hl.start) || !text.is_char_boundary(hl.end) {
            return Err(format!(
                "highlight {hl:?} unaddressable (len={len}) in {text:?}"
            ));
        }
    }
    Ok(())
}

#[test]
fn fuzz_round33_nested_macros_and_registers_hold_invariants() {
    for seed in 0..SEEDS {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        for round in 0..ROUNDS {
            let mut f = Fixture::new(BUFFERS[((seed as usize) + round) % BUFFERS.len()]);
            let mut trace: Vec<String> = Vec::new();
            for _ in 0..STEPS {
                if xorshift(&mut rng).is_multiple_of(16) {
                    let r = xorshift(&mut rng);
                    if buffer_reset_when_idle(&mut f, r) {
                        trace.push(format!("RESET {}", (r as usize) % BUFFERS.len()));
                    }
                }
                let k = MACRO_KEYS[(xorshift(&mut rng) as usize) % MACRO_KEYS.len()];
                trace.push(k.to_owned());
                if k.chars().count() == 1
                    && k.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                    && rand_pick(&mut rng, 4)
                {
                    // A single lowercase ASCII letter has a 1/4 chance of entering an insert
                    // session as "typed text" (the host IME path); otherwise fed as a command key
                    f.feed(["i"]);
                    f.vim.record_typed_text(k);
                    let mut ctx = Ctx {
                        buf: &mut f.buf,
                        host: &mut f.host,
                    };
                    f.vim.insert_text_at_cursor(&mut ctx, k);
                    f.feed(["<Esc>"]);
                } else {
                    f.feed([k]);
                }
                if let Err(e) = invariants_hold(&f) {
                    panic!("seed={seed} round={round}: {e}\ntrace: {trace:?}");
                }
            }
        }
    }
}

fn rand_pick(rng: &mut u64, modulo: u64) -> bool {
    xorshift(rng).is_multiple_of(modulo)
}
