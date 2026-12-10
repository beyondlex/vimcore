//! Shared test harness.
//!
//! One `Rc<RefCell<String>>` backs two views — a [`BufferView`] implementing
//! `VimBuffer(Mut)` and a [`HostView`] implementing `VimHost` — so a `Ctx`
//! can hold disjoint `&mut`s, exactly like a real host integration.

// every test target compiles this module separately and each uses a
// different subset of the helpers
#![allow(dead_code)]

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use vimcore::buffer::{VimBuffer, VimBufferMut};
use vimcore::host::{HostCapabilities, VimHost};
use vimcore::key::Key;
use vimcore::state::{Ctx, KeyResult, VimState};

type Shared = Rc<RefCell<String>>;

#[derive(Clone)]
pub struct BufferView(pub Shared);

impl BufferView {
    /// A standalone buffer (tests that drive the engine without a
    /// [`Fixture`], e.g. the read-only pipeline where two views of one text
    /// must not share a `RefCell`).
    pub fn from_text(text: &str) -> Self {
        BufferView(Rc::new(RefCell::new(text.to_owned())))
    }
}

impl VimBuffer for BufferView {
    fn len(&self) -> usize {
        self.0.borrow().len()
    }
    fn line_count(&self) -> usize {
        let text = self.0.borrow();
        if text.is_empty() {
            1
        } else if text.ends_with('\n') {
            text.split('\n').count() - 1
        } else {
            text.split('\n').count()
        }
    }
    fn char_at(&self, offset: usize) -> Option<char> {
        let text = self.0.borrow();
        if offset >= text.len() || !text.is_char_boundary(offset) {
            return None;
        }
        text[offset..].chars().next()
    }
    fn prev_char_offset(&self, offset: usize) -> Option<usize> {
        let text = self.0.borrow();
        if offset == 0 || offset > text.len() || !text.is_char_boundary(offset) {
            return None;
        }
        text[..offset]
            .chars()
            .next_back()
            .map(|c| offset - c.len_utf8())
    }
    fn line_range(&self, line: usize) -> Range<usize> {
        let text = self.0.borrow();
        let mut start = 0usize;
        let total = if text.is_empty() {
            1
        } else if text.ends_with('\n') {
            text.split('\n').count() - 1
        } else {
            text.split('\n').count()
        };
        if line >= total {
            return text.len()..text.len();
        }
        for (i, part) in text.split('\n').enumerate() {
            if i == line {
                let end = if i + 1 == text.split('\n').count() {
                    start + part.len()
                } else {
                    start + part.len() + 1
                };
                return start..end;
            }
            start += part.len() + 1;
        }
        start..start
    }
    fn offset_to_line(&self, offset: usize) -> usize {
        let text = self.0.borrow();
        let mut offset = offset.min(text.len());
        // The host must see whole functions: a few engine render paths (e.g. the `>` row of
        // :marks) may deliver an offset inside a multibyte char before defensive flooring
        while offset > 0 && !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let line = text[..offset].split('\n').count() - 1;
        line.min(self.line_count() - 1)
    }
    fn slice(&self, range: Range<usize>) -> String {
        self.0.borrow()[range].to_owned()
    }
}

impl VimBufferMut for BufferView {
    fn insert_text(&mut self, offset: usize, text: &str) -> bool {
        self.0.borrow_mut().insert_str(offset, text);
        true
    }
    fn delete_range(&mut self, range: Range<usize>) -> bool {
        self.0.borrow_mut().replace_range(range, "");
        true
    }
}

pub struct HostView {
    text: Shared,
    pub viewport: (usize, usize),
    pub clipboard: Option<String>,
    pub highlights: Vec<Range<usize>>,
    pub current_highlight: Option<Range<usize>>,
    pub scrolled_to: Vec<usize>,
    pub group_count: usize,
    /// `:w` counter (Ex command tests).
    pub saved: usize,
    /// `:q` flag (Ex command tests).
    pub close_requested: bool,
    /// Force flag of the latest close request (`:q!`/`:wq`/`ZZ` = true).
    pub close_forced: bool,
    /// status_message texts (Ex feedback tests).
    pub statuses: Vec<String>,
    /// dispatch_host_action ids (config bridge tests).
    pub actions: Vec<String>,
    /// bell() counter (operator/parity tests assert the engine stays quiet).
    pub bells: usize,
    /// :bfirst/:blast calls in order (true = first, false = last).
    pub first_last_calls: Vec<bool>,
    /// What first_buffer/last_buffer return (false = nothing to switch to).
    pub first_last_result: bool,
    undo_stack: Vec<(String, usize)>,
    redo_stack: Vec<(String, usize)>,
    open_group: Option<u64>,
}

