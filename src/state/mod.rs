//! Engine state and the key-handling pipeline.
//!
//! The pipeline mirrors IdeaVim's `KeyHandler` consumer chain, simplified for
//! a synchronous engine:
//!
//! ```text
//! mapping queue → char-argument → count → register → operator-pending
//!   → command trie (per phase) → fall back to the host (Unknown)
//! ```
//!
//! `KeyResult::Unknown` is the contract with the host: an unknown key is fed
//! back to gpui's normal key handling (keymap bindings, IME, ...).

use crate::buffer::{clamp_cursor, VimBuffer, VimBufferMut};
use crate::cmdline::Cmdline;
use crate::host::{ScrollAnchor, VimHost, VimHostRo};
use crate::key::{Key, KeyKind, Modifiers};
use crate::keymap::{self, Keymaps, MappingMatch};
use crate::marks::Marks;
use crate::mode::{Mode, VisualKind};
use crate::motions::Motion;
use crate::ops::{self, Operator};
use crate::options::Options;
use crate::registers::Registers;
use crate::search::SearchState;
use crate::tables::{mapping_class_for, CmdKind, CommandTables, NormalCmd, Phase, VisualCmd};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, Mutex};

mod number;

/// Buffer + host pair threaded through all engine calls.
pub struct Ctx<'a> {
    pub buf: &'a mut dyn VimBufferMut,
    pub host: &'a mut dyn VimHost,
}

/// The READ-ONLY twin of [`Ctx`]: a `&dyn VimBuffer` (no write primitives at
/// all) plus a [`VimHostRo`] (no undo stack, no save, no buffer cycling).
///
/// This is the shape a viewing host — a diff viewer, a log pager, a preview
/// pane — can actually produce, which [`Ctx`] cannot: it demands a
/// `&mut dyn VimBufferMut`. Feed it to [`VimState::handle_key_ro`] and the
/// full mode machine, motions, text objects, search, marks, scrolling and
/// yank work; edits answer `E21`.
pub struct CtxRo<'a> {
    pub buf: &'a dyn VimBuffer,
    pub host: &'a mut dyn VimHostRo,
}

/// What happened to a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyResult {
    /// The engine used (or deliberately swallowed) the key.
    Consumed,
    /// The engine does not handle this key: the host should process it.
    Unknown,
}

/// How an insert session was started (drives cursor placement + `Esc`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsertKind {
    Insert,              // i
    Append,              // a
    InsertFirstNonBlank, // I
    AppendLineEnd,       // A
    OpenLine {
        below: bool,
    }, // o / O
    InsertAtColumnZero,  // gI
    /// gi: insert where the last insert session ended (`^` mark), or at the
    /// cursor when there is none.
    LastInsertExit, // gi
    Change,              // c / s / S / C
    Replace,             // R: overwrite instead of insert
}

/// Pending multi-row insert of a visual-block `I`/`A`/`c`: on exit the
/// typed text is replicated onto every other row (single undo group).
#[derive(Debug)]
struct BlockInsert {
    /// (insert offset, row's line index) for the non-cursor rows, both taken
    /// at session start. The offset already accounts for a block `c`
    /// deletion; the line index decides which rows shift with the typing.
    rows: Vec<(usize, usize)>,
    /// Line index the typing happens on (session start; vertical motions are
    /// locked out mid-session, so this stays the typing row throughout).
    typing_line: usize,
    /// Byte length of the typing row at session start. The exact per-row
    /// shift on exit is this row's length DELTA — typing, backspace and
    /// autoindent newlines all fold into it (an estimate from the typed
    /// text's length drifted when the session edited the row otherwise, and
    /// replication offsets landed mid-character).
    /// `{count}I`/`{count}A` repeat the typed text this many times per row
    /// (audit C6; 1 = no repeat).
    repeat: usize,
    typing_line_len: usize,
    /// Text typed on the cursor row so far (mirrors the buffer bytes the
    /// session appended).
    text: String,
    /// Cursor offset right after the last appended chunk; a backspace
    /// landing here undoes typed text and shrinks `text` to match.
    typed_end: Option<usize>,
    /// Byte offset of the block's LEFT edge on the block's FIRST row (taken
    /// at session start, after the block `c`/`C` deletion and any `A` pads).
    /// The first row is always at or above the typing row, so rows shifting
    /// below the typing row never invalidate it.
    first_line_edge: usize,
    /// `I`/`A` park the cursor ON `first_line_edge` (vim `op_insert` sets
    /// `w_cursor.col = oap->start.col`); `c`/`C` park it on the LAST typed
    /// char of that row (vim `op_change` keeps the insert cursor and only
    /// `check_cursor()`s). 9.1 oracles: `<C-v>jlAab<Esc>` → col 2 (edge),
    /// `<C-v>jlcab<Esc>` → col 3 (last typed char).
    park_on_edge: bool,
}

/// Pending count-repeat of a plain insert session (`3ifoo<Esc>` types foo
/// three times): the count, whether the session opened a LINE (`o`/`O` so
/// each copy gets its own line), and the text typed so far. Sessions that
/// navigated (arrows/backspace/enter) or typed multi-line text do not
/// replicate. `.` repeats one copy (documented divergence from vim).
#[derive(Debug)]
struct InsertRepeat {
    count: usize,
    linewise: bool,
    text: String,
    /// Cursor offset right after `start_insert` — the anchor of the
    /// navigation guard below. Unlike `insert_change_pos` (set on the FIRST
    /// typed char) this exists even when nothing is typed, which is what
    /// makes `3o<Esc>` replicable (vim 9.1 probe: count empty `o` copies).
    anchor: usize,
    /// What the session actually put in the buffer: `text` with autoindent
    /// expanded at every newline. The exit invariant compares the cursor
    /// against `anchor + expanded.len()`: with `autoindent` the buffer grows
    /// by MORE than `text` at each `<CR>`, so the old raw-length check
    /// failed and `3ifoo<CR>bar<Esc>` silently dropped the count (vim 9.1
    /// probe P24: three foo/bar pairs, indent included). Keeping the
    /// expanded text (not a buffer slice) sidesteps boundary questions —
    /// any cursor drift (arrows, backspace) still fails the length check.
    expanded: String,
    /// `<C-t>` strokes inside the session (audit D10): each replayed round
    /// re-runs one stroke at the line start, so the copies carry the indent
    /// drift the typed text alone can't express.
    indent_strokes: usize,
    /// The whitespace unit the last stroke added (per-stroke indent).
    /// Read back on the `.` replay's `<C-t>` rescale path (`InsertRepeat`
    /// replication, audit D10).
    indent_unit: String,
}

/// Synthetic pending-key marker for a recorded [`RecordedStep::Text`]: when
/// the `.` replay reaches it, the stashed text is applied through
/// `insert_text_at_cursor` instead of the key pipeline. Not producible by
/// `Key::parse`, so it can never collide with real keys or mappings.
pub(crate) const DOT_TEXT_MARKER: &str = "\u{0}dot-text";

/// Safety valve for the pending-key pipeline: one keystroke may legitimately
/// enqueue thousands of keys (a mapping RHS, a replayed macro — `10000@a`
/// with a five-key macro is 50k), but a live lock (e.g. a macro that expands
/// to itself) must not hang the host. On trip the queue is dropped.
const MAX_PIPELINE_STEPS: usize = 100_000;

/// Depth limit for nested mapping expansions. A `:map x y` + `:map y x` pair
/// would otherwise ping-pong forever; vim errors out the same way.
const MAX_MAP_DEPTH: usize = 1_000; // vim 9.1 default maxmapdepth=1000

/// Cap for the jumplist (`C-o`/`C-i` history) and the changelist (`g;`/`g,`).
const LIST_LIMIT: usize = 100;

/// vim's `E21` status text, verbatim (9.1 oracle: `:set nomodifiable` + `x`
/// → `E21: Cannot make changes, 'modifiable' is off`).
pub const E21_MODIFIABLE_OFF: &str = "E21: Cannot make changes, 'modifiable' is off";

/// One recorded step of the last change, for `.` repeat. Typed text is
/// recorded as [`RecordedStep::Text`] (it never goes through the key
/// pipeline — on macOS it arrives via the IME — so replay must not feed it
/// back as keys either, or the host would insert it a second time).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RecordedStep {
    Key(Key),
    Text(String),
}

/// State collected while a char-argument command waits for its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CharArgCmd {
    Find {
        forward: bool,
        till: bool,
    },
    Replace,
    MarkSet,
    JumpMark {
        linewise: bool,
    },
    /// `q{reg}` / the trailing `q` that stops recording.
    MacroRecord,
    /// `@{reg}` / `@@`.
    MacroPlay,
    /// Visual `r{char}`: replace the whole selection with one char.
    VisualReplace,
}

impl CharArgCmd {
    /// The command key that opened this wait — what `showcmd` displays while
    /// the argument is pending (`r`, `f`, `'`, …; vim's showcmd shows the
    /// partial command, and the old implementation showed nothing here).
    pub(crate) fn pending_key(self) -> &'static str {
        match self {
            CharArgCmd::Find { forward, till } => match (forward, till) {
                (true, false) => "f",
                (true, true) => "t",
                (false, false) => "F",
                (false, true) => "T",
            },
            CharArgCmd::Replace | CharArgCmd::VisualReplace => "r",
            CharArgCmd::MarkSet => "m",
            CharArgCmd::JumpMark { linewise } => {
                if linewise {
                    "'"
                } else {
                    "`"
                }
            }
            CharArgCmd::MacroRecord => "q",
            CharArgCmd::MacroPlay => "@",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    pub offset: usize,
    /// Visual column (bytes from line start) kept across vertical moves,
    /// like vim's `wv_col`. `None` = derive from offset.
    pub desired_col: Option<usize>,
}

/// Marker for an in-progress insert session. The session's undo group lives
/// in `open_undo` and its exit point in `marks.last_insert_exit`; the engine
/// only needs to know *whether* a session is open (exit behavior is currently
/// uniform across insert kinds).
#[derive(Clone, Copy, Debug)]
pub(crate) struct InsertSession;

/// The digit-collection state of `i_CTRL-V` literal input (audit H1/H2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QuotePending {
    /// Waiting for the next key — control keys inserted literally
    Single,
    /// Decimal (up to 3 digits) / octal (3 digits)
    Radix {
        base: u32,
        max_digits: usize,
        buffer: String,
    },
    /// Hexadecimal (2/4/8 digits)
    Hex { max_digits: usize, buffer: String },
}

/// What a search prompt (`/`/`?`) opened over: vim's search-as-motion
/// (`d/pat<CR>` deletes through the match start, `v?pat<CR>` extends the
/// selection). Armed when the prompt opens under an operator or inside
/// visual mode; consumed by the prompt's execute, dropped by its cancel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchMotion {
    /// Operator-pending: on execute the operator completes over the
    /// exclusive span cursor..match-start (9.1 probe: `d/bar<CR>` on
    /// "foo bar\nbaz" leaves "bar\nbaz"; miss reports E486 and aborts).
    Operator,
    /// Visual: on execute the cursor jumps to the match start and the
    /// selection extends (anchor stays); visual mode is kept.
    Visual(crate::mode::VisualKind),
}

/// The vim engine. Hosts embed one per buffer/editor.
pub struct VimState {
    pub mode: Mode,
    pub cursor: Cursor,
    /// vim's `'modifiable'`: `false` rejects every editing command with
    /// `E21` (bell + status message, key still `Consumed`) while leaving
    /// motions, text objects, search, marks, scrolling and yank fully
    /// working. This is what a read-only host (diff viewer, log pager) sets
    /// once at startup — see [`VimState::set_modifiable`] and
    /// [`VimState::handle_key_ro`].
    pub(crate) modifiable: bool,
    pub(crate) visual_anchor: Option<usize>,

    // pending command assembly
    count: Option<usize>,
    pub(crate) register: Option<char>,
    register_pending: bool,
    /// The armed operator (`d` of `dw`); `pub(crate)` because the cmdline's
    /// search-motion path (same crate, other module) checks whether the
    /// operator survived to the prompt's execute.
    pub(crate) op: Option<Operator>,
    /// o_v/o_V: the pending `v`/`V` after an operator overrides the next
    /// motion's kind (v = charwise inclusive, V = linewise — `:h o_v`;
    /// audit5 B-9: `dvgo` used to bell on the `v`)
    pub(crate) motion_force: Option<crate::motions::MotionKind>,
    /// vim op_delete's use_reg_one: the operator's motion was one of the
    /// special jumps (`%`, `` ` ``/`'`, `/`/`?`/`n`/`N`, `{`/`}`) — even a
    /// single-line charwise delete then writes the numbered ring
    /// (audit5 C-1..C-4)
    pub(crate) use_reg_one: bool,
    /// u_undoredo's uh_visual swap slot (audit5 C-19): the LAST VISUAL
    /// selection as of the group's opening; undo/redo swap it with the live
    /// value so `gv` re-selects the pre-change selection on restored text
    pending_visual_swap: Option<(usize, usize, crate::mode::VisualKind)>,
    op_count: Option<usize>,
    cmd_seq: Vec<Key>,
    char_arg_cmd: Option<CharArgCmd>,

    pub(crate) char_arg: Option<char>,
    pub(crate) last_find: Option<(char, bool, bool)>,

    pending_keys: VecDeque<Key>,
    map_depth: usize,

    /// `.` repeat: the last change as replayable steps, plus the in-progress
    /// recording. Text typed during an insert session is recorded as
    /// [`RecordedStep::Text`]. Visual-mode changes ARE repeatable —
    /// `finish_visual_op` commits the recording after the mode drop, and the
    /// replay re-enters visual mode and rebuilds the selection (block
    /// replication is excluded via `recording_blocked`).
    last_change: Vec<RecordedStep>,
    /// `.`-replay steps of the change being typed right now. `pub(crate)`:
    /// `begin_cmdline` drops the stale `:` prefix when an Ex prompt opens —
    /// Ex lines never join the `.` recording (round 30).
    pub(crate) recording: Vec<RecordedStep>,
    recording_mutated: bool,
    recording_blocked: bool,
    /// Set while `.` replays: keys flow through the pipeline but recording
    /// and committing are suppressed so `last_change` stays put.
    replaying: bool,
    /// Recording stays LIVE during `@` macro playback (vim treats macro keys
    /// as typed input — each change inside the macro refreshes the redo
    /// buffer, so `.` after `@a` repeats the macro's last change, not
    /// whatever preceded the macro; 9.1 probe `qaxq~0@a.`). Only `.`'s own
    /// replay keeps it off, or the replay would append to its own source.
    replay_records: bool,
    replay_texts: VecDeque<String>,
    /// Hosts suppress recording while IME composition previews mutate the
    /// buffer; only the committed text becomes part of a `.` repeat.
    recording_suppressed: bool,

    /// Macro registers (`q`/`@`). Stored as recorded steps (not register
    /// text): the notation round-trip through `Key::parse` is lossy for
    /// named keys, and typed text never flows through the key pipeline.
    /// Shared-capable: multiple engine instances in one session (one panel
    /// each) can share one macro table through [`VimState::share_globals`].
    macros: Arc<Mutex<HashMap<char, Vec<RecordedStep>>>>,
    /// Active `q` recording: the register and the steps captured so far.
    macro_capture: Option<(char, Vec<RecordedStep>)>,
    /// Last register executed with `@` (for `@@`).
    last_macro_played: Option<char>,
    /// Nesting depth of `execute_ex` (vim's `do_cmdline` `call_depth`), the
    /// counter behind `E169: Command too recursive`. See `MAX_EX_DEPTH`.
    pub(crate) ex_depth: usize,
    /// The register currently being EXECUTED (`@{reg}` playback), vim's
    /// `reg_executing`. While it is set `q` neither starts nor stops a
    /// recording and takes no character argument — vim's `nv_record` is
    /// gated on `reg_executing == 0` (`src/normal.c`). Without the gate a
    /// played `q` can flip the recording state mid-macro, so the macro
    /// captures its own `@{reg}` keys and replays itself; combined with
    /// eager replay expansion that is unbounded memory (fuzz round 36).
    /// 9.1 probes: `:let @b='qax'` + `@b` → `@a` stays empty, no recording
    /// opens (`a`/`x` run as plain commands); `:let @c='q'` + `qa@cxq` →
    /// `"a` is `@cx`, the played `q` did not stop the session.
    reg_executing: Option<char>,

    /// Remaining keys of a `:noremap` expansion: the mapping table is not
    /// consulted while these are consumed (no recursive remap).
    no_remap_left: usize,
    /// A user mapping just expanded: the queued expansion belongs to the
    /// mapping, so a cmdline entry inside it must not break the queue early.
    pub(crate) expanding_mapping: bool,
    /// Keys still queued from a mapping expansion: the pipeline must not
    /// RECORD them. Vim's macros and redo buffer store keys AS TYPED
    /// (`qaxq` with `:nmap x dd` stores "x" — 9.1 probe: `@a` runs one dd,
    /// not three): the LHS is recorded where the mapping MATCHES, and its
    /// expansion replays from that match instead of living in the macro.
    /// Decrementing here keeps the skip exactly in step with the queued
    /// expansion keys, including nested expansions.
    pub(crate) expansion_keys_left: usize,
    /// Changelist (`g;`/`g,`): positions of recent changes, newest last;
    /// `change_pos` indexes the current entry.
    /// A deque, not a `Vec`: the cap drops the oldest entry from the front on
    /// the edit hot path (`Vec::remove(0)` shifts the whole backlog).
    changes: VecDeque<usize>,
    change_pos: usize,
    /// A fresh edit parks the changelist cursor one slot PAST the newest
    /// entry (vim's model): the first `g;` lands ON the newest change, and
    /// only SUBSEQUENT walks go older (audit E8).
    changelist_fresh: bool,
    /// For the `gq`/`gw` spellings of Operator::Format: the trigger letter
    /// (`q` or `w`) to match in the linewise doubling.
    format_trigger: Option<char>,
    /// Visual state while the visual `:` prompt is open: (kind, anchor,
    /// cursor-at-prompt). Cancel restores the selection intact; on execute
    /// the `'<`/`'>` marks are written from the PROMPT-TIME range — vim
    /// keeps the executed range, not "anchor..post-command cursor".
    pub(crate) cmdline_visual: Option<(crate::mode::VisualKind, usize, usize)>,
    /// A `/`/`?` prompt opened as a MOTION (`d/pat<CR>`, `v?pat<CR>`) — see
    /// [`SearchMotion`]. Consumed by the prompt's Enter (operator completes
    /// over the match / selection extends), dropped by its Esc.
    pub(crate) search_motion: Option<SearchMotion>,
    /// `:action <unknown-id>` is silently ignored instead of reported.
    /// Hosts sharing one rc file across apps set this while applying the
    /// user layer (mappings aimed at other apps are expected to miss).
    pub(crate) lenient_actions: bool,
    /// Whether every edit re-runs the search highlight scan (default). Huge
    /// file hosts turn this off and refresh on their own schedule.
    hlsearch_live_update: bool,
    /// Visual-block `I`/`A`/`c`: the rows (insert offsets in ascending row
    /// order) that receive the typed text when the session exits, and the
    /// text typed on the cursor row so far.
    block_insert: Option<BlockInsert>,
    /// Pending count-repeat of a plain insert session (see [`InsertRepeat`]).
    insert_repeat: Option<InsertRepeat>,

    /// Jumplist (`C-o`/`C-i`): visited positions, `jump_pos` = index of the
    /// current entry. Jump motions and search execution append the origin
    /// and destination; forward entries are truncated on a new jump.
    /// A deque for the same reason as `changes`.
    jumps: VecDeque<usize>,
    jump_pos: usize,

    pub(crate) insert_session: Option<InsertSession>,
    pub(crate) insert_register_pending: bool,
    /// `i_CTRL-R CTRL-R`/`CTRL-O`/`CTRL-P` literal forms (audit E-C-1): the
    /// ctrl key that armed the literal insert, remembered across the extra
    /// pending step. `None` = plain `i_CTRL-R {reg}`.
    pub(crate) insert_register_literal: Option<char>,
    /// The pre-edit cursor at the moment pending_visual_marks was stored
    /// (audit C12/C13 — gv's cursor end takes the operator's position at
    /// ENTRY; the edit funnels adjust it along the lines to post-edit
    /// coordinates — the funnels USED to skip this field despite the doc,
    /// stranding the block/linewise `gv` cursor end at a stale byte).
    pub(crate) pending_visual_cursor: Option<usize>,
    /// Per-register sync marks for the macro=register unification (audit
    /// D4): a register write newer than the mark re-parses the macro from
    /// the register text; otherwise the lossless macro cache plays.
    macro_sync_gen: HashMap<char, u64>,
    /// The mark batch an undo restored (audit E4), kept for the matching
    /// REDO: vim UNSETS those marks when the deletion is redone
    /// (oracle: `ma dd u <C-r>` → getpos("'a") = 0,0) and restores them
    /// again on the next undo (getpos = 1,3).
    ///
    /// The batch is DIRECTIONAL: `pending_restore_from_redo` says which step
    /// produced it (false = parked by an UNDO, the next redo may unset it;
    /// true = parked by a REDO, the next undo may restore it). A step in the
    /// OTHER direction ignores a stale batch and pops the log instead — the
    /// old unconditional take() made `ma dd u u` re-restore the same batch
    /// instead of the older edit's marks, and `ma dd u <C-r> mb dd u`
    /// restored batch 1 at batch 2's undo. A NEW edit kills the pairing
    /// outright (open_undo_group), like vim killing the redo chain.
    pending_restore: Option<Vec<(char, usize)>>,
    /// Which step parked `pending_restore` (see its doc). Meaningless when
    /// `pending_restore` is None.
    pending_restore_from_redo: bool,
    /// Byte offset of the group's first edit — the undo cursor hint
    /// (audit D9). Set by the edit funnels; None = fall back to the cursor.
    /// The OFFSET itself (not its line start) so a normal-mode edit keeps
    /// the cursor column on undo.
    undo_hint_offset: Option<usize>,
    /// A bell rang during the current replayed key (@/`.` count rounds):
    /// vim aborts the whole replay on the first error (`:h @`).
    pub(crate) replay_error: bool,
    /// The last `execute_ex` call ended in an error message. vim's
    /// `do_cmdline` stops a `|` command chain at the first failing command
    /// (`:s/zzz/y/|1d` deletes nothing), while the engine used to run the
    /// tail unconditionally. Cleared at the start of every top-level
    /// `execute_ex`; the bar splitter reads it between the head and tail.
    pub(crate) ex_error: bool,
    /// The `!{motion}` operator span before the prompt opens (audit B3): on
    /// Enter, filter these lines through the shell command typed in the prompt.
    pub(crate) filter_span: Option<ops::OpSpan>,
    /// Origin of the `=` prompt: true = opened from insert mode `<C-r>=` (the
    /// evaluated result is inserted back at the cursor; cancelling returns to
    /// the insert session), false = the Normal `"=` prefix (the result goes
    /// into the expression register, audit C9).
    pub(crate) expr_prompt_insert_origin: bool,
    /// The current operator span came from a TEXT OBJECT (`daw`/`dip`…): the
    /// end of an object span does not take part in the motion span's "join
    /// lines" rule (vim 9.1: `daw` on "a   \n\nb" leaves the empty line,
    /// audit B2).
    pub(crate) op_from_object: bool,
    /// The literal-input state machine of `i_CTRL-V` (audit H1/H2): Single =
    /// waiting for the next key; Decimal/Hex/Octal = collecting digits per
    /// radix (vim: 0ddd decimal, xHH hex 2 digits, uHHHH 4 digits,
    /// UHHHHHHHH 8 digits, oOO octal 3 digits).
    pub(crate) insert_quote: Option<QuotePending>,
    /// The inserted text accumulated by the current insert session — written
    /// into the `".` register when the session ends (audit D1).
    pub(crate) insert_session_text: String,
    /// `i_CTRL-K` digraph: waiting for two characters (audit H3).
    pub(crate) insert_digraph_first: Option<char>,
    /// First buffer position typed into during the current insert session.
    /// Plain `i`-sessions run no command `bump`, so this is what puts them
    /// on the changelist (vim's `g;` lands on the first inserted char).
    insert_change_pos: Option<usize>,
    /// vim's `did_ai` flag, session-scoped: the CURRENT line's indentation
    /// was inserted by the autoindent machinery (an `o`/`O` open, a linewise
    /// change's indent restore, or a `<CR>` split) and NOTHING has been
    /// typed since. While set, the three Esc/CR/BS paths below strip an
    /// untouched whitespace-only line's indent, exactly like vim (round 16
    /// probes S1/S3/S5/S8: `o<Esc>` leaves a PLAIN empty line, not the
    /// indent; `o<CR><Esc>` leaves both lines empty; `o<BS>` deletes the
    /// whole indent; `cc<Esc>` ditto). Typing any non-newline text clears
    /// it — `ofoo<BS><BS><BS><Esc>` KEEPS the indent (probe S4).
    pub(crate) insert_did_ai: bool,

    pub options: Options,
    /// Host-registered Ex commands, dispatched before the built-in table
    /// (see [`crate::ex`] and [`VimState::register_ex`]).
    pub ex_registry: crate::ex::ExRegistry,
    /// The register file. Shared-capable: multiple engine instances in one
    /// session (one panel each) can share one file through
    /// [`VimState::share_globals`] — vim semantics keep registers
    /// session-global while undo stays per instance.
    pub registers: Arc<Mutex<Registers>>,
    pub marks: Marks,
    pub search: SearchState,
    pub cmdline: Cmdline,
    pub keymaps: Keymaps,
    /// `:iabbrev` insert-mode abbreviations, largest LHS first (the longest
    /// spelling wins, like vim's abbreviation lookup).
    pub(crate) insert_abbrevs: Vec<(String, String)>,
    tables: CommandTables,

    /// Replace-mode undo stack: `(buffer offset, original char)` per typed
    /// char (`None` = appended past the line end). The offset matters: BS
    /// restores ONLY when the top entry IS the position being backspaced —
    /// after a cursor move the top belongs elsewhere and vim restores
    /// nothing (probe 9.1 matrix, round 14: `Rabc<Left><BS>` leaves the
    /// text alone; the old bare-LIFO popped it and wrote the wrong char).
    pub(crate) replace_overwritten: Vec<(usize, Option<char>)>,

    /// Buffer offset where typing on the CURRENT line of the insert/Replace
    /// session began (`None` = nothing typed on this line yet). This is vim's
    /// insert-start anchor for `<C-w>`/`<C-u>`: they delete the newly typed
    /// characters, never text that predated the session on this line (9.1
    /// probes, round 30: "abcd" with insert at col 2, type `X`, `<C-w>` →
    /// "abcd" — the pre-existing `ab` survives; a second `<C-w>` with the
    /// cursor back at the anchor is a NO-OP, it does not walk off into the
    /// pre-existing word either). Reset by `<CR>` (each line owns its run of
    /// typed text), vertical moves (the new line has no typed text yet) and
    /// session exit; `<BS>` and horizontal moves leave it alone.
    pub(crate) insert_typed_start: Option<usize>,

    /// The session was opened at the line end "after the text" (`A`,
    /// `AppendLineEnd`). While nothing is typed, `<C-u>`/`<C-w>` first clear
    /// the line TEXT (staying on the line) instead of joining upward; a
    /// second press at column 0 then joins. Cleared when the line clears.
    pub(crate) insert_at_line_end_past_text: bool,

    /// Pre-edit selection bounds of a visual change (`viwc`, visual `d`/`y`/`~`,
    /// visual-block `I`/`A`/`c`, visual `r`). vim re-selects the ORIGINAL
    /// selection with `gv` after such a change (9.1 probes: `viwcX<Esc>gv`
    /// spans the original byte range; after `vlld` undo brings the selection
    /// back) — the stash is written back (floored onto the post-edit text) in
    /// `exit_insert`/`finish_visual_op`, because the op.s own edit funnels
    /// would otherwise adjust the pair: an inner delete collapses it onto the
    /// deletion point, leaving `gv` zero-width. Visual `p`/`P` do NOT stash —
    /// their `gv` reselects the JUST-PUT text (`finish_visual_put`).
    pending_visual_marks: Option<(usize, usize, VisualKind)>,

    /// `$` was pressed inside a BLOCKWISE visual selection (the LineEnd
    /// motion armed it; any other motion disarms it — vim tracks the same
    /// state as curswant=MAXCOL). While set, the block covers each selected
    /// row from column 0 to its own content end (see
    /// [`crate::ops::BlockSpan::dollar`]).
    pub(crate) block_dollar: bool,
    /// Blockwise visual's VIRTUAL cursor column: `j`/`k` past short rows
    /// clamp the cursor BYTE, but the block's right edge stays at the moved
    /// column (vim is column-based in block mode — audit G1/G3). `None`
    /// outside block mode / when the real column should win.
    pub(crate) block_cursor_col: Option<usize>,
    /// Blockwise visual's VIRTUAL ANCHOR column (audit E1 case C): after
    /// `o`/`O` the anchor byte can sit clamped on a short row, and re-reading
    /// its display column would shrink the block — the anchor's virtual edge
    /// rides here until the next `C-v`/exit resets it.
    pub(crate) block_anchor_vcol: Option<usize>,

    undo_seq: u64,
    open_undo: Option<u64>,
    /// Whether `open_undo` has been announced to the host (lazy group
    /// opening — see `flush_undo_group`).
    undo_group_announced: bool,
    /// Bumped by every buffer mutation (the `edit_*` funnels, engine-driven
    /// undo/redo, option changes through `:set`). Lets `n`/`N` tell whether
    /// the cached match list still describes the current text.
    pub(crate) edit_generation: u64,
    /// Platform plumbing (gpui-vim): printable chars the key interceptor
    /// declined in insert mode. On Linux/Windows the platform delivers that
    /// same char again through the text-input path, where it must be placed
    /// without re-running the pipeline. A QUEUE, not a slot: a mapping
    /// prefix can hold several printables in one `handle_key` call
    /// (`:imap jk <Esc>` then typing `jx` — the `j` was answered Consumed
    /// while it was a mapping prefix, and the `x` breaks the prefix in the
    /// same walk; a single Option overwrote the `j` and the character was
    /// lost from the buffer).
    /// A `VecDeque`: hosts drain it one char per event, so popping the
    /// front must not shift the rest (same reason as `pending_keys`).
    pub(crate) pending_unknown_chars: VecDeque<char>,
}

impl Default for VimState {
    fn default() -> Self {
        Self::new()
    }
}

/// Session-level globals shared across engine instances.
///
/// A multi-panel host (a merge view's three panes, several editors in one
/// window) gives every [`VimState`] its own buffer and undo history but ONE
/// handle to these — matching vim, where registers and macros are
/// session-global while undo is per buffer. Construct once, hand clones to
/// each instance via [`VimState::share_globals`]:
///
/// ```no_run
/// let globals = vimcore::state::SharedGlobals::new();
/// let mut left = vimcore::state::VimState::new();
/// let mut right = vimcore::state::VimState::new();
/// left.share_globals(&globals);
/// right.share_globals(&globals);
/// // yy in `left`, p in `right` — same register file
/// ```
///
/// Unshared instances (the default) keep private globals; nothing changes
/// for single-engine hosts.
#[derive(Clone, Default)]
pub struct SharedGlobals {
    registers: Arc<Mutex<Registers>>,
    macros: Arc<Mutex<HashMap<char, Vec<RecordedStep>>>>,
}

impl SharedGlobals {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VimState {
    pub fn new() -> Self {
        VimState {
            mode: Mode::Normal,
            cursor: Cursor {
                offset: 0,
                desired_col: None,
            },
            modifiable: true,
            visual_anchor: None,
            count: None,
            register: None,
            register_pending: false,
            op: None,
            motion_force: None,
            use_reg_one: false,
            pending_visual_swap: None,
            op_count: None,
            cmd_seq: Vec::new(),
            char_arg_cmd: None,
            char_arg: None,
            last_find: None,
            pending_keys: VecDeque::new(),
            map_depth: 0,
            last_change: Vec::new(),
            recording: Vec::new(),
            recording_mutated: false,
            recording_blocked: false,
            replaying: false,
            replay_records: false,
            replay_texts: VecDeque::new(),
            recording_suppressed: false,
            macros: Arc::new(Mutex::new(HashMap::new())),
            macro_capture: None,
            last_macro_played: None,
            ex_depth: 0,
            reg_executing: None,
            no_remap_left: 0,
            expanding_mapping: false,
            expansion_keys_left: 0,
            lenient_actions: false,
            hlsearch_live_update: true,
            changes: VecDeque::new(),
            change_pos: 0,
            changelist_fresh: false,
            format_trigger: None,
            cmdline_visual: None,
            search_motion: None,
            block_insert: None,
            insert_repeat: None,
            jumps: VecDeque::new(),
            jump_pos: 0,
            insert_session: None,
            insert_register_pending: false,
            insert_register_literal: None,
            filter_span: None,
            pending_visual_cursor: None,
            macro_sync_gen: HashMap::new(),
            pending_restore: None,
            pending_restore_from_redo: false,
            undo_hint_offset: None,
            replay_error: false,
            ex_error: false,
            expr_prompt_insert_origin: false,
            op_from_object: false,
            insert_quote: None,
            insert_session_text: String::new(),
            insert_digraph_first: None,
            insert_change_pos: None,
            insert_did_ai: false,
            options: Options::default(),
            ex_registry: crate::ex::ExRegistry::default(),
            registers: Arc::new(Mutex::new(Registers::default())),
            marks: Marks::default(),
            search: SearchState::default(),
            cmdline: Cmdline::default(),
            keymaps: Keymaps::default(),
            insert_abbrevs: Vec::new(),
            tables: CommandTables::build(),
            replace_overwritten: Vec::new(), // (offset, original) pairs — see field doc
            insert_typed_start: None,
            insert_at_line_end_past_text: false,
            pending_visual_marks: None,
            block_dollar: false,
            block_cursor_col: None,
            block_anchor_vcol: None,
            undo_seq: 0,
            open_undo: None,
            undo_group_announced: false,
            edit_generation: 0,
            pending_unknown_chars: VecDeque::new(),
        }
    }

    // ---- read API for hosts ------------------------------------------------

    /// Lock the register file. The field is an `Arc<Mutex<…>>` so several
    /// engine instances can share one file (see [`Self::share_globals`]);
    /// this helper is the crate's one spelling for taking the lock.
    pub(crate) fn regs(&self) -> std::sync::MutexGuard<'_, Registers> {
        self.registers.lock().unwrap()
    }