impl VimHost for HostView {
    fn viewport(&self) -> (usize, usize) {
        self.viewport
    }
    fn scroll_to_line(&mut self, line: usize) {
        self.scrolled_to.push(line);
    }
    fn clipboard_write(&mut self, text: &str) {
        self.clipboard = Some(text.to_owned());
    }
    fn clipboard_read(&self) -> Option<String> {
        self.clipboard.clone()
    }
    fn set_search_highlights(&mut self, matches: &[Range<usize>], current: Option<Range<usize>>) {
        self.highlights = matches.to_vec();
        self.current_highlight = current;
    }
    fn changed(&mut self) {}

    fn bell(&mut self) {
        self.bells += 1;
    }

    fn save(&mut self) {
        self.saved += 1;
    }

    fn request_close(&mut self) {
        self.close_requested = true;
        self.close_forced = false;
    }

    fn request_close_forced(&mut self, forced: bool) {
        self.close_requested = true;
        self.close_forced = forced;
    }

    fn status_message(&mut self, message: &str) {
        self.statuses.push(message.to_owned());
    }

    fn buffer_name(&self) -> &str {
        "test-buffer"
    }

    fn dispatch_host_action_hinted(&mut self, id: &str, _strict: bool) {
        self.actions.push(id.to_owned());
    }

    fn first_buffer(&mut self) -> bool {
        self.first_last_calls.push(true);
        self.first_last_result
    }

    fn last_buffer(&mut self) -> bool {
        self.first_last_calls.push(false);
        self.first_last_result
    }

    fn begin_undo_group(&mut self, id: u64, cursor: usize) {
        if self.open_group != Some(id) {
            self.undo_stack.push((self.text.borrow().clone(), cursor));
            // a FRESH change after an undo kills the redo branch (vim's undo
            // is a tree — audit5 C-15: after `u`, `x` then `<C-r>` can only bell)
            self.redo_stack.clear();
            self.open_group = Some(id);
            self.group_count += 1;
        }
    }
    fn undo(&mut self) -> Option<usize> {
        let (text, cursor) = self.undo_stack.pop()?;
        self.redo_stack.push((self.text.borrow().clone(), cursor));
        *self.text.borrow_mut() = text;
        self.open_group = None;
        Some(cursor)
    }
    fn redo(&mut self) -> Option<usize> {
        let (text, cursor) = self.redo_stack.pop()?;
        self.undo_stack.push((self.text.borrow().clone(), cursor));
        *self.text.borrow_mut() = text;
        self.open_group = None;
        Some(cursor)
    }
    // The harness undo answers from the same shared text the engine sees, so
    // it is replay-safe by construction — declare it and keep the macro-with-
    // undo tests on the "host gets asked" path.
    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities {
            macro_host_undo: true,
        }
    }
}

/// One engine session over one buffer.
pub struct Fixture {
    pub buf: BufferView,
    pub host: HostView,
    pub vim: VimState,
    _keep: Shared,
}

impl Fixture {
    pub fn new(initial: &str) -> Self {
        let shared: Shared = Rc::new(RefCell::new(initial.to_owned()));
        Fixture {
            buf: BufferView(shared.clone()),
            host: HostView {
                text: shared.clone(),
                viewport: (0, 9),
                clipboard: None,
                highlights: Vec::new(),
                current_highlight: None,
                scrolled_to: Vec::new(),
                group_count: 0,
                saved: 0,
                close_requested: false,
                close_forced: false,
                statuses: Vec::new(),
                actions: Vec::new(),
                bells: 0,
                first_last_calls: Vec::new(),
                first_last_result: true,
                undo_stack: Vec::new(),
                redo_stack: Vec::new(),
                open_group: None,
            },
            vim: VimState::new(),
            _keep: shared,
        }
    }

    pub fn at(initial: &str, line: usize, col: usize) -> Self {
        let mut f = Fixture::new(initial);
        let line_start = f.buf.line_start(line);
        f.vim.cursor.offset = line_start + col;
        f
    }

    pub fn feed<I: AsRef<str>>(&mut self, keys: impl IntoIterator<Item = I>) -> &mut Self {
        for k in keys {
            // Key::parse (NOT parse_key_sequence): the test domain names KEYS
            // — "up" is the arrow key, "dd" would be a Named key. Ex command
            // lines must be fed one char per item (or via <...> notation).
            let key = Key::parse(k.as_ref());
            let mut ctx = Ctx {
                buf: &mut self.buf,
                host: &mut self.host,
            };
            let _ = self.vim.handle_key(&mut ctx, key);
        }
        self
    }

    /// Feed one pre-built `Key` (control chars the notation parser can't
    /// spell). Not every test crate uses it.
    pub fn feed_raw(&mut self, key: Key) -> KeyResult {
        let mut ctx = Ctx {
            buf: &mut self.buf,
            host: &mut self.host,
        };
        self.vim.handle_key(&mut ctx, key)
    }

    /// Simulate the IME text-input path (what the host does with typed text).
    pub fn type_text(&mut self, s: &str) {
        // A prompt owns typed characters as KEY events (`:`/`/`/`?`/`=` —
        // vim's cmdline input is keystrokes, not IME text). The old
        // fall-through lost the text entirely: insert_text_at_cursor
        // refuses non-insert modes, so `i<C-r>=1+1<CR>` evaluated an EMPTY
        // prompt. Feed each char through the pipeline instead.
        if matches!(self.vim.mode(), vimcore::mode::Mode::CommandLine { .. }) {
            for c in s.chars() {
                self.feed([c.to_string()]);
            }
            return;
        }
        self.vim.record_typed_text(s);
        let mut ctx = Ctx {
            buf: &mut self.buf,
            host: &mut self.host,
        };
        self.vim.insert_text_at_cursor(&mut ctx, s);
    }

    /// Simulate the IME committed-composition replacement path
    /// (`VimState::replace_range` — the host swapping a composition range).
    pub fn ime_replace(&mut self, range: std::ops::Range<usize>, text: &str) {
        let mut ctx = Ctx {
            buf: &mut self.buf,
            host: &mut self.host,
        };
        self.vim.replace_range(&mut ctx, range, text);
    }

    pub fn text(&self) -> String {
        self.buf.0.borrow().clone()
    }

    pub fn cursor(&self) -> usize {
        self.vim.cursor.offset
    }

    pub fn line(&self) -> usize {
        self.buf.offset_to_line(self.vim.cursor.offset)
    }
}

/// Convenience: run `keys` from `(line, col)` and return the fixture.
/// Deterministic xorshift64 PRNG shared by the fuzz lanes (each lane used
/// to carry its own byte-identical copy).
pub fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// 64-bit LCG shared by the fuzz lanes that want an LCG rather than
/// [`xorshift`] (rounds 23-25 carried three byte-identical copies).
pub struct Lcg(pub u64);

impl Lcg {
    pub fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Assert a byte offset is addressable in `text`: within bounds and on a
/// char boundary (the buffer end counts as a boundary).
pub fn assert_addressable(what: &str, off: usize, text: &str, ctx: &str) {
    assert!(
        off <= text.len() && (off == text.len() || text.is_char_boundary(off)),
        "{ctx}: {what} offset {off} not addressable in {text:?}"
    );
}

/// Whole-engine addressability invariant: the cursor, every line range and
/// every published highlight lie on a char boundary within the buffer.
pub fn assert_fixture_addressable(f: &Fixture, context: &str) {
    let len = f.buf.len();
    let text = f.text();
    let cur = f.vim.cursor.offset;
    assert!(
        cur <= len && text.is_char_boundary(cur),
        "{context}: cursor {cur} unaddressable (len={len}) in {text:?}"
    );
    for line in 0..f.buf.line_count() {
        let (s, e) = (f.buf.line_start(line), f.buf.line_end(line));
        assert!(
            s <= e && e <= len && text.is_char_boundary(s) && text.is_char_boundary(e),
            "{context}: line {line} range {s}..{e} broken (len={len}) in {text:?}"
        );
    }
    for hl in f
        .host
        .highlights
        .iter()
        .chain(f.host.current_highlight.iter())
    {
        assert!(
            hl.end <= len && text.is_char_boundary(hl.start) && text.is_char_boundary(hl.end),
            "{context}: highlight {hl:?} unaddressable in {text:?}"
        );
    }
}

/// Whole-engine invariant shared by the fuzz lanes (rounds 20/33/35/36 each
/// carried a byte-identical copy): the cursor, every mark and every published
/// highlight must be addressable in the current text, and the host must see
/// at least one line.
pub fn check_fixture_invariants(f: &Fixture) -> Result<(), String> {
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

pub fn edit(initial: &str, line: usize, col: usize, keys: &[&str]) -> Fixture {
    let mut f = Fixture::at(initial, line, col);
    f.feed(keys);
    f
}

/// Type one Ex command line into the prompt, char by char (`f.feed` treats
/// each item as one key; a whole line would parse as a Named key).
pub fn ex(f: &mut Fixture, line: &str) {
    let mut keys: Vec<String> = vec![":".to_owned()];
    keys.extend(line.chars().map(|c| c.to_string()));
    keys.push("<CR>".to_owned());
    f.feed(keys);
}