    /// Lock the macro table (see [`Self::regs`] for why it is a mutex).
    pub(crate) fn macro_table(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<char, Vec<RecordedStep>>> {
        self.macros.lock().unwrap()
    }

    /// Join this instance to a shared-globals session: registers and macros
    /// become one file/table with every other instance sharing `globals`.
    /// Undo, marks, jumps and search state stay per instance (vim
    /// semantics). Existing content in this instance's registers/macros is
    /// REPLACED by the session's (share early, at construction time).
    pub fn share_globals(&mut self, globals: &SharedGlobals) {
        self.registers = Arc::clone(&globals.registers);
        self.macros = Arc::clone(&globals.macros);
    }

    /// The session handle this instance currently belongs to. Hand the
    /// result to another instance's [`Self::share_globals`] to put both on
    /// one file.
    pub fn shared_globals(&self) -> SharedGlobals {
        SharedGlobals {
            registers: Arc::clone(&self.registers),
            macros: Arc::clone(&self.macros),
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn cursor_offset(&self) -> usize {
        self.cursor.offset
    }

    /// Announce that the host has READ a buffer into the engine: vim seeds
    /// the operator marks `'[`/`']` from the read range (`src/fileio.c`,
    /// `b_op_start`/`b_op_end`), so `` `] `` works before any edit. Call this
    /// after loading text (and after `:e`/`:read`); `:enew` on an empty
    /// buffer seeds nothing.
    ///
    /// The engine cannot do this itself: [`VimState::new`] has no buffer.
    pub fn buffer_loaded(&mut self, buf: &dyn VimBuffer) {
        self.marks.set('[', 0);
        if buf.is_empty() {
            // an empty read seeds `'[` only; vim leaves `']` unset
            // (getpos("']") is [0,0,0,0] after `:e` on a 0-byte file)
            return;
        }
        let last = buf.last_line();
        self.marks.set(']', buf.line_start(last));
    }

    /// `(anchor, cursor, kind)` while in visual mode (raw, unnormalized).
    pub fn visual_selection(&self) -> Option<(usize, usize, VisualKind)> {
        match self.mode {
            Mode::Visual { kind } => Some((self.visual_anchor?, self.cursor.offset, kind)),
            // the visual `:` prompt: the selection is the FROZEN prompt-time
            // range. The live `visual_anchor` may already be stale here (it
            // survives the prompt while other code moves the cursor), and
            // reporting it handed hosts a mid-character anchor (fuzz round
            // 13) — the snapshot pair is floored by the edit funnels instead.
            Mode::CommandLine { .. } => {
                let (kind, anchor, prompt_cursor) = self.cmdline_visual?;
                Some((anchor, prompt_cursor, kind))
            }
            // outside visual there is no selection (a stale anchor must not
            // keep rendering one)
            _ => None,
        }
    }

    /// Status-bar mode text (`-- INSERT --` etc.).
    pub fn mode_indicator(&self) -> &'static str {
        self.mode.indicator()
    }

    /// Pending-key display for `showcmd` (e.g. `"3d"` while typing `3dd`).
    pub fn showcmd(&self) -> String {
        if !self.options.showcmd {
            return String::new();
        }
        let mut s = String::new();
        if let Some(r) = self.register {
            s.push('"');
            s.push(r);
        }
        if let Some(c) = self.count.or(self.op_count) {
            s.push_str(&c.to_string());
        }
        if let Some(op) = self.op {
            s.push_str(op_keys(op));
        }
        for key in &self.cmd_seq {
            s.push_str(&key.notation());
        }
        if let Some(cmd) = self.char_arg_cmd {
            s.push_str(cmd.pending_key());
            if let Some(c) = self.char_arg {
                s.push(c);
            }
        }
        if matches!(self.mode, Mode::Visual { .. }) {
            if let Some((_, _, kind)) = self.visual_selection() {
                s.push_str(kind.indicator());
            }
        }
        s
    }

    /// Cursor width hint: block in normal/visual modes, bar in insert.
    pub fn cursor_is_block(&self) -> bool {
        !matches!(self.mode, Mode::Insert | Mode::Replace)
    }

    /// True when no command input is partially assembled: no pending count,
    /// register prefix, operator, char argument, multi-key sequence or
    /// queued keys — and no OPEN PROMPT (a `:`/`/` cmdline owns everything
    /// typed into it; a host hijacking a key mid-prompt on this gate would
    /// eat literal prompt text like the `u` of `:ru`). Hosts that route some
    /// keys AROUND the engine (e.g. `VimEdit`'s local undo stack) must only
    /// intercept when this is true — an `u` arriving while `g` is pending
    /// belongs to `gu`, and hijacking it breaks `gu`/`guw`/`guu`. Insert
    /// mode deliberately stays "idle": text input is the host's job there.
    pub fn is_idle(&self) -> bool {
        if matches!(self.mode, Mode::CommandLine { .. }) {
            return false;
        }
        self.count.is_none()
            && self.register.is_none()
            && !self.register_pending
            && self.op.is_none()
            && self.op_count.is_none()
            && self.char_arg_cmd.is_none()
            && self.cmd_seq.is_empty()
            && self.pending_keys.is_empty()
    }

    pub fn options_mut(&mut self) -> &mut Options {
        &mut self.options
    }

    pub fn keymaps_mut(&mut self) -> &mut Keymaps {
        &mut self.keymaps
    }

    /// The register currently recording a macro (`q`), for host status UI.
    pub fn macro_recording(&self) -> Option<char> {
        self.macro_capture.as_ref().map(|(reg, _)| *reg)
    }

    /// Number of recorded steps in a macro register (0 when unset). Status
    /// UI / test observability: macros live as step lists, not text.
    pub fn macro_len(&self, reg: char) -> usize {
        self.macro_table().get(&reg).map_or(0, Vec::len)
    }

    /// True while a visual-block `I`/`A`/`c` session is gathering text for
    /// multi-row replication (insert mode locks vertical motions then).
    pub(crate) fn in_block_insert(&self) -> bool {
        self.block_insert.is_some()
    }

    /// The end offset of the block session's typed text, if any (for the
    /// block-session BS rule: only the last typed char deletes).
    pub(crate) fn block_typed_end(&self) -> Option<usize> {
        self.block_insert.as_ref().and_then(|b| b.typed_end)
    }

    /// Remember where the block session's typed text ends (its cursor after
    /// an append), so a backspace there can shrink the replica text.
    pub(crate) fn block_note_typed_end(&mut self, at: usize) {
        if let Some(block) = &mut self.block_insert {
            block.typed_end = Some(at);
        }
    }

    /// Backspace undo for a block session: when the cursor is exactly at the
    /// end of the appended text, drop its last char from the replica. `at`
    /// is the cursor offset BEFORE the deletion.
    pub(crate) fn block_backspace_undo(&mut self, at: usize) {
        let Some(block) = &mut self.block_insert else {
            return;
        };
        if block.typed_end == Some(at) {
            // shave the same span the buffer edit removed: a whole grapheme
            // cluster (a cluster typed via the IME path is ONE backspace)
            if let Some(start) = crate::buffer::last_grapheme_start(&block.text) {
                let removed = block.text.len() - start;
                block.text.truncate(start);
                block.typed_end = Some(at - removed);
            }
        }
    }

    /// C-w/C-u undo for a block session, the multi-char twin of
    /// [`Self::block_backspace_undo`]: when the deletion stroke ended at the
    /// append's end, shave its `removed` bytes off the replica so the
    /// exit-side delta guard still sees pure typing and replicates. Strokes
    /// that don't end at the append (after an arrow move) change nothing —
    /// the guard then skips replication, as for any other navigation.
    pub(crate) fn block_shave_typed_suffix(&mut self, append_end: usize, removed: usize) {
        if self.block_typed_end() != Some(append_end) {
            return;
        }
        let Some(block) = &mut self.block_insert else {
            return;
        };
        // the shave must land on the replica's own char grid — a session
        // that navigated before deleting has text/buffer desynced (or a
        // multi-byte char straddling the cut); leave it alone and let the
        // exit-side delta guard skip replication
        let new_len = block.text.len().checked_sub(removed);
        if let Some(new_len) = new_len {
            if block.text.is_char_boundary(new_len) {
                block.text.truncate(new_len);
                block.typed_end = Some(append_end - removed);
            }
        }
    }

    /// vim's `'modifiable'` — [`VimState::set_modifiable`]'s getter.
    pub fn is_modifiable(&self) -> bool {
        self.modifiable
    }

    /// Turn vim's `'modifiable'` on/off. With it off, every editing command
    /// (operator execution, `i/a/o/O/R`, `x`/`~`/`r`, `:s`, `:!` filters,
    /// paste, `.`, undo/redo) is refused with `E21` + a bell while motions,
    /// text objects, search, marks, scrolling and `y` keep working — the
    /// read-only host's one-line opt-in:
    ///
    /// ```ignore
    /// impl VimBuffer for MyView { /* … */ }
    /// impl VimBufferMut for MyView {}   // no methods: writes refuse
    /// vim.set_modifiable(false);
    /// ```
    ///
    /// The key is always reported `Consumed` (a refusal is the engine having
    /// handled it — vim does not leak it back to the host either).
    pub fn set_modifiable(&mut self, modifiable: bool) {
        self.modifiable = modifiable;
    }

    /// Host-side recording suppression: while set, text placed into the
    /// buffer is NOT recorded for `.` repeat. Wrap IME composition preview
    /// mutations (the raw pinyin) with this; only the committed text should
    /// be repeatable.
    pub fn set_recording_suppressed(&mut self, suppressed: bool) {
        self.recording_suppressed = suppressed;
    }

    /// Platform plumbing (see [`VimState::take_pending_unknown_chars`]).
    /// Queue-APPEND semantics, matching the field: `Some(c)` joins the BACK
    /// of the queue — an overwrite here would drop chars an earlier mapping
    /// prefix parked, the very bug the queue exists for (see the field doc).
    /// `None` clears it (the host's composition ended, nothing is pending).
    pub fn set_pending_unknown_char(&mut self, c: Option<char>) {
        match c {
            Some(c) => self.pending_unknown_chars.push_back(c),
            None => self.pending_unknown_chars.clear(),
        }
    }

    /// Platform plumbing: printable chars the key interceptor declined in
    /// insert mode and which the platform will deliver again through the
    /// text-input path, in order. Drained by the host as the platform
    /// replays them.
    pub fn take_pending_unknown_chars(&mut self) -> Vec<char> {
        self.pending_unknown_chars.drain(..).collect()
    }

    /// Single-char spelling of [`VimState::take_pending_unknown_chars`] for
    /// hosts that place one char per event.
    pub fn take_pending_unknown_char(&mut self) -> Option<char> {
        self.pending_unknown_chars.pop_front()
    }

    /// Column helper for vertical motions.
    pub(crate) fn desired_column(&self, buf: &dyn VimBuffer) -> usize {
        match self.cursor.desired_col {
            Some(col) => col,
            None => self.display_column_ts(buf, self.cursor.offset),
        }
    }

    /// [`buffer::display_column_with`] at the engine's `'tabstop'` — the
    /// column-memory paths (`j`/`k`, scroll family) count VIRTUAL columns
    /// (audit A2: a TAB covers `ts` cells, not one).
    pub(crate) fn display_column_ts(&self, buf: &dyn VimBuffer, offset: usize) -> usize {
        crate::buffer::display_column_with(buf, offset, self.options.tabstop)
    }

    // ---- top-level entry ---------------------------------------------------

    /// Feed one keystroke into the engine over a READ-ONLY buffer + host
    /// (see [`CtxRo`]).
    ///
    /// This is [`VimState::handle_key`] with the buffer and the host
    /// presented through adapters that cannot write: [`crate::RoBuffer`]'s write
    /// primitives refuse and [`crate::RoHost`]'s editing-side hooks are inert. The
    /// main pipeline — and only the main pipeline — runs, so there is no
    /// second copy of the key handler to keep in sync; `'modifiable'`
    /// is forced off for the duration of the call, which is what turns every
    /// editing command into vim's `E21` before it can reach a write.
    ///
    /// The read-only host's whole integration is therefore:
    ///
    /// ```ignore
    /// impl VimBuffer for MyView { /* … */ }      // read access only
    /// impl VimHostRo for MyHost { /* … */ }      // no undo / save / buffers
    /// let mut ctx = CtxRo { buf: &my_view, host: &mut my_host };
    /// vim.handle_key_ro(&mut ctx, key);
    /// ```
    ///
    /// `modifiable` is restored to its pre-call value on the way out, so a
    /// host that toggles it (`:set noma` from the cmdline) keeps its choice.
    pub fn handle_key_ro(&mut self, ctx: &mut CtxRo, key: Key) -> KeyResult {
        self.with_readonly_ctx(ctx, |vim, inner| vim.handle_key(inner, key))
    }

    /// The one read-only adapter: wrap a [`CtxRo`] so the writable pipeline
    /// can run against it, with `'modifiable'` forced off for the duration.
    ///
    /// [`crate::buffer::RoBuffer`]'s write primitives refuse and
    /// [`crate::host::RoHost`]'s editing hooks are inert, so every edit turns
    /// into vim's `E21` before it can reach a write. `Ro` entries exist so the
    /// engine has ONE key pipeline instead of two copies to keep in sync.
    fn with_readonly_ctx<T>(
        &mut self,
        ctx: &mut CtxRo,
        run: impl FnOnce(&mut Self, &mut Ctx) -> T,
    ) -> T {
        let was_modifiable = self.modifiable;
        self.modifiable = false;
        let mut buf = crate::buffer::RoBuffer::new(ctx.buf);
        let mut host = crate::host::RoHost::new(&mut *ctx.host);
        let mut inner = Ctx {
            buf: &mut buf,
            host: &mut host,
        };
        let out = run(self, &mut inner);
        self.modifiable = was_modifiable;
        out
    }

    /// Feed one keystroke into the engine.
    pub fn handle_key(&mut self, ctx: &mut Ctx, mut key: Key) -> KeyResult {
        // an escape is an escape no matter which modifiers the platform
        // layered on top of it (hyper-key taps like caps-lock→Esc mappings
        // can release their modifiers in the same event). This runs *before*
        // the Cmd passthrough so `<D-Esc>` still exits insert mode.
        if matches!(&key.kind, KeyKind::Named(name) if name == "escape") {
            key.modifiers = Modifiers::NONE;
        }

        // Space arrives under two spellings — `Named("space")` from the gpui
        // key path and `Char(' ')` from the text-input path (and from every
        // `<Space>` mapping, since parse_angle canonicalizes to Char).
        // Canonicalize so mapping lookups and char-argument commands see one
        // key no matter which path delivered it. The modifiers ride along:
        // ctrl+space must reach a `<C-Space>` mapping, not the plain `l`.
        if matches!(&key.kind, KeyKind::Named(name) if name == "space") {
            key.kind = KeyKind::Char(' ');
        }

        // <S-Tab> in insert is a NO-OP (vim 9.1 oracle: `A<S-Tab>` appends
        // nothing) — it must be consumed BEFORE the named→Char fold and the
        // shift strip below would turn it into a plain Tab (audit K2; the
        // old path delivered a Tab that synthesized two spaces)
        if matches!(self.mode, Mode::Insert | Mode::Replace)
            && key.modifiers.shift
            && key.modifiers.is_plain()
            && matches!(&key.kind, KeyKind::Named(n) if n == "tab")
        {
            return KeyResult::Consumed;
        }

        // Any other single-character NAMED key folds to the Char spelling
        // (modifiers preserved): `Key::ctrl("w")` and `Key::ctrl_char('w')`
        // are two spellings of the same keystroke, but only the Char form
        // matched the command tables and the insert-mode ctrl chords — a
        // host constructing the Named form got a silently dead key.
        if let KeyKind::Named(name) = &key.kind {
            let mut chars = name.chars();
            if let (Some(c), None) = (chars.next(), chars.next()) {
                key.kind = KeyKind::Char(c);
            }
        }

        // A printable key's shift flag is redundant: the character itself
        // already encodes it (macOS hands over `I` as shift+i with key_char
        // "I", `$` as shift+4 with key_char "$"), while commands and mappings
        // are declared as plain chars (`Key::parse("I")`, `Key::parse("$")`).
        // Drop the flag so shifted keys hit the same command-table entries —
        // otherwise every uppercase letter and shifted punctuation misses.
        if key.modifiers.shift && key.modifiers.is_plain() && matches!(key.kind, KeyKind::Char(_)) {
            key.modifiers.shift = false;
        }

        // other host command chords (Cmd-…) always pass through
        if key.modifiers.platform {
            return KeyResult::Unknown;
        }

        if let Mode::CommandLine { prompt } = self.mode {
            // An Ex (`:`) command line never enters the `.` recording — vim's
            // `.` only repeats normal-mode changes (9.1 round-30 probe: `x`,
            // `:s/b/X/`, `j.` repeats the `x`, not the substitution; the old
            // code baked the whole `:s/a/b/<CR>` keystroke run into
            // `last_change`). Search prompts (`/`, `?`) DO record: a
            // search-motion change (`d/foo<CR>`) replays its full key run.
            // Macro capture takes everything either way — a register holds
            // the keys as typed (`:h q`) — but the two paths must not
            // DOUBLE-push: `record_key` already writes the macro copy.
            if prompt == ':' {
                if self.reg_executing.is_none() {
                    if let Some((_, keys)) = &mut self.macro_capture {
                        keys.push(RecordedStep::Key(key.clone()));
                    }
                }
            } else if self.recording_active() {
                self.record_key(&key);
            }
            return self.cmdline_key(ctx, key);
        }

        self.pending_keys.push_back(key.clone());
        self.run_pipeline(ctx)
    }

    /// True when the engine is HOLDING keystrokes that wait for a user
    /// mapping to complete (vim's ambiguous-prefix state: `<Leader>` pressed,
    /// insert-mode `j` of `jk`). The host's timeout contract: when a feed
    /// returns `Consumed` and this is true, start a `'timeoutlen'` timer;
    /// when it fires, call [`VimState::pending_timeout`]. The timer is the
    /// HOST's business — the engine is a pure synchronous state machine and
    /// never measures time itself.
    ///
    /// A mapping RHS that opened a prompt keeps its queued continuation, so
    /// the probe reports false while the prompt is open (the prompt owns the
    /// queue; a timeout settle must not steal its text).
    pub fn has_pending_prefix(&self) -> bool {
        !self.pending_keys.is_empty() && !matches!(self.mode, Mode::CommandLine { .. })
    }

    /// The keys currently held by [`VimState::has_pending_prefix`], in
    /// arrival order — the status-line's chord-waiting hint (`<Space>…`).
    /// Empty when nothing is pending.
    pub fn pending_prefix_keys(&self) -> Vec<Key> {
        self.pending_keys.iter().cloned().collect()
    }

    /// vim's `'timeoutlen'` flush: settle the held keys as if the timeout
    /// had expired — each executes AS TYPED (no further mapping resolution),
    /// while everything else behaves like a real keystroke: a key with its
    /// own meaning runs it (insert-mode `j` is declined back to the host for
    /// text placement; a digit arms the count), a live builtin prefix (`g`
    /// of `gg`) stays armed, and a key that is nothing at all hits the
    /// existing unknown-key path (bell). The held keys are recorded exactly
    /// once, at settle time — they were never recorded while waiting (the
    /// wait happens before the pipeline's record site), so macros and `.`
    /// learn the keys the user actually typed.
    ///
    /// No-op when nothing is pending or a prompt is open. Returns `Unknown`
    /// when a settled key was declined (insert-mode printables: the host
    /// places the parked text, same contract as `handle_key`).
    pub fn pending_timeout(&mut self, ctx: &mut Ctx) -> KeyResult {
        if !self.has_pending_prefix() {
            return KeyResult::Consumed;
        }
        // vim: after the timeout the pending characters are no longer
        // candidates for a mapping. `no_remap_left` is the engine's existing
        // "these keys skip the mapping table" budget (`:noremap` expansions
        // use it); sizing it to the held segment covers exactly the settle.
        self.no_remap_left = self.pending_keys.len();
        self.run_pipeline(ctx)
    }

    /// [`Self::pending_timeout`] for the READ-ONLY pipeline: a viewing host owns a
    /// `CtxRo`, but `has_pending_prefix` still goes true on it — without
    /// this entry the held prefix could only be DISCARDED
    /// (`drop_pending_prefix`), losing the key vim executes when the
    /// timeout expires. Same adapter shape as `handle_key_ro`.
    pub fn pending_timeout_ro(&mut self, ctx: &mut CtxRo) -> KeyResult {
        self.with_readonly_ctx(ctx, |vim, inner| vim.pending_timeout(inner))
    }

    /// Discard the held keys WITHOUT replaying them (vim discards pending
    /// input when the focus leaves a window). The host's cancel path —
    /// session end, pane switch, blur; a `'timeoutlen'` timer that should
    /// never fire. Contrast [`VimState::pending_timeout`], which executes
    /// the held keys as typed.
    pub fn drop_pending_prefix(&mut self) {
        self.pending_keys.clear();
        // the dropped segment can only be user-typed keys (an expansion
        // resolves within one `handle_key`), but a stale budget would
        // silently bypass mapping resolution for LATER keystrokes — same
        // cleanup the runaway guard does
        self.no_remap_left = 0;
        self.expansion_keys_left = 0;
        self.expanding_mapping = false;
    }

    /// The replay teardown shared by the pipeline's three exit paths (the
    /// runaway breaker, the `replay_error` abort and the queue-drain end):
    /// kill the replay state so no stale flag leaks into later keystrokes.
    /// The per-site extras (queue clears, recording reset, republish) stay
    /// at the call sites — they differ deliberately.
    fn stop_replay(&mut self) {
        self.replaying = false;
        self.replay_records = false;
        self.replay_texts.clear();
        self.reg_executing = None;
    }

    /// The pending-keys walk shared by [`VimState::handle_key`] and
    /// [`VimState::pending_timeout`]: resolve the queue front through the
    /// mapping table, drain what resolves, and leave whatever is still
    /// waiting for the next keystroke. Returns `Unknown` when any processed
    /// key was declined (the same contract as `handle_key`).
    fn run_pipeline(&mut self, ctx: &mut Ctx) -> KeyResult {
        let mut guard = 0usize;
        let mut any_unknown = false;

        while let Some(front) = self.pending_keys.front().cloned() {
            guard += 1;
            if guard > MAX_PIPELINE_STEPS {
                self.pending_keys.clear();
                // a stale no-remap budget would silently bypass mapping
                // resolution for every LATER keystroke until it drained
                self.no_remap_left = 0;
                self.expansion_keys_left = 0;
                self.reset_pending();
                self.discard_change_record();
                self.stop_replay();
                return KeyResult::Consumed;
            }

            match self.mapping_step(ctx) {
                MappingStep::Expanded => continue,
                // both end the pipeline with the queue preserved for the next
                // keystroke (a mapping or builtin still waiting for more keys).
                // map_depth resets WITH the loop: the counter only guards
                // runaway expansion WITHIN one walk — letting it persist
                // across calls ratcheted it toward a false runaway abort that
                // wiped freshly typed text
                MappingStep::Wait | MappingStep::Done => {
                    self.map_depth = 0;
                    // mirror the drain-time cleanup below: a stale flag with
                    // an empty queue would keep the cmdline-break check (next
                    // call) from breaking out of a mapping-entered prompt
                    if self.pending_keys.is_empty() {
                        self.expanding_mapping = false;
                    }
                    // keys declined EARLIER in this walk still decide the
                    // result — returning Consumed here told the host the
                    // engine handled everything, and the host-side IME
                    // interceptor would swallow the declined text for good
                    return if any_unknown {
                        KeyResult::Unknown
                    } else {
                        KeyResult::Consumed
                    };
                }
                MappingStep::FallThrough => {}
            }

            self.pending_keys.pop_front();
            // replayed text is applied inline, not through the key pipeline
            // (matches! — a `KeyKind::Named(String)` build here would
            // allocate on EVERY key of the pipeline, hot path)
            if matches!(&front.kind, KeyKind::Named(n) if n == DOT_TEXT_MARKER) {
                if let Some(text) = self.replay_texts.pop_front() {
                    // an `@` replay re-records the text step (the interactive
                    // path gets it from the host's record_typed_text), or the
                    // macro's insert session commits as [i, Esc] and `.` after
                    // the macro replays an EMPTY insert
                    if !text.is_empty() && self.recording_active() {
                        self.record_typed_text(&text);
                    }
                    self.insert_text_at_cursor(ctx, &text);
                }
                continue;
            }
            // record the key optimistically; keys the engine DECLINES
            // (insert-mode printables on macOS: the host places that text
            // itself) are popped again below — the text placement records
            // the Text step instead, exactly once. Otherwise every typed
            // char would replay twice. Mapping-expansion keys are never
            // recorded here (see `expansion_keys_left`): the LHS was
            // recorded where the mapping matched.
            let recorded = if self.expansion_keys_left > 0 {
                self.expansion_keys_left -= 1;
                false
            } else if self.recording_active() {
                self.record_key(&front);
                true
            } else {
                false
            };
            let outcome = self.process_key(ctx, front);
            if self.replay_error {
                // vim aborts the WHOLE replay on the first failing command:
                // the remaining keys AND the remaining count rounds are
                // dropped (audit D2)
                self.replay_error = false;
                self.pending_keys.clear();
                self.stop_replay();
                self.recording.clear();
                self.recording_mutated = false;
                // the aborted keys may have edited mid-replay: republish the
                // hlsearch scan so no stale highlight survives the break
                // (fuzz round 20 seed 5)
                self.republish_search(ctx);
                break;
            }
            if recorded && outcome == ProcessOutcome::Unknown {
                self.unrecord_key();
            }
            match outcome {
                ProcessOutcome::Consumed => {}
                ProcessOutcome::Unknown => any_unknown = true,
                ProcessOutcome::Feed(keys) => {
                    for key in keys.into_iter().rev() {
                        self.pending_keys.push_front(key);
                    }
                }
            }
            // a mapping RHS that enters cmdline mode must keep processing
            // its queued keys (`:action Foo<CR>` as a mapping RHS)
            if matches!(self.mode, Mode::CommandLine { .. })
                && !self.replaying
                && !self.expanding_mapping
            {
                break;
            }
        }
        self.map_depth = 0;
        if self.pending_keys.is_empty() && self.replaying {
            self.stop_replay();
            self.expanding_mapping = false;
            self.recording.clear();
            self.recording_mutated = false;
        }
        if self.pending_keys.is_empty() {
            self.expanding_mapping = false;
        }
        // A visual `:` snapshot is consumed by its prompt's execute (marks
        // written from the prompt-time range) or cancel (selection restored).
        // Any leftover while the prompt is GONE means a close path bypassed
        // both — keeping it would let `visual_selection` report a stale frozen
        // selection to the host, so drop it here (the sweep runs after every
        // keystroke; a live prompt leaves its snapshot untouched above). The
        // search-motion arming gets the same sweep: the prompt's execute or
        // cancel consumes it, and a leftover would complete a LATER search
        // as a motion.
        if !matches!(self.mode, Mode::CommandLine { .. }) {
            self.cmdline_visual = None;
            self.search_motion = None;
        }
        if any_unknown {
            KeyResult::Unknown
        } else {
            KeyResult::Consumed
        }
    }

    /// Try to resolve the queue front through the user's mappings.
    ///
    /// Skipped while an operator is pending (vim uses `:omap` there, which
    /// is not supported yet) and while a `:noremap` expansion is being
    /// consumed (no recursive remap).
    fn mapping_step(&mut self, ctx: &mut Ctx) -> MappingStep {
        if self.no_remap_left > 0 {
            self.no_remap_left -= 1;
            return MappingStep::FallThrough;
        }
        if self.op.is_some() {
            return MappingStep::FallThrough;
        }
        // A partial builtin command is being assembled (`cmd_seq` holds the
        // `g` of `gj`): vim routes the continuation key straight into the
        // command — mappings are only consulted BETWEEN commands, never for
        // a partial command's next key (probe 9.1: `:nnoremap j G` + typed
        // `gj` runs the builtin `gj`; the mapped `G` does not fire).
        if !self.cmd_seq.is_empty() {
            return MappingStep::FallThrough;
        }
        let class = mapping_class_for(self.mode);
        // Waiting keeps the key IN the queue: insert-mode printables are
        // declined by the pipeline and delivered by the host later, so
        // popping them here would lose them.
        let contiguous: &[Key] = self.pending_keys.make_contiguous();
        match keymap::lookup(self.keymaps.table(class), contiguous) {
            MappingMatch::Match {
                used,
                expansion,
                noremap,
            } => {
                // Record the keys AS TYPED (see `expansion_keys_left`): the
                // LHS keys are drained here and would otherwise never reach
                // the pipeline's record site, while their expansion would be
                // recorded key by key — a recorded macro then held the RHS
                // text instead of the user's keystroke, and replaying it ran
                // the command once per expansion key.
                let typed: Vec<Key> = self.pending_keys.drain(..used).collect();
                if self.expansion_keys_left == 0 && self.recording_active() {
                    for k in &typed {
                        self.record_key(k);
                    }
                }
                self.expansion_keys_left = self
                    .expansion_keys_left
                    .saturating_sub(used)
                    .saturating_add(expansion.len());
                if noremap {
                    self.no_remap_left = expansion.len();
                }
                self.expanding_mapping = true;
                for key in expansion.into_iter().rev() {
                    self.pending_keys.push_front(key);
                }
                self.map_depth += 1;
                if self.map_depth > MAX_MAP_DEPTH {
                    self.pending_keys.clear();
                    self.no_remap_left = 0;
                    self.expansion_keys_left = 0;
                    self.reset_pending();
                    self.note_bell(ctx);
                    return MappingStep::Done;
                }
                MappingStep::Expanded
            }
            // a longer mapping may still follow — BUT if the built-in
            // command trie already resolves the combined input, prefer it:
            // `gg` must fire on the second press even when a `gt` mapping
            // exists (vim resolves the moment the input stops being a
            // mapping prefix)
            MappingMatch::Waiting => {
                if matches!(self.mode, Mode::Insert | Mode::Replace) {
                    return MappingStep::Wait;
                }
                let mut combined: Vec<Key> = self.cmd_seq.clone();
                combined.extend(self.pending_keys.iter().cloned());
                let phase = match self.mode {
                    Mode::Visual { .. } => Phase::Visual,
                    _ => Phase::Normal,
                };
                let builtin = self.tables.trie(phase).get(&combined);
                if !matches!(builtin, keymap::Walk::Hit(_)) {
                    // no builtin for the combined input either — the queued
                    // keys must stay for the mapping to complete (e.g.
                    // `<Leader>a`, ambiguous on BOTH sides)
                    return MappingStep::Wait;
                }
                // `,` is both a complete builtin (repeat-find reverse) and a
                // live mapping prefix (`<Leader>d` with the default
                // mapleader): vim without 'timeout' keeps waiting while the
                // combined input can still grow into a mapping — fire the
                // builtin only when no mapping can extend it.
                let mapping_can_extend = match self.keymaps.table(class) {
                    Some(table) => matches!(table.get(&combined), keymap::Walk::Pending),
                    None => false,
                };
                if mapping_can_extend {
                    return MappingStep::Wait;
                }
                let keymap::Walk::Hit(kind) = builtin else {
                    unreachable!("checked Hit above");
                };
                let kind = *kind;
                let queued: Vec<Key> = self.pending_keys.drain(..).collect();
                self.cmd_seq.clear();
                // typed keys only (see `expansion_keys_left`): an expansion
                // that resolves straight into a builtin must not bake its
                // RHS text into the macro either
                if self.expansion_keys_left == 0 && self.recording_active() {
                    for k in &queued {
                        self.record_key(k);
                    }
                }
                self.expansion_keys_left = self.expansion_keys_left.saturating_sub(queued.len());
                // a resolved command consumes cleanly; Feed can't occur for
                // a terminal trie hit
                let _ = self.execute_command(ctx, kind);
                MappingStep::Done
            }
            MappingMatch::None => MappingStep::FallThrough,
        }
    }

    /// Serialize recorded steps into register TEXT (audit D4 — vim's macros
    /// ARE registers; `qax` lands "x" in `"a`, pasteable and overwriteable).
    fn macro_steps_to_text(steps: &[RecordedStep]) -> String {
        let mut out = String::new();
        for step in steps {
            match step {
                RecordedStep::Text(t) => out.push_str(t),
                RecordedStep::Key(k) => {
                    if let Some(c) = k.printable_char() {
                        out.push(c);
                    } else if *k == Key::escape() || *k == Key::ctrl_char('[') {
                        out.push('\u{1b}');
                    } else if matches!(&k.kind, KeyKind::Named(n) if n == "enter")
                        || *k == Key::ctrl_char('m')
                    {
                        out.push('\r');
                    } else if matches!(&k.kind, KeyKind::Named(n) if n == "backspace")
                        || *k == Key::ctrl_char('h')
                    {
                        out.push('\u{8}');
                    } else if matches!(&k.kind, KeyKind::Named(n) if n == "tab") {
                        out.push('\t');
                    } else if k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform {
                        if let KeyKind::Char(c) = k.kind {
                            let upper = c.to_ascii_uppercase();
                            if upper.is_ascii_alphabetic() {
                                if let Some(b) = char::from_u32(upper as u32 - 'A' as u32 + 1) {
                                    out.push(b);
                                }
                            }
                        }
                    }
                    // other named keys have no byte form — skipped
                }
            }
        }
        out
    }

    /// Parse register TEXT back into replayable steps (the D4 inverse).
    fn macro_text_to_steps(text: &str) -> Vec<RecordedStep> {
        text.chars()
            .map(|c| match c {
                '\u{1b}' => RecordedStep::Key(Key::escape()),
                '\r' => RecordedStep::Key(Key::named("enter")),
                '\u{8}' => RecordedStep::Key(Key::ctrl_char('h')),
                '\t' => RecordedStep::Key(Key::named("tab")),
                c if (c as u32) < 27 && c != '\u{8}' && c != '\t' && c != '\r' => {
                    let letter = char::from_u32(c as u32 + 'A' as u32 - 1).unwrap_or('a');
                    RecordedStep::Key(Key::ctrl_char(letter))
                }
                c => RecordedStep::Key(Key::char(c)),
            })
            .collect()
    }

    pub(crate) fn note_bell(&mut self, ctx: &mut Ctx) {
        ctx.host.bell();
    }

    /// Report a vim error message on the status channel AND abort any running
    /// `@`/`.` replay — the pair every `E###` in the engine needs, so it lives
    /// in one place. vim's own error paths all end in the same two steps
    /// (`emsg()` then the `forceit`/`got_char` unwind that stops the typeahead
    /// the macro was fed from), and a site that only called
    /// [`VimState::fail_replay`] would beep without ever saying why.
    ///
    /// Not every `status_message` is an error: the `:set`/`:marks` listings
    /// reuse the same channel, and those must NOT fail a replay, so they keep
    /// calling the host method directly.
    pub(crate) fn report_error(&mut self, ctx: &mut Ctx, message: &str) {
        ctx.host.status_message(message);
        self.ex_error = true;
        self.fail_replay(ctx);
    }

    /// `:iabbrev` storage: `(lhs, rhs)`, longest LHS first so the lookup
    /// takes the longest spelling. Re-defining an LHS replaces it.
    pub(crate) fn define_abbrev(&mut self, lhs: String, rhs: String) {
        self.insert_abbrevs.retain(|(l, _)| *l != lhs);
        self.insert_abbrevs.push((lhs, rhs));
        self.insert_abbrevs
            .sort_by_key(|b| std::cmp::Reverse(b.0.chars().count()));
    }

    /// Remove an `:iunabbrev`; returns whether it existed (the command reports
    /// vim's E24 when not).
    pub(crate) fn remove_abbrev(&mut self, lhs: &str) -> bool {
        let before = self.insert_abbrevs.len();
        self.insert_abbrevs.retain(|(l, _)| l != lhs);
        self.insert_abbrevs.len() != before
    }

    /// The abbreviation the word ending at the insert point answers, plus
    /// the BYTE OFFSET where the LHS starts. `typed` is the not-yet-inserted
    /// prefix of the same chunk (hosts may deliver a whole sentence at
    /// once, so the word can span buffer text and pending text).
    fn abbrev_before(
        &self,
        buf: &dyn crate::buffer::VimBuffer,
        at: usize,
        typed: &str,
    ) -> Option<(String, usize)> {
        // walk back over the keyword characters before the insert point
        // (`_` is a keyword char in vim: `_foo` is one word and must not
        // match an abbreviation `foo`)
        let mut start = at;
        while let Some(prev) = buf.prev_char_offset(start) {
            match buf.char_at(prev) {
                Some(c) if crate::word::is_word_char(c) => start = prev,
                _ => break,
            }
        }
        let word = format!("{}{}", buf.slice(start..at), typed);
        let typed_start = at + typed.len();
        // the LHS must start on a WORD BOUNDARY: `xfoo` is the word xfoo, so
        // its `foo` suffix is not an abbreviation occurrence (vim's
        // `vim_iswordc` boundary test)
        for (lhs, _) in &self.insert_abbrevs {
            let Some(lead) = word.strip_suffix(lhs.as_str()) else {
                continue;
            };
            let boundary_ok = lead
                .chars()
                .next_back()
                .is_none_or(|c| !crate::word::is_word_char(c));
            if boundary_ok {
                return Some((lhs.clone(), typed_start - lhs.len()));
            }
        }
        None
    }

    /// Split `text` at the first abbreviation trigger: the part before the
    /// trigger is typed normally, the trigger itself (and anything after)
    /// comes back as `rest`. `None` when the abbreviation does not apply.
    fn split_abbrev_trigger(
        &self,
        buf: &dyn crate::buffer::VimBuffer,
        text: &str,
    ) -> Option<(String, String)> {
        for (i, c) in text.char_indices() {
            if crate::word::is_word_char(c) {
                continue;
            }
            let at = self.cursor.offset;
            // an early non-keyword char with no abbreviation behind it is
            // just text: keep scanning for a later trigger
            if self.abbrev_before(buf, at, &text[..i]).is_some() {
                return Some((text[..i].to_owned(), text[i..].to_owned()));
            }
        }
        // the text ends on a word char: nothing to trigger yet
        None
    }

    /// Replace the pending LHS before the cursor with its RHS.
    fn expand_insert_abbrev(&mut self, ctx: &mut Ctx, typed: &str) {
        if !typed.is_empty() {
            self.insert_text_at_cursor(ctx, typed);
        }
        let at = self.cursor.offset;
        let Some((lhs, start)) = self.abbrev_before(ctx.buf, at, "") else {
            return;
        };
        let rhs = self
            .insert_abbrevs
            .iter()
            .find(|(l, _)| *l == lhs)
            .map(|(_, r)| r.clone())
            .unwrap_or_default();
        self.edit_replace(ctx, start..at, &rhs);
        self.cursor.offset = start + rhs.len();
        self.cursor.desired_col = None;
    }

    /// vim's `E21` — an edit was attempted with `'modifiable'` off (or the
    /// host's write primitive refused it). A HARD failure: the message goes
    /// to the status channel and a running `@`/`.` replay aborts, exactly
    /// like every other error vim reports (9.1 oracle: `x`, `dw`, `i`,
    /// `:s/a/b/`, `u`, `dd`, `p`, `J`, `~`, `o`, `O`, `C`, `S`, `gUiw`, `>G`
    /// all report E21 under `:set nomodifiable`, while `y`, `yy`, `m{a}` and
    /// `:q` stay legal).
    pub(crate) fn report_readonly(&mut self, ctx: &mut Ctx) {
        self.report_error(ctx, E21_MODIFIABLE_OFF);
    }

    /// [`VimState::report_readonly`] plus the pending-command reset the
    /// direct-dispatch paths (visual-block `I`/`A`) owe: a refused key must
    /// not leave a count or a register prefix armed for the NEXT one.
    pub(crate) fn reject_readonly_pending(&mut self, ctx: &mut Ctx) {
        self.reset_pending();
        self.report_readonly(ctx);
    }

    /// A HARD command failure during a replay: vim aborts the remaining
    /// macro keys and rounds (`:h @` error semantics — oracle D2: a failed
    /// `fx` kills the rest of `2@a`). Plain stuck motions only beep and
    /// continue, exactly like vim's non-error beeps.
    pub(crate) fn fail_replay(&mut self, ctx: &mut Ctx) {
        self.note_bell(ctx);
        if self.replaying {
            self.replay_error = true;
        }
    }

    /// Push one key onto the `.` recording and the active macro capture.
    /// Callers gate on [`Self::recording_active`]: a `.` replay must not
    /// append to the recording (its steps come FROM the recording), while an
    /// `@` replay keeps recording so the macro's changes land in
    /// `last_change`.
    ///
    /// Keys delivered BY an executed register never join the macro capture:
    /// vim stuffs them with `ins_typebuf(..., nottyped = TRUE)`, and only
    /// `nottyped == FALSE` reads reach `gotchars()`/`recordbuff`
    /// (`src/getchar.c`). 9.1 probe: `:let @c='x'` + `qa@cq` → `"a` is `@c`,
    /// not `@cx`. The `.` recording keeps them (vim's redo model, above).
    fn record_key(&mut self, key: &Key) {
        self.recording.push(RecordedStep::Key(key.clone()));
        if self.reg_executing.is_none() {
            if let Some((_, keys)) = &mut self.macro_capture {
                keys.push(RecordedStep::Key(key.clone()));
            }
        }
    }

    /// Undo [`VimState::record_key`] when the engine declines the key.
    fn unrecord_key(&mut self) {
        self.recording.pop();
        if self.reg_executing.is_none() {
            if let Some((_, keys)) = &mut self.macro_capture {
                keys.pop();
            }
        }
    }

    /// Recording is live for real keystrokes AND during `@` macro playback
    /// (vim's redo model: macro keys count as typed input). Only `.`'s own
    /// replay keeps it off.
    fn recording_active(&self) -> bool {
        !self.replaying || self.replay_records
    }

    /// Enter replay mode (`.` repeat / `@` macro): pipeline results are no
    /// longer recorded, and the stale recording accumulated so far is
    /// dropped (the `.` key itself must not become the first step of the
    /// next change).
    fn begin_replay(&mut self) {
        // replay through the pipeline with `.` recording suppressed; the
        // pipeline guard handles recursive macros
        self.replaying = true;
        self.recording.clear();
        self.recording_mutated = false;
    }

    /// Queue `steps` for replay, `count` times. Plain keys re-enter the key
    /// pipeline; recorded text is applied inline via the synthetic
    /// [`DOT_TEXT_MARKER`] key.
    ///
    /// The queue is built EAGERLY, so the budget is the queue's REMAINING
    /// room, not a fresh `MAX_PIPELINE_STEPS` per call: a macro that plays
    /// itself (`"a` == "@a", or one that recorded its own `@a`) re-enters
    /// here for EVERY queued `@`, so a per-call budget grows the queue faster
    /// than the pipeline drains it — fuzz round 36 hit ~100k keys queued per
    /// consumed key and a ~50 GB footprint before the iteration guard could
    /// trip. Beyond the budget the replay stops early instead of tripping the
    /// lose-everything guard.
    fn enqueue_replay(&mut self, steps: &[RecordedStep], count: usize) {
        let room = MAX_PIPELINE_STEPS.saturating_sub(self.pending_keys.len());
        let rounds = (room / steps.len().max(1)).min(count);
        for _ in 0..rounds {
            for step in steps {
                match step {
                    RecordedStep::Key(key) => self.pending_keys.push_back(key.clone()),
                    RecordedStep::Text(text) => {
                        self.replay_texts.push_back(text.clone());
                        self.pending_keys.push_back(Key::named(DOT_TEXT_MARKER));
                    }
                }
            }
        }
    }

    fn process_key(&mut self, ctx: &mut Ctx, key: Key) -> ProcessOutcome {
        match self.mode {
            Mode::Normal => self.normal_key(ctx, key),
            Mode::Visual { .. } => self.visual_key(ctx, key),
            Mode::Insert | Mode::Replace => self.insert_key(ctx, key),
            Mode::CommandLine { .. } => {
                self.cmdline_key(ctx, key);
                ProcessOutcome::Consumed
            }
        }
    }

    pub(crate) fn reset_pending(&mut self) {
        self.count = None;
        self.register = None;
        self.register_pending = false;
        self.op = None;
        self.op_count = None;
        self.motion_force = None;
        self.use_reg_one = false;
        self.cmd_seq.clear();
        self.char_arg_cmd = None;
        self.char_arg = None;
    }

    // ---- undo grouping -----------------------------------------------------

    /// Open a new undo group unless one is already open for the current
    /// logical command, and return its id.
    ///
    /// The host hook does NOT fire here: groups get opened speculatively by
    /// whole command families, several of which turn out to be no-ops (`x` on
    /// an empty line, `J` at EOF, `i<Esc>`, `p` with an empty register, a
    /// failed `r`). A host snapshot for a group that never edits would
    /// consume a real undo step — vim's `u` skips its own no-ops (probe:
    /// `x` on an empty line leaves the undo count untouched). The id is just
    /// recorded; [`VimState::flush_undo_group`] announces it lazily, right
    /// before the group's FIRST actual edit, when the cursor is still
    /// pre-edit as the `begin_undo_group` contract requires.
    fn open_undo_group(&mut self) -> u64 {
        match self.open_undo {
            Some(id) => id,
            None => {
                self.undo_seq += 1;
                let id = self.undo_seq;
                self.open_undo = Some(id);
                // the pre-change selection is what undo must restore for
                // `gv` (u_undoredo swaps uh_visual — audit5 C-19)
                self.pending_visual_swap = self.marks.last_visual;
                // a fresh edit kills the undo/redo mark-restore pairing, the
                // same way the host contract kills the redo chain on a new
                // change (host.rs begin_undo_group CONTRACT) — without this
                // the NEXT undo would resurrect a batch that no longer
                // matches the edit it undoes (`ma dd u <C-r> mb dd u` used
                // to restore mark a instead of b)
                self.pending_restore = None;
                id
            }
        }
    }

    /// Announce the pending group to the host (once). Called by the three
    /// `edit_*` funnels — the only paths that actually mutate the buffer.
    fn flush_undo_group(&mut self, ctx: &mut Ctx) {
        if let Some(id) = self.open_undo {
            if !self.undo_group_announced {
                self.undo_group_announced = true;
                // the undo cursor hint is the FIRST EDIT's line, not the
                // cursor: Ex range commands run far from where the cursor
                // sat before (`:5d` from line 1 must undo ONTO line 5 —
                // audit D9/oracle Y1; normal-mode commands already edit at
                // the cursor, so their shape is unchanged)
                let hint = self.undo_hint_offset.unwrap_or(self.cursor.offset);
                let hint = crate::buffer::floor_to_char_boundary(ctx.buf, hint);
                ctx.host.begin_undo_group(id, hint);
            }
        }
    }

    /// Open (or reuse) the undo group for the current logical command.
    ///
    /// Deliberately does NOT touch `recording_mutated`: whole command
    /// families open the group speculatively and several turn out to be
    /// no-ops (`x` on an empty line, `p` with an empty register). Marking
    /// the recording mutated here let a no-op command REPLACE `last_change`
    /// — `.` then replayed the no-op instead of the previous real change
    /// (vim's redo record is only written by actual edits). The three
    /// `edit_*` funnels set the flag when bytes actually moved.
    pub(crate) fn begin_edit(&mut self) {
        self.open_undo_group();
    }

    /// Close any open undo group (end of a logical command or insert session).
    pub(crate) fn end_edit(&mut self, ctx: &mut Ctx) {
        // The deterministic close signal — only for groups that actually
        // announced (an edit-less `i<Esc>` never did, so no spurious push).
        if self.undo_group_announced {
            if let Some(id) = self.open_undo {
                ctx.host.end_undo_group(id, self.cursor.offset);
            }
        }
        self.open_undo = None;
        self.undo_group_announced = false;
        self.undo_hint_offset = None;
    }

    pub(crate) fn bump(&mut self, ctx: &mut Ctx) {
        self.record_change_position(self.cursor.offset);
        self.republish_search(ctx);
        ctx.host.changed();
    }

    /// [`VimState::bump`], but only when the buffer actually changed since
    /// `gen_before` (an `edit_*` funnel ran). Commands that can no-op (`x` on
    /// an empty line, `p` with an empty register, `J` at EOF, `~` past the
    /// line end, visual `<` with no indent to remove) must not feed the
    /// changelist: vim 9.1 skips its own no-ops (`g;` after a no-op `x` walks
    /// straight past it, probe `jx gg x g;g;` stays on the changed line).
    pub(crate) fn bump_if_edited(&mut self, ctx: &mut Ctx, gen_before: u64) {
        if self.edit_generation != gen_before {
            self.bump(ctx);
        }
    }

    /// Record `offset` as the latest change position: the `.` mark and the
    /// changelist entry (`g;`/`g,`), deduping consecutive repeats.
    fn record_change_position(&mut self, offset: usize) {
        self.marks.last_change = Some(offset);
        self.changelist_fresh = true;
        if self.changes.back() != Some(&offset) {
            self.changes.truncate(self.change_pos + 1);
            self.changes.push_back(offset);
            if self.changes.len() > LIST_LIMIT {
                self.changes.pop_front();
            }
            self.change_pos = self.changes.len() - 1;
        } else if self.change_pos != self.changes.len() - 1 {
            // dedup branch: the new edit sits ON the newest entry — the
            // list is unchanged, but the "current" pointer must still move
            // to it, or a later `g,` walks from a stale position
            self.change_pos = self.changes.len() - 1;
        }
    }

    /// Buffer edits shift the byte offsets behind any published highlights;
    /// recompute and republish so `hlsearch` visuals follow the text. No-op
    /// while nothing is published (`:noh`, no pattern) — editing must not
    /// revive cleared highlights.
    pub(crate) fn republish_search(&mut self, ctx: &mut Ctx) {
        // hosts embedding the engine in huge-file editors can turn this off
        // (set_hlsearch_live_update(false)) and call refresh_highlights on
        // their own schedule (e.g. 150ms after the last edit)
        if !self.hlsearch_live_update {
            return;
        }
        self.republish_search_inner(ctx);
    }

    /// The scan-and-publish body shared by the per-edit path and the host's
    /// explicit [`VimState::refresh_highlights`] — the `hlsearch_live_update`
    /// guard lives ONLY in `republish_search`: putting it here silently
    /// no-op'd the explicit refresh forever (a host with live updates off
    /// never got a fresh match list — fuzz round 13, huge-file host mode).
    fn republish_search_inner(&mut self, ctx: &mut Ctx) {
        if !self.options.hlsearch {
            return;
        }
        // NOTE: an empty last_matches cache must NOT early-return here —
        // after a deletion removes the last match, later edits have to
        // re-scan to notice the pattern matching again.
        let Some(pattern) = self.search.pattern.clone() else {
            return;
        };
        let matches = crate::search::all_matches(self, ctx.buf, &pattern);
        if matches.is_empty() {
            self.search.last_matches.clear();
            ctx.host.set_search_highlights(&[], None);
            return;
        }
        let current = matches
            .iter()
            .find(|m| m.start >= self.cursor.offset)
            .or_else(|| matches.last())
            .cloned();
        self.search.last_matches = matches;
        self.search.matches_generation = Some(self.edit_generation);
        self.search.matches_pattern = Some(pattern);
        let shown =
            crate::search::published_highlights(&self.search.last_matches, current.as_ref())
                .into_owned();
        ctx.host.set_search_highlights(&shown, current);
    }

    // ---- buffer edits (the ONLY mutation paths; keep marks in sync) -------

    /// After the host swapped the text underneath the engine (undo/redo),
    /// every stored byte offset can be stale: past the end, or inside a
    /// multi-byte char of the NEW text. Floor them onto the nearest surviving
    /// boundary so later reads (`gv`, `'>`, `g;`, `C-o`) stay addressable —
    /// consumers floor individually, but a bounded mark is worth more than a
    /// clamped read.
    fn sanitize_stored_offsets(&mut self, buf: &dyn VimBuffer) {
        let floor = |off: usize| crate::buffer::floor_to_char_boundary(buf, off);
        self.marks.floor_all(&floor);
        for pos in self.changes.iter_mut() {
            *pos = floor(*pos);
        }
        for pos in self.jumps.iter_mut() {
            *pos = floor(*pos);
        }
        // the live selection survives a host undo (`u` right after `gv:`'s
        // cmdline closes back into visual) — same invariant as the edits
        if let Some(anchor) = self.visual_anchor.as_mut() {
            *anchor = floor(*anchor);
        }
        if let Some((_, a, c)) = self.cmdline_visual.as_mut() {
            *a = floor(*a);
            *c = floor(*c);
        }
    }

    /// Apply a mark-style offset adjustment to everything that stores a raw
    /// byte offset outside the marks map: the changelist, the jumplist, the
    /// C-w/C-u typing anchor and the stashed `gv` cursor end. Both lists hold
    /// plain offsets like the marks do, so they need the same shifting when
    /// the text moves under them (vim adjusts its jumplist and changelist on
    /// every edit; a list that stayed stale made `g;`/`C-o` land at pre-edit
    /// positions).
    ///
    /// `visual_anchor` and `cmdline_visual` are deliberately NOT here: only
    /// [`Self::edit_insert`] shifts them, the delete/replace shapes fold them
    /// through [`Self::refloor_stored_offsets`] instead.
    fn adjust_tracked_offsets(&mut self, adjust: impl Fn(usize) -> usize + Copy) {
        for positions in [&mut self.changes, &mut self.jumps] {
            for pos in positions.iter_mut() {
                *pos = adjust(*pos);
            }
        }
        if let Some(t) = self.insert_typed_start.as_mut() {
            *t = adjust(*t);
        }
        if let Some(v) = self.pending_visual_cursor.as_mut() {
            *v = adjust(*v);
        }
    }

    /// The bookkeeping every real buffer edit claims BEFORE it touches bytes.
    ///
    /// The undo hint is set by the FIRST edit of the group only: vim's `u`
    /// lands where the change began, and Ex range commands run far from the
    /// cursor (`:5d` from line 1 must undo ONTO line 5 — audit D9/oracle Y1).
    /// `recording_mutated` is the "`.` has a real change now" flag —
    /// [`Self::begin_edit`] deliberately leaves it alone so a no-op command
    /// cannot replace `last_change`.
    fn note_edit_start(&mut self, at: usize) {
        self.undo_hint_offset.get_or_insert(at);
        if self.recording_active() {
            self.recording_mutated = true;
        }
    }

    /// All engine buffer mutations go through these three wrappers so marks
    /// (`a-z`, `^ . < >`) and the last-visual span shift with the text. Never
    /// call `ctx.buf.insert_text/delete_range/replace_range` directly.
    pub(crate) fn edit_insert(&mut self, ctx: &mut Ctx, at: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        self.note_edit_start(at);
        self.flush_undo_group(ctx);
        if !ctx.buf.insert_text(at, text) {
            // Safety net for a host that forgot `set_modifiable(false)`: the
            // write primitive refused, so vim's E21 applies and NO stored
            // offset moves (the shift bookkeeping below would strand marks
            // inside text that was never written).
            self.report_readonly(ctx);
            return;
        }
        let len = text.len();
        self.marks.adjust_insert(at, len);
        // the C-w/C-u typing anchor and the stashed `gv` cursor end ride along
        // like every stored offset (the field doc claims the latter; the
        // funnels used to skip it, leaving block/linewise `gv` with a stale
        // cursor end after the op's own edits)
        self.adjust_tracked_offsets(|p| if p > at { p + len } else { p });
        // the two RAW selection fields live outside that set: a host IME insert
        // while a visual selection is live used to strand the anchor
        // mid-character in the inserted text (fuzz round 16 — the delete/replace
        // funnels handle their shapes through refloor_stored_offsets instead)
        if let Some(anchor) = self.visual_anchor.as_mut() {
            if *anchor > at {
                *anchor += len;
            }
        }
        if let Some((_, a, c)) = self.cmdline_visual.as_mut() {
            if *a > at {
                *a += len;
            }
            if *c > at {
                *c += len;
            }
        }
        self.edit_generation += 1;
        // same standing addressability pass as delete/replace: a pre-existing
        // stale offset must not survive any of the three funnels
        self.refloor_stored_offsets(ctx);
    }

    pub(crate) fn edit_delete(&mut self, ctx: &mut Ctx, range: Range<usize>) {
        if range.start >= range.end {
            return;
        }
        self.note_edit_start(range.start);
        // marks swallowed by this deletion are logged for the undo (audit
        // E4 — vim restores a deleted line's marks together with the text),
        // and a stored visual selection that dies WHOLE with its line folds
        // onto the surviving line with its columns kept (audit E5 — vim
        // 9.1: `vly dd gv` re-selects the survivor line's same columns
        // instead of a broken cross-line span)
        let destroyed: Vec<(char, usize)> = self
            .marks
            .items()
            .into_iter()
            .filter(|(name, off)| {
                name.is_ascii_alphabetic() && *off >= range.start && *off < range.end
            })
            .collect();
        self.marks.log_deleted_marks(destroyed);
        let visual_fold = self.marks.last_visual.and_then(|(lo, hi, kind)| {
            // stored offsets may predate a byte-grid change — floor before
            // any line math (fuzz round 8: a mid-char offset panicked
            // offset_to_line)
            let lo = crate::buffer::floor_to_char_boundary(ctx.buf, lo);
            let hi = crate::buffer::floor_to_char_boundary(ctx.buf, hi);
            let line = ctx.buf.offset_to_line(lo);
            let dies_whole = lo >= range.start
                && hi <= range.end
                && hi > lo
                && ctx.buf.line_range(line).end <= range.end;
            dies_whole.then(|| {
                let ls = ctx.buf.line_start(line);
                (lo - ls, hi - ls, kind)
            })
        });
        self.flush_undo_group(ctx);
        if !ctx.buf.delete_range(range.clone()) {
            self.report_readonly(ctx);
            return;
        }
        self.marks.adjust_delete(range.clone());
        if let Some((rel_lo, rel_hi, kind)) = visual_fold {
            let line = ctx
                .buf
                .offset_to_line(crate::buffer::floor_to_char_boundary(
                    ctx.buf,
                    range.start.min(ctx.buf.len()),
                ));
            let ls = ctx.buf.line_start(line);
            let content = ctx.buf.line_end(line) - ls;
            let new_lo = ls + rel_lo.min(content);
            let new_hi = ls + rel_hi.min(content);
            self.marks.last_visual = Some((new_lo.min(new_hi), new_hi.max(new_lo), kind));
        }
        let (start, end) = (range.start, range.end);
        let adjust = |p: usize| {
            if p >= end {
                p - (end - start)
            } else if p > start {
                start
            } else {
                p
            }
        };
        self.adjust_tracked_offsets(adjust);
        self.edit_generation += 1;
        // Relative shifts keep offsets on char boundaries of the OLD text,
        // but two shapes can still leave them unaddressable: a deletion
        // reaching the buffer end shifts offsets past the NEW end, and an
        // equal-length replace redraws the byte grid under inner offsets
        // (`gJ`'s `\n`→space swap strands a mark mid-`中`). Floor+clamp the
        // stored offsets onto the current text — the engine's standing
        // addressability invariant (fuzz-enforced).
        self.refloor_stored_offsets(ctx);
    }

    /// Floor every stored byte offset onto the nearest char boundary of the
    /// CURRENT text (also caps at the buffer end). Used by the edit funnels
    /// after the relative mark adjustment.
    ///
    /// `visual_anchor` / `cmdline_visual` live OUTSIDE the marks map (raw
    /// fields) and so miss the marks' relative shift; they still must obey
    /// the standing addressability invariant — an Ex command run from the
    /// visual `:` prompt (`gv:` then `@:`) rewrites the text while the live
    /// selection survives, and a stale anchor resumed mid-character made
    /// host renders panic (fuzz round 13).
    fn refloor_stored_offsets(&mut self, ctx: &Ctx) {
        let buf: &dyn crate::buffer::VimBuffer = ctx.buf;
        let floor = |p: &mut usize| {
            *p = crate::buffer::floor_to_char_boundary(buf, *p);
        };
        self.marks.for_each_pos(floor);
        for pos in self.changes.iter_mut() {
            floor(pos);
        }
        for pos in self.jumps.iter_mut() {
            floor(pos);
        }
        if let Some(t) = self.insert_typed_start.as_mut() {
            floor(t);
        }
        if let Some(v) = self.pending_visual_cursor.as_mut() {
            floor(v);
        }
        if let Some(anchor) = self.visual_anchor.as_mut() {
            floor(anchor);
        }
        if let Some((_, a, c)) = self.cmdline_visual.as_mut() {
            floor(a);
            floor(c);
        }
    }

    pub(crate) fn edit_replace(&mut self, ctx: &mut Ctx, range: Range<usize>, text: &str) {
        if range.start >= range.end {
            return self.edit_insert(ctx, range.start, text);
        }
        self.note_edit_start(range.start);
        self.flush_undo_group(ctx);
        if !ctx.buf.replace_range(range.clone(), text) {
            self.report_readonly(ctx);
            return;
        }
        let new_len = text.len();
        self.marks.adjust_replace(range.clone(), new_len);
        // same inner-preservation rule as marks: an equal-length replace
        // keeps inner offsets valid (same char positions), a length-changing
        // one collapses them onto the range start
        let delta = new_len as isize - range.len() as isize;
        let preserve_inner = new_len == range.len();
        let (start, end) = (range.start, range.end);
        let adjust = move |p: usize| {
            if p >= end {
                (p as isize + delta).max(0) as usize
            } else if p > start && !preserve_inner {
                start
            } else {
                p
            }
        };
        self.adjust_tracked_offsets(adjust);
        self.edit_generation += 1;
        self.refloor_stored_offsets(ctx);
    }

    // ---- movement ------------------------------------------------------------

    pub(crate) fn apply_motion_result(
        &mut self,
        ctx: &mut Ctx,
        motion: Motion,
        result: crate::motions::MotionResult,
    ) {
        // the goal column must be read BEFORE the cursor lands: once the
        // cursor sits on a wide char that clamped it, the derived column
        // would be the clamped one, not the original (vim's wv_col)
        let preserves_column = matches!(
            motion,
            Motion::Up
                | Motion::Down
                | Motion::ScrollHalfDown
                | Motion::ScrollHalfUp
                | Motion::PageUp
                | Motion::PageDown
        );
        let desired = if preserves_column {
            Some(self.desired_column(ctx.buf))
        } else {
            None
        };

        // vim's `past_line` landing (src/normal.c `nv_right`): in charwise
        // Visual `l`/`<Space>` may park the cursor ON the line-end position,
        // which is what makes the newline part of the selection (`vlx` joins
        // the rows). `clamp_cursor` would flatten that back onto the last
        // character and the break could never be selected, so this single
        // landing bypasses it. Any other offset/motion still clamps.
        let past_line_landing = matches!(
            self.mode,
            Mode::Visual {
                kind: crate::mode::VisualKind::Char
            }
        ) && matches!(motion, Motion::Right)
            && result.offset < ctx.buf.len()
            && ctx.buf.char_at(result.offset) == Some('\n');
        self.cursor.offset = if past_line_landing {
            result.offset
        } else {
            clamp_cursor(ctx.buf, result.offset)
        };
        // `$` parks ON the last char but its GOAL column is the line's
        // exclusive end — a following `j` lands on the next line's LAST
        // char (vim's curswant=MAXCOL; audit C13: `$j` used to land one
        // char short of the end)
        if matches!(motion, Motion::LineEnd) {
            let line = ctx.buf.offset_to_line(self.cursor.offset);

            self.cursor.desired_col = Some(crate::buffer::display_column(
                ctx.buf,
                ctx.buf.line_end(line),
            ));
        }
        // the blockwise `$` state rides on the motion: LineEnd arms it
        // (`$`, `<End>` — vim's curswant=MAXCOL), anything else disarms it
        self.block_dollar = matches!(motion, Motion::LineEnd)
            && matches!(
                self.mode,
                Mode::Visual {
                    kind: crate::mode::VisualKind::Block
                }
            );
        if result.kind == crate::motions::MotionKind::Linewise {
            if preserves_column {
                let desired = desired.unwrap();
                self.cursor.desired_col = Some(desired);
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                self.cursor.offset = crate::buffer::offset_for_display_column_with(
                    ctx.buf,
                    line,
                    desired,
                    self.options.tabstop,
                );
            } else {
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                self.cursor.offset = ctx.buf.first_non_blank(line);
                self.cursor.desired_col = None;
            }
        } else if !preserves_column && !matches!(motion, Motion::LineEnd) {
            // LineEnd KEEPS its exclusive-end goal column (audit C13 — the
            // blanket reset turned a following `j` one char short)
            self.cursor.desired_col = None;
        }
        if matches!(self.mode, Mode::Visual { .. }) {
            self.sync_visual_range(ctx.buf);
        }
        let line = ctx.buf.offset_to_line(self.cursor.offset);
        ctx.host.scroll_to_line(line);
    }

    pub(crate) fn goto_motion(&mut self, ctx: &mut Ctx, motion: Motion, count: usize) -> bool {
        let origin = self.cursor.offset;
        let result = motion.target(self, ctx, count);
        // blockwise visual keeps a VIRTUAL cursor column: `h`/`l` widen the
        // block past short rows (the byte cursor may not move — the ROW is
        // clamped, the COLUMN is not) and `j`/`k` must not shrink the block
        // to a clamped row's width (vim is column-based here — audit G1/G3)
        let in_block = matches!(
            self.mode,
            Mode::Visual {
                kind: crate::mode::VisualKind::Block
            }
        );
        if in_block {
            let ts = self.options.tabstop.max(1);
            let col = self.block_cursor_col.get_or_insert_with(|| {
                crate::buffer::display_column_with(ctx.buf, self.cursor.offset, ts)
            });
            match motion {
                // `l`/`h` land on the NEXT/PREV character, so the block edge
                // follows that character's DISPLAY column, not a flat +1 cell
                // — a wide (CJK) char spans 2 cells and a tab up to 'tabstop'
                // (9.1 oracles: `<C-v>jlx` on 中文字 deletes BOTH 中文, and
                // `<C-v>jl` on "\tabc" covers the tab + 'a'). When the byte
                // cursor cannot move (line end/start) the column still shifts
                // by one VIRTUAL cell so the block can extend past a short row.
                Motion::Right | Motion::Left => {
                    if result.moved {
                        *col = crate::buffer::display_column_with(ctx.buf, result.offset, ts);
                    } else if motion == Motion::Right {
                        *col = col.saturating_add(count.max(1));
                    } else {
                        *col = col.saturating_sub(count.max(1));
                    }
                }
                _ => {}
            }
        }
        if !result.moved {
            return false;
        }
        if in_block {
            match motion {
                Motion::LineEnd => {}
                // j/k leave the curswant alone (audit C2 — a short row
                // squeezes only THAT row's view of the rectangle; the block
                // width comes back when the cursor leaves the row). The
                // per-row clamp lives in span_from_visual_block.
                Motion::Up | Motion::Down => {}
                // any other motion re-anchors at where it landed
                Motion::Right | Motion::Left => {}
                other => {
                    let ts = self.options.tabstop.max(1);
                    *self.block_cursor_col.get_or_insert_with(|| {
                        crate::buffer::display_column_with(ctx.buf, self.cursor.offset, ts)
                    }) = crate::buffer::display_column_with(
                        ctx.buf,
                        clamp_cursor(ctx.buf, result.offset),
                        ts,
                    );
                    let _ = other;
                }
            }
        }
        self.apply_motion_result(ctx, motion, result);
        if motion.is_jump() {
            self.record_jump(origin, self.cursor.offset);
        }
        true
    }

    /// Append a jump (origin -> dest) to the jumplist, discarding any
    /// forward entries (like stepping back then jumping anew in a browser).
    /// Also re-points the jump-context mark (`''`/`` `` ``) at the origin,
    /// like vim.
    pub(crate) fn record_jump(&mut self, origin: usize, dest: usize) {
        self.marks.last_jump = Some(origin);
        if self.jump_pos + 1 < self.jumps.len() {
            self.jumps.truncate(self.jump_pos + 1);
        }
        if self.jumps.back() != Some(&origin) {
            self.jumps.push_back(origin);
        }
        if self.jumps.back() != Some(&dest) {
            self.jumps.push_back(dest);
        }
        while self.jumps.len() > LIST_LIMIT {
            self.jumps.pop_front();
        }
        self.jump_pos = self.jumps.len() - 1;
    }

    // ---- insert sessions -------------------------------------------------------

    pub(crate) fn begin_insert(&mut self, kind: InsertKind) {
        // HOW the session was opened. An `A` (and the append-family entry
        // points) types at the LINE END "after the last character", a column
        // past it that the byte model carries as the `\n` itself. In vim the
        // line's own text still lies BEFORE that insertion point, so a first
        // `<C-u>`/`<C-w>` with nothing typed clears the line TEXT and keeps
        // the line; only a SECOND one joins upward. Every other entry point
        // (`i` at column 0, a cursor parked on a character) joins at once.
        self.insert_at_line_end_past_text =
            matches!(kind, InsertKind::Append | InsertKind::AppendLineEnd);
        // A new session for `".` accumulates from empty text (audit D1)
        self.insert_session_text.clear();
        // `.` must not replay `gi`'s positioning jump (audit D10 — vim's dot
        // replay replays only the insert ACTION itself, landing at the CURRENT
        // cursor): swap the [g, i] just recorded on the dot-replay tail for
        // [i], so the replay means "enter insert at the current cursor".
        // Macro capture stays untouched — inside a macro `gi` is the keystroke
        // itself, and `@` replay must run the jump as-is.
        if kind == InsertKind::LastInsertExit {
            let n = self.recording.len();
            let is_key = |s: Option<&RecordedStep>, c: char| matches!(s, Some(RecordedStep::Key(k)) if *k == Key::char(c));
            if n >= 2
                && is_key(self.recording.get(n - 2), 'g')
                && is_key(self.recording.get(n - 1), 'i')
            {
                self.recording.pop();
                self.recording.pop();
                self.recording.push(RecordedStep::Key(Key::char('i')));
            }
        }
        // Reuse an open undo group when one exists: the change family (c/s/S/C)
        // deletes the span through a group that is already open, and the
        // deletion + subsequent typing must undo as ONE step. Without this the
        // host would snapshot between deletion and typing, so the first `u`
        // only undid the typing and a second one was needed for the deletion.
        self.open_undo_group();
        self.insert_session = Some(InsertSession);
        // a NEW session supersedes any count-repeat left over from a previous
        // one (`3o` still open when a visual-block `I`/`A`/`c` starts): the
        // stale repeat fired inside the block session's exit_insert, inserting
        // its copies AFTER the replica row offsets were recorded and desyncing
        // the block replication into mid-character inserts (fuzz round 13).
        // execute_command re-arms the repeat AFTER start_insert returns, so a
        // plain `3i` keeps its count.
        self.insert_repeat = None;
        self.insert_did_ai = false;
        // a fresh session owns a fresh typing anchor (see the field doc):
        // C-w/C-u floor at the first typed byte of THIS session's line
        self.insert_typed_start = None;
        self.mode = if kind == InsertKind::Replace {
            Mode::Replace
        } else {
            Mode::Insert
        };
        self.cursor.desired_col = None;
    }

    /// Count-repeat insert on session exit: `3ifoo<Esc>` typed "foo" once,
    /// this appends two more copies. Only plain type-then-escape sessions
    /// replicate: the cursor must still sit exactly at `anchor +
    /// expanded.len()` — any arrow move / backspace / external edit drifts
    /// it off and skips replication. Linewise (`3ofoo<Esc>`) copies get
    /// their own lines below, each with the opened line's indent.
    ///
    /// An EMPTY linewise session still replicates: vim 9.1 opens [count]
    /// lines for `3o<Esc>` (probe round 16: `2o<Esc>` → two empty lines).
    /// The copies are PLAIN empty lines — the opened line's autoindent is
    /// dropped, matching how vim strips a whitespace-only autoindented line
    /// at Esc (see `insert_did_ai`). Charwise kinds (`3i`/`3A`/`3R`) with
    /// nothing typed repeat nothing.
    /// The cursor-anchored LINEWISE span `[count]` lines tall — the shared
    /// shape of the doubling path (`3dd`), `S`, `Y` and the `guu`-family:
    /// from the cursor line through the (count-1)-th line below, clamped at
    /// the buffer end.
    fn linewise_span_at_cursor(&self, ctx: &Ctx, count: usize) -> ops::OpSpan {
        let line = ctx.buf.offset_to_line(self.cursor.offset);
        let last = (line + count - 1).min(ctx.buf.last_line());
        ops::OpSpan {
            start: ctx.buf.line_start(line),
            end: ctx.buf.line_range(last).end,
            linewise: true,
        }
    }

    /// Indent strokes (`<C-t>`) land in the buffer too: the count-repeat's
    /// cursor invariant must count them (audit D10).
    pub(crate) fn count_insert_indent(&mut self, indent: &str) {
        if let Some(rep) = &mut self.insert_repeat {
            rep.expanded.push_str(indent);
            rep.indent_strokes += 1;
            rep.indent_unit = indent.to_owned();
        }
    }

    /// One backspace inside a COUNT-INSERT session (`3ifo<BS>`): the repeat
    /// text loses its last char, so the exit invariant re-tightens and the
    /// copies replay the NET text — vim's BS never cancels a count repeat
    /// (oracle rg6; audit D12). Arrow keys keep canceling it by breaking the
    /// cursor invariant.
    pub(crate) fn count_insert_backspace(&mut self) {
        if let Some(rep) = &mut self.insert_repeat {
            rep.text.pop();
            rep.expanded.pop();
        }
    }

    fn replicate_count_insert(&mut self, ctx: &mut Ctx) {
        let Some(rep) = self.insert_repeat.take() else {
            return;
        };
        // a block session never carries a count-repeat (mutually exclusive by
        // construction); if one is still armed here the two replication passes
        // would fight over the same exit — bail instead
        if self.block_insert.is_some() {
            return;
        }
        // the cursor must sit exactly at the end of what the session wrote —
        // any arrow move / backspace / external edit drifts it off and skips
        // replication (the same no-move guarantee as before, now measured in
        // EXPANDED bytes so autoindent sessions don't false-bail)
        if self.cursor.offset != rep.anchor + rep.expanded.len() {
            return;
        }
        let copies = rep.count - 1;
        if rep.text.is_empty() {
            if !rep.linewise {
                return;
            }
            // vim probe R1/R7: empty `o` copies carry NO indent — the
            // ai-indent of an untouched line never survives Esc
            let extra = "\n".repeat(crate::ops::clamped_repeat_count(1, copies));
            let at = ctx.buf.line_end(ctx.buf.offset_to_line(self.cursor.offset));
            self.edit_insert(ctx, at, &extra);
            self.cursor.offset = at + extra.len();
            self.cursor.desired_col = None;
            return;
        }
        // Replace sessions OVERWRITE on repeat instead of inserting: each
        // copy consumes as many characters as the typed text has (9.1:
        // `3Rab<Esc>` on "abcdefghij" → "abababghij"). Still in Replace mode
        // here — exit_insert flips to Normal after this runs. A session that
        // typed a newline keeps the repeat off: the overwrite span and the
        // seam line model both assume single-line typing (arrows/BS bail via
        // the end-of-text invariant above; Enter does not).
        if self.mode == Mode::Replace {
            if rep.text.contains('\n') {
                return;
            }
            // clamp FIRST: the overwrite span and the replacement text must
            // walk off the same copy count, or a clamped repeat makes the
            // span swallow more than the text replaces (both legs used to
            // disagree — unreachable without an >8MB session, but the two
            // legs sharing one number is the only safe shape)
            let copies = crate::ops::clamped_repeat_count(rep.expanded.len(), copies);
            let line_end = ctx.buf.line_end(ctx.buf.offset_to_line(self.cursor.offset));
            let chars_per_copy = rep.text.chars().count();
            let mut end = self.cursor.offset;
            for _ in 0..copies * chars_per_copy {
                match ctx.buf.next_char_offset(end) {
                    Some(next) if next <= line_end => end = next,
                    _ => break,
                }
            }
            let extra = rep.expanded.repeat(copies);
            self.edit_replace(ctx, self.cursor.offset..end, &extra);
            self.cursor.offset += extra.len();
            self.cursor.desired_col = None;
            return;
        }
        if rep.linewise {
            if rep.text.contains('\n') {
                return;
            }
            let line = ctx.buf.offset_to_line(self.cursor.offset);
            let ls = ctx.buf.line_start(line);
            let indent_str = ctx.buf.slice(ls..ls + ctx.buf.line_indent(line).0);
            let at = ctx.buf.line_end(line);
            // one unit per copy; the repeat count is byte-capped like the
            // paste path (`clamped_repeat_count`) — `99999999o` + typed text
            // must not turn a small session into a multi-gigabyte insert
            let unit = format!("\n{indent_str}{}", rep.text);
            let copies = crate::ops::clamped_repeat_count(unit.len(), copies);
            let extra = unit.repeat(copies);
            let extra_len = extra.len();
            self.edit_insert(ctx, at, &extra);
            self.cursor.offset = at + extra_len;
        } else if rep.indent_strokes > 0 && !rep.text.is_empty() {
            // audit D10 (`3i<C-t>x`): each replayed round re-runs ONE
            // indent stroke at the line start and the typed text at the
            // (advancing) typing point — "\t\t\txxxab" for three rounds
            let line = ctx.buf.offset_to_line(self.cursor.offset);
            let mut cursor = self.cursor.offset;
            for _ in 0..copies {
                let unit = rep.indent_unit.clone();
                self.edit_insert(ctx, ctx.buf.line_start(line), &unit);
                cursor += unit.len();
                let text = rep.text.clone();
                self.edit_insert(ctx, cursor, &text);
                cursor += text.len();
            }
            self.cursor.offset = cursor;
            self.cursor.desired_col = None;
            return;
        } else {
            // vim repeats what LANDED in the buffer, indent included (9.1
            // probe P24: `3ifoo<CR>bar<Esc>` under ai → three foo/bar pairs).
            // The expanded accumulation IS that text, self-consistent by
            // construction.
            let segment = rep.expanded.clone();
            let copies = crate::ops::clamped_repeat_count(segment.len(), copies);
            let extra = segment.repeat(copies);
            let len = extra.len();
            self.edit_insert(ctx, self.cursor.offset, &extra);
            self.cursor.offset += len;
        }
        self.cursor.desired_col = None;
    }

    /// The Esc/CR side of the `insert_did_ai` contract: delete the leading
    /// whitespace of `line` when it is whitespace-only (an untouched
    /// autoindent — see the field doc). Returns the number of bytes removed
    /// (0 when the line has content or is empty); callers adjust the cursor
    /// when the stripped line sits above it (`exit_insert`) or park at the
    /// line start (`insert_text_at_cursor`'s CR-led split).
    fn strip_ai_line(&mut self, ctx: &mut Ctx, line: usize) -> usize {
        if !self.insert_did_ai || line >= ctx.buf.line_count() {
            return 0;
        }
        let ls = ctx.buf.line_start(line);
        let le = ctx.buf.line_end(line);
        if le > ls && ctx.buf.slice(ls..le).chars().all(char::is_whitespace) {
            self.begin_edit();
            // report the REAL byte count: a read-only host rejects the
            // delete (edit_delete early-outs), and returning the planned
            // count would rewind the cursor over bytes that never left
            let gen = self.edit_generation;
            self.edit_delete(ctx, ls..le);
            if self.edit_generation == gen {
                0
            } else {
                le - ls
            }
        } else {
            0
        }
    }

    pub(crate) fn exit_insert(&mut self, ctx: &mut Ctx) {
        // Esc is an abbreviation terminator: `i foo<Esc>` expands just like
        // `i foo <Esc>` (vim's `i_abbrev` treats it as a non-keyword end).
        if !self.insert_abbrevs.is_empty() {
            let at = self.cursor.offset;
            if self.abbrev_before(ctx.buf, at, "").is_some() {
                self.expand_insert_abbrev(ctx, "");
            }
        }
        // `".` = the text of the most recent insert (audit D1). Empty sessions
        // (`i<Esc>`) are accounted for too: vim 9.1 clears `".` after an empty
        // session, so `<C-a>`/`<C-r>.` no longer paste stale text from earlier
        // sessions (oracle: after `ihi<Esc>i<Esc>`, `string(@.)` = '' — audit D7a)
        let text = std::mem::take(&mut self.insert_session_text);
        let typed_anything = !text.is_empty();
        self.regs().store_last_insert(text);
        // count-repeat insert (`3ifoo<Esc>`): replicate the typed text while
        // the session's undo group is open and BEFORE the exit cursor
        // step-back, so the cursor lands one left of the LAST copy (vim).
        // Runs BEFORE the did_ai strip: the replicate reads the typing
        // line's indent for non-empty copies (`3ofoo<Esc>` → "    foo" per
        // copy, probe R2) and the anchor check needs the cursor unmoved.
        let typing_line = ctx.buf.offset_to_line(self.cursor.offset);
        self.replicate_count_insert(ctx);
        // autoindent strip (probes S1/S3/S6/S8): the TYPING line may differ
        // from the cursor line here (a count-repeat moved the cursor onto
        // the last copy — `3o<Esc>` must strip the opened line too, probe
        // R1), so both get the treatment
        if self.insert_did_ai {
            let cursor_line = ctx.buf.offset_to_line(self.cursor.offset);
            if self.strip_ai_line(ctx, cursor_line) > 0 {
                self.cursor.offset = ctx.buf.line_start(cursor_line);
            }
            if typing_line != cursor_line {
                let removed = self.strip_ai_line(ctx, typing_line);
                if typing_line < cursor_line {
                    self.cursor.offset = self.cursor.offset.saturating_sub(removed);
                }
            }
            self.cursor.desired_col = None;
        }
        // back one char unless at the line start (Replace mode too: vim
        // leaves the cursor on the last replaced character). The step-back
        // is GRAPHEME-aware: prev_char_offset would park the cursor on a
        // trailing combining mark / VS16 / ZWJ-joined member, where the next
        // `x` splits the cluster (deleting only the mark).
        let insert_exit = self.cursor.offset;
        let line_start = ctx
            .buf
            .line_start(ctx.buf.offset_to_line(self.cursor.offset));
        if self.cursor.offset > line_start {
            if let Some(prev) = crate::buffer::prev_grapheme_offset(ctx.buf, self.cursor.offset) {
                let candidate = prev.max(line_start);
                // never park ON the line terminator: a host whose line model
                // collapses the buffer's trailing newline reports the
                // post-`o` cursor (at the phantom line's start == buffer end)
                // as "past line N" — the step-back then landed on that
                // line's `\n`, where the next `x` joined the lines
                // (fuzz round 25: `ddo<Esc>` on "ab\n\u{0301}")
                if ctx.buf.char_at(candidate) != Some('\n') {
                    self.cursor.offset = candidate;
                }
            }
        }
        // `^`/gi stop AFTER the last inserted char, not on it (audit E9 —
        // vim 9.1: `l` + "XY" + Esc leaves `'^` at col 4 = past the Y; the
        // engine parked ON the Y, so `gi` re-typed one char early)
        self.marks.last_insert_exit = Some(insert_exit);
        self.marks.set('^', insert_exit);
        // `'[`/`']` change marks for the session (audit5 C-7/C-16/C-17 —
        // ins_esc's b_op_start/b_op_end accounting; i/a/o/O/R and the
        // c-family share this exit): '[ = first inserted char, '] = one
        // past the last. Empty sessions leave the pair untouched, like vim.
        if typed_anything {
            if let Some(start) = self.insert_typed_start {
                self.marks.set('[', start);
                self.marks.set(']', insert_exit);
            }
        }
        // visual-block I/A/c: replicate the typed text onto the other rows
        // while the session's undo group is still open (one `u` restores
        // all). Rows BELOW the typing row shift by that row's exact byte
        // delta (see `BlockInsert::typing_line_len`); rows above don't move.
        if let Some(block) = self.block_insert.take() {
            // The replica model's own premise: the typing row grew by EXACTLY
            // `block.text.len()` bytes (the same delta the row offsets below
            // are shifted by). A session that navigated (<Left>+BS, <C-w>)
            // edited the row in ways `block.text` didn't track — delta and
            // text disagree — and replicating it gave the OTHER rows text the
            // typing row no longer corresponds to. On divergence keep the
            // typing row's edits and skip replication.
            let cur_len =
                ctx.buf.line_end(block.typing_line) - ctx.buf.line_start(block.typing_line);
            // signed on purpose: a session that NET-DELETED (arrows + BS)
            // would wrap a usize subtraction into a huge positive "delta";
            // the mismatch check must see it as negative
            let delta = cur_len as isize - block.typing_line_len as isize;
            // {count}I/{count}A repeat the typed text per row (audit C6)
            let repeat = block.repeat.max(1);

            let pure_typing = delta >= 0 && delta as usize == block.text.len();

            if !block.text.is_empty() && pure_typing {
                // extend the typing row FIRST (the cursor sits at its typed
                // end) — the rows below shift by the EXTENDED delta
                let mut delta = delta;
                if repeat > 1 {
                    // the same allocation ceiling as every other repeat path
                    // (registers::clamped_repeat): `99999999Ixy` on two rows
                    // must not grow the buffer by hundreds of megabytes —
                    // `take_total_count()` lets a count of up to 10^9 through
                    let extra = crate::registers::clamped_repeat(&block.text, repeat - 1);
                    self.edit_insert(ctx, self.cursor.offset, &extra);
                    self.cursor.offset += extra.len();
                    delta += extra.len() as isize;
                    self.republish_search(ctx);
                }
                let shift = delta;
                let mut rows: Vec<usize> = block
                    .rows
                    .into_iter()
                    .map(|(adjusted, line)| {
                        if line > block.typing_line {
                            (adjusted as isize + shift).max(0) as usize
                        } else {
                            adjusted
                        }
                    })
                    .collect();
                rows.sort_unstable_by(|a, b| b.cmp(a)); // bottom-up inserts
                for offset in rows {
                    // the delta model assumes ONLY typing happened on the
                    // session's typing row; any other length change above a
                    // row (a stale count-repeat, a host-side rewrite) leaves
                    // the shifted offset unaligned — floor it so a replica
                    // lands at worst one char off, never mid-character (the
                    // buffer insert itself would panic the host)
                    let offset = crate::buffer::floor_to_char_boundary(ctx.buf, offset);
                    let replica = if repeat > 1 {
                        // same ceiling as the typing-row extension above
                        std::borrow::Cow::Owned(crate::registers::clamped_repeat(
                            &block.text,
                            repeat,
                        ))
                    } else {
                        std::borrow::Cow::Borrowed(block.text.as_str())
                    };
                    self.edit_insert(ctx, offset, &replica);
                    // a row ABOVE the cursor shifts everything below it, the
                    // cursor's byte offset included: edit_insert adjusts
                    // marks/jumplist but the cursor is caller-managed, and a
                    // stale offset points `text.len()` bytes early — mid-
                    // character on multi-byte text (fuzz-caught)
                    if offset < self.cursor.offset {
                        self.cursor.offset += replica.len();
                    }
                }
                // vim parks the exit cursor on the block's FIRST row (op_insert
                // sets `w_cursor.lnum = oap->start.lnum`). The COLUMN differs
                // by command: `I`/`A` sit ON the block's left edge
                // (`w_cursor.col = oap->start.col`), `c`/`C` on the LAST typed
                // char of that row (`op_change` keeps the insert cursor and
                // only `check_cursor()`s). `first_line <= typing_line` always,
                // so `first_line_edge` never shifts. The old formula used the
                // first REPLICA row + text end — a row low for `c` (typing row
                // == first row) and past the appended text for `A` (audit D11
                // `.`-redo row offset was a symptom of the row, not the col).
                if block.park_on_edge {
                    self.cursor.offset =
                        crate::buffer::clamp_cursor(ctx.buf, block.first_line_edge);
                } else {
                    let at = crate::buffer::floor_to_char_boundary(
                        ctx.buf,
                        block.first_line_edge + block.text.len(),
                    );
                    let line_start = ctx.buf.line_start(ctx.buf.offset_to_line(at));
                    self.cursor.offset = crate::buffer::prev_grapheme_offset(ctx.buf, at)
                        .unwrap_or(at)
                        .max(line_start);
                }
            }
        }
        self.commit_change_record();
        // a plain insert session never ran a command `bump`: its first typed
        // position is the changelist entry (vim probe: `i`-typing at col 2
        // then `g;` lands on that exact offset). The position was taken at
        // the session's FIRST typed char and is NOT adjusted by the edit
        // funnels — a mid-session line join (BS at line start, <C-w>) shifts
        // the text under it, so floor it onto the CURRENT text (fuzz round
        // 9: a stale entry landed mid-multibyte-char and `:marks`'s `.` line
        // panicked in the host's offset_to_line)
        if let Some(pos) = self.insert_change_pos.take() {
            let pos = crate::buffer::floor_to_char_boundary(ctx.buf, pos);
            self.record_change_position(pos);
        }
        self.insert_session = None;
        self.insert_did_ai = false;
        self.insert_typed_start = None;
        // the live `'<`/`'>` range is dead once insert mode ends: a session
        // entered from visual (`viwc`, block `I`) leaves offsets pointing at
        // pre-edit bytes, and `parse_range` must fall back to the `'<`/`'>`
        // marks instead of preferring the stale live range
        self.marks.active_visual = None;
        // gv after a visual change: vim re-selects the PRE-EDIT selection
        // bounds (9.1 probe: `viwcX<Esc>gv` spans the original byte range,
        // block `I` the original block) — write the stash here, after the
        // session's edits, exactly as vim's marks survive them. The raw
        // pre-edit offsets must still be floored onto the post-edit text:
        // the session may have changed byte lengths mid-range (insert-BS
        // line joins, <C-w>...), and stored offsets stay addressable — the
        // engine's standing invariant (fuzz-enforced), same tradeoff as
        // `sanitize_stored_offsets` after a host undo.
        self.write_pending_visual_marks(ctx);
        self.republish_search(ctx);
        self.end_edit(ctx);
        self.mode = Mode::Normal;
        self.insert_register_pending = false;
        self.insert_register_literal = None;
        ctx.host.changed();
    }

    /// Insert `text` at the cursor (the IME path, and internal insert helpers).
    ///
    /// Only meaningful in insert/replace mode. Newlines get autoindent.
    pub fn insert_text_at_cursor(&mut self, ctx: &mut Ctx, text: &str) {
        if !matches!(self.mode, Mode::Insert | Mode::Replace) || text.is_empty() {
            return;
        }
        // `:iabbrev`: a typed non-keyword char closes the word before it, so
        // the abbreviation (if any) expands first and the rest of `text`
        // continues normally.
        if !self.insert_abbrevs.is_empty() {
            if let Some((lead, rest)) = self.split_abbrev_trigger(ctx.buf, text) {
                self.expand_insert_abbrev(ctx, &lead);
                if !rest.is_empty() {
                    self.insert_text_at_cursor(ctx, &rest);
                }
                return;
            }
        }
        // `".` accumulation: the text actually inserted in the session, settled by exit_insert (audit D1)
        self.insert_session_text.push_str(text);
        // a newline inside a block session splits the typing row the same way
        // a locked vertical move would (replica offsets assume one line per
        // row) — reject like the <CR> lock
        if text.contains('\n') && self.in_block_insert() {
            self.note_bell(ctx);
            return;
        }
        // the replica text follows what ACTUALLY landed in the buffer
        // (rejected text must not reach the replication on exit)
        if let Some(block) = &mut self.block_insert {
            block.text.push_str(text);
        }
        // autoindent lifecycle (see insert_did_ai): a `<CR>`-led split on an
        // untouched whitespace-only line strips that line's indent first —
        // vim probe S3: `o<CR><Esc>` leaves BOTH lines empty, because the CR
        // removes the stale autoindent of the line being split. Then the
        // flag transitions: text ending on `\n` re-arms it for the new line
        // (with autoindent on), any typed non-newline char disarms it
        // (probe S4: `ofoo<BS><BS><BS><Esc>` KEEPS the indent).
        if text.starts_with('\n') && self.insert_did_ai {
            let line = ctx.buf.offset_to_line(self.cursor.offset);
            if self.strip_ai_line(ctx, line) > 0 {
                self.cursor.offset = ctx.buf.line_start(line);
            }
        }
        self.insert_did_ai = self.options.autoindent && text.ends_with('\n');
        self.begin_edit();
        let line_start = ctx
            .buf
            .line_start(ctx.buf.offset_to_line(self.cursor.offset));
        let indent_chars = ctx
            .buf
            .slice(line_start..line_start + self.current_line_indent(ctx));
        let at = self.cursor.offset;
        if self.insert_change_pos.is_none() {
            self.insert_change_pos = Some(at);
        }
        let expanded = if self.options.autoindent && !indent_chars.is_empty() {
            text.replace('\n', &format!("\n{indent_chars}"))
        } else {
            text.to_owned()
        };
        if let Some(rep) = &mut self.insert_repeat {
            rep.text.push_str(text);
            // the buffer grows by the EXPANDED text (autoindent included) —
            // the exit invariant must count THESE bytes
            rep.expanded.push_str(&expanded);
        }
        if self.mode == Mode::Replace {
            // overwrite up to the text length, then insert the remainder.
            // Each overwritten char is stashed WITH ITS OFFSET so Backspace
            // can match the position (see the field doc); chars appended
            // past the line end record `None` at their new offsets —
            // backspacing over them plain-deletes. Offsets are recorded in
            // POST-EDIT coordinates (where the typed char lands), not where
            // the original sat: a wide original (`中` under `a`) shifts the
            // text, and pre-edit coordinates made the BS match fail —
            // `R中a<BS>` used to restore nothing (round 30 probe).
            //
            // A typed `<CR>` is NOT an overwrite: vim's Replace-mode CR only
            // splits the line, consuming nothing (`R<CR>` on "abc" keeps the
            // "a" — 9.1 probe). The overwrite loop stops at the first `\n`
            // (and at the line end); everything from there on is a pure
            // insert recorded as `None` entries, so backspacing over the
            // break joins the lines back instead of "restoring" a eaten char.
            let mut end = at;
            let line_end = ctx.buf.line_end(ctx.buf.offset_to_line(at));
            let mut typed_prefix = 0usize;
            let mut overwritten = 0usize;
            for c in expanded.chars() {
                if c == '\n' {
                    break;
                }
                match ctx.buf.next_char_offset(end) {
                    Some(next) if next <= line_end => {
                        self.replace_overwritten
                            .push((at + typed_prefix, ctx.buf.char_at(end)));
                        typed_prefix += c.len_utf8();
                        end = next;
                        overwritten += 1;
                    }
                    _ => break,
                }
            }
            // appended chars land from the post-edit end of the overwritten
            // run onward, one per char of the appended tail of `expanded`
            // (the `\n` + autoindent suffix included)
            let tail_bytes_start = expanded
                .char_indices()
                .nth(overwritten)
                .map(|(i, _)| i)
                .unwrap_or(expanded.len());
            let mut pos = at + typed_prefix;
            for c in expanded[tail_bytes_start..].chars() {
                self.replace_overwritten.push((pos, None));
                pos += c.len_utf8();
            }
            self.edit_replace(ctx, at..end.min(line_end.max(at)), &expanded);
        } else {
            self.edit_insert(ctx, at, &expanded);
        }
        self.cursor.offset = at + expanded.len();
        // advance the typing anchor: a newline re-anchors to the NEXT line's
        // typing start (each line owns its C-w/C-u floor); plain text moves
        // it back to the first typed byte on this line
        if expanded.contains('\n') {
            self.insert_typed_start = Some(self.cursor.offset);
        } else if self.insert_typed_start.is_none() {
            self.insert_typed_start = Some(at);
        }
        self.block_note_typed_end(self.cursor.offset);
        self.republish_search(ctx);
        ctx.host.changed();
    }

    /// Whether each edit re-runs the hlsearch scan (default true). Huge-file
    /// hosts set false and call [`VimState::refresh_highlights`] on their own
    /// schedule (debounce/interval), keeping per-keystroke cost O(edit).
    pub fn set_hlsearch_live_update(&mut self, live: bool) {
        self.hlsearch_live_update = live;
    }

    /// Re-run the highlight scan and publish to the host (for hosts that
    /// disabled [`VimState::set_hlsearch_live_update`]).
    pub fn refresh_highlights(&mut self, ctx: &mut Ctx) {
        self.republish_search_inner(ctx);
    }

    /// [`VimState::refresh_highlights`] on the read-only pipeline: re-scans
    /// the CURRENT buffer and republishes, so a host that swaps the text
    /// underneath the engine (pane/window switches in a multi-view layout)
    /// can re-align `hlsearch` without feeding a synthetic key.
    /// No-op without a live search pattern.
    pub fn refresh_highlights_ro(&mut self, ctx: &mut CtxRo) {
        self.with_readonly_ctx(ctx, |vim, inner| {
            vim.republish_search_inner(inner);
        });
    }

    /// While set, `:action <unknown-id>` misses are silently ignored
    /// (host chooses whether the bridge reports; shared rc files contain
    /// mappings aimed at other apps).
    pub fn set_lenient_actions(&mut self, lenient: bool) {
        self.lenient_actions = lenient;
    }

    pub fn lenient_actions(&self) -> bool {
        self.lenient_actions
    }

    /// Apply a parsed user config (`~/.vimcorerc` style): options via the
    /// `:set` machinery, mappings into the per-mode mapping tables.
    pub fn apply_config(&mut self, config: &crate::config::Config) -> crate::config::ConfigStats {
        let mut stats = crate::config::ConfigStats::default();
        for setting in &config.settings {
            let ok = match setting {
                crate::config::Setting::On(name) => self.options.set_boolean(name, true),
                crate::config::Setting::Off(name) => self.options.set_boolean(name, false),
                crate::config::Setting::Toggle(name) => match self.options.bool_option(name) {
                    Some(current) => self.options.set_boolean(name, !current),
                    None => false,
                },
                crate::config::Setting::Value(name, value) => {
                    self.options.set_value(name, value).is_ok()
                }
                crate::config::Setting::Arithmetic { name, op, operand } => self
                    .options
                    .apply_set_operator(name, *op, operand, &format!("{name}{}{operand}", op))
                    .is_ok(),
                crate::config::Setting::Reset(name) => self.options.reset_value(name),
            };
            if ok {
                stats.options += 1;
            } else {
                stats.ignored += 1;
            }
        }
        for mapping in &config.mappings {
            self.keymaps.map(
                mapping.class,
                &mapping.lhs,
                mapping.rhs.clone(),
                mapping.noremap,
            );
            stats.mappings += 1;
        }
        stats.ignored += config.ignored.len();
        stats
    }

    /// Host-side entry for typed/composed text (the IME placement path).
    /// Records the text as ONE Text step for `.`/macro replay — the key
    /// pipeline declines these chars, so recording them as keys too would
    /// double every typed character on replay.
    ///
    /// NOTE: the block-insert replica text is NOT appended here — the text
    /// may still be REJECTED by [`VimState::insert_text_at_cursor`] (a `\n`
    /// mid-block-session), and the replica must only carry text that actually
    /// landed in the buffer. `insert_text_at_cursor` appends on success.
    pub fn record_typed_text(&mut self, text: &str) {
        if text.is_empty() || !self.recording_active() || self.recording_suppressed {
            return;
        }
        if self.insert_session.is_some() {
            match self.recording.last_mut() {
                Some(RecordedStep::Text(existing)) => existing.push_str(text),
                _ => self.recording.push(RecordedStep::Text(text.to_owned())),
            }
            // see `record_key`: text delivered by an executed register is
            // "not typed" and stays out of the macro capture
            if self.reg_executing.is_none() {
                if let Some((_, keys)) = &mut self.macro_capture {
                    keys.push(RecordedStep::Text(text.to_owned()));
                }
            }
        }
    }

    pub(crate) fn current_line_indent(&self, ctx: &Ctx) -> usize {
        let line = ctx.buf.offset_to_line(self.cursor.offset);
        let (indent, _) = ctx.buf.line_indent(line);
        indent
    }

    /// Replace an arbitrary range (IME committed composition text).
    ///
    /// The range is floored to char boundaries first, like
    /// [`VimState::set_cursor_offset`]: a host converting from a UTF-16
    /// text-model coordinate space can hand over a mid-character byte
    /// offset, and the raw buffer write would panic the host from a legal
    /// engine call path (fuzz round 16 injected exactly that).
    pub fn replace_range(&mut self, ctx: &mut Ctx, range: Range<usize>, text: &str) {
        let range = crate::buffer::floor_to_char_boundary(ctx.buf, range.start)
            ..crate::buffer::floor_to_char_boundary(ctx.buf, range.end);
        // Only close the group when this call OPENED it. Mid-insert-session
        // IME commits arrive here with the session's group already open:
        // closing it split the session into one undo unit per composition
        // commit, so `i<Esc>u` after two commits restored only the last one
        // (vim keeps the whole insert session as one undo block).
        let owns_group = self.open_undo.is_none();
        self.begin_edit();
        self.edit_replace(ctx, range.clone(), text);
        // place the cursor at the end of the replacement when it touches it
        if range.contains(&self.cursor.offset) || self.cursor.offset == range.end {
            self.cursor.offset = range.start + text.len();
        } else if self.cursor.offset > range.end {
            // signed delta: a SHRINKING replacement must pull the cursor
            // back — the old saturating_sub turned the negative delta into 0
            // and left the cursor past the new buffer end (fuzz round 16)
            let delta = text.len() as isize - range.len() as isize;
            self.cursor.offset = (self.cursor.offset as isize + delta).max(0) as usize;
        }
        // the cursor is caller-managed through the edit funnels; this is the
        // one host path that rewrites arbitrary ranges, so keep its outcome
        // inside the standing addressability invariant
        self.cursor.offset = crate::buffer::floor_to_char_boundary(ctx.buf, self.cursor.offset);
        // committed text is a real edit: keep the published highlights and
        // the match cache in step with the buffer, like every other path
        self.republish_search(ctx);
        ctx.host.changed();
        // close the group ONLY when this call opened it. Hosts MAY call this
        // outside an insert session (a REPL-style substitution) — there the
        // group must not dangle, or the host's NEXT edit would glue into the
        // same undo step and one `u` would revert two unrelated changes.
        // Inside a session the group stays open for the session's exit.
        if owns_group {
            self.end_edit(ctx);
        }
    }

    /// Park the cursor on `offset` after an edit: clamp it back onto an
    /// addressable position (line end / grapheme start) and drop the sticky
    /// column, which was captured against the PRE-edit text and is meaningless
    /// once bytes were inserted or removed around it.
    ///
    /// Every landing site needs both halves — leaving `desired_col` set makes
    /// the next `j`/`k` jump back to a column that no longer exists on this
    /// line. Callers that clamp by hand (or forget to) diverge only under a
    /// later vertical move, which is why this is one function.
    pub(crate) fn land_cursor(&mut self, buf: &dyn VimBuffer, offset: usize) {
        self.cursor.offset = clamp_cursor(buf, offset);
        self.cursor.desired_col = None;
    }

    /// Host-initiated cursor move (e.g. a mouse click). `offset` may be any
    /// byte position — a host translating a click can easily land inside a
    /// multi-byte char — so it is floored to a char boundary first; handing
    /// a mid-char offset onward would panic in `offset_to_line`.
    ///
    /// IGNORED while a visual-block insert session is open: a click mid-
    /// session would move the typing point to another row, and the replica
    /// offsets assume every keystroke lands on the session's typing row
    /// (vertical moves are locked out for the same reason — fuzz round 8
    /// caught the replication then writing past the buffer end).
    pub fn set_cursor_offset(&mut self, buf: &dyn VimBuffer, offset: usize) {
        if self.in_block_insert() {
            return;
        }
        // a click during an open prompt must not move the buffer cursor:
        // vim ignores it, and the engine's cmdline range defaults read this
        // offset when the command executes
        if matches!(self.mode, Mode::CommandLine { .. }) {
            return;
        }
        let offset = crate::buffer::floor_to_char_boundary(buf, offset);
        let offset = clamp_cursor(buf, offset);
        self.cursor.offset = offset;
        self.cursor.desired_col = None;
        // In visual mode a click moves the CURSOR only: vim's selection
        // follows while the anchor stays put (`:h visual-use`, mouse drag
        // aside — hosts use set_visual_range for that). Overwriting the
        // anchor collapsed the selection to zero width, so a later `d`
        // deleted a single char instead of the dragged-out range.
        if matches!(self.mode, Mode::Visual { .. }) {
            self.sync_visual_range(buf);
        }
    }

    /// Host-initiated visual selection (e.g. a mouse drag). Both ends are
    /// floored to char boundaries, like [`VimState::set_cursor_offset`].
    /// Ignored mid-block-insert-session, same as clicks.
    ///
    /// Also ignored OUTSIDE normal/visual modes entirely: a drag delivered
    /// during an open insert session or prompt used to overwrite
    /// `self.mode` with `Visual` while `insert_session`/the cmdline state
    /// stayed alive — the mode machine then split in two (Esc ran
    /// `exit_visual` but never closed the insert session's undo group).
    /// vim never starts a selection outside normal/visual.
    pub fn set_visual_range(&mut self, buf: &dyn VimBuffer, anchor: usize, cursor: usize) {
        if self.in_block_insert() {
            return;
        }
        if !matches!(self.mode, Mode::Normal | Mode::Visual { .. }) {
            return;
        }
        let anchor = crate::buffer::floor_to_char_boundary(buf, anchor);
        let cursor = crate::buffer::floor_to_char_boundary(buf, cursor);
        self.visual_anchor = Some(clamp_cursor(buf, anchor));
        self.cursor.offset = clamp_cursor(buf, cursor);
        self.block_dollar = false;
        if !matches!(self.mode, Mode::Visual { .. }) {
            self.mode = Mode::Visual {
                kind: VisualKind::Char,
            };
        }
        // a drag IS a selection: `'<`/`'>` must resolve to it, or a visual `:`
        // command either fails with E20 (no selection recorded yet) or, worse,
        // silently acts on the PREVIOUS session's range left in `last_visual`
        // (`:h mouse-visual`; the sibling `set_cursor_offset` publishes the
        // same way)
        self.sync_visual_range(buf);
    }

    // ---- visual helpers ---------------------------------------------------------

    /// Republish the live `'<`/`'>` range from the current anchor + cursor
    /// after the cursor moved (a motion, a click, a search jump).
    ///
    /// The exclusive end is one GRAPHEME past the cursor: `cursor + 1` BYTES
    /// would land inside a multi-byte cursor char (or between a base and its
    /// combining mark) and break the `'<`/`'>` range resolution that visual
    /// `:` and `gv` depend on. No-op without an anchor — the caller has not
    /// selected anything yet.
    pub(crate) fn sync_visual_range(&mut self, buf: &dyn VimBuffer) {
        let Some(anchor) = self.visual_anchor else {
            return;
        };
        let cursor = self.cursor.offset;
        let (lo, hi) = (anchor.min(cursor), anchor.max(cursor));
        let end = crate::buffer::next_grapheme_offset(buf, hi).unwrap_or(hi);
        self.marks.active_visual = Some((lo, end));
    }

    pub(crate) fn enter_visual(&mut self, kind: VisualKind) {
        self.visual_anchor = Some(self.cursor.offset);
        self.mode = Mode::Visual { kind };
        self.marks.active_visual = Some((self.cursor.offset, self.cursor.offset));
        self.block_dollar = false;
        // block mode tracks a VIRTUAL cursor column once it DIVERGES from
        // the real one (`j`/`k` across short rows must not shrink the
        // block, audit G1/G3); None = cursor column, identical to the
        // anchor's at entry
        self.block_cursor_col = None;
        self.block_anchor_vcol = None;
    }

    pub(crate) fn exit_visual(&mut self, ctx: &mut Ctx) {
        // capture the span BEFORE moving the cursor: the cursor lands on the
        // selection start, and re-reading the selection after that collapse
        // forward selections (cursor right of anchor) to a single char,
        // breaking `gv`
        if let Some((lo, hi, kind)) = self.clamped_visual_bounds(ctx.buf) {
            // LINEWISE selections store the raw line span (start ..
            // line_range(end)); the +1 form made `'>` resolve past the
            // selected lines (audit E3b)
            let end = if matches!(kind, crate::mode::VisualKind::Line) {
                let last = ctx.buf.offset_to_line(hi);
                ctx.buf.line_range(last).end
            } else {
                ctx.buf.next_char_offset(hi).unwrap_or(hi)
            };
            self.marks.last_visual = Some((lo, end, kind));
            // remember which end was the live CURSOR — `gv` puts the cursor
            // back there (audit C12; reverse selections used to land on the
            // `>` side)
            self.marks.last_visual_cursor = Some(self.cursor.offset);
        }
        self.visual_anchor = None;
        self.marks.active_visual = None;
        self.mode = Mode::Normal;
        self.block_dollar = false;
        self.block_cursor_col = None;
        self.block_anchor_vcol = None;
        // vim's `end_visual_mode` (src/normal.c) saves the marks FIRST and only
        // then calls `adjust_cursor_eol` (src/ops.c): a cursor left on the
        // line's NUL steps back onto the last character. That order is what
        // makes `vlx`-style selections keep the newline in `gv`/`'<`-`'>` while
        // the Normal-mode cursor sits on a real character (audit3 C11: after
        // `lllvlll<Esc>` on "abcdef" vim reports 1:6, not the 1:7 it showed
        // during the selection). Only the col>0 case moves — column 0 is a
        // legal cursor position (an empty line).
        self.adjust_cursor_off_line_end(ctx.buf);
        self.discard_change_record();
        ctx.host.changed();
    }

    /// vim's `adjust_cursor_eol()`: step the cursor left when it sits on a
    /// line's terminator (its "NUL") rather than on a character, except at
    /// column 0.
    fn adjust_cursor_off_line_end(&mut self, buf: &dyn crate::buffer::VimBuffer) {
        // an offset past the buffer IS the last line's terminator, so the
        // column test must read the line's end, not the raw offset (a Visual
        // `gr` over the whole buffer can park at `len`, and stepping back
        // from there lands ON the `\n` instead of the last grapheme)
        let line = buf.offset_to_line(self.cursor.offset.min(buf.len()));
        if self.cursor.offset <= buf.line_start(line) {
            return;
        }
        let terminator = buf.line_end(line);
        if buf.char_at(self.cursor.offset) == Some('\n') || self.cursor.offset >= terminator {
            self.cursor.offset =
                crate::buffer::prev_grapheme_offset(buf, terminator).unwrap_or(self.cursor.offset);
        }
    }

    /// Restore the cursor to a visual range start (used after visual ops).
    /// Row-wise application of an operator over a visual block. Only
    /// Delete / Yank / Change are supported in v1 (other operators bell).
    /// Store the block rows into the register file (blockwise, rows joined
    /// by `\n` WITHOUT padding — vim's block registers keep the raw row
    /// texts; the width rides in the register type, and the put side pads).
    /// The explicit `register` prefix is honored (`"a` + block delete);
    /// without one the delete targets (numbered ring / `-`) + unnamed
    /// mirror apply. Row texts must be sliced BEFORE any edit.
    fn store_block_rows(
        &mut self,
        ctx: &mut Ctx,
        rows: &[std::ops::Range<usize>],
        register: Option<char>,
    ) {
        let text = rows
            .iter()
            .map(|r| ctx.buf.slice(r.clone()))
            .collect::<Vec<_>>()
            .join("\n");
        // the clipboard mirror rides with the register store: the D/C-end
        // and yank arms each synced inline, but this path (block `d`/`c`)
        // skipped it, so `"+` block deletes never reached the host
        // clipboard (vim's op_delete mirrors every `+`-register write)
        crate::registers::sync_clipboard_host(ctx.host, register, &text);
        self.regs().store_delete(
            register,
            text,
            crate::registers::RegisterKind::Blockwise,
            false,
        );
    }

    fn apply_block_operator(&mut self, ctx: &mut Ctx, op: Operator) {
        if !self.modifiable && op.is_edit() {
            self.report_readonly(ctx);
            self.reset_pending();
            return;
        }
        let Some(block) = ops::span_from_visual_block(self, ctx.buf) else {
            self.note_bell(ctx);
            return;
        };
        // PRE-edit block bounds for `gv` — all ops share one capture (see
        // `pending_visual_marks`); the insert-opening arms (`c`/`I`/`A`)
        // hand the same stash to `exit_insert` later.
        self.pending_visual_marks = Some((
            block.first_start(),
            block.last_end(),
            crate::mode::VisualKind::Block,
        ));
        self.pending_visual_cursor = Some(self.cursor.offset);
        // every block column read below is a VIRTUAL column: a leading TAB
        // covers 'tabstop' cells, so a ts=1 read puts the same digit at a
        // different column on tab-indented rows (9.1 oracle, `<C-v>jlD` on
        // `abcdef`/`\tabcde` at ts=4 deletes from column 2 on both rows)
        let ts = self.options.tabstop.max(1);
        match op {
            // blockwise `D`: from the block's left column to each row's END
            // (`:h v_D` — audit G2; the old miss fell through to the
            // linewise delete and wiped the whole buffer)
            Operator::DeleteToEnd => {
                let rows: Vec<std::ops::Range<usize>> = (block.first_line
                    ..=block.first_line + block.rows.len() - 1)
                    .map(|line| {
                        let from = crate::buffer::offset_for_display_column_with(
                            ctx.buf,
                            line,
                            block.col_lo,
                            ts,
                        );
                        from..ctx.buf.line_end(line)
                    })
                    .collect();
                let text = rows
                    .iter()
                    .map(|r| ctx.buf.slice(r.clone()))
                    .collect::<Vec<_>>()
                    .join("\n");
                crate::registers::sync_clipboard_host(ctx.host, self.register, &text);
                self.regs().store_delete(
                    self.register,
                    text,
                    crate::registers::RegisterKind::Blockwise,
                    false,
                );
                self.begin_edit();
                let adjusted = self.delete_block_rows(ctx, &rows);
                self.end_edit(ctx);
                self.bump(ctx);
                self.reset_pending();
                self.land_cursor(ctx.buf, adjusted.first().copied().unwrap_or(0));
                self.finish_visual_op(ctx);
            }
            Operator::Delete => {
                // the deleted block becomes the register content (vim 9.1:
                // `<C-v>jlld` + `p` pastes the block back; `"0` untouched).
                // The engine used to store NOTHING here, so `p` after a
                // block delete pasted stale register content.
                self.store_block_rows(ctx, &block.rows, self.register);
                self.begin_edit();
                let adjusted = self.delete_block_rows(ctx, &block.rows);
                self.end_edit(ctx);
                self.bump(ctx);
                self.reset_pending();
                self.land_cursor(ctx.buf, adjusted.first().copied().unwrap_or(0));
                self.finish_visual_op(ctx);
            }
            Operator::Yank => {
                // rows go into the register VERBATIM (vim 9.1 probe: a
                // block yank over rows "long"/"abc" stores "long\nabc" —
                // the short row is NOT padded; the old code padded to the
                // rectangle width, so `:reg`/`"+` showed trailing spaces
                // vim doesn't have. Put-side padding is where the rectangle
                // comes back — put_blockwise pads the cursor column and
                // `A`/`I` pads are append-side too.)
                let block_text = block
                    .rows
                    .iter()
                    .map(|range| ctx.buf.slice(range.clone()))
                    .collect::<Vec<_>>()
                    .join("\n");
                crate::registers::sync_clipboard_host(ctx.host, self.register, &block_text);
                self.regs().store_yank(
                    self.register,
                    block_text,
                    crate::registers::RegisterKind::Blockwise,
                );
                self.land_cursor(ctx.buf, block.first_start());
                self.finish_visual_op(ctx);
            }
            // block `C`/`S`: change from the block's left column to each
            // row's END, one line per highlighted row surviving (`:h v_b_C`
            // — audit C10; the LinewiseOp spelling merged the rows)
            Operator::BlockChangeToEnd => {
                let ranges: Vec<std::ops::Range<usize>> = (block.first_line
                    ..=block.first_line + block.rows.len() - 1)
                    .map(|line| {
                        let from = crate::buffer::offset_for_display_column_with(
                            ctx.buf,
                            line,
                            block.col_lo,
                            ts,
                        );
                        from..ctx.buf.line_end(line)
                    })
                    .collect();
                let text = ranges
                    .iter()
                    .map(|r| ctx.buf.slice(r.clone()))
                    .collect::<Vec<_>>()
                    .join("\n");
                crate::registers::sync_clipboard_host(ctx.host, self.register, &text);
                self.regs().store_delete(
                    self.register,
                    text,
                    crate::registers::RegisterKind::Blockwise,
                    false,
                );
                self.begin_edit();
                let adjusted = self.delete_block_rows(ctx, &ranges);
                self.bump(ctx);
                self.reset_pending();
                // the cursor parks on the FIRST highlighted row's left edge
                // and the typing happens THERE; rows below shift by their
                // deleted lengths (carried in `adjusted`)
                self.cursor.offset = clamp_cursor(ctx.buf, adjusted[0]);
                let typing_line = ctx.buf.offset_to_line(self.cursor.offset);
                let mut rows: Vec<(usize, usize)> = Vec::new();
                for (i, line) in
                    (block.first_line..=block.first_line + block.rows.len() - 1).enumerate()
                {
                    if line == typing_line {
                        continue;
                    }
                    rows.push((adjusted[i.min(adjusted.len() - 1)], line));
                }
                self.block_insert = Some(BlockInsert {
                    rows,
                    typing_line,
                    typing_line_len: ctx.buf.line_end(typing_line)
                        - ctx.buf.line_start(typing_line),
                    text: String::new(),
                    typed_end: None,
                    repeat: 1,
                    first_line_edge: self.cursor.offset,
                    park_on_edge: false,
                });
                self.begin_insert(InsertKind::Insert);
                // NO end_edit here: the undo group stays open across the
                // typing session, exactly like block `c` below — vim undoes
                // `<C-v>jlCXY<Esc>` with ONE `u` (delete + typed text are a
                // single step; the group closes in `exit_insert`). The old
                // early end_edit split the two into two undo steps.
            }
            Operator::Change => {
                // block `c` stores the deleted block too (vim 9.1 probe:
                // `<C-v>jlc` + `p` after the session pastes the deleted
                // rows — same delete-semantics as the Delete arm)
                self.store_block_rows(ctx, &block.rows, self.register);
                self.begin_edit();
                // block `c` continues into insert: the stash captured at
                // entry rides to `exit_insert` (see `pending_visual_marks`)
                let adjusted = self.delete_block_rows(ctx, &block.rows);
                self.bump(ctx);
                self.reset_pending();
                self.cursor.offset = clamp_cursor(ctx.buf, adjusted[0]);
                let typing_line = ctx.buf.offset_to_line(self.cursor.offset);
                self.block_insert = Some(BlockInsert {
                    rows: adjusted[1..]
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(i, offset)| (offset, block.first_line + 1 + i))
                        .collect(),
                    typing_line,
                    typing_line_len: ctx.buf.line_end(typing_line)
                        - ctx.buf.line_start(typing_line),
                    text: String::new(),
                    typed_end: None,
                    repeat: 1,
                    first_line_edge: self.cursor.offset,
                    park_on_edge: false,
                });
                self.begin_insert(InsertKind::Insert);
                // blockwise `c` needs per-row text replication that a replay of
                // the recorded keys cannot reproduce (the typed text is applied
                // as one inline step) — keep it out of `.`
                self.recording_blocked = true;
            }
            // blockwise case flip: every row's covered span maps per char
            // (vim 9.1: `<C-v>jllU` uppercases the block, cursor parks at the
            // block's start). Bottom-up so earlier rows survive the byte-
            // length changes multi-char case mappings (ß→SS) make below.
            Operator::Lowercase | Operator::Uppercase | Operator::ToggleCase | Operator::Rot13 => {
                let gen = self.edit_generation;
                self.begin_edit();
                for range in block.rows.iter().rev() {
                    if range.is_empty() {
                        continue;
                    }
                    let text = ctx.buf.slice(range.clone());
                    let mapped = crate::ops::case_mapped_text(op, &text);
                    self.edit_replace(ctx, range.clone(), &mapped);
                }
                self.end_edit(ctx);
                self.land_cursor(ctx.buf, block.first_start());
                self.bump_if_edited(ctx, gen);
                self.finish_visual_op(ctx);
            }
            // block `>` indents every highlighted line by one shiftwidth,
            // cursor parked on the first line's start (audit C5 — the
            // fallback bell refused a command vim performs)
            Operator::IndentRight => {
                let gen = self.edit_generation;
                self.begin_edit();
                for line in block.first_line..block.first_line + block.rows.len() {
                    crate::ops::shift_line(self, ctx, line, true);
                }
                self.end_edit(ctx);
                // vim parks the cursor at the first line's column 1 (the
                // indent just moved under it — 9.1 oracle f1)
                self.cursor.offset = ctx.buf.line_start(block.first_line);
                self.cursor.desired_col = None;
                self.bump_if_edited(ctx, gen);
                self.finish_visual_op(ctx);
            }
            // block `<` is vim's own quirk: the text does NOT dedent, but
            // the command still succeeds and parks the cursor on the first
            // line's first non-blank (audit C14 — the engine belled)
            Operator::IndentLeft => {
                self.cursor.offset = ctx.buf.first_non_blank(block.first_line);
                self.cursor.desired_col = None;
                self.finish_visual_op(ctx);
            }
            _ => ctx.host.bell(),
        }
    }

    /// Delete every block row bottom-up; returns each row's insertion
    /// offset ADJUSTED for the deletions below it (valid after all rows
    /// are gone). Empty rows contribute no shift.
    fn delete_block_rows(&mut self, ctx: &mut Ctx, rows: &[std::ops::Range<usize>]) -> Vec<usize> {
        // a row's final offset shifts by the deletions ABOVE it: prefix-sum
        // top-down first, then delete bottom-up (keeps later offsets valid)
        let mut adjusted = vec![0usize; rows.len()];
        let mut shift = 0usize;
        for i in 0..rows.len() {
            adjusted[i] = rows[i].start.saturating_sub(shift);
            if !rows[i].is_empty() {
                shift += rows[i].len();
            }
        }
        for range in rows.iter().rev() {
            if !range.is_empty() {
                self.edit_delete(ctx, range.clone());
            }
        }
        adjusted
    }

    /// Visual-block `I` (insert at the left edge) and `A` (append at the
    /// right edge): typing lands on the cursor row, the rest replicate on
    /// exit. `I` on rows shorter than the block inserts at their line end;
    /// `A` pads short rows with spaces up to the block's right edge first,
    /// exactly like vim (vim 9.1: block cols 3-5, row `ab` → `ab   X`).
    fn begin_block_insert(&mut self, ctx: &mut Ctx, append: bool, repeat: usize) {
        let Some(block) = ops::span_from_visual_block(self, ctx.buf) else {
            self.note_bell(ctx);
            return;
        };
        // pads for short rows under `A`, collected first and applied
        // BOTTOM-UP so the row offsets computed below stay valid. vim pads
        // any row that ends before the APPEND column (col_hi is the EXCLUSIVE
        // end = the append column itself; 9.1 probe: block cols 0-2 on rows
        // "123456"/"12" gives "123 X456"/"12  X" — the short row pads to the
        // append column, not just to col_lo). The old `range.is_empty()`
        // filter left rows ending between col_lo and col_hi unpadded, and
        // `A` appended at the row's own end instead. A `$` block skips the
        // pads: each row appends at its OWN line end (the block has no
        // shared right edge to pad out to).
        let pads: Vec<(usize, usize)> = if append && !block.dollar {
            // pad widths are VIRTUAL columns: a TAB in the row covers
            // 'tabstop' cells, so a ts=1 read padded a tab-indented short row
            // one space too many (9.1 oracle, block `A` at ts=4)
            let ts = self.options.tabstop.max(1);
            block
                .rows
                .iter()
                .enumerate()
                .filter_map(|(i, _)| {
                    let line = block.first_line + i;
                    let width =
                        crate::buffer::display_column_with(ctx.buf, ctx.buf.line_end(line), ts);
                    // `.then` (lazy): the subtraction must not run when the
                    // row is LONGER than the block — `then_some` would
                    // evaluate `col_hi - width` first and overflow
                    (width < block.col_hi).then(|| (line, block.col_hi - width))
                })
                .collect()
        } else {
            Vec::new()
        };
        if !pads.is_empty() {
            self.begin_edit();
            // pads move text after them; the cursor is caller-managed (edit
            // funnels never touch it), so a pad on a row ABOVE the cursor's
            // shifts the cursor's byte offset — without the adjustment it
            // landed mid-character in multi-byte text (fuzz round 13) and
            // the row recomputation below read a bogus cursor line
            let cursor_before = self.cursor.offset;
            let mut cursor_shift = 0usize;
            for (line, pad) in pads.iter().rev() {
                let at = ctx.buf.line_end(*line);
                if at <= cursor_before {
                    cursor_shift += pad;
                }
                self.edit_insert(ctx, at, &" ".repeat(*pad));
            }
            self.cursor.offset += cursor_shift;
            // the pads moved text after the match cache's offsets — every
            // other edit path republishes the hlsearch scan; skipping it
            // here left `last_matches` pointing mid-character until the
            // session exits (fuzz round 11)
            self.republish_search(ctx);
        }
        let cursor_line = ctx.buf.offset_to_line(self.cursor.offset);
        // `$` blocks carry their rows as whole-line content already; the
        // column-model recompute below has no meaningful col_lo/col_hi to
        // offer (col_hi is a placeholder), so the precomputed rows are used
        // verbatim: `I` inserts at each row's line start, `A` appends at
        // each row's own line end — vim's `$`-block `I`/`A` (9.1 probes).
        let ranges: Vec<std::ops::Range<usize>> = if block.dollar {
            block.rows.clone()
        } else {
            // the pads above shifted every row below them: recompute each row's
            // byte range against the CURRENT buffer instead of trusting the
            // pre-pad spans in block.rows
            let last_row_line = block.first_line + block.rows.len() - 1;
            (block.first_line..=last_row_line)
                .map(|line| {
                    ops::block_row_range(
                        ctx.buf,
                        line,
                        block.col_lo,
                        block.col_hi,
                        self.options.tabstop,
                    )
                })
                .collect()
        };
        let mut rows = Vec::new();
        let mut typing_offset = None;
        for (i, range) in ranges.iter().enumerate() {
            let line = block.first_line + i;
            let offset = if append {
                if range.is_empty() {
                    ctx.buf.line_end(line)
                } else {
                    range.end
                }
            } else if range.is_empty() {
                ctx.buf.line_end(line)
            } else {
                range.start
            };
            if line == cursor_line {
                typing_offset = Some(offset);
            } else {
                rows.push((offset, line));
            }
        }
        let Some(typing_offset) = typing_offset else {
            self.note_bell(ctx);
            return;
        };
        // block `I`/`A` continue into insert: stash the block bounds for
        // `gv` (see `pending_visual_marks`) — this entry does not pass
        // through `apply_block_operator`, so it captures its own
        self.pending_visual_marks = Some((
            block.first_start(),
            block.last_end(),
            crate::mode::VisualKind::Block,
        ));
        self.pending_visual_cursor = Some(self.cursor.offset);
        self.cursor.offset = typing_offset;
        self.cursor.desired_col = None;
        self.block_insert = Some(BlockInsert {
            rows,
            typing_line: cursor_line,
            typing_line_len: ctx.buf.line_end(cursor_line) - ctx.buf.line_start(cursor_line),
            text: String::new(),
            typed_end: None,
            repeat,
            // vim `op_insert`: the exit cursor is `oap->start.col` on the
            // block's FIRST row — the block's left edge, NOT the append point
            // (`A`) nor the last typed char.
            first_line_edge: ranges
                .first()
                .map(|r| r.start)
                .unwrap_or_else(|| ctx.buf.line_start(block.first_line)),
            park_on_edge: true,
        });
        self.begin_insert(InsertKind::Insert);
        // Recording retention for visual-block I/A (audit D11): vim's `.`
        // replays the original key sequence [C-v…, I, text, Esc], and the
        // replay path re-runs the whole begin_block_insert → exit_insert
        // replication machinery, so the row pasting regenerates naturally on
        // replay. (Recording for block `c` is still off — see the paragraph
        // above.)
    }

    /// The `(lo, hi, kind)` bounds of the live selection, lo/hi CLAMPED onto
    /// the current text. An operator may have just deleted the selection's
    /// bytes: the raw anchor/cursor then point past the new end (or mid-char),
    /// and storing them un-clamped left `gv`/`'>` reading out-of-bounds
    /// offsets.
    fn clamped_visual_bounds(&self, buf: &dyn VimBuffer) -> Option<(usize, usize, VisualKind)> {
        let (anchor, cursor, kind) = self.visual_selection()?;
        let (lo, hi) = crate::buffer::clamped_pair(buf, anchor, cursor);
        Some((lo, hi, kind))
    }

    pub(crate) fn finish_visual_op(&mut self, ctx: &mut Ctx) {
        // The op's own edit already ran, so the live selection's byte pair
        // is ADJUSTED — and the adjustment has two different vim truths:
        //
        // * char/block selections: the lines survive, and vim's marks keep
        //   their columns (`vlld` on "hello world" leaves '< '> over the
        //   line head; undo restores the text under the same marks). The
        //   byte adjust instead collapses an inner pair onto the deletion
        //   point, which left `gv` zero-width with no way back — so write
        //   the PRE-edit bounds stashed at op entry, floored onto the
        //   post-edit text (`exit_insert` does the same for `c`).
        // * linewise selections: the selected LINES are gone, and vim moves
        //   their marks onto the line that took their place (`Vjd` then
        //   `:'<,'>d` must delete just that surviving line — round 7). The
        //   adjusted pair already encodes that collapse, so it wins.
        if !matches!(
            self.pending_visual_marks,
            Some((_, _, crate::mode::VisualKind::Line))
        ) {
            self.write_pending_visual_marks(ctx);
            self.finish_visual_op_tail(ctx);
            return;
        }
        self.write_adjusted_last_visual(ctx);
        self.finish_visual_op_tail(ctx);
    }

    /// Write the stashed PRE-edit selection bounds ([`Self::pending_visual_marks`])
    /// onto `'<`/`'>` as the change's lasting visual range, consuming the
    /// stash. The raw pre-edit offsets are floored onto the post-edit text
    /// (the op's edits may have shifted byte lengths mid-range) and
    /// normalized to lo..hi. Linewise ops skip this and keep the ADJUSTED
    /// live bounds instead — vim moves their marks onto the surviving line
    /// (see `finish_visual_op`).
    fn write_pending_visual_marks(&mut self, ctx: &Ctx) {
        if let Some((lo, hi, kind)) = self.pending_visual_marks.take() {
            let (lo, hi) = crate::buffer::clamped_pair(ctx.buf, lo, hi);
            self.marks.last_visual = Some((lo, hi, kind));
            // the PRE-EDIT cursor rides the same edit funnels as the span,
            // landing on the post-edit coordinates of the same spot
            let cursor = self
                .pending_visual_cursor
                .take()
                .unwrap_or(self.cursor.offset);
            self.marks.last_visual_cursor =
                Some(crate::buffer::floor_to_char_boundary(ctx.buf, cursor));
        }
    }

    /// The adjusted-bounds write (`finish_visual_op`'s linewise arm and the
    /// no-stash fallback).
    fn write_adjusted_last_visual(&mut self, ctx: &mut Ctx) {
        if let Some((lo, hi, kind)) = self.clamped_visual_bounds(ctx.buf) {
            // linewise: normalize onto the covered lines (audit E3b — the
            // live bounds' cursor byte is mid-line for `Vj`)
            let (lo, end) = if matches!(kind, crate::mode::VisualKind::Line) {
                let first = ctx.buf.offset_to_line(lo);
                let last = ctx.buf.offset_to_line(hi);
                (ctx.buf.line_start(first), ctx.buf.line_range(last).end)
            } else {
                (lo, ctx.buf.next_char_offset(hi).unwrap_or(hi))
            };
            self.marks.last_visual = Some((lo, end, kind));
            self.marks.last_visual_cursor = Some(crate::buffer::floor_to_char_boundary(
                ctx.buf,
                self.cursor.offset,
            ));
        }
    }

    fn finish_visual_op_tail(&mut self, ctx: &mut Ctx) {
        self.visual_anchor = None;
        // the selection is resolved — the live range must go, or `parse_range`
        // keeps preferring it over the just-written `'<`/`'>` marks while the
        // offsets are already stale (pre-edit bytes deleted out from under
        // them, probe: `Vjd` then `:'<,'>d` emptied the whole buffer)
        self.marks.active_visual = None;
        self.block_dollar = false;
        if !matches!(self.mode, Mode::Insert | Mode::Replace) {
            self.mode = Mode::Normal;
        }
        // the visual keys (`v`, the motions, the operator) were recorded by
        // the pipeline; committing them makes visual changes `.`-repeatable —
        // replay re-enters visual mode and rebuilds the selection at the
        // cursor. Committed AFTER the mode drop: `commit_change_record` keeps
        // accumulating while the mode is still Visual.
        self.commit_change_record();
        self.cursor.offset = clamp_cursor(ctx.buf, self.cursor.offset);
        ctx.host.changed();
    }

    /// nv_put_opt's `was_visual` tail for the char/line visual `p`/`P`.
    ///
    /// Two vim truths land here (vim 9.1):
    /// * `do_put` clears `VIsual_active` unconditionally
    ///   (register.c:2332) — the paste ends visual mode. (`P` used to skip
    ///   this and left the engine in a stale selection.)
    /// * `gv` reselects the JUST-PUT text, not the replaced selection:
    ///   nv_put_opt writes `b_visual.vi_start/vi_end = b_op_start/b_op_end`
    ///   (normal.c: "Selecting the just put text seems to be the most
    ///   useful"; oracle `ylvllpgvx` on "abcdef" → `gv x` leaves "def").
    ///
    /// `put_lo`/`put_len` are the paste's own byte span at post-edit
    /// coordinates. Written straight onto `'<`/`'>` (bypassing
    /// [`Self::finish_visual_op`]'s pre-edit/adjusted-bounds writes, which
    /// exist for operators that keep the selection's shape — a put does not).
    fn finish_visual_put(
        &mut self,
        ctx: &mut Ctx,
        kind: VisualKind,
        put_lo: usize,
        put_len: usize,
    ) {
        // linewise: normalize onto whole lines (the `'<`/`'>` convention for
        // line-kind ranges); the paste text already ends in `\n`, so
        // put_lo + put_len is the following line's start
        let lo = if matches!(kind, crate::mode::VisualKind::Line) {
            ctx.buf
                .line_start(ctx.buf.offset_to_line(put_lo.min(ctx.buf.len())))
        } else {
            put_lo
        };
        self.marks.last_visual = Some((lo, put_lo + put_len, kind));
        self.marks.last_visual_cursor = Some(crate::buffer::floor_to_char_boundary(
            ctx.buf,
            self.cursor.offset,
        ));
        self.finish_visual_op_tail(ctx);
    }

    /// Swap the `p`/`P` just recorded for `d`, so `.` replays the DELETE vim
    /// actually ran.
    ///
    /// `nv_put_opt` retypes the command as `cap->cmdchar = 'd'` before its
    /// `nv_operator` call, and vim's redo entry is built from THAT, so
    /// `Vp.` on a cold register removes another line instead of pasting the one
    /// the failed put just stored in `""` (9.1 oracle on `one/two/three`:
    /// `Vp` → `two|three`, `.` → `three`). Only the `.` recording is edited:
    /// a captured macro keeps the keys as typed, because `@a` must run the real
    /// `Vp` (vim stashes the register with `nottyped`, see `record_key`).
    fn record_put_as_delete(&mut self) {
        if !self.recording_active() {
            return;
        }
        let last_is_put = matches!(
            self.recording.last(),
            Some(RecordedStep::Key(key))
                if matches!(key.kind, KeyKind::Char('p' | 'P')) && key.modifiers.is_plain()
        );
        if last_is_put {
            self.recording.pop();
            self.recording.push(RecordedStep::Key(Key::char('d')));
        }
    }

    /// The message half of a failed paste, VISUAL arm (the normal-mode twin is
    /// in [`crate::ops::put_ex`]). Each unresolvable register has its own vim
    /// error — see [`crate::registers::unset_read_message`]; `"=` with no
    /// remembered expression stays silent but still beeps.
    fn report_failed_paste(&mut self, ctx: &mut Ctx, register: char) {
        if let Some(message) = crate::registers::unset_read_message(register) {
            ctx.host.status_message(&message);
        }
        self.fail_replay(ctx);
    }

    /// Visual `p`/`P` whose register turned out to be EMPTY.
    ///
    /// `nv_put_opt` (normal.c) deletes the selection FIRST — `nv_operator` +
    /// `do_pending_operator` under `msg_silent` — and only then calls `do_put`,
    /// which finds nothing to paste. The delete is therefore NOT part of the
    /// failure: `p` records it as an ordinary delete (unnamed + the `"1` ring
    /// get the selection), `P` sends it to the blackhole and touches no
    /// register. This overturns the old "round 4 fix #7" reading that the
    /// selection survives; the 9.1 oracle below re-tests it.
    ///
    /// What vim records for `.` is the DELETE it ran (`cap->cmdchar = 'd'`), so
    /// `Vp.` repeats a plain line delete even when a later yank fills the
    /// register — see [`VimState::record_put_as_delete`].
    ///
    /// `gv` afterwards spans the CURSOR, not the deleted text: `do_put` opens
    /// with `b_op_start = b_op_end = w_cursor` and `nv_put_opt` ends by copying
    /// those into `b_visual`. The char/block pair collapses to one offset; a
    /// LINE selection reselects the line that took the deleted one's place,
    /// exactly like `Vd` (9.1 oracle on `aa\nbb\ncc\ndd\n`: `Vp` leaves
    /// `'<`/`'>` at 1:1..1:3, `vlp` at 1:1..1:1 where `vld` leaves 1:1..1:2).
    ///
    /// Whether Visual MODE survives depends on which door `do_put` left by:
    /// see [`crate::registers::paste_failure_keeps_visual`].
    fn failed_visual_put(
        &mut self,
        ctx: &mut Ctx,
        span: &ops::OpSpan,
        kind: VisualKind,
        register: char,
        keep_registers: bool,
    ) {
        self.record_put_as_delete();
        // the pre-edit stash must not survive: `finish_visual_op` would restore
        // the bounds of the text this delete is about to remove
        self.pending_visual_marks = None;
        self.pending_visual_cursor = None;
        self.take_total_count();
        self.begin_edit();
        if keep_registers {
            // `P`'s arm: nv_put_opt sets `oap->regname = '_'`, so the delete is
            // invisible to every register (9.1 oracle: `VP` on a cold register
            // deletes the line and leaves `""` EMPTY)
            let _ = std::mem::take(&mut self.use_reg_one);
            let saved = self.register;
            self.register = Some(crate::registers::BLACKHOLE);
            ops::delete_span(self, ctx, span, Some(crate::registers::BLACKHOLE));
            self.register = saved;
        } else {
            ops::delete_span(self, ctx, span, None);
        }
        self.end_edit(ctx);
        self.bump(ctx);
        self.report_failed_paste(ctx, register);
        self.visual_put_empty_aftermath(ctx, kind, register);
        self.reset_pending();
    }

    /// The marks/mode bookkeeping of a failed visual put, once the delete has
    /// landed. See [`VimState::failed_visual_put`].
    fn visual_put_empty_aftermath(&mut self, ctx: &mut Ctx, kind: VisualKind, register: char) {
        let at = crate::buffer::floor_to_char_boundary(ctx.buf, self.cursor.offset);
        let (lo, end) = if matches!(kind, VisualKind::Line) {
            // delete_span parked the cursor on the surviving line's first
            // non-blank; vim's line-kind `'<`/`'>` cover the whole line
            let line = ctx.buf.offset_to_line(at);
            (ctx.buf.line_start(line), ctx.buf.line_range(line).end)
        } else {
            (at, at)
        };
        self.marks.last_visual = Some((lo, end, kind));
        self.marks.last_visual_cursor = Some(at);
        if crate::registers::paste_failure_keeps_visual(register) {
            // still in Visual — and the collapsed selection WORKS from here
            // (9.1 oracle: `V"#px` deletes the surviving line, not the original
            // three)
            self.visual_anchor = Some(at);
            self.cursor.offset = at;
            self.cursor.desired_col = None;
            self.sync_visual_range(ctx.buf);
            ctx.host.changed();
            return;
        }
        self.finish_visual_op_tail(ctx);
    }
}

fn op_keys(op: Operator) -> &'static str {
    match op {
        Operator::Delete => "d",
        Operator::DeleteToEnd => "D",
        Operator::Change => "c",
        Operator::Yank => "y",
        Operator::IndentLeft => "<",
        Operator::IndentRight => ">",
        Operator::Lowercase => "gu",
        Operator::Uppercase => "gU",
        Operator::ToggleCase => "g~",
        Operator::Rot13 => "g?",
        Operator::Format => "gq",
        Operator::Filter => "!",
        Operator::Reindent => "=",
        Operator::BlockChangeToEnd => "C",
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ProcessOutcome {
    Consumed,
    Unknown,
    Feed(Vec<Key>),
}

/// What the mapping layer decided for the key at the front of the pending
/// queue (see [`VimState::mapping_step`]).
#[derive(Debug, PartialEq, Eq)]
enum MappingStep {
    /// A mapping matched: the front keys were replaced by its expansion —
    /// run the pipeline again on the expansion.
    Expanded,
    /// The pipeline is finished for this keystroke: either the
    /// builtin-vs-mapping ambiguity resolved to the builtin (which was
    /// executed), or a runaway mapping expansion was aborted.
    Done,
    /// Input may still grow into a mapping (or is declined in insert
    /// mode): keep the queue and wait for more keys.
    Wait,
    /// No mapping applies — pop the front key and run it through the mode
    /// handlers.
    FallThrough,
}

impl VimState {
    // ---- normal mode -----------------------------------------------------

    // normal_key and visual_key share four pipeline stages (char-argument
    // completion, the `"{reg}` prefix, count digits and the final trie walk)
    // but DELIBERATELY differ elsewhere:
    // * Esc sits before the trie walk in visual (it must always abort the
    //   selection) but after it in normal (a partial prefix like `g` must
    //   first get its chance to miss);
    // * a missed multi-key sequence retries without its first key in normal,
    //   while visual just clears (the retry would re-run visual commands);
    // * operator doubling and the gq/gw spelling bookkeeping only exist in
    //   normal mode.

    /// Complete a pending `"{reg}` prefix: the next printable key names the
    /// register for the following command; anything else cancels it with a
    /// bell (vim keeps the pending count, so only the register is dropped).
    fn register_pending_key(&mut self, ctx: &mut Ctx, key: &Key) -> ProcessOutcome {
        self.register_pending = false;
        if let Some(c) = key.printable_char() {
            // `""` is vim's explicit unnamed register and behaves EXACTLY
            // like no prefix — in particular `""dd` still rotates the
            // numbered ring (probe 9.1: dd, ""dd, "1p pastes the SECOND
            // deleted line). Storing Some('"') would route the delete into
            // unnamed only and freeze the ring.
            if c == '"' {
                self.register = None;
            } else if c == crate::registers::EXPRESSION {
                // `"=` opens the expression prompt; the evaluated result
                // becomes the `=` register for the following paste (audit
                // C9 — the old miss had no such register and `p` fell flat)
                self.expr_prompt_insert_origin = false;
                self.register = None;
                self.begin_cmdline('=');
                return ProcessOutcome::Consumed;
            } else {
                self.register = Some(c);
            }
        } else {
            self.register = None;
            self.note_bell(ctx);
        }
        ProcessOutcome::Consumed
    }

    /// Absorb a count digit (`3` → count 3, `30` → count 30). A leading `0`
    /// is not a count — it falls through to the trie as the line-start
    /// motion. Returns `None` when the key is not a count digit. Saturating
    /// arithmetic: `99999999999999999dd` must not panic on usize overflow.
    fn count_digit_key(&mut self, key: &Key) -> Option<ProcessOutcome> {
        if let KeyKind::Char(c) = &key.kind {
            if key.modifiers.is_plain() && c.is_ascii_digit() {
                let d = c.to_digit(10).unwrap() as usize;
                if !(d == 0 && self.count.is_none()) {
                    self.count = Some(self.count.unwrap_or(0).saturating_mul(10).saturating_add(d));
                    return Some(ProcessOutcome::Consumed);
                }
                // 0 falls through to the trie (line-start motion)
            }
        }
        None
    }

    fn normal_key(&mut self, ctx: &mut Ctx, key: Key) -> ProcessOutcome {
        // 0. escape clears pending state FIRST — before the `"{reg}` prefix
        //    or a partial trie walk can swallow it: `3"<Esc>` must cancel
        //    the count (not leave it armed for the next command), and
        //    `g<Esc>` must cancel QUIETLY (routing it through the trie-miss
        //    retry rang the bell; vim cancels silently)
        if key == Key::escape() || key == Key::ctrl_char('[') {
            self.reset_pending();
            self.discard_change_record();
            if !self.search.last_matches.is_empty() {
                crate::search::clear_highlights(self, ctx);
            }
            return ProcessOutcome::Consumed;
        }

        // 1. complete a pending char-argument
        if self.char_arg_cmd.is_some() {
            return self.complete_char_arg(ctx, key);
        }
        if self.register_pending {
            return self.register_pending_key(ctx, &key);
        }

        // 2. operator doubling: dd / yy / >> / guu / g~~ / gqq / gww ...
        // (gq/gw need the remembered spelling: their trigger letters are
        // not derivable from the operator alone)
        if self.op.is_some() && self.cmd_seq.is_empty() {
            let trigger = if self.op == Some(Operator::Format) {
                self.format_trigger
            } else {
                Self::operator_trigger(self.op.unwrap())
            };
            if let (Some(trigger), KeyKind::Char(c), true) =
                (trigger, &key.kind, key.modifiers.is_plain())
            {
                if trigger == *c {
                    let count = self.take_total_count();
                    // `3cc` with the count running past the last line fails
                    // the WHOLE command — vim's op_change refuses to enter
                    // insert on a phantom line (oracle x4: `G3ccX<Esc>` on
                    // "a\nb" leaves both lines; audit5 B-18). dd/yy keep
                    // their silent clamp.
                    if self.op == Some(Operator::Change) {
                        let line = ctx.buf.offset_to_line(self.cursor.offset);
                        if line + count.saturating_sub(1) > ctx.buf.last_line() {
                            self.note_bell(ctx);
                            self.reset_pending();
                            return ProcessOutcome::Consumed;
                        }
                    }
                    let span = self.linewise_span_at_cursor(ctx, count);
                    self.complete_operator_with_span(ctx, span);
                    return ProcessOutcome::Consumed;
                }
            }
        }

        // o_v / o_V (`:h o_v`): after an operator, a plain `v`/`V` forces
        // the next motion charwise-inclusive / linewise (audit5 B-9 — the
        // key used to trie-miss and cancel `dvgo` entirely)
        if self.op.is_some() && self.cmd_seq.is_empty() {
            if key == crate::key::Key::char('v') {
                self.motion_force = Some(crate::motions::MotionKind::Inclusive);
                return ProcessOutcome::Consumed;
            }
            if key == crate::key::Key::char('V') {
                self.motion_force = Some(crate::motions::MotionKind::Linewise);
                return ProcessOutcome::Consumed;
            }
        }

        // 3. a pending trie walk
        if !self.cmd_seq.is_empty() {
            let phase = if self.op.is_some() {
                Phase::Pending
            } else {
                Phase::Normal
            };
            let mut seq = self.cmd_seq.clone();
            seq.push(key.clone());
            match self.tables.trie(phase).get(&seq) {
                keymap::Walk::Hit(kind) => {
                    // remember the gq/gw spelling BEFORE cmd_seq is cleared
                    // (execute_command reads it for the linewise doubling)
                    if *kind == CmdKind::Operator(Operator::Format) {
                        // the spelling letter is the LAST key of [g, q|w]
                        self.format_trigger = match seq.last().map(|k| &k.kind) {
                            Some(KeyKind::Char('w')) => Some('w'),
                            _ => Some('q'),
                        };
                    }
                    self.cmd_seq.clear();
                    return self.execute_command(ctx, *kind);
                }
                keymap::Walk::Pending => {
                    self.cmd_seq = seq;
                    return ProcessOutcome::Consumed;
                }
                keymap::Walk::Miss => {
                    // execute the longest terminal prefix, re-feed the rest
                    if let Some((len, kind)) = self.tables.longest_terminal(phase, &seq) {
                        self.cmd_seq.clear();
                        let rest = seq[len..].to_vec();
                        let outcome = self.execute_command(ctx, kind);
                        if rest.is_empty() {
                            return outcome;
                        }
                        return ProcessOutcome::Feed(rest);
                    }
                    // nothing matched: drop the first key, retry the rest
                    self.cmd_seq.remove(0);
                    let mut rest = self.cmd_seq.clone();
                    self.cmd_seq.clear();
                    rest.push(key);
                    // `gugu` & co. reach this retry (the pending-phase trie
                    // has no operator rows): the re-fed trigger completes
                    // the operator doubling, which must stay quiet — vim
                    // finishes `gugu` without a bell. Any other remainder
                    // still rings (`dgx` = no such motion).
                    if !self.completes_operator_doubling(&rest) {
                        self.note_bell(ctx);
                    }
                    if rest.is_empty() {
                        return ProcessOutcome::Consumed;
                    }
                    return ProcessOutcome::Feed(rest);
                }
            }
        }

        // 4. count digits
        if let Some(outcome) = self.count_digit_key(&key) {
            return outcome;
        }

        // 5. register prefix — NOT under a pending operator: vim rejects
        //    the `"` there (bell, operator cancelled, the following keys
        //    start fresh — `d"aw<Esc>` must NOT delete into register `a`,
        //    audit C6)
        if key.kind == KeyKind::Char('"') && key.modifiers.is_plain() && self.op.is_none() {
            self.register_pending = true;
            return ProcessOutcome::Consumed;
        }

        // 6. search prompts & the Ex command line
        if key.modifiers.is_plain() {
            match &key.kind {
                KeyKind::Char('/') | KeyKind::Char('?') => {
                    // the count rides INTO the prompt (3/foo = 3rd match)
                    // instead of leaking into the next command (vim 9.1).
                    // Under an operator the prompt IS the motion (`d/pat`):
                    // the operator count folds in (`2d/pat` ≡ `d2/pat`, two
                    // matches out) and the arm tells the prompt's execute to
                    // complete the operator over the match span.
                    let backward = matches!(&key.kind, KeyKind::Char('?'));
                    if self.op.is_some() {
                        self.cmdline.search_count = self.take_total_count();
                        self.search_motion = Some(SearchMotion::Operator);
                    } else {
                        self.cmdline.search_count = self.count.take().unwrap_or(0);
                    }
                    self.register = None;
                    self.begin_cmdline(if backward { '?' } else { '/' });
                    return ProcessOutcome::Consumed;
                }
                KeyKind::Char(':') => {
                    // vim consumes a count into the RANGE: `3:` prefields
                    // `.,.+2` (probe: `3:d<CR>` deletes 3 lines); without it
                    // the count leaked and silently scaled the next command
                    let count = self.count.take();
                    self.register = None;
                    self.begin_cmdline(':');
                    if let Some(n) = count {
                        self.cmdline.buffer.push_str(".,.+");
                        self.cmdline.buffer.push_str(&(n - 1).to_string());
                        self.cmdline.cursor = self.cmdline.buffer.len();
                    }
                    return ProcessOutcome::Consumed;
                }
                _ => {}
            }
        }

        // 7. arrow / navigation keys
        if let Some(outcome) = self.navigation_key(ctx, &key) {
            return outcome;
        }

        // 8. the command trie
        let phase = if self.op.is_some() {
            Phase::Pending
        } else {
            Phase::Normal
        };
        let single = [key.clone()];
        match self.tables.trie(phase).get(&single) {
            keymap::Walk::Hit(kind) => self.execute_command(ctx, *kind),
            keymap::Walk::Pending => {
                self.cmd_seq.push(key);
                ProcessOutcome::Consumed
            }
            keymap::Walk::Miss => {
                if key.modifiers.control || key.modifiers.alt {
                    return ProcessOutcome::Unknown;
                }
                self.reset_pending();
                self.note_bell(ctx);
                ProcessOutcome::Consumed
            }
        }
    }

    /// Arrow keys etc. behave like their vim equivalents in normal/visual.
    fn navigation_key(&mut self, ctx: &mut Ctx, key: &Key) -> Option<ProcessOutcome> {
        if !key.modifiers.is_plain() {
            return None;
        }
        let name = match &key.kind {
            KeyKind::Named(name) => name.as_str(),
            _ => return None,
        };
        let motion = match name {
            "left" => Motion::Left,
            "right" => Motion::Right,
            "up" => Motion::Up,
            "down" => Motion::Down,
            "home" => Motion::LineStart,
            "end" => Motion::LineEnd,
            "pageup" => Motion::PageUp,
            "pagedown" => Motion::PageDown,
            // visual <Del> is vim's `d` (delete the whole selection, probe:
            // `viw<Del>` removes the word) — it must fall through to the
            // visual command table's Operator(Delete) row, not delete one
            // char at the cursor while the selection stays alive
            "delete" if matches!(self.mode, Mode::Visual { .. }) => return None,
            // <Del> is `x`: one dispatch (the trie-routed `x` runs the
            // identical delete + commit, so a hand-copy here only risks
            // drifting — this one had already grown its own end_command)
            "delete" => {
                return Some(
                    self.execute_command(ctx, CmdKind::Normal(NormalCmd::DeleteCharForward)),
                )
            }
            _ => return None,
        };
        // a navigation key completes a PENDING OPERATOR like any motion
        // (`d<Down>` = `dj`, vim): route through execute_command so the
        // count merges (2d3<Down>) and the operator pipeline runs whole
        if self.op.is_some() {
            return Some(self.execute_command(ctx, CmdKind::Motion(motion)));
        }
        let count = self.count.take().unwrap_or(1);
        if !self.goto_motion(ctx, motion, count) {
            self.note_bell(ctx);
        }
        // end-of-command bookkeeping, same as execute_command's Motion arm:
        // without the commit, the recorded motion key survives into the NEXT
        // change's `.` record (`<Down>` then `x` then `.` replayed
        // [Down, x] — vim's redo buffer never contains plain motions)
        self.end_command(ctx);
        Some(ProcessOutcome::Consumed)
    }

    // ---- visual mode ---------------------------------------------------------

    fn visual_key(&mut self, ctx: &mut Ctx, key: Key) -> ProcessOutcome {
        // Esc aborts the selection unconditionally — BEFORE the `"{reg}`
        // prefix or a partial trie walk can swallow it (`3"<Esc>` must
        // cancel count+register AND the selection; with register_pending
        // checked first the Esc was eaten as a register name, the count
        // survived and silently scaled the NEXT command — vim cancels all).
        // <C-c> is vim's cancel synonym.
        if key == Key::escape() || key == Key::ctrl_char('[') || key == Key::ctrl_char('c') {
            self.reset_pending();
            self.exit_visual(ctx);
            return ProcessOutcome::Consumed;
        }
        if self.char_arg_cmd.is_some() {
            return self.complete_char_arg(ctx, key);
        }
        if self.register_pending {
            return self.register_pending_key(ctx, &key);
        }

        if !self.cmd_seq.is_empty() {
            let mut seq = self.cmd_seq.clone();
            seq.push(key.clone());
            match self.tables.trie(Phase::Visual).get(&seq) {
                keymap::Walk::Hit(kind) => {
                    self.cmd_seq.clear();
                    return self.execute_command(ctx, *kind);
                }
                keymap::Walk::Pending => {
                    self.cmd_seq = seq;
                    return ProcessOutcome::Consumed;
                }
                keymap::Walk::Miss => {
                    if let Some((len, kind)) = self.tables.longest_terminal(Phase::Visual, &seq) {
                        self.cmd_seq.clear();
                        let rest = seq[len..].to_vec();
                        let outcome = self.execute_command(ctx, kind);
                        return if rest.is_empty() {
                            outcome
                        } else {
                            ProcessOutcome::Feed(rest)
                        };
                    }
                    self.cmd_seq.clear();
                    // a stale count must not survive an unmapped key: vim
                    // cancels it, and a surviving count would silently scale
                    // the NEXT motion (`3<C-unknown>` then `j` jumps 3 lines)
                    self.reset_pending();
                    self.note_bell(ctx);
                    return ProcessOutcome::Consumed;
                }
            }
        }

        if let Some(outcome) = self.count_digit_key(&key) {
            return outcome;
        }
        if key.kind == KeyKind::Char('"') && key.modifiers.is_plain() {
            self.register_pending = true;
            return ProcessOutcome::Consumed;
        }
        // <C-o> in visual mode: vim beeps and the selection CONTINUES —
        // nothing moves, nothing exits (visual.txt's beep-and-continue list;
        // 9.1 PTY probes r3x: `vjj<C-o>x` deletes the still-live selection,
        // bell observed, jumplist untouched). The old r3c oracle recording
        // ("mode()=n, cursor at the visual cursor end") was measurement
        // contamination: the probe's `:echo mode()` keystroke itself ends
        // Visual mode, so it read `n` no matter what C-o had done. The old
        // engine code silently EXITED Visual here — matching neither.
        if key == Key::ctrl_char('o') {
            ctx.host.bell();
            return ProcessOutcome::Consumed;
        }
        // `:` in visual mode seeds the cmdline with '<,'>; Esc at the
        // prompt returns to the selection, executing it drops to normal
        if key.modifiers.is_plain() && key.kind == KeyKind::Char(':') {
            let kind = match self.mode {
                Mode::Visual { kind } => kind,
                _ => crate::mode::VisualKind::Char,
            };
            self.cmdline_visual = Some((
                kind,
                self.visual_anchor.unwrap_or(self.cursor.offset),
                self.cursor.offset,
            ));
            self.count = None;
            self.register = None;
            self.begin_cmdline(':');
            self.cmdline.buffer.push_str("'<,'>");
            self.cmdline.cursor = self.cmdline.buffer.len();
            return ProcessOutcome::Consumed;
        }
        // `/`/`?` in visual mode: vim's search-as-motion — on execute the
        // cursor jumps to the match start and the selection extends; the
        // prompt's cancel restores the selection untouched. The kind rides
        // along because the prompt's execute path resets the mode to Normal
        // before it runs.
        if key.modifiers.is_plain() && matches!(&key.kind, KeyKind::Char('/') | KeyKind::Char('?'))
        {
            let kind = match self.mode {
                Mode::Visual { kind } => kind,
                _ => crate::mode::VisualKind::Char,
            };
            self.search_motion = Some(SearchMotion::Visual(kind));
            self.cmdline.search_count = self.count.take().unwrap_or(0);
            self.register = None;
            self.begin_cmdline(if matches!(&key.kind, KeyKind::Char('?')) {
                '?'
            } else {
                '/'
            });
            return ProcessOutcome::Consumed;
        }
        // visual-block I/A: insert at the block edge on every row
        if matches!(
            self.mode,
            Mode::Visual {
                kind: crate::mode::VisualKind::Block
            }
        ) {
            if let (KeyKind::Char(c), true) = (&key.kind, key.modifiers.is_plain()) {
                match *c {
                    'I' | 'A' => {
                        if !self.modifiable {
                            self.reject_readonly_pending(ctx);
                            return ProcessOutcome::Consumed;
                        }
                        let repeat = self.take_total_count().max(1);
                        self.begin_block_insert(ctx, *c == 'A', repeat);
                        return ProcessOutcome::Consumed;
                    }
                    // X / Y / C / S are the BLOCK operators in block mode
                    // (`:h v_b_X` family — audit C8/C9/C10; the old
                    // LinewiseOp spellings wiped whole lines / collapsed
                    // them)
                    'X' => {
                        self.apply_block_operator(ctx, Operator::Delete);
                        return ProcessOutcome::Consumed;
                    }
                    // block `Y` is a YANK — legal with 'modifiable' off
                    'Y' => {
                        self.apply_block_operator(ctx, Operator::Yank);
                        return ProcessOutcome::Consumed;
                    }
                    'C' => {
                        // per-row change TO END OF LINE (`:h v_b_C` — audit
                        // C10; plain block `c` deletes only the block slice).
                        // `S` is NOT a block operator: vim treats it like the
                        // charwise/linewise visual `S` — a LINEWISE change of
                        // the selected rows (9.1 oracle: `<C-v>jllS Z<Esc>` on
                        // "long line here"/"abc"/"def" → "Z"/"def" with a
                        // linewise register; it used to run BlockChangeToEnd).
                        // It falls through to the Visual `LinewiseOp(Change)`
                        // table entry below.
                        self.apply_block_operator(ctx, Operator::BlockChangeToEnd);
                        return ProcessOutcome::Consumed;
                    }
                    _ => {}
                }
            }
        }

        if let Some(outcome) = self.navigation_key(ctx, &key) {
            return outcome;
        }

        let single = [key.clone()];
        match self.tables.trie(Phase::Visual).get(&single) {
            keymap::Walk::Hit(kind) => self.execute_command(ctx, *kind),
            keymap::Walk::Pending => {
                self.cmd_seq.push(key);
                ProcessOutcome::Consumed
            }
            keymap::Walk::Miss => {
                if key.modifiers.control || key.modifiers.alt {
                    return ProcessOutcome::Unknown;
                }
                // a stale count must not survive an unmapped key: vim cancels
                // it, and a surviving count would silently scale the NEXT
                // motion (`3<C-unknown>` then `j` jumps 3 lines)
                self.reset_pending();
                self.note_bell(ctx);
                ProcessOutcome::Consumed
            }
        }
    }

    // ---- operator completion & command execution -----------------------------

    /// Execute a resolved command. `count`/`register` come from pending state.
    pub(crate) fn execute_command(&mut self, ctx: &mut Ctx, kind: CmdKind) -> ProcessOutcome {
        // `q` is INERT while a register executes: vim's `nv_record` runs
        // `do_record()` only when `reg_executing == 0` (`src/normal.c`), so a
        // played `q` neither opens nor closes a recording AND takes no
        // character argument (the following key stays a normal command).
        // Skipping this gate let a macro capture its own `@{reg}` keys, which
        // then replayed itself — fuzz round 36 grew the queue to ~50 GB.
        // 9.1 probes: `:let @b='qax'` + `@b` → `"a` empty, line reads "defx";
        // `:let @c='q'` + `qa@cxq` → `"a` is `@cx`.
        if kind == CmdKind::Normal(NormalCmd::RecordMacro) && self.reg_executing.is_some() {
            return ProcessOutcome::Consumed;
        }
        // `q` while recording stops immediately (vim semantics) — it must not
        // wait for a char argument, or the NEXT key would be eaten as the
        // "stop key" and the real trailing `q` would stay in the macro
        if kind == CmdKind::Normal(NormalCmd::RecordMacro) && self.macro_capture.is_some() {
            if let Some((reg, mut keys)) = self.macro_capture.take() {
                keys.pop(); // drop the stopping `q` (captured by the hook)
                            // the macro IS the register (audit D4b): the text lands in
                            // `"a..` so `"ap` pastes it and any register write replaces
                            // the macro
                let text = Self::macro_steps_to_text(&keys);
                self.regs().store_named_plain(reg, text);
                let gen = self.regs().write_gen;
                self.macro_sync_gen.insert(reg, gen);
                self.macro_table().insert(reg, keys);
                // vim: the recording register counts as "used", so `@@`
                // replays it right after recording
                self.last_macro_played = Some(reg);
            }
            // `q` takes no count (vim drops it): a count typed before the
            // stop (`2q`) must not silently scale the NEXT command. The stop
            // key was already pushed onto the `.` log, and the in-session
            // changes committed earlier — without clearing, the stray `q`
            // bakes into the NEXT change's recording and `.` would replay a
            // MacroRecord that wedges the engine in a recording session
            // (round17: `qaxq` + `J` + `.`).
            self.recording.clear();
            self.recording_mutated = false;
            self.count = None;
            self.register = None;
            self.register_pending = false;
            return ProcessOutcome::Consumed;
        }
        // 'modifiable' off: refuse an editing command at its EXECUTION point
        // (E21 + bell, key still consumed). Arming an operator is exempt —
        // vim's `d` waits silently and the E21 only arrives once the motion
        // completes it (`complete_operator_with_span`), which is also what
        // keeps the cursor from drifting on `dw`.
        if !self.modifiable && kind.is_edit() && !matches!(kind, CmdKind::Operator(_)) {
            self.reset_pending();
            self.report_readonly(ctx);
            return ProcessOutcome::Consumed;
        }
        // char-argument commands wait for their argument first
        if kind.takes_char() {
            self.char_arg_cmd = Some(match kind {
                CmdKind::Motion(Motion::FindChar { forward, till }) => {
                    CharArgCmd::Find { forward, till }
                }
                CmdKind::Motion(Motion::MarkJump { linewise })
                | CmdKind::Normal(NormalCmd::JumpMark { linewise }) => {
                    CharArgCmd::JumpMark { linewise }
                }
                CmdKind::Normal(NormalCmd::ReplaceChar) => CharArgCmd::Replace,
                CmdKind::Normal(NormalCmd::MarkSet) => CharArgCmd::MarkSet,
                CmdKind::Normal(NormalCmd::RecordMacro) => CharArgCmd::MacroRecord,
                CmdKind::Normal(NormalCmd::PlayMacro) => CharArgCmd::MacroPlay,
                CmdKind::Visual(VisualCmd::ReplaceChar) => CharArgCmd::VisualReplace,
                _ => unreachable!("takes_char out of sync"),
            });
            return ProcessOutcome::Consumed;
        }
        match kind {
            CmdKind::Motion(mut motion) => {
                // `1G` lands on line 1 while a bare `G` lands on the last
                // line — but both reach `Motion::target` as count==1 (absent
                // counts are defaulted there). Rewrite the explicit-`1` case
                // to `gg` before the count collapses.
                if motion == (Motion::GoToLine { first: false })
                    && self.count == Some(1)
                    && self.op_count.is_none()
                {
                    motion = Motion::GoToLine { first: true };
                }
                // Same collapse for `%`: bare `%` matches the bracket under
                // the cursor, but TYPED `1%` is the file-percentage form
                // (vim's nv_percent accepts any count 1..=100). The old
                // `count > 1` guard turned `1%` into a bracket search that
                // belled on bracket-less lines (9.1: `1%` on 200 lines lands
                // on line 2). GoToFilePercent computes the 1% line directly.
                if motion == (Motion::MatchBracket)
                    && self.count == Some(1)
                    && self.op_count.is_none()
                {
                    motion = Motion::GoToFilePercent;
                }
                let count = self.take_total_count();
                // Remember a `cw`-family command: its span gets special
                // post-processing below. (The old approach rewrote the
                // motion to `ce`, which swallowed the next line's word on
                // every crossing case — see the comment at the trim.)
                let is_cw = self.op == Some(Operator::Change)
                    && matches!(motion, Motion::WordStart { .. })
                    && ctx
                        .buf
                        .char_at(self.cursor.offset)
                        .is_some_and(|c| !c.is_whitespace());
                if self.op.is_some() {
                    // op_delete's use_reg_one: special-jump motions shift the
                    // numbered ring even for small deletes. vim sets the flag
                    // in nv_brace (`(`/`)`), nv_para (`{`/`}`), nv_percent,
                    // nv_ident (`*`/`#` → StarSearch), do_search (`n`/`N` →
                    // SearchNext) and nv_mark (`` ` ``/`'` → MarkJump) — the
                    // sentence pair was missing (`d)` → @1 + @-, oracle E1)
                    // and so was StarSearch (`d*` → @1 + @-, oracle E2).
                    self.use_reg_one = matches!(
                        motion,
                        Motion::MatchBracket
                            | Motion::ParaNext
                            | Motion::ParaPrev
                            | Motion::SentenceNext
                            | Motion::SentencePrev
                            | Motion::SearchNext { .. }
                            | Motion::StarSearch { .. }
                            | Motion::MarkJump { .. }
                    );
                    let mut result = motion.target(self, ctx, count);
                    // o_v/o_V override the motion's own kind
                    if let Some(force) = self.motion_force.take() {
                        result.kind = force;
                    }
                    if !result.moved {
                        // A stuck `dl`/`d<Space>` at the line END still deletes
                        // the char under the cursor (`dl` ≡ `x`, `:h x` — audit
                        // B2); `Motion::Right` now reports that itself as an
                        // INCLUSIVE landing under an operator, so no special
                        // case is needed here (only an EMPTY line stays stuck,
                        // and vim beeps for that — oracle `dl` on "\nabc\n").
                        if matches!(motion, Motion::SelectMatch { .. }) {
                            self.report_search_miss(ctx);
                        } else {
                            self.note_bell(ctx);
                        }
                        self.reset_pending();
                        return ProcessOutcome::Consumed;
                    }
                    // gn as an operator target covers exactly the match
                    // (cursor..target would drag in the gap before it)
                    let mut span = match motion {
                        Motion::SelectMatch { .. } => match self.search.last_found_match.clone() {
                            Some(range) => ops::OpSpan {
                                start: range.start,
                                end: range.end,
                                linewise: false,
                            },
                            None => {
                                self.report_search_miss(ctx);
                                self.reset_pending();
                                return ProcessOutcome::Consumed;
                            }
                        },
                        _ => ops::span_from_motion(self, ctx.buf, motion, result, count, self.op),
                    };
                    // `cw`/`cW` = the `dw` span with the trailing whitespace
                    // excluded (all probed against vim 9.1): `cw` on "ab cd"
                    // changes "ab"; `c2w` on "a|b c|d" from 'a' changes
                    // "a\nb", not "a\nb c"; `cw` on a single-char word
                    // changes that word only; the blank-line promotion stays
                    // linewise. The old WordEnd rewrite ignored the crossing
                    // rules entirely — `cw` on "b" wiped "b\nc".
                    if is_cw && !span.linewise && span.end > span.start {
                        let covered = ctx.buf.slice(span.start..span.end);
                        let trimmed =
                            covered.trim_end_matches(|c: char| c.is_whitespace() && c != '\n');
                        span.end = span.start + trimmed.len();
                    }
                    self.complete_operator_with_span(ctx, span);
                } else {
                    if !self.goto_motion(ctx, motion, count) {
                        // `n`/`N`/`*` misses get vim's message channel, not
                        // just a bare bell (E35 before any search, E486 with
                        // the pattern otherwise). `*` on a line with NOTHING
                        // at the cursor is vim's E348 instead — the old code
                        // reported E486 quoting a stale pattern from some
                        // unrelated earlier search.
                        if matches!(motion, Motion::StarSearch { .. }) {
                            let line = ctx.buf.offset_to_line(self.cursor.offset);
                            let line_blank = ctx
                                .buf
                                .slice(ctx.buf.line_start(line)..ctx.buf.line_end(line))
                                .chars()
                                .all(char::is_whitespace);
                            if line_blank {
                                ctx.host.status_message("E348: No string under cursor");
                                self.note_bell(ctx);
                            } else {
                                self.report_search_miss(ctx);
                            }
                        } else if matches!(motion, Motion::SearchNext { .. }) {
                            self.report_search_miss(ctx);
                        } else {
                            self.note_bell(ctx);
                        }
                    }
                }
                self.end_command(ctx);
                ProcessOutcome::Consumed
            }
            CmdKind::Object(object) => {
                // the pending count belongs to the OBJECT (`d2aw` = two
                // objects; vim extends the selection the same way under `v`)
                let count = self.take_total_count().max(1);
                match self.mode {
                    Mode::Visual { .. } => {
                        // extend the selection to the object
                        let Some(span) = ops::object_span_count(self, ctx.buf, object, count)
                        else {
                            self.note_bell(ctx);
                            return ProcessOutcome::Consumed;
                        };
                        // vim's object finders rewrite the selection KIND
                        // (src/textobject.c): `current_par` forces 'V' and
                        // every other finder forces 'v' (a Ctrl-V selection
                        // keeps its rectangle). Without this `Vaw` deleted
                        // the whole line and `vap` stayed charwise (9.1
                        // oracle: `Vawd` on "abc def"/"jkl mno" leaves
                        // "def"; `vapd` deletes the whole paragraph).
                        if !matches!(
                            self.mode,
                            Mode::Visual {
                                kind: VisualKind::Block
                            }
                        ) {
                            let kind = match object {
                                crate::objects::TextObject::Paragraph { .. } => VisualKind::Line,
                                _ => VisualKind::Char,
                            };
                            self.mode = Mode::Visual { kind };
                        }
                        self.visual_anchor = Some(span.start);
                        let end = span.end.min(ctx.buf.len());
                        // an EMPTY object range (vi( on `()`) collapses to a
                        // zero-width selection at its start. The step-back is
                        // grapheme-aware: prev_char_offset parks on a
                        // trailing combining mark when the object ends with
                        // a cluster (`viw` on "ab\u{0301}")
                        self.cursor.offset = if end > span.start {
                            crate::buffer::prev_grapheme_offset(ctx.buf, end)
                                .unwrap_or(span.start)
                                .max(span.start)
                        } else {
                            span.start
                        };
                        self.cursor.desired_col = None;
                        // the live `'<`/`'>` range must follow the extension:
                        // a visual `:` right after `viw`/`vi(` resolves its
                        // range through marks.active_visual (same rule as
                        // motion-extended selections in apply_motion_result)
                        self.marks.active_visual = Some((span.start, span.end));
                    }
                    _ if self.op.is_some() => {
                        let Some(span) = ops::object_span_count(self, ctx.buf, object, count)
                        else {
                            self.note_bell(ctx);
                            self.reset_pending();
                            return ProcessOutcome::Consumed;
                        };
                        self.op_from_object = true;
                        self.complete_operator_with_span(ctx, span);
                        self.op_from_object = false;
                    }
                    _ => ctx.host.bell(),
                }
                ProcessOutcome::Consumed
            }
            CmdKind::Operator(op) => {
                if matches!(self.mode, Mode::Visual { .. }) {
                    self.apply_visual_operator(ctx, op);
                } else {
                    // the prefix count becomes the OPERATOR count (`2d3w` =
                    // 6 words, vim 9.1): leaving it in `count` would let the
                    // motion's digit run concatenate onto it (2 then 3
                    // reading as 23). take_total_count multiplies the two.
                    self.op_count = self.count.take();
                    self.op = Some(op);
                }
                ProcessOutcome::Consumed
            }
            CmdKind::EnterInsert(insert) => {
                // vim's count-repeat insert: a count typed before i/a/I/A/
                // gI/gi/o/O/R repeats the typed text that many times on exit
                // (for c/s the count belongs to the motion; visual-block
                // sessions never repeat). Replace REPEATS (9.1 probe:
                // `3Rab<Esc>` on "abcdefghij" → "abababghij") — the old
                // exclusion silently dropped the count and typed one group.
                let count = self.take_total_count();
                self.start_insert(ctx, insert);
                if count > 1 && !matches!(insert, InsertKind::Change) && self.block_insert.is_none()
                {
                    self.insert_repeat = Some(InsertRepeat {
                        expanded: String::new(),
                        count,
                        linewise: matches!(insert, InsertKind::OpenLine { .. }),
                        text: String::new(),
                        anchor: self.cursor.offset,
                        indent_strokes: 0,
                        indent_unit: String::new(),
                    });
                }
                self.end_command(ctx);
                ProcessOutcome::Consumed
            }
            CmdKind::EnterVisual(kind) => {
                self.enter_visual(kind);
                // {count}v / {count}V / {count}<C-v> PRE-SELECT count units
                // (audit C7 — the count was dropped and one unit selected)
                let count = self.take_total_count();
                if count > 1 {
                    match kind {
                        crate::mode::VisualKind::Char => {
                            let _ = self.goto_motion(ctx, crate::motions::Motion::Right, count - 1);
                        }
                        crate::mode::VisualKind::Line => {
                            let _ = self.goto_motion(ctx, crate::motions::Motion::Down, count - 1);
                        }
                        crate::mode::VisualKind::Block => {
                            let _ = self.goto_motion(ctx, crate::motions::Motion::Right, count - 1);
                        }
                    }
                }
                // a `"{reg}` prefix typed BEFORE entering visual rides with
                // the selection — end_command preserves it now that the mode
                // is Visual (see its comment)
                self.end_command(ctx);
                ProcessOutcome::Consumed
            }
            CmdKind::Normal(cmd) => {
                self.execute_normal_cmd(ctx, cmd);
                self.end_command(ctx);
                ProcessOutcome::Consumed
            }
            CmdKind::Visual(cmd) => {
                self.execute_visual_cmd(ctx, cmd);
                self.end_command(ctx);
                ProcessOutcome::Consumed
            }
        }
    }

    /// Apply an operator to the current visual selection and leave visual mode
    /// (unless the operator opened insert, e.g. `c`).
    ///
    /// A pending count applies only to the INDENT operators (vim 9.1: `Vj3>`
    /// shifts three shiftwidths; `Vj3d` deletes the selection once — a count
    /// before d/y is meaningless there).
    fn apply_visual_operator(&mut self, ctx: &mut Ctx, op: Operator) {
        if matches!(
            self.mode,
            Mode::Visual {
                kind: crate::mode::VisualKind::Block
            }
        ) {
            self.apply_block_operator(ctx, op);
            return;
        }
        if !self.modifiable && op.is_edit() {
            // E21 with the selection intact: vim leaves visual mode's
            // selection and cursor alone on a refused operator
            self.report_readonly(ctx);
            self.reset_pending();
            return;
        }
        let Some(span) = ops::span_from_visual(self, ctx.buf) else {
            self.note_bell(ctx);
            return;
        };
        // PRE-edit bounds for `gv`/`'<`/`'>` — every op, not just `c`: the
        // op's own edit must not eat the selection's bounds (see
        // `pending_visual_marks`). Consumed by `exit_insert` (ops that enter
        // insert) or `finish_visual_op` (the rest).
        let kind = match self.mode {
            Mode::Visual { kind } => kind,
            _ => crate::mode::VisualKind::Char,
        };
        self.pending_visual_marks = Some((span.start, span.end, kind));
        self.pending_visual_cursor = Some(self.cursor.offset);
        let count = self.take_total_count().max(1);
        let gen_before = self.edit_generation;
        self.begin_edit();
        if matches!(op, Operator::IndentLeft | Operator::IndentRight) {
            // the count applies to indent operators (vim 9.1: `Vj3>` shifts
            // three shiftwidths). The line range is resolved ONCE — looping
            // `ops::apply` would reuse the original byte span, which drifts
            // off the tail lines as earlier indents insert bytes. The cursor
            // lands where the single-count apply would put it.
            let (first, last) = span.lines(ctx.buf);
            for _ in 0..count {
                for line in first..=last {
                    ops::shift_line(self, ctx, line, matches!(op, Operator::IndentRight));
                }
            }
            if self.edit_generation != gen_before {
                self.cursor.offset = ctx.buf.first_non_blank(first.min(ctx.buf.last_line()));
                self.cursor.desired_col = None;
            } else {
                // nothing to remove (`V<` on an unindented line): vim's
                // failed-operator bell, same rule as the L3 normal `<<`
                self.note_bell(ctx);
            }
        } else {
            ops::apply(self, ctx, op, &span, self.register);
            // vim normalizes the cursor onto the operator's TOP-LEFT corner
            // before running a Visual op (`ops.c`: `curwin->w_cursor =
            // oap->start` after start/end are ordered). Delete/change and the
            // case operators already land there through their own edit;
            // YANK has no edit to carry the move, so `vlly`/`Vjy` used to
            // stay on the selection end. The linewise corner is column 0
            // (the first-non-blank landing belongs to `>`/`<` alone).
            // `yy`/`yG` in NORMAL mode are untouched (they stay put).
            if matches!(op, Operator::Yank) && span.end > span.start {
                self.cursor.offset = if matches!(kind, crate::mode::VisualKind::Line) {
                    ctx.buf.line_start(ctx.buf.offset_to_line(span.start))
                } else {
                    span.start
                };
                self.cursor.desired_col = None;
                // `'<`/`'>` are written from the PRE-edit pair here (a yank
                // changes no text, so writing after the move would record the
                // corner). A LINEWISE selection's `'>` is the line END
                // (`getpos("'>")` on `Vjy` reports col MAXCOL), and its
                // cursor the first column.
                if matches!(kind, crate::mode::VisualKind::Line) {
                    let first = ctx.buf.offset_to_line(span.start);
                    let last = ctx.buf.offset_to_line(span.end.saturating_sub(1));
                    self.marks.last_visual = Some((
                        ctx.buf.line_start(first),
                        ctx.buf.line_range(last).end,
                        kind,
                    ));
                    self.marks.last_visual_cursor = Some(self.cursor.offset);
                    self.pending_visual_marks = None;
                }
            }
        }
        // an operator that entered insert mode (visual `c`) keeps its group
        // open so deletion + typing undo as one step
        if self.insert_session.is_none() {
            self.end_edit(ctx);
        }
        self.bump_if_edited(ctx, gen_before);
        self.reset_pending();
        if matches!(self.mode, Mode::Visual { .. }) {
            self.finish_visual_op(ctx);
        }
    }

    /// An operator got its motion/object (from the trie or a doubled key).
    pub(crate) fn complete_operator_with_span(&mut self, ctx: &mut Ctx, span: ops::OpSpan) {
        let Some(op) = self.op.take() else { return };
        // vim's op_* check 'modifiable' before touching the text: `dw` under
        // `:set nomodifiable` is E21 and the cursor stays put (9.1 oracle).
        if !self.modifiable && op.is_edit() {
            self.reset_pending();
            self.report_readonly(ctx);
            return;
        }
        self.op_count = None;
        let gen_before = self.edit_generation;
        self.begin_edit();
        ops::apply(self, ctx, op, &span, self.register);
        // vim 9.1: a normal-mode CHARWISE yank parks the cursor on the FIRST
        // character of the operated range (pos1) — probes: `y0` from col7
        // lands col1; `yiw` from mid-word lands the word start; forward
        // motions are unchanged (pos1 == cursor). Linewise yank never moves
        // (`yy`/`y2j`/`yG` stay put); visual `y` stays at the selection end
        // (it completes through apply_visual_operator, not here).
        if op == Operator::Yank && !span.linewise && span.end > span.start {
            self.cursor.offset = span.start;
            self.cursor.desired_col = None;
        }
        // an operator that entered insert mode (cw/ciw/cc) keeps its group
        // open so deletion + typing undo as one step
        if self.insert_session.is_none() {
            self.end_edit(ctx);
        }
        // an indent with nothing to do (`<<` at col 0) is vim's bell —
        // audit L3
        if self.edit_generation == gen_before
            && matches!(op, Operator::IndentLeft | Operator::IndentRight)
        {
            self.note_bell(ctx);
        }
        // pure yanks and empty spans (`yw`, `d$` on an empty line) must not
        // feed the changelist / `.` mark / host.changed — vim 9.1 keeps yank
        // out of `:changes` (probe: yiw adds no entry)
        self.bump_if_edited(ctx, gen_before);
        self.reset_pending();
        if self.insert_session.is_none() {
            self.commit_change_record();
        }
    }

    /// vim's feedback for a failed `n`/`N`/`*` jump: E35 before any search
    /// was entered, E486 with the pattern otherwise — plus the bell.
    pub(crate) fn report_search_miss(&mut self, ctx: &mut Ctx) {
        // a search-type miss is a HARD failure: aborts a running replay
        match &self.search.pattern {
            Some(pattern) => {
                ctx.host
                    .status_message(&format!("E486: Pattern not found: {pattern}"));
            }
            None => ctx
                .host
                .status_message("E35: No previous regular expression"),
        }
        self.fail_replay(ctx);
    }

    /// Does `rest` (re-fed after a trie miss) complete the pending operator's
    /// doubling — `gu` pending, rest == [`u`]? Only then is the retry silent;
    /// anything else keeps its bell.
    fn completes_operator_doubling(&self, rest: &[Key]) -> bool {
        if rest.len() != 1 {
            return false;
        }
        let Some(op) = self.op else {
            return false;
        };
        let trigger = if op == Operator::Format {
            self.format_trigger
        } else {
            Self::operator_trigger(op)
        };
        let Some(trigger) = trigger else {
            return false;
        };
        matches!(
            &rest[0].kind,
            KeyKind::Char(c) if *c == trigger && rest[0].modifiers.is_plain()
        )
    }

    /// Prefix count × operator count, defaulting each to 1. Capped at vim's
    /// 999999999 (`normal.c` clamps a typed count there): counts arrive
    /// unvalidated from the keyboard, and `3p` scales the register text by
    /// the count — an absurd count must not multiply into an unbounded
    /// allocation downstream.
    pub(crate) fn take_total_count(&mut self) -> usize {
        const COUNT_CAP: usize = 999_999_999;
        let pre = self.count.take().unwrap_or(1);
        let post = self.op_count.take().unwrap_or(1);
        pre.saturating_mul(post).min(COUNT_CAP)
    }

    /// `:h redo-register`: rewrite the recorded steps of a put from a
    /// numbered register in place, bumping `"1`→`"2` … capped at `"9`. The
    /// recognized shape is what the put pipeline records: optional leading
    /// count digits, the `"` prefix, the register digit 1-8, optional count
    /// digits, ending in `p`/`P`. Anything else (a yank into `"1`, a named
    /// register, a delete) is left alone — vim only walks the ring for puts.
    fn bump_redo_register(steps: &mut [RecordedStep]) -> bool {
        let plain_key =
            |k: &RecordedStep, f: &dyn Fn(&Key) -> bool| matches!(k, RecordedStep::Key(k) if f(k));
        let plain_digit = |k: &Key| {
            k.modifiers.is_plain() && matches!(k.kind, KeyKind::Char(c) if c.is_ascii_digit())
        };
        let mut i = 0;
        while i < steps.len() && plain_key(&steps[i], &plain_digit) {
            i += 1;
        }
        let quote = |k: &Key| k.modifiers.is_plain() && matches!(k.kind, KeyKind::Char('"'));
        if !steps.get(i).is_some_and(|k| plain_key(k, &quote)) {
            return false;
        }
        let reg_ok = |k: &Key| {
            k.modifiers.is_plain() && matches!(k.kind, KeyKind::Char(c) if matches!(c, '1'..='8'))
        };
        if !steps.get(i + 1).is_some_and(|k| plain_key(k, &reg_ok)) {
            return false;
        }
        let put_ok = |k: &Key| k.modifiers.is_plain() && matches!(k.kind, KeyKind::Char('p' | 'P'));
        if !steps.last().is_some_and(|k| plain_key(k, &put_ok)) {
            return false;
        }
        if let Some(RecordedStep::Key(Key {
            kind: KeyKind::Char(c),
            ..
        })) = steps.get(i + 1)
        {
            let bumped = Key::char((*c as u8 + 1) as char);
            steps[i + 1] = RecordedStep::Key(bumped);
            true
        } else {
            false
        }
    }

    /// End of a complete top-level command: commit the recording if the
    /// command mutated the buffer. An active insert session commits later,
    /// in `exit_insert` (the session is part of the same change).
    pub(crate) fn commit_change_record(&mut self) {
        if self.replaying && !self.replay_records {
            return;
        }
        if self.recording_blocked {
            self.discard_change_record();
        } else if matches!(self.mode, Mode::Visual { .. }) {
            // a visual change spans several commands (`v`, the motions, the
            // operator) — keep accumulating; the commit lands when the
            // selection resolves (`finish_visual_op`, `exit_insert`)
        } else if self.recording_mutated && !self.recording.is_empty() {
            self.last_change = std::mem::take(&mut self.recording);
            self.recording_mutated = false;
        } else {
            self.recording.clear();
            self.recording_mutated = false;
        }
    }

    /// Drop the in-progress recording (Esc / canceled command): the keys
    /// typed so far never became a change and must not leak into the next one.
    pub(crate) fn discard_change_record(&mut self) {
        self.recording.clear();
        self.recording_mutated = false;
        self.recording_blocked = false;
    }

    /// End of a complete top-level command.
    fn end_command(&mut self, ctx: &mut Ctx) {
        if self.insert_session.is_none() {
            self.commit_change_record();
        }
        self.count = None;
        // a `"{reg}` prefix stays pending THROUGH visual mode: vim applies
        // `"+Vjd` to the visual operator — the prefix rides across `V` and
        // the visual `j`/`l` moves (PTY probes: the clipboard receives the
        // deleted rows; `"+j dd` even survives a plain move). Everywhere
        // else the prefix dies with the command, like vim's pending state.
        if !matches!(self.mode, Mode::Visual { .. }) {
            self.register = None;
        }
        self.register_pending = false;
        self.cmd_seq.clear();
        if self.insert_session.is_none() {
            self.end_edit(ctx);
        }
    }

    /// The operator's own key, for `dd`/`yy`/`>>` and `guu`/`g~~` doubling —
    /// derived from [`op_keys`] so the two spellings can't drift apart.
    /// `Format` has none: its trigger letter (`q`/`w`) is remembered
    /// separately because either spelling starts the same operator.
    pub(crate) fn operator_trigger(op: Operator) -> Option<char> {
        match op {
            Operator::Format => None,
            other => op_keys(other).chars().last(),
        }
    }

    /// The span END for `D` (DeleteToEnd) with a count. Model from byte-level
    /// vim 9.1 PTY probes (round 19, 10+ shapes, all stable):
    /// * default: the span stops at the CONTENT end of the count-th line —
    ///   every newline (the file eol included) survives (`D` on the last
    ///   line truncates to `abc\nde\n`; `99D` from mid-line → `a\n`; at col 0
    ///   the cursor line is EMPTIED, never removed — `D` at col 0 of any
    ///   line keeps an empty line behind).
    /// * `count >= 2` from the line start: the covered lines vanish WHOLE —
    ///   `2D` at col 0 of ['a','b','c'] → ['c'] (the old model left a
    ///   phantom empty line), `99D` at (0,0) on two lines → empty buffer.
    ///
    /// C (ChangeToEnd) deliberately does NOT take the whole-line branch: it
    /// keeps the cursor line alive for typing (probe: `C` at col 0 types on
    /// the EMPTIED line, `2C` at col 0 → ['new','cccc','dddd']).
    fn delete_to_end_span(
        ctx: &Ctx,
        line: usize,
        count: usize,
        last: usize,
        span_start: usize,
    ) -> usize {
        if count >= 2 && span_start == ctx.buf.line_start(line) {
            return ctx.buf.line_range(last).end;
        }
        ctx.buf.line_end(last)
    }

    /// One host history step (`u` / `<C-r>`, shared body of both arms).
    /// The host swaps the buffer text underneath the engine: cached match
    /// offsets go stale until a re-scan (generation bump) and the restored
    /// cursor may sit inside a multi-byte char of the NEW text — floor it
    /// before the clamp. The stale vertical goal from before the step must
    /// not steer a following `j` (JumpBackward/OlderChange clear it — same
    /// drift, same cure). Returns false at the host's history edge.
    pub(crate) fn history_step(&mut self, ctx: &mut Ctx, undo: bool) -> bool {
        let Some(offset) = (if undo {
            ctx.host.undo()
        } else {
            ctx.host.redo()
        }) else {
            return false;
        };
        self.edit_generation += 1;
        self.sanitize_stored_offsets(ctx.buf);
        // u_undoredo swaps the stored visual selection with the live one —
        // undo restores the pre-change selection, redo swaps it back
        // (audit5 C-19: `vlly dd u gvy` yanks "abcd" again)
        if let Some(saved) = self.pending_visual_swap.take() {
            self.pending_visual_swap = self.marks.last_visual;
            // the restored text may be shorter than the recorded selection
            // (undo past it to an earlier state) — clamp the pair onto the
            // restored buffer so gv stays addressable
            let lo = crate::buffer::floor_to_char_boundary(ctx.buf, saved.0.min(ctx.buf.len()));
            let hi = crate::buffer::floor_to_char_boundary(ctx.buf, saved.1.min(ctx.buf.len()));
            self.marks.last_visual = Some((lo, hi, saved.2));
        }
        // `'[`/`']`: both marks point at the stepped change's FIRST line,
        // column 0 (audit5 C-6 — oracle `3|x u` → (1,1), `<C-r>` ditto)
        {
            let line = ctx.buf.offset_to_line(clamp_cursor(
                ctx.buf,
                crate::buffer::floor_to_char_boundary(ctx.buf, offset),
            ));
            let ls = ctx.buf.line_start(line);
            self.marks.set('[', ls);
            self.marks.set(']', ls);
        }
        if !undo {
            // the redo re-applies the deletion: the marks an UNDO restored
            // are UNSET again (vim 9.1 oracle: getpos("'a") = 0,0 after
            // `ma dd u <C-r>`; the next undo restores them again — audit E4
            // redo). The batch is consumed only when it was parked by the
            // undo side (from_redo == false); after a CONSECUTIVE redo the
            // parked batch no longer matches the older edit being redone —
            // drop it so the next undo pops the log's fresh batch.
            if let Some(batch) = self.pending_restore.take() {
                if self.pending_restore_from_redo {
                    self.pending_restore = None;
                } else {
                    for (name, _) in &batch {
                        self.marks.remove(*name);
                    }
                    self.pending_restore = Some(batch);
                    self.pending_restore_from_redo = true;
                }
            }
        }
        if undo {
            // vim restores the marks of deleted text together with the text
            // (audit E4): put the newest destroyed batch back, keeping only
            // positions the restored text can address. A batch parked by the
            // REDO side (from_redo == true) is the one to restore; a batch
            // parked by an undo is stale for a consecutive undo (`ma dd u
            // u` must restore the OLDER edit's marks, not replay the same
            // batch) — pop the log instead.
            let batch = match self.pending_restore.take() {
                Some(b) if self.pending_restore_from_redo => b,
                _ => self.marks.take_restorable_marks().unwrap_or_default(),
            };
            if !batch.is_empty() {
                for (name, off) in &batch {
                    // floor_to_char_boundary already clamps past-buffer
                    // offsets to buf.len(), so no extra bounds check here
                    let off = crate::buffer::floor_to_char_boundary(ctx.buf, *off);
                    // vim 9.1 parks a restored mark on its line's LAST
                    // character (oracle: `ma dd u` on "  foo" →
                    // getpos("'a") = (1,5) — the trailing 'o', not the
                    // original column)
                    let line = ctx.buf.offset_to_line(off);
                    let end = ctx.buf.line_end(line);
                    let off = if end > ctx.buf.line_start(line) {
                        ctx.buf.prev_char_offset(end).unwrap_or(off)
                    } else {
                        off
                    };
                    self.marks.set(*name, off);
                }
                self.pending_restore = Some(batch);
                self.pending_restore_from_redo = false;
            }
        }
        self.land_cursor(
            ctx.buf,
            crate::buffer::floor_to_char_boundary(ctx.buf, offset),
        );
        // the host swap shrank/grew the text under the published highlights:
        // recompute them from the restored text (fuzz round 20 seed 5 — the
        // newly-fuzzable `:u` spelling exposed the old gap)
        self.republish_search(ctx);
        true
    }

    /// The shared body of `p`/`P`/`gp`/`gP` — the four command arms differed
    /// only in the (below, leave_after) pair handed to the put machinery.
    fn run_put(&mut self, ctx: &mut Ctx, below: bool, leave_after: bool) {
        let count = self.take_total_count();
        let register = self.register.unwrap_or(crate::registers::UNNAMED);
        let gen = self.edit_generation;
        self.begin_edit();
        crate::ops::put_ex(self, ctx, register, count, below, leave_after);
        self.end_edit(ctx);
        self.bump_if_edited(ctx, gen);
    }

    /// Execute a resolved Normal-mode command (the `CmdKind::Normal` arms of
    /// the command table). Conventions across the arms:
    /// * `take_total_count` collapses `[3]d[d]`-style prefix counts into the
    ///   command's own repeat count (absent count = 1);
    /// * every buffer mutation is bracketed by `begin_edit`/`end_edit` so a
    ///   whole command is ONE host undo group, and `bump` afterwards updates
    ///   marks/jumplist bookkeeping;
    /// * the char-argument commands (`r`, `m`, `q`, `@`, `` ` ``/`'`) only
    ///   arm the pending state here — the next keystroke completes them in
    ///   `complete_char_arg`.
    pub(crate) fn execute_normal_cmd(&mut self, ctx: &mut Ctx, cmd: NormalCmd) {
        match cmd {
            // x: delete count chars starting at the cursor
            NormalCmd::DeleteCharForward => {
                let count = self.take_total_count();
                let register = self.register.take();
                let gen = self.edit_generation;
                self.begin_edit();
                ops::delete_chars(self, ctx, count, false, register);
                self.end_edit(ctx);
                self.bump_if_edited(ctx, gen);
                // a full no-op (empty line) is vim's bell, not silence
                if self.edit_generation == gen {
                    self.note_bell(ctx);
                }
            }
            // X: delete count chars before the cursor (never crosses the
            // line start)
            NormalCmd::DeleteCharBackward => {
                let count = self.take_total_count();
                let register = self.register.take();
                let gen = self.edit_generation;
                self.begin_edit();
                ops::delete_chars(self, ctx, count, true, register);
                self.end_edit(ctx);
                self.bump_if_edited(ctx, gen);
                // line start: nothing backward to delete — vim beeps
                if self.edit_generation == gen {
                    self.note_bell(ctx);
                }
            }
            // s: like x, but drop into insert (one undo group covers the
            // delete AND the typed replacement via `begin_insert`'s group
            // reuse)
            NormalCmd::SubstituteChar => {
                let count = self.take_total_count();
                let count_chars = count;
                let gen = self.edit_generation;
                // Route through the Change operator like `S`/`C`/`cw`: the
                // charwise span is the `x` region (count chars, never past
                // the line end) and `ops::apply(Change)` runs the deletion
                // under the same kind of edit that `cw` does. The bare
                // `delete_chars` path left `last_change` as a plain `x`:
                // `.` after `sX<Esc>` deleted again instead of typing X.
                let start = self.cursor.offset;
                let line_end = ctx.buf.line_end(ctx.buf.offset_to_line(start));
                let end = ops::advance_graphemes(ctx.buf, start, count_chars, line_end);
                let span = ops::OpSpan {
                    start,
                    end,
                    linewise: false,
                };
                if span.end > span.start {
                    self.begin_edit();
                    ops::apply(self, ctx, Operator::Change, &span, self.register);
                } else {
                    self.start_insert(ctx, InsertKind::Change);
                }
                // the delete half failing (empty line) still beeps like a
                // failed `x`, but the insert half runs (vim same)
                if self.edit_generation == gen {
                    self.note_bell(ctx);
                }
                self.bump_if_edited(ctx, gen);
            }
            // S: clear [count] lines' content but keep the lines themselves
            // (linewise `cc` — ops::apply preserves the indent; vim 9.1
            // probe: `3S` on lines 2-4 clears exactly those three)
            NormalCmd::SubstituteLine => {
                let count = self.take_total_count();
                // a count reaching past the last line fails the WHOLE
                // command — vim does not enter insert and does not touch
                // the buffer (oracle x4: `G3ccX<Esc>` on "a\nb" leaves
                // both lines; audit5 B-18 — the engine clamped and typed
                // into a shortened change)
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                if line + count.saturating_sub(1) > ctx.buf.last_line() {
                    self.note_bell(ctx);
                    return;
                }
                let span = self.linewise_span_at_cursor(ctx, count);
                let gen = self.edit_generation;
                self.begin_edit();
                ops::apply(self, ctx, Operator::Change, &span, self.register);
                self.bump_if_edited(ctx, gen);
            }
            // C: change to end of line; a count changes through the END of
            // the count-th line down. vim's model is "delete [count] lines,
            // at least to end of line" (9.1 probes: `2C` from (1,2) on
            // ['aaaa','bbbb','cccc','dddd'] → ['anew','cccc','dddd'] — the
            // covered lines vanish whole, the LAST covered line keeps its
            // trailing newline so the following line survives; only when the
            // count reaches the buffer end does that newline go too, `99D`
            // on a 2-line buffer → ['a']). Count 1 never joins, like d$.
            NormalCmd::ChangeToEnd => {
                let count = self.take_total_count();
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                let last = (line + count - 1).min(ctx.buf.last_line());
                // C keeps the cursor line ALIVE for typing (vim 9.1 probe:
                // `C` at col 0 of a middle line types on the EMPTIED line,
                // unlike D which deletes it whole) — covered lines below
                // vanish, the content end of the count-th line bounds the
                // span, and the file's final newline always survives.
                let span = ops::OpSpan {
                    start: self.cursor.offset,
                    end: ctx.buf.line_end(last),
                    linewise: false,
                };
                if span.end > span.start {
                    self.begin_edit();
                    ops::apply(self, ctx, Operator::Change, &span, self.register);
                    self.bump(ctx);
                } else {
                    self.start_insert(ctx, InsertKind::AppendLineEnd);
                }
            }
            // D: delete to end of line; a count deletes the covered lines
            // whole (same end rules as `C` above)
            NormalCmd::DeleteToEnd => {
                let count = self.take_total_count();
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                let last = (line + count - 1).min(ctx.buf.last_line());
                let span = ops::OpSpan {
                    start: self.cursor.offset,
                    end: Self::delete_to_end_span(ctx, line, count, last, self.cursor.offset),
                    linewise: false,
                };
                if span.end > span.start {
                    self.begin_edit();
                    ops::apply(self, ctx, Operator::Delete, &span, self.register);
                    self.bump(ctx);
                } else {
                    // D on an empty (or cursor-at-line-end-blank) line
                    // deletes nothing — vim beeps
                    self.note_bell(ctx);
                }
            }
            // Y: yank count whole lines (linewise, so `p` opens lines)
            NormalCmd::YankLine => {
                let count = self.take_total_count();
                let span = self.linewise_span_at_cursor(ctx, count);
                ops::yank_span(self, ctx, &span, self.register);
            }
            // r{char}: the replacement char arrives as a char argument
            NormalCmd::ReplaceChar => {
                self.char_arg_cmd = Some(CharArgCmd::Replace);
            }
            // ~: swap case under the cursor, advancing per char
            NormalCmd::ToggleChar => {
                let count = self.take_total_count();
                let gen = self.edit_generation;
                self.begin_edit();
                let done = ops::toggle_chars(self, ctx, count);
                self.end_edit(ctx);
                if done {
                    self.bump_if_edited(ctx, gen);
                } else {
                    // `~` with nothing under the cursor (empty line) is
                    // vim's bell — audit L4
                    self.note_bell(ctx);
                }
            }
            // p: put after the cursor / below the current line
            NormalCmd::PutAfter => self.run_put(ctx, true, false),
            // ]p / [p: linewise paste with the indent ADJUSTED to the
            // current line (`:h ]p` — audit M1; the old miss degraded to a
            // plain `p` that kept the register's original indent)
            NormalCmd::PasteIndent { below } => {
                let count = self.take_total_count();
                let register = self.register.unwrap_or(crate::registers::UNNAMED);
                let Some(data) = self.regs().get_for_paste(register, ctx.host) else {
                    self.note_bell(ctx);
                    return;
                };
                if data.kind != crate::registers::RegisterKind::Linewise {
                    // vim's ]p adjusts line-oriented text; other register
                    // kinds degrade to the plain paste
                    crate::ops::put_ex(self, ctx, register, count, below, false);
                    return;
                }
                let repeated = crate::registers::clamped_repeat(&data.text, count.max(1));
                let cur_line = ctx.buf.offset_to_line(self.cursor.offset);
                let (cur_indent, _) = ctx.buf.line_indent(cur_line);
                let ts = self.options.tabstop.max(1);
                // Indent widths are DISPLAY columns: a TAB covers up to the
                // next 'tabstop' boundary, not one cell (vim's get_indent()).
                // Counting it as 1 made `]p` under a tab-indented target line
                // re-indent the pasted block one space short (9.1 probe:
                // "\tcur" + "    reg" -> the copy lands with a TAB).
                let target_width = crate::buffer::display_width_with(
                    &ctx.buf.slice(
                        ctx.buf.line_start(cur_line)..ctx.buf.line_start(cur_line) + cur_indent,
                    ),
                    ts,
                );
                // the FIRST pasted line's original indent defines the shift;
                // every line keeps its relative offset
                let first = repeated.lines().next().unwrap_or("");
                let orig_width = crate::buffer::display_width_with(
                    first
                        .chars()
                        .take_while(|c| *c == ' ' || *c == '\t')
                        .collect::<String>()
                        .as_str(),
                    ts,
                );
                let delta = target_width as i64 - orig_width as i64;
                let mut adjusted: Vec<String> = Vec::new();
                for line in repeated.lines() {
                    let line_w = crate::buffer::display_width_with(
                        line.chars()
                            .take_while(|c| *c == ' ' || *c == '\t')
                            .collect::<String>()
                            .as_str(),
                        ts,
                    );
                    let new_w = (line_w as i64 + delta).max(0) as usize;
                    let indent =
                        crate::buffer::indent_whitespace(new_w, self.options.expandtab, ts);
                    let rest = line
                        .chars()
                        .skip_while(|c| *c == ' ' || *c == '\t')
                        .collect::<String>();
                    adjusted.push(format!("{indent}{rest}"));
                }
                let text = format!("{}\n", adjusted.join("\n"));
                // Below a trailing-newline-less LAST line the line-range end
                // IS the buffer end — pasting there with no separator glued
                // the first pasted line onto the current one (`yy j ]p` on
                // noeol "ab\ncd" = "ab\ncdab\n" — audit C3). Open the
                // separator line like `put_ex` does.
                let has_newline = ctx.buf.line_range(cur_line).end > ctx.buf.line_end(cur_line);
                let (insert_at, text, cursor_at) = if below && !has_newline {
                    let at = ctx.buf.len();
                    (at, format!("\n{text}"), at + 1)
                } else if below {
                    let at = ctx.buf.line_range(cur_line).end.min(ctx.buf.len());
                    (at, text, at)
                } else {
                    (
                        ctx.buf.line_start(cur_line),
                        text,
                        ctx.buf.line_start(cur_line),
                    )
                };
                let gen = self.edit_generation;
                self.begin_edit();
                self.edit_insert(ctx, insert_at, &text);
                self.end_edit(ctx);
                self.cursor.offset = ctx.buf.first_non_blank(ctx.buf.offset_to_line(cursor_at));
                self.cursor.desired_col = None;
                self.bump_if_edited(ctx, gen);
            }
            // ga: `<a> 97,  Hex 61,  Octal 141` style char info (`:h ga`,
            // audit J2)
            NormalCmd::CharInfo => match ctx.buf.char_at(self.cursor.offset) {
                Some(c) => {
                    let dec = c as u32;
                    ctx.host
                        .status_message(&format!("{c}  {dec},  Hex {:x},  Octal {:o}", dec, dec));
                }
                None => ctx.host.bell(),
            },
            // g8: the char's UTF-8 bytes as `<c3 a9>` (`:h g8`, audit J3)
            NormalCmd::ByteInfo => {
                let at = self.cursor.offset;
                match ctx.buf.char_at(at) {
                    Some(c) => {
                        let mut buf = [0u8; 4];
                        let bytes = c.encode_utf8(&mut buf).as_bytes();
                        let hexes: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
                        ctx.host.status_message(&format!("<{}>", hexes.join(" ")));
                    }
                    None => ctx.host.bell(),
                }
            }
            // gp: paste after, cursor just past the new text (audit G6)
            NormalCmd::PutAfterGp => self.run_put(ctx, true, true),
            // gP: paste before, cursor just past the new text
            NormalCmd::PutBeforeGp => self.run_put(ctx, false, true),
            // P: put before the cursor / above the current line
            NormalCmd::PutBefore => self.run_put(ctx, false, false),
            // J: join with separator logic (space unless line ends in
            // whitespace or next starts with `)`)
            NormalCmd::Join => {
                let count = self.take_total_count();
                let gen = self.edit_generation;
                self.begin_edit();
                let performed = ops::join_lines(self, ctx, count, false);
                self.end_edit(ctx);
                self.bump_if_edited(ctx, gen);
                // at EOF there is no next line to join — vim beeps (a count
                // running past the buffer end beeps after the partial joins)
                if performed < count.max(2) - 1 {
                    self.note_bell(ctx);
                }
            }
            // gJ: join without any separator, keep the next line's indent
            NormalCmd::JoinLiteral => {
                let count = self.take_total_count();
                let gen = self.edit_generation;
                self.begin_edit();
                let performed = ops::join_lines(self, ctx, count, true);
                self.end_edit(ctx);
                self.bump_if_edited(ctx, gen);
                if performed < count.max(2) - 1 {
                    self.note_bell(ctx);
                }
            }
            // u / <C-r>: step the HOST history stack back/forward count
            // times. The host swaps the buffer text underneath the engine, so
            // every step must re-sync the engine's cached offsets to the new
            // text (see `history_step`).
            NormalCmd::Undo | NormalCmd::Redo => {
                let count = self.take_total_count();
                let undo = cmd == NormalCmd::Undo;
                for _ in 0..count {
                    // Inside a replay the host is consulted only when it
                    // declared MACRO_HOST_UNDO; otherwise the engine answers
                    // with the plain "nothing to undo" bell (the host's undo
                    // often lives in view state a replayed key never reaches,
                    // and macros must behave the same across hosts).
                    let stepped = if self.replaying && !ctx.host.capabilities().macro_host_undo {
                        false
                    } else {
                        self.history_step(ctx, undo)
                    };
                    if !stepped {
                        self.note_bell(ctx);
                        break;
                    }
                }
                // NO extra republish_search here: every successful
                // history_step already republishes on the restored text
                // (an O(full-buffer) scan — `3u` used to run it four times
                // where three suffice). A failed step changes nothing, so
                // there is nothing to republish on that path either.
                ctx.host.changed();
            }
            // m{char}: mark set is completed by the char argument
            NormalCmd::MarkSet => {
                self.char_arg_cmd = Some(CharArgCmd::MarkSet);
            }
            // q{reg}: record; the SAME `q` command stops it (see
            // execute_command's early handling)
            NormalCmd::RecordMacro => {
                self.char_arg_cmd = Some(CharArgCmd::MacroRecord);
            }
            // @{reg} / @@: play; replay goes through the key pipeline
            NormalCmd::PlayMacro => {
                self.char_arg_cmd = Some(CharArgCmd::MacroPlay);
            }
            // `{char} (linewise=false) / '{char} (linewise): jump to mark
            NormalCmd::JumpMark { linewise } => {
                self.char_arg_cmd = Some(CharArgCmd::JumpMark { linewise });
            }
            // doubled case/indent operators (guu, g~~, >> with count, ...):
            // linewise application over count lines
            NormalCmd::LinewiseOp(op) => {
                let count = self.take_total_count();
                let span = self.linewise_span_at_cursor(ctx, count);
                let gen = self.edit_generation;
                self.begin_edit();
                ops::apply(self, ctx, op, &span, self.register);
                self.end_edit(ctx);
                if self.edit_generation == gen {
                    // `<<` with no indent to remove (etc.) is vim's bell —
                    // audit L3
                    self.note_bell(ctx);
                }
                self.bump_if_edited(ctx, gen);
            }
            // zz / zt / zb: hosts own actual scrolling; the engine only
            // reports which line should land where in the viewport
            NormalCmd::ScrollCenter | NormalCmd::ScrollTop | NormalCmd::ScrollBottom => {
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                // hosts implement the actual scroll; notify with the line
                // and the anchor (zz/zt/zb semantics)
                let anchor = match cmd {
                    NormalCmd::ScrollCenter => ScrollAnchor::Center,
                    NormalCmd::ScrollTop => ScrollAnchor::Top,
                    _ => ScrollAnchor::Bottom,
                };
                ctx.host.scroll_to_line_anchored(line, anchor);
            }
            // `.`: replay the last recorded change, count times. Steps are
            // queued, not executed inline, so each step flows back through
            // the normal key pipeline — mappings INCLUDED (the recording
            // holds keys as typed, so a mapped key re-expands on replay,
            // exactly like vim).
            NormalCmd::RepeatChange => {
                let count = self.take_total_count().max(1);
                if self.last_change.is_empty() {
                    self.note_bell(ctx);
                    return;
                }
                let mut steps = self.last_change.clone();
                // redo-register (`:h redo-register`): `.` repeating a PUT
                // from a numbered register walks the ring (`"1P` then `.`
                // pastes "2, then "3 …). vim increments the register per
                // `.` invocation regardless of replay success, so the
                // bumped steps also become the recorded change — the probe
                // (`dd dd "1P .` on one/two/three) restores both lines.
                if Self::bump_redo_register(&mut steps) {
                    self.last_change = steps.clone();
                }
                // [count]. REPLACES the count recorded inside the change
                // (`:h .` — audit D1; the old path replayed the leading
                // digit keys AND multiplied the rounds). Strip the recorded
                // leading digits, re-arm the fresh count as keys, and play
                // ONE round.
                let mut rounds = count;
                if count > 1 {
                    let mut i = 0usize;
                    while i < steps.len() {
                        match &steps[i] {
                            RecordedStep::Key(k)
                                if k.modifiers.is_plain()
                                    && matches!(k.kind, KeyKind::Char(c) if c.is_ascii_digit()) =>
                            {
                                i += 1;
                            }
                            _ => break,
                        }
                    }
                    if i > 0 {
                        let count_text = count.to_string();
                        steps = count_text
                            .chars()
                            .map(|c| RecordedStep::Key(Key::char(c)))
                            .chain(steps.into_iter().skip(i))
                            .collect();
                        rounds = 1;
                    }
                }
                // a `.` typed INSIDE a macro playback keeps the macro's
                // recording live (see `replay_records`); only a fresh `.`
                // suppresses recording
                let fresh = !self.replaying;
                self.begin_replay();
                if fresh {
                    self.replay_records = false;
                }
                self.enqueue_replay(&steps, rounds);
            }
            // g; / g,: walk the changelist. Hits the edge → vim's E662/E664
            // style message + bell, cursor stays at the last valid entry.
            NormalCmd::OlderChange | NormalCmd::NewerChange => {
                let older = cmd == NormalCmd::OlderChange;
                let count = self.take_total_count().max(1);
                if self.changes.is_empty() {
                    ctx.host.status_message("E664: changelist is empty");
                    self.note_bell(ctx);
                    return;
                }
                // A FRESH edit parks the cursor one slot PAST the newest
                // entry in vim's model, so the first `g;` lands ON the newest
                // change without a step and stays silent (audit E8 — the
                // engine started one entry too old AND faked an E662 on the
                // first press). The flag clears on the first walk.
                let mut fresh = std::mem::take(&mut self.changelist_fresh);
                for _ in 0..count {
                    let moved = if older {
                        if fresh {
                            fresh = false;
                            true
                        } else if self.change_pos == 0 {
                            false
                        } else {
                            self.change_pos -= 1;
                            true
                        }
                    } else if self.change_pos + 1 < self.changes.len() {
                        self.change_pos += 1;
                        true
                    } else {
                        false
                    };
                    if !moved {
                        // vim separates the two dead ends: E662 walking
                        // backward past the oldest entry, E663 forward past
                        // the newest (the engine used to report E662 both ways)
                        let message = if older {
                            "E662: At start of changelist"
                        } else {
                            "E663: At end of changelist"
                        };
                        ctx.host.status_message(message);
                        self.note_bell(ctx);
                        break;
                    }
                }
                let offset =
                    crate::buffer::floor_to_char_boundary(ctx.buf, self.changes[self.change_pos]);
                self.land_cursor(ctx.buf, offset);
                ctx.host
                    .scroll_to_line(ctx.buf.offset_to_line(self.cursor.offset));
                ctx.host.changed();
            }
            // gn / gN: visual-select the match containing the cursor, else
            // the next one in the search direction (`gN`: before it). In
            // visual mode the selection is reshaped to the match. Feeds the
            // cgn + `.` workflow: change one match, then repeat on the rest.
            NormalCmd::SelectMatch { backward } => {
                let count = self.take_total_count().max(1);
                let mut from = self.cursor.offset;
                let mut found = None;
                for step in 0..count {
                    // see motions.rs SelectMatch: step > 0 is strict so the
                    // backward iteration advances instead of re-selecting
                    match crate::search::find_match_from(self, ctx.buf, from, backward, step > 0) {
                        Some(range) => {
                            from = if backward { range.start } else { range.end };
                            found = Some(range);
                        }
                        None => {
                            found = None;
                            break;
                        }
                    }
                }
                let Some(range) = found else {
                    self.report_search_miss(ctx);
                    return;
                };
                // floor both endpoints: a stale-cache match (or a max()
                // against a mid-char start) must not park the cursor or the
                // anchor inside a multi-byte char (fuzz round 8)
                let range = crate::buffer::floor_to_char_boundary(ctx.buf, range.start)
                    ..crate::buffer::floor_to_char_boundary(ctx.buf, range.end);
                self.visual_anchor = Some(range.start);
                // cursor ON the last GRAPHEME of the match: `end - 1` bytes
                // would sit INSIDE a multi-byte final char (fuzz: a `中`
                // match parked the cursor mid-char), and prev_char_offset
                // would sit on a trailing combining mark
                self.cursor.offset = crate::buffer::prev_grapheme_offset(ctx.buf, range.end)
                    .unwrap_or(range.start)
                    .max(range.start);
                self.cursor.desired_col = None;
                if !matches!(self.mode, Mode::Visual { .. }) {
                    self.mode = Mode::Visual {
                        kind: crate::mode::VisualKind::Char,
                    };
                }
                self.marks.active_visual = Some((range.start, range.end));
                ctx.host
                    .scroll_to_line(ctx.buf.offset_to_line(self.cursor.offset));
                ctx.host.changed();
            }
            // <C-a> / <C-x>: increment/decrement the number at or after the
            // cursor (a count adds that many)
            NormalCmd::IncrementNumber | NormalCmd::DecrementNumber => {
                let count = self.take_total_count().max(1) as i64;
                let delta = if cmd == NormalCmd::IncrementNumber {
                    count
                } else {
                    -count
                };
                if !self.increment_number_at_cursor(ctx, delta) {
                    ctx.host.status_message("E18: Unexpected end of file");
                    self.note_bell(ctx);
                }
            }
            // <C-o> / <C-i>: walk the jumplist backwards/forwards. The list
            // behaves like browser history: a fresh jump discards the
            // forward entries (see record_jump).
            NormalCmd::JumpBackward | NormalCmd::JumpForward => {
                let backward = cmd == NormalCmd::JumpBackward;
                let count = self.take_total_count().max(1);
                for _ in 0..count {
                    let moved = if backward {
                        if self.jump_pos == 0 {
                            false
                        } else {
                            self.jump_pos -= 1;
                            true
                        }
                    } else if self.jump_pos + 1 < self.jumps.len() {
                        self.jump_pos += 1;
                        true
                    } else {
                        false
                    };
                    if !moved {
                        self.note_bell(ctx);
                        break;
                    }
                    self.land_cursor(
                        ctx.buf,
                        crate::buffer::floor_to_char_boundary(ctx.buf, self.jumps[self.jump_pos]),
                    );
                    ctx.host
                        .scroll_to_line(ctx.buf.offset_to_line(self.cursor.offset));
                }
                ctx.host.changed();
            }
            // gv: re-select the last visual range (its kind, too)
            NormalCmd::RestoreVisual => {
                if let Some((lo, hi, kind)) = self.marks.last_visual {
                    self.block_dollar = false;
                    // floor the anchor too (defensive: the stored span is
                    // refloored on every edit, but a host text swap between
                    // engines must not resurrect a mid-char offset)
                    self.visual_anchor = Some(crate::buffer::floor_to_char_boundary(
                        ctx.buf,
                        lo.min(ctx.buf.len()),
                    ));
                    // hi is the exclusive end; floor(hi-1) is the START of
                    // the last covered char, boundary-safe for multi-byte.
                    // clamp_cursor on top: the text may have SHRUNK under the
                    // stored range — a stale hi then points at/past a line
                    // terminator, and Esc from the restored selection left a
                    // normal-mode cursor parked on the `\n` (fuzz round 25)
                    // gv's cursor rule (9.1 oracle matrix, audit C12/C13):
                    // CHARWISE re-selection parks at the selection START
                    // (both directions — fresh oracle: `v3l<Esc>gv` and the
                    // reverse `vb<Esc>gv` both land on offset 0); LINEWISE
                    // and BLOCK re-selection keep the stored CURSOR end
                    // (`V$j<Esc>gv` re-lands on the carried column; block
                    // lands on its last row's cursor end). Floored onto the
                    // current text.
                    let stored = self.marks.last_visual_cursor.map(|c| {
                        crate::buffer::clamp_cursor(
                            ctx.buf,
                            crate::buffer::floor_to_char_boundary(ctx.buf, c),
                        )
                    });
                    if matches!(kind, crate::mode::VisualKind::Char) {
                        // vim's gv re-selects CHARWISE as a REVERSE
                        // selection: cursor on the start, anchor on the end
                        // (9.1 oracle matrix — both directions land the
                        // cursor on offset lo; the anchor keeps the span
                        // wide so `gv d` still operates)
                        self.cursor.offset = crate::buffer::clamp_cursor(ctx.buf, lo);
                        self.visual_anchor = Some(crate::buffer::clamp_cursor(
                            ctx.buf,
                            crate::buffer::floor_to_char_boundary(ctx.buf, hi.saturating_sub(1))
                                .min(ctx.buf.len()),
                        ));
                    } else {
                        self.cursor.offset = stored.unwrap_or_else(|| {
                            crate::buffer::clamp_cursor(
                                ctx.buf,
                                crate::buffer::floor_to_char_boundary(
                                    ctx.buf,
                                    hi.saturating_sub(1),
                                )
                                .min(ctx.buf.len()),
                            )
                        });
                    }
                    self.mode = Mode::Visual { kind };
                }
            }
            // ZZ / ZQ: the host owns persistence and window lifetime. Both
            // may close with unsaved changes (ZZ writes first, ZQ is :q!)
            NormalCmd::WriteQuit => {
                ctx.host.save();
                ctx.host.request_close_forced(true);
            }
            NormalCmd::QuitNoSave => {
                ctx.host.request_close_forced(true);
            }
            // C-e / C-y: scroll the VIEW `count` lines; the cursor only
            // follows when the scroll would push it out of the viewport
            NormalCmd::ScrollLines { down } => {
                let count = self.take_total_count().max(1);
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                let delta = if down { count as i32 } else { -(count as i32) };
                ctx.host.scroll_lines(delta);
                ctx.host.scroll_to_line(line);
            }
            // &: repeat the last :s on the current line — the STORED range
            // is dropped (vim 9.1 probe: `:1s/a/B/` + `+` + `&` substituted
            // on line 2, not the stored line 1) and so are the flags (`&`
            // has none of its own). substitute_without_flags does both
            // strips; a range typed on the replay itself (`:3,4&` is not
            // routed here — only the bare `&` key) does not exist.
            // g&: `:%s{sep}pat{sep}rep{sep}{flags}` — the stored command's
            // RANGE is dropped and its FLAGS kept (opposite of `&`, audit
            // E10)
            NormalCmd::RepeatSubstituteGlobal => match self.cmdline.last_substitute.clone() {
                Some(last) => {
                    let replay = Self::substitute_dropping_range_pub(&last);
                    let whole = (0usize, ctx.buf.last_line());
                    self.execute_substitute_ranged(ctx, &replay, whole)
                }
                None => {
                    ctx.host
                        .status_message("E33: No previous substitute regular expression");
                    self.note_bell(ctx);
                }
            },
            NormalCmd::RepeatSubstitute => match self.cmdline.last_substitute.clone() {
                Some(last) => {
                    let last = Self::strip_substitute_flags_for_repeat(&last);
                    self.execute_ex(ctx, &last)
                }
                None => {
                    // vim: E33 "No previous substitute regular expression"
                    ctx.host
                        .status_message("E33: No previous substitute regular expression");
                    self.note_bell(ctx);
                }
            },
        }
    }

    /// Visual-block `p`/`P`: a blockwise register replaces the block row by
    /// row; any other register's text is replicated onto every row.
    fn block_put_replace(&mut self, ctx: &mut Ctx) {
        self.block_put_replace_impl(ctx, false);
    }

    /// audit5 C-14: `P` in block visual deletes the selection into the
    /// blackhole and keeps the paste source registers untouched.
    fn block_put_replace_keep(&mut self, ctx: &mut Ctx) {
        self.block_put_replace_impl(ctx, true);
    }

    fn block_put_replace_impl(&mut self, ctx: &mut Ctx, keep_registers: bool) {
        let register = self.register.unwrap_or(crate::registers::UNNAMED);
        let Some(block) = ops::span_from_visual_block(self, ctx.buf) else {
            self.note_bell(ctx);
            return;
        };
        // PRE-edit block bounds for `gv` (see `pending_visual_marks`)
        self.pending_visual_marks = Some((
            block.first_start(),
            block.last_end(),
            crate::mode::VisualKind::Block,
        ));
        self.pending_visual_cursor = Some(self.cursor.offset);
        let Some(data) = self.regs().get_for_paste(register, ctx.host) else {
            self.failed_block_put(ctx, &block, register, keep_registers);
            return;
        };
        self.recording_blocked = true;
        // The deleted selection becomes the register content (vim's swap
        // idiom: `<C-v>jy` + `<C-v>jp` + another `p` pastes the JUST-DELETED
        // block back — 9.1 probe). The DELETED text goes to the unnamed
        // mirror / delete targets even when the PASTE came from an explicit
        // register (`"a` stays untouched — 9.1 probe `viw"ap` leaves "a").
        // Rows sliced BEFORE the deletions.
        // keep_registers (P): the replaced block goes to the blackhole —
        // nothing recorded, the paste source survives
        self.store_block_rows(
            ctx,
            &block.rows,
            if keep_registers { Some('_') } else { None },
        );
        self.begin_edit();
        let cursor_to = block.first_start();
        match data.kind {
            crate::registers::RegisterKind::Blockwise => {
                // plain split, no trailing-\n trim: an empty last block row
                // yields a legitimate trailing `\n` (see put_blockwise)
                let rows: Vec<&str> = data.text.split('\n').collect();
                // vim 9.1 probe: register rows beyond the selection land at
                // the block's left column on the EXISTING lines below the
                // selection, and only rows past the buffer's last line open
                // new ones (3-row register on a 2-row block → the third row
                // merges into the next line; at the buffer tail it becomes a
                // new padded line). The engine used to drop them.
                if rows.len() > block.rows.len() {
                    let below_first = block.first_line + block.rows.len();
                    let line_count = ctx.buf.line_count();
                    let extra_count = rows.len() - block.rows.len();
                    let merged = extra_count.min(line_count.saturating_sub(below_first));
                    let indent = " ".repeat(block.col_lo);
                    if extra_count > merged {
                        let mut extra = String::new();
                        for row in &rows[block.rows.len() + merged..] {
                            extra.push('\n');
                            extra.push_str(&indent);
                            extra.push_str(row);
                        }
                        // before the last line's newline (see put_blockwise)
                        let at = ctx.buf.line_end(line_count - 1);
                        self.edit_insert(ctx, at, &extra);
                    }
                    for j in (0..merged).rev() {
                        crate::ops::insert_block_row_at_column(
                            self,
                            ctx,
                            below_first + j,
                            block.col_lo,
                            self.options.tabstop.max(1),
                            rows[block.rows.len() + j],
                        );
                    }
                }
                for (i, range) in block.rows.iter().enumerate().rev() {
                    if range.is_empty() {
                        continue;
                    }
                    // a register with FEWER rows than the selection leaves the
                    // exhausted rows EMPTY — vim does not cycle or repeat the
                    // last row (9.1 probe: 2-row register on a 3-row block →
                    // the third row's covered span is just deleted)
                    let text = rows.get(i).copied().unwrap_or("");
                    self.edit_delete(ctx, range.clone());
                    if !text.is_empty() {
                        self.edit_insert(ctx, range.start, text);
                    }
                }
            }
            _ => {
                let adjusted = self.delete_block_rows(ctx, &block.rows);
                let text = data.text.trim_end_matches('\n');
                if !text.is_empty() {
                    for &offset in adjusted.iter().rev() {
                        self.edit_insert(ctx, offset, text);
                    }
                }
            }
        }
        self.land_cursor(ctx.buf, cursor_to);
        self.end_edit(ctx);
        self.bump(ctx);
        self.finish_visual_op(ctx);
    }

    /// Block-visual `p`/`P` with an EMPTY register: the same
    /// delete-then-fail shape as [`VimState::failed_visual_put`], with the
    /// block's own row slicing (9.1 oracle on `aa/bb/cc/dd`: `<C-v>jjp` →
    /// `a/b/c/dd`, cursor 1:1, `'<`/`'>` collapsed to 1:1..1:1, Normal mode;
    /// `<C-v>jj"=p` keeps the selection alive like the other specials).
    fn failed_block_put(
        &mut self,
        ctx: &mut Ctx,
        block: &ops::BlockSpan,
        register: char,
        keep_registers: bool,
    ) {
        self.record_put_as_delete();
        // the pre-edit stash would restore the bounds of the rows about to go
        self.pending_visual_marks = None;
        self.pending_visual_cursor = None;
        self.take_total_count();
        self.store_block_rows(
            ctx,
            &block.rows,
            if keep_registers {
                Some(crate::registers::BLACKHOLE)
            } else {
                None
            },
        );
        self.begin_edit();
        let _adjusted = self.delete_block_rows(ctx, &block.rows);
        self.end_edit(ctx);
        self.bump(ctx);
        self.report_failed_paste(ctx, register);
        self.land_cursor(ctx.buf, block.first_start());
        self.visual_put_empty_aftermath(ctx, VisualKind::Block, register);
        self.reset_pending();
    }

    pub(crate) fn execute_visual_cmd(&mut self, ctx: &mut Ctx, cmd: VisualCmd) {
        match cmd {
            VisualCmd::Exit => {
                self.exit_visual(ctx);
            }
            VisualCmd::ToggleKind { to } => {
                let current = match self.mode {
                    Mode::Visual { kind } => kind,
                    _ => return,
                };
                let target = match to {
                    'v' => VisualKind::Char,
                    'V' => VisualKind::Line,
                    _ => VisualKind::Block,
                };
                if current == target {
                    self.exit_visual(ctx);
                } else {
                    self.mode = Mode::Visual { kind: target };
                    // the block virtual-column state belongs to BLOCK mode:
                    // a kind round-trip (C-v→v→C-v) must re-derive the edges
                    // from the real cursor columns, not keep the stale ones
                    // (audit C1 — the stale col squeezed the rectangle)
                    if target == VisualKind::Block {
                        self.block_cursor_col = None;
                        self.block_anchor_vcol = None;
                    }
                }
            }
            VisualCmd::SwapEnds => {
                let Some((anchor, cursor, _)) = self.visual_selection() else {
                    return;
                };
                if matches!(
                    self.mode,
                    Mode::Visual {
                        kind: crate::mode::VisualKind::Block
                    }
                ) {
                    // `o` in a BLOCK swaps the ROW ends only, each corner
                    // keeping its own virtual column — the rectangle is the
                    // same after the swap (`:h v_o`; audit E1 — the old raw
                    // byte swap let a short line's clamped byte re-derive the
                    // column edges and shrink/move the rectangle)
                    let (a_line, c_line) = (
                        ctx.buf.offset_to_line(anchor),
                        ctx.buf.offset_to_line(cursor),
                    );
                    // block corners are VIRTUAL columns: TABs expand by
                    // 'tabstop' (the same rule as block D/C and g<C-a>)
                    let ts = self.options.tabstop.max(1);
                    let (a_col, c_col) = (
                        crate::buffer::display_column_with(ctx.buf, anchor, ts),
                        self.block_cursor_col.unwrap_or_else(|| {
                            crate::buffer::display_column_with(ctx.buf, cursor, ts)
                        }),
                    );
                    self.visual_anchor = Some(crate::buffer::offset_for_display_column_with(
                        ctx.buf, c_line, a_col, ts,
                    ));
                    self.cursor.offset =
                        crate::buffer::offset_for_display_column_with(ctx.buf, a_line, c_col, ts);
                    // the anchor lands CLAMPED on a short row — its virtual
                    // column must survive in the field or the next span read
                    // re-derives a narrower block (audit E1 case C)
                    self.block_anchor_vcol = Some(a_col);
                } else {
                    self.visual_anchor = Some(cursor);
                    self.cursor.offset = anchor;
                }
            }
            // O: in block mode the cursor moves to the other corner of the
            // block IN THE SAME LINE (`:h v_O`; three vim 9.1 probes agree:
            // anchor (0,0) cursor (1,2) → cursor (1,0) + anchor (0,2), i.e.
            // cursor keeps its ROW and takes the block's other COLUMN edge,
            // the anchor mirrors it so the rectangle is unchanged — the
            // round-8 tests had this backwards from a misread probe). On a
            // single-row block this is a real horizontal move (cursor
            // (0,2) → (0,0)), not a no-op. In char/line visual O is vim's
            // synonym of `o`.
            VisualCmd::SwapEndsKeepCol => {
                let is_block = matches!(
                    self.mode,
                    Mode::Visual {
                        kind: crate::mode::VisualKind::Block
                    }
                );
                let Some((anchor, cursor, _)) = self.visual_selection() else {
                    return;
                };
                if !is_block {
                    // char/line visual: O is vim's synonym of `o` (probe 9.1:
                    // `vllO` and `VjO` both mirror the ends, no bell)
                    self.visual_anchor = Some(cursor);
                    self.cursor.offset = anchor;
                    return;
                }
                let (a_line, c_line) = (
                    ctx.buf.offset_to_line(anchor),
                    ctx.buf.offset_to_line(cursor),
                );
                // block edges are VIRTUAL columns (TABs expand by 'tabstop');
                // a ts=1 read lands the swapped corner on the wrong char in a
                // tab-indented row (same family as the block D/C/g<C-a> pins)
                let ts = self.options.tabstop.max(1);
                let (a_col, c_col) = (
                    crate::buffer::display_column_with(ctx.buf, anchor, ts),
                    self.block_cursor_col
                        .unwrap_or_else(|| crate::buffer::display_column_with(ctx.buf, cursor, ts)),
                );
                self.visual_anchor = Some(crate::buffer::offset_for_display_column_with(
                    ctx.buf, a_line, c_col, ts,
                ));
                self.cursor.offset =
                    crate::buffer::offset_for_display_column_with(ctx.buf, c_line, a_col, ts);
                // the moving edge's virtual column MUST follow the cursor to
                // its new corner — the stale value re-widened/narrowed the
                // rectangle on the next span read (audit E2)
                self.block_cursor_col = Some(a_col);
                self.block_anchor_vcol = Some(c_col);
                self.cursor.desired_col = None;
            }
            VisualCmd::InsertAtSelection { append } => {
                // v/V's I/A: one insert at the selection's start row (I) /
                // one append at the selection end (A), then Normal — the
                // per-row replication is block-mode only (audit5 C-11/C-12;
                // oracle VjI-<Esc> → "-aa, VjA-<Esc> → aa,-bb)
                let Some((anchor, cursor, kind)) = self.visual_selection() else {
                    return;
                };
                let (lo, hi) = (anchor.min(cursor), anchor.max(cursor));
                // append lands at the LIVE CURSOR end (2026-10-09 oracle:
                // V+A inserts at the cursor's own position — line-kind
                // cursor sits at the last line's start, giving "-bb"; v+A
                // appends after the highlighted char)
                let pos = if append {
                    match kind {
                        // the line-kind visual cursor is clamped ON the last
                        // char — the oracle's landing (start of that line)
                        // is the line's own start
                        crate::mode::VisualKind::Line => ctx
                            .buf
                            .line_start(ctx.buf.offset_to_line(self.cursor.offset)),
                        _ => crate::buffer::next_grapheme_offset(ctx.buf, hi).unwrap_or(hi),
                    }
                } else {
                    match kind {
                        crate::mode::VisualKind::Line => {
                            ctx.buf.first_non_blank(ctx.buf.offset_to_line(lo))
                        }
                        _ => lo,
                    }
                };
                // Resolve the selection BY HAND instead of `exit_visual`:
                // exit_visual ends with discard_change_record, which would
                // wipe the pipeline's recording of the visual keys — and
                // vim's `.` replays [v…, I/A, text, Esc] WHOLESALE (PTY
                // oracle: `viwIhi<Esc>w.` → "hione hitwo three", `VjI-<Esc>j.`
                // re-inserts the dash on the next line; the same audit-D11
                // model the block-mode I/A path already implements). Marks +
                // live-range drop mirror exit_visual; the mode switch to
                // Insert happens in start_insert below.
                if let Some((blo, bhi, bkind)) = self.clamped_visual_bounds(ctx.buf) {
                    let end = if matches!(bkind, crate::mode::VisualKind::Line) {
                        let last = ctx.buf.offset_to_line(bhi);
                        ctx.buf.line_range(last).end
                    } else {
                        ctx.buf.next_char_offset(bhi).unwrap_or(bhi)
                    };
                    self.marks.last_visual = Some((blo, end, bkind));
                    self.marks.last_visual_cursor = Some(self.cursor.offset);
                }
                self.visual_anchor = None;
                self.marks.active_visual = None;
                self.block_dollar = false;
                self.block_cursor_col = None;
                self.block_anchor_vcol = None;
                self.cursor.offset = pos;
                self.cursor.desired_col = None;
                // the position is already exact — plain Insert (an
                // AppendLineEnd here would re-park the cursor at the line
                // end and undo the landing above)
                self.start_insert(ctx, InsertKind::Insert);
            }
            VisualCmd::PutReplaceKeep => {
                // nv_put_opt's keep_registers = (cmdchar == 'P'): the replaced
                // selection is DELETED (blackhole — nothing recorded), the
                // paste source survives untouched (audit5 C-13/C-14)
                if matches!(
                    self.mode,
                    Mode::Visual {
                        kind: crate::mode::VisualKind::Block
                    }
                ) {
                    self.block_put_replace_keep(ctx);
                    return;
                }
                let register = self.register.unwrap_or(crate::registers::UNNAMED);
                let Some(span) = ops::span_from_visual(self, ctx.buf) else {
                    return;
                };
                let kind = match self.mode {
                    Mode::Visual { kind } => kind,
                    _ => crate::mode::VisualKind::Char,
                };
                let Some(stashed) = self.regs().get_for_paste(register, ctx.host) else {
                    // the delete already ran before do_put discovered the
                    // register was empty — `P` keeps that delete (to the
                    // blackhole) and only skips the paste
                    self.failed_visual_put(ctx, &span, kind, register, true);
                    return;
                };
                self.begin_edit();
                // blackhole delete: no register side effects at all
                let _ = std::mem::take(&mut self.use_reg_one);
                let saved_register = self.register;
                self.register = Some('_');
                ops::delete_span(self, ctx, &span, Some('_'));
                self.register = saved_register;
                let (put_lo, put_len) = {
                    let data = stashed;
                    let repeated = crate::registers::clamped_repeat(
                        &data.text,
                        self.take_total_count().max(1),
                    );
                    if data.kind == crate::registers::RegisterKind::Linewise {
                        let text = crate::registers::ensure_linewise_terminator(repeated);
                        let at = ctx.buf.line_start(ctx.buf.offset_to_line(span.start));
                        self.edit_insert(ctx, at, &text);
                        self.cursor.offset = ctx.buf.first_non_blank(ctx.buf.offset_to_line(at));
                        (at, text.len())
                    } else {
                        let at = span.start.min(ctx.buf.len());
                        self.edit_insert(ctx, at, &repeated);
                        let end = at + repeated.len();
                        // a MULTILINE charwise paste parks on the FIRST pasted
                        // character (do_put MCHAR multi-line arm restores
                        // b_op_start — vim 9.1 `Gviwp` lands on (3,1)); a
                        // single-line paste stays on the last pasted char.
                        self.cursor.offset = if repeated.contains('\n') {
                            crate::buffer::clamp_cursor(ctx.buf, at)
                        } else {
                            crate::buffer::prev_grapheme_offset(ctx.buf, end).unwrap_or(at)
                        };
                        (at, repeated.len())
                    }
                };
                self.end_edit(ctx);
                self.bump(ctx);
                self.cursor.desired_col = None;
                // visual ends, and `gv` reselects the pasted text (vim 9.1 —
                // see finish_visual_put); `P` used to leave Visual active
                self.finish_visual_put(ctx, kind, put_lo, put_len);
            }
            VisualCmd::PutReplace => {
                if matches!(
                    self.mode,
                    Mode::Visual {
                        kind: crate::mode::VisualKind::Block
                    }
                ) {
                    self.block_put_replace(ctx);
                    return;
                }
                let register = self.register.unwrap_or(crate::registers::UNNAMED);
                let Some(span) = ops::span_from_visual(self, ctx.buf) else {
                    return;
                };
                let kind = match self.mode {
                    Mode::Visual { kind } => kind,
                    _ => crate::mode::VisualKind::Char,
                };
                let Some(stashed) = self.regs().get_for_paste(register, ctx.host) else {
                    // nv_put_opt deletes the selection BEFORE do_put looks at
                    // the register, so an empty one still costs the text
                    self.failed_visual_put(ctx, &span, kind, register, false);
                    return;
                };
                // the deleted selection goes to the UNNAMED mirror / delete
                // targets (vim 9.1 probe: `viw"ap` leaves register `a` with
                // its previous content and puts the replaced text in `"`).
                // Passing the paste register here used to overwrite it.
                self.begin_edit();
                ops::delete_span(self, ctx, &span, None);
                // visual `p` with a count repeats the register; the byte
                // ceiling keeps `99999999p` from allocating register × count
                let data = stashed;
                let repeated =
                    crate::registers::clamped_repeat(&data.text, self.take_total_count().max(1));
                let (put_lo, put_len) = if data.kind == crate::registers::RegisterKind::Linewise {
                    let text = crate::registers::ensure_linewise_terminator(repeated);
                    // A LINEWISE selection pastes at the start of the line
                    // where the selection began — NOT at the post-delete
                    // cursor: delete_span parks it on the surviving line's
                    // first non-blank, and inserting there shreds that line
                    // (vim 9.1 probe: `Vp` with "XY" over ['abc'] when
                    // ' ghi' survives → ['XY', ' ghi', …], indent intact).
                    // span_from_visual clamps a Line-kind span.start to its
                    // line start; the murky charwise-selection case keeps
                    // the cursor anchor (documented divergence).
                    let at = if span.linewise {
                        span.start.min(ctx.buf.len())
                    } else {
                        self.cursor.offset
                    };
                    self.edit_insert(ctx, at, &text);
                    self.cursor.offset = ctx.buf.first_non_blank(ctx.buf.offset_to_line(at));
                    (at, text.len())
                } else if span.linewise {
                    // a CHARWISE register replacing a LINEWISE
                    // selection: the text becomes the line(s)
                    // themselves (vim: "aaa" over line 2 → one "aaa"
                    // line, ccc intact — audit G5; the old raw insert
                    // glued the following line onto the pasted text)
                    let text = crate::registers::ensure_linewise_terminator(repeated);
                    let at = span.start.min(ctx.buf.len());
                    self.edit_insert(ctx, at, &text);
                    self.cursor.offset = ctx.buf.first_non_blank(ctx.buf.offset_to_line(at));
                    (at, text.len())
                } else {
                    // The insert position takes the delete region's true
                    // start, not cursor.offset: delete_span parks the
                    // cursor via clamp_cursor, and clamp has "parking"
                    // semantics (an offset at the line end is pulled back
                    // onto the last char) — when span.start sits exactly at
                    // the line end (selection hugging EOL, e.g. v$) the
                    // paste would land BEFORE the EOL char, leaving that
                    // char after the pasted text instead
                    let at = span.start.min(ctx.buf.len());
                    self.edit_insert(ctx, at, &repeated);
                    // cursor on the last pasted GRAPHEME start — byte - 1
                    // sits inside a multi-byte character, prev_char_offset
                    // sits on a trailing combining mark. A MULTILINE
                    // charwise paste instead parks on the FIRST pasted
                    // character (do_put MCHAR multi-line arm — vim 9.1
                    // `Gviwp` lands on (3,1) = byte 4).
                    let end = at + repeated.len();
                    self.cursor.offset = if repeated.contains('\n') {
                        crate::buffer::clamp_cursor(ctx.buf, at)
                    } else {
                        crate::buffer::prev_grapheme_offset(ctx.buf, end).unwrap_or(at)
                    };
                    (at, repeated.len())
                };
                self.end_edit(ctx);
                self.bump(ctx);
                // nv_put_opt rewrites `gv` to the just-put text and do_put
                // ends visual mode — see finish_visual_put
                self.finish_visual_put(ctx, kind, put_lo, put_len);
            }
            // `g C-a`: sequential increment — line i gets +count+i (oracle:
            // three `1`s → 2/3/4 at count 1; audit K1)
            VisualCmd::IncrementNumber | VisualCmd::DecrementNumber => {
                // `{Visual}C-a`/`C-x` are NON-sequential: every covered line
                // gets the same `count * delta` (`:h v_CTRL-A`; 9.1 oracle
                // `VjC-a` on three `1`s → `2/2/2`).
                let positive = cmd == VisualCmd::IncrementNumber;
                let gen = self.edit_generation;
                self.begin_edit();
                self.visual_increment(ctx, positive);
                self.end_edit(ctx);
                self.bump_if_edited(ctx, gen);
            }
            VisualCmd::SequentialIncrement => {
                // in BLOCK mode the block's column window bounds both the
                // rows and the columns that may increment (audit C4 — the
                // old span was a diagonal charwise slice and whole rows
                // outside the block got incremented)
                let block_window = self.visual_selection().and_then(|(_a, _c, _)| {
                    if !matches!(
                        self.mode,
                        Mode::Visual {
                            kind: VisualKind::Block
                        }
                    ) {
                        return None;
                    }
                    let block = ops::span_from_visual_block(self, ctx.buf)?;
                    Some((
                        block.first_line,
                        block.rows.len(),
                        block.col_lo,
                        block.col_hi,
                    ))
                });
                // BLOCK mode iterates the block's own rows (the diagonal
                // charwise span says nothing useful here)
                let (first, last) = if let Some((first_line, row_count, _, _)) = block_window {
                    (first_line, first_line + row_count - 1)
                } else {
                    let Some(span) = ops::span_from_visual(self, ctx.buf) else {
                        self.note_bell(ctx);
                        return;
                    };
                    (
                        ctx.buf.offset_to_line(span.start),
                        ops::last_line_of_span(ctx.buf, &span),
                    )
                };
                let base = self.take_total_count().max(1);
                let gen = self.edit_generation;
                self.begin_edit();
                for (i, line) in (first..=last).enumerate() {
                    // audit C3: row i gets +count*(i+1) — the count
                    // MULTIPLIES per row (the old `base + i` ignored the
                    // count for i > 0)
                    let delta = crate::state::number::NumberDelta::new(
                        true,
                        base.saturating_mul(i + 1) as u64,
                    )
                    .signed(false);
                    if let Some((first_line, row_count, col_lo, col_hi)) = block_window {
                        // block g C-a: only the rows the block covers, and
                        // only numbers whose digits lie inside the column
                        // window
                        if line < first_line || line >= first_line + row_count {
                            continue;
                        }
                        // find a digit run whose start column lies inside
                        // the block's column window (a number straddling the
                        // left edge counts — its digits are IN the block)
                        let ls = ctx.buf.line_start(line);
                        let le = ctx.buf.line_end(line);
                        let mut found: Option<usize> = None;
                        let mut probe = ls;
                        while probe < le {
                            let col = crate::buffer::display_column_with(
                                ctx.buf,
                                probe,
                                self.options.tabstop,
                            );
                            if col >= col_hi {
                                break;
                            }
                            if col >= col_lo
                                && ctx.buf.char_at(probe).is_some_and(|c| c.is_ascii_digit())
                            {
                                found = Some(probe);
                                break;
                            }
                            probe += ctx.buf.char_at(probe).map(|c| c.len_utf8()).unwrap_or(1);
                        }
                        if let Some(at) = found {
                            self.cursor.offset = at;
                            self.increment_number_at_cursor(ctx, delta);
                        }
                        continue;
                    }
                    self.cursor.offset = ctx.buf.line_start(line);
                    self.increment_number_at_cursor(ctx, delta);
                }
                self.end_edit(ctx);
                self.bump_if_edited(ctx, gen);
                self.reset_pending();
                if matches!(self.mode, Mode::Visual { .. }) {
                    self.finish_visual_op(ctx);
                }
            }
            VisualCmd::Join { literal } => {
                let Some(span) = ops::span_from_visual(self, ctx.buf) else {
                    return;
                };
                // vim's visual `J` ignores the typed count: the join length
                // is the SELECTED line count (do_pending_operator sets
                // oap->line_count from the selection; OP_JOIN only clamps
                // `< 2 → 2`, cap->count0 is not consulted). 9.1 oracle:
                // `VjJ` and `Vj3J` both give "a b\nc\nd" on "a\nb\nc\nd".
                let _ = self.take_total_count();
                let (first, last) = span.lines(ctx.buf);
                let requested = last - first + 1;
                self.begin_edit();
                self.cursor.offset = span.start;
                let performed = ops::join_lines(self, ctx, requested, literal);
                self.end_edit(ctx);
                self.bump(ctx);
                // a selection/count reaching past the buffer's last line
                // leaves joins undone — vim beeps
                if performed < requested.max(2) - 1 {
                    self.note_bell(ctx);
                }
                self.finish_visual_op(ctx);
            }
            // `r{char}` waits for its argument: the replacement is applied
            // in `complete_char_arg`'s VisualReplace arm
            VisualCmd::ReplaceChar => {}
            // Y / D / X / C / S: vim's LINEWISE visual spellings (9.1
            // probes: `vlD` deletes the covered line whole, `vlY` yanks it
            // linewise, `vlC`/`vlS` linewise-change it). The covered-lines
            // span replaces the charwise selection; everything else runs
            // the standard operator path.
            VisualCmd::LinewiseOp(op) => {
                let Some(span) = ops::span_from_visual(self, ctx.buf) else {
                    return;
                };
                let (first, last) = span.lines(ctx.buf);
                let line_span = ops::OpSpan {
                    start: ctx.buf.line_start(first),
                    end: ctx.buf.line_range(last).end,
                    linewise: true,
                };
                // PRE-edit bounds for `gv` — every op (see
                // `pending_visual_marks`); `c` hands the same stash to
                // `exit_insert`, the rest consume it in `finish_visual_op`
                let kind = match self.mode {
                    Mode::Visual { kind } => kind,
                    _ => crate::mode::VisualKind::Char,
                };
                self.pending_visual_marks = Some((line_span.start, line_span.end, kind));
                self.pending_visual_cursor = Some(self.cursor.offset);
                let count = self.take_total_count();
                let gen_before = self.edit_generation;
                self.begin_edit();
                if count > 1 && matches!(op, Operator::IndentLeft | Operator::IndentRight) {
                    for _ in 0..count {
                        for line in first..=last {
                            ops::shift_line(self, ctx, line, matches!(op, Operator::IndentRight));
                        }
                    }
                } else {
                    ops::apply(self, ctx, op, &line_span, self.register);
                }
                if self.insert_session.is_none() {
                    self.end_edit(ctx);
                }
                self.bump_if_edited(ctx, gen_before);
                self.reset_pending();
                if matches!(self.mode, Mode::Visual { .. }) {
                    self.finish_visual_op(ctx);
                }
            }
            // zz / zt / zb: report the anchored scroll and KEEP the
            // selection — vim scrolls without leaving visual mode
            VisualCmd::Scroll(anchor) => {
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                ctx.host.scroll_to_line_anchored(line, anchor);
            }
        }
    }

    /// `start_insert` places the cursor per `InsertKind` then begins a session.
    pub(crate) fn start_insert(&mut self, ctx: &mut Ctx, kind: InsertKind) {
        match kind {
            InsertKind::Insert | InsertKind::Change | InsertKind::Replace => {}
            InsertKind::Append => {
                if !ctx.buf.at_line_end(self.cursor.offset) {
                    self.cursor.offset =
                        crate::buffer::next_grapheme_offset(ctx.buf, self.cursor.offset)
                            .unwrap_or(self.cursor.offset);
                }
            }
            InsertKind::InsertFirstNonBlank => {
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                if ctx.buf.line_is_blank(line) {
                    // all-blank line: vim's `I` types AFTER the blanks (`"   "
                    // + IZ → "   Z"`, vim 9.1) — at the line end, not before
                    // the last space where `^` parks the block cursor
                    self.cursor.offset = ctx.buf.line_end(line);
                } else {
                    self.cursor.offset = ctx.buf.first_non_blank(line);
                }
            }
            InsertKind::AppendLineEnd => {
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                self.cursor.offset = ctx.buf.line_end(line);
            }
            InsertKind::InsertAtColumnZero => {
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                self.cursor.offset = ctx.buf.line_start(line);
            }
            InsertKind::LastInsertExit => {
                if let Some(off) = self.marks.last_insert_exit {
                    self.cursor.offset = crate::buffer::floor_to_char_boundary(ctx.buf, off);
                }
            }
            InsertKind::OpenLine { below } => {
                // open the undo group BEFORE mutating, so the snapshot the
                // host takes can actually undo the inserted line
                self.begin_edit();
                let line = ctx.buf.offset_to_line(self.cursor.offset);
                let line_start = ctx.buf.line_start(line);
                // copy the line's indent VERBATIM (tabs stay tabs; the old
                // " ".repeat(indent) silently retabbed tab-indented files) —
                // gated on 'autoindent' like vim (`:set noai` + `o` starts
                // the line at column 0)
                let indent_str = if self.options.autoindent {
                    let (indent, _) = ctx.buf.line_indent(line);
                    ctx.buf.slice(line_start..line_start + indent)
                } else {
                    String::new()
                };
                if below {
                    let at = ctx.buf.line_end(line);
                    self.edit_insert(ctx, at, &format!("\n{indent_str}"));
                    self.cursor.offset = at + 1 + indent_str.len();
                } else {
                    let at = ctx.buf.line_start(line);
                    self.edit_insert(ctx, at, &format!("{indent_str}\n"));
                    self.cursor.offset = at + indent_str.len();
                }
                // the opened line is a change even before typing (`o` + Esc
                // still created a line): record it for `.`/`g;`
                self.bump(ctx);
            }
        }
        self.begin_insert(kind);
        if kind == InsertKind::Replace {
            self.replace_overwritten.clear();
        }
        // the opened line's indent is pure autoindent: while nothing is
        // typed on it, Esc/CR/BS may strip it (see `insert_did_ai`). Set
        // AFTER `begin_insert` — the session start clears the flag, and the
        // opened indent must survive that clear.
        if matches!(kind, InsertKind::OpenLine { .. }) {
            self.insert_did_ai = true;
        }
    }

    // ---- char-argument commands -------------------------------------------------

    /// The `char_arg_cmd` set by the command table is completed here: the
    /// next key supplies the argument (a register name for `@`/`q`, a mark
    /// for `` ` ``/`'`/`m`, a replacement char for `r`). Esc cancels the
    /// whole pending command; any other non-printable key cancels it too
    /// with a bell — vim's PTY probe (round 19): an arrow during `r`'s wait
    /// aborts the replace and the NEXT key runs as a fresh command, exactly
    /// this shape (the comment used to claim "still waiting", which the code
    /// never did).
    /// Shared tail of the `f`/`t`/`F`/`T` and `'`/`` ` `` arms (they were
    /// character-for-character copies): under an operator the motion is the
    /// SPAN target, without one it is a plain jump. Returns false when the
    /// motion failed (bell + reset done; the arm must early-return).
    fn char_arg_motion_jump(&mut self, ctx: &mut Ctx, motion: Motion) -> bool {
        let count = self.take_total_count();
        if self.op.is_some() {
            let result = motion.target(self, ctx, count);
            if !result.moved {
                // a failed `f`/`t`/mark jump is a HARD failure (audit D2 —
                // aborts a running replay)
                self.fail_replay(ctx);
                self.reset_pending();
                return false;
            }
            let span = ops::span_from_motion(self, ctx.buf, motion, result, count, self.op);
            self.complete_operator_with_span(ctx, span);
        } else if !self.goto_motion(ctx, motion, count) {
            self.fail_replay(ctx);
        }
        true
    }

    fn complete_char_arg(&mut self, ctx: &mut Ctx, key: Key) -> ProcessOutcome {
        let Some(cmd) = self.char_arg_cmd.take() else {
            return ProcessOutcome::Consumed;
        };
        if key == Key::escape() || key == Key::ctrl_char('[') {
            self.reset_pending();
            return ProcessOutcome::Consumed;
        }
        // `r<C-E>` / `r<C-Y>` take the replacement char from the line
        // below/above at the same column (`:h r`; `10r<C-E>` copies 10
        // characters from the line below).
        if cmd == CharArgCmd::Replace && (key == Key::ctrl_char('e') || key == Key::ctrl_char('y'))
        {
            let count = self.take_total_count();
            let gen = self.edit_generation;
            self.begin_edit();
            let done =
                ops::replace_chars_from_neighbor(self, ctx, key == Key::ctrl_char('e'), count);
            self.end_edit(ctx);
            if done {
                self.bump_if_edited(ctx, gen);
            } else {
                self.note_bell(ctx);
            }
            self.char_arg = None;
            self.end_command(ctx);
            return ProcessOutcome::Consumed;
        }
        // <CR> carries a printable meaning ONLY for the replace commands:
        // `r<CR>` splits the line with the replacement break (vim probe) and
        // visual `r<CR>` replaces every selected char with a break (PTY
        // probe: `vllr<CR>` on "abcdef" → three empty lines + "def"). Every
        // other char-argument command treats Enter as a failed argument —
        // vim's `f<CR>`/`m<CR>`/`'<CR>` do not act, and a FAILED `f<CR>`
        // must not overwrite `last_find`, or the next `;` would re-search
        // for the newline instead of the last find's char.
        // (`r<C-E>` / `r<C-Y>` above take the replacement char from the
        // neighboring line at the same column — `:h r`.)
        let c = if key == Key::enter()
            && matches!(cmd, CharArgCmd::Replace | CharArgCmd::VisualReplace)
        {
            '\n'
        } else if let Some(c) = key.printable_char() {
            c
        } else {
            self.reset_pending();
            self.note_bell(ctx);
            return ProcessOutcome::Consumed;
        };
        self.char_arg = Some(c);
        match cmd {
            CharArgCmd::Find { forward, till } => {
                self.last_find = Some((c, forward, till));
                if !self.char_arg_motion_jump(ctx, Motion::FindChar { forward, till }) {
                    return ProcessOutcome::Consumed;
                }
            }
            CharArgCmd::Replace => {
                let count = self.take_total_count();
                let gen = self.edit_generation;
                self.begin_edit();
                let done = ops::replace_chars(self, ctx, c, count);
                self.end_edit(ctx);
                if done {
                    self.bump_if_edited(ctx, gen);
                } else {
                    // a cancelled `r` (count past line end, empty line) is
                    // vim's bell, not silence — audit L1/L2
                    self.note_bell(ctx);
                }
            }
            CharArgCmd::VisualReplace => {
                // Visual `r{char}`: replace every selected char (the visual
                // op path exits visual mode + commits the change record).
                // Stash the PRE-edit bounds for `gv` (see
                // `pending_visual_marks`)
                if let Some((lo, hi, kind)) = self.clamped_visual_bounds(ctx.buf) {
                    let end = ctx.buf.next_char_offset(hi).unwrap_or(hi);
                    self.pending_visual_marks = Some((lo, end, kind));
                }
                let gen = self.edit_generation;
                self.begin_edit();
                ops::visual_replace(self, ctx, c);
                self.end_edit(ctx);
                self.bump_if_edited(ctx, gen);
                self.reset_pending();
                if matches!(self.mode, Mode::Visual { .. }) {
                    self.finish_visual_op(ctx);
                }
            }
            CharArgCmd::MarkSet => {
                self.marks.set(c, self.cursor.offset);
            }
            CharArgCmd::MacroRecord => {
                // starting `q{reg}`; the stop is handled in execute_command.
                // vim accepts `q{0-9a-zA-Z"}` — `q"` records into the UNNAMED
                // register slot so `@"` can replay it (audit D8; a stray
                // non-alphanumeric key still beeps and stays idle). The count
                // before `q` is dropped too.
                if !c.is_ascii_alphanumeric() && c != '"' {
                    self.char_arg = None;
                    self.reset_pending();
                    self.note_bell(ctx);
                    return ProcessOutcome::Consumed;
                }
                // `qA` APPENDS to register a's recording (vim): the capture
                // starts from the register's existing steps and lands back
                // in the lowercase slot on stop
                let slot = if c == '"' { c } else { c.to_ascii_lowercase() };
                let seed = if c.is_ascii_uppercase() {
                    self.macro_table().get(&slot).cloned().unwrap_or_default()
                } else {
                    Vec::new()
                };
                self.macro_capture = Some((slot, seed));
            }
            CharArgCmd::MacroPlay => {
                // nv_at records ANY register name as the "last played" one —
                // including ':' (a `@:` then `@@` repeats the Ex command
                // line; audit E-C-13). Resolve the register FIRST so both the
                // explicit `@:` and a later `@@` reach the same Ex arm.
                let reg = if c == '@' {
                    self.last_macro_played
                } else {
                    Some(c)
                };
                if reg == Some(':') {
                    // `@:` repeats the last executed Ex command line, [count]
                    // times (audit D3 — the count was ignored)
                    let count = self.take_total_count().max(1);
                    self.last_macro_played = Some(':');
                    match self.cmdline.last_command.clone() {
                        Some(line) => {
                            for _ in 0..count {
                                self.execute_ex(ctx, &line);
                            }
                        }
                        None => self.note_bell(ctx),
                    }
                    self.char_arg = None;
                    self.end_command(ctx);
                    return ProcessOutcome::Consumed;
                }
                // the register is the SOURCE OF TRUTH for a-z once it was
                // written after the recording (audit D4 — vim's macros ARE
                // registers): `"ayy` replaces `@a`, and `qax` round-trips
                // through `"ap`. A register the macro recorder has synced
                // plays from the LOSSLESS key cache (named keys / Ex steps
                // survive the round trip).
                if let Some(r) = reg {
                    if r.is_ascii_lowercase() {
                        let gen = self.regs().write_gen;
                        let synced = self.macro_sync_gen.get(&r) == Some(&gen);
                        if !synced {
                            let named = self.regs().named_text(r);
                            match named {
                                Some(data) => {
                                    let steps = Self::macro_text_to_steps(&data);
                                    self.macro_table().insert(r, steps);
                                    self.macro_sync_gen.insert(r, gen);
                                }
                                None => {
                                    self.macro_table().remove(&r);
                                }
                            }
                        }
                    }
                }
                match reg.and_then(|r| self.macro_table().get(&r).map(|keys| (r, keys.clone()))) {
                    Some((r, keys)) => {
                        // remember the RESOLVED register: for `@@` the pressed
                        // key is '@' itself, which is not a stored macro
                        self.last_macro_played = Some(r);
                        let count = self.take_total_count().max(1);
                        // macro keys replay as typed input: recording stays
                        // live so the LAST change inside the macro becomes
                        // `last_change` (`.` after `@a` repeats it — vim 9.1)
                        self.begin_replay();
                        self.replay_records = true;
                        self.reg_executing = Some(r);
                        self.enqueue_replay(&keys, count);
                    }
                    None => ctx.host.bell(),
                }
            }
            CharArgCmd::JumpMark { linewise } => {
                // Under an operator the mark jump is the SPAN target (`d'a`
                // linewise-deletes through the mark's line, `d`a` charwise
                // cursor..mark — direction-independent, vim 9.1 probes);
                // without one it is a plain jump.
                // An unset mark gets vim's message channel, not just a bare
                // bell (`:h mark-motions`: "E20: Mark 'a not set" — same text
                // the Ex range parser reports for `:'a`).
                if self.marks.resolve(c, ctx.buf).is_none() {
                    ctx.host.status_message(&format!("E20: Mark '{c} not set"));
                }
                if !self.char_arg_motion_jump(ctx, Motion::MarkJump { linewise }) {
                    return ProcessOutcome::Consumed;
                }
            }
        }
        self.char_arg = None;
        self.end_command(ctx);
        ProcessOutcome::Consumed
    }
}
