//! Registers: `"a`-`"z`, the unnamed register, the yank register `"0`,
//! the numbered delete ring `"1`-`"9`, the small-delete register `"-`,
//! the clipboard registers `"+`/`"*` and the blackhole `"_`.

use crate::host::VimHost;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterKind {
    Charwise,
    Linewise,
    /// Visual-block text: rows stored `\n`-separated, each row's byte length
    /// decided at put time by the block's columns (`:h blockwise-register`).
    Blockwise,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Register {
    pub text: String,
    pub kind: RegisterKind,
}

/// The register file. `"x` reads/writes register `x`; the unnamed register is
/// the register named `"` itself and mirrors every YANK/DELETE write (vim
/// semantics). The special slots — search, last-insert, last-command,
/// expression — deliberately bypass the mirror (each writer documents it).
#[derive(Clone, Debug, Default)]
pub struct Registers {
    /// Bumped on EVERY register write (audit D4): the macro player compares
    /// it against its per-register sync mark to notice `"ayy`-style
    /// overwrites without losing unserializable recorded keys.
    pub(crate) write_gen: u64,
    named: HashMap<char, Register>,
    /// Last written register for unnamed access.
    last: Option<Register>,
}

pub const UNNAMED: char = '"';
pub const BLACKHOLE: char = '_';
pub const CLIPBOARD: char = '+';
/// `"*` — vim's other system-clipboard register. The host exposes one
/// clipboard, so the engine aliases both spellings onto it.
pub const SELECTION: char = '*';
pub const SMALL_DELETE: char = '-';
pub const YANK: char = '0';
/// `".` — the last inserted text (audit D1)
pub const LAST_INSERT: char = '.';
/// `":` — the last Ex command line (audit D3)
pub const LAST_COMMAND: char = ':';
/// `"=` — the expression register result (audit C9). The prompt evaluates a
/// constant arithmetic expression; the decimal result pastes charwise.
pub const EXPRESSION: char = '=';

/// The registers vim RESOLVES at paste time instead of reading a stored slot:
/// `"%`/`"#` from the file names, `":`/`"/` from the command and search
/// history, `".` from the last insert, `"=` from the prompt. None of them is a
/// legal yank/delete TARGET (`"%dd`/`".dd`/`":dd`/`"/dd` all raise E354 and
/// leave the buffer untouched; vim 9.1 also shows that an intervening motion
/// like `".j` ENDS the prefix, so a LATER `dd` deletes normally — the engine
/// gets that from `end_command` clearing the register after every command).
///
/// `=` is refused as a write TARGET because it is COMPUTED, not because the
/// engine lacks an evaluator. The blackhole `"_`, the clipboard `"+`/`"*`, the
/// small-delete `"-`, the alternate file `"#` and the unnamed `""` are
/// deliberately NOT listed: vim writes through them (`"#yy` even aliases to
/// `"0`), and their special behavior lives in the store funnels rather than in
/// a rejection.
const READ_ONLY_SPECIALS: &[char] = &[LAST_INSERT, LAST_COMMAND, EXPRESSION, '%', '/'];

/// Whether `name` may be the TARGET of a yank/delete write.
pub fn is_write_valid(name: char) -> bool {
    !READ_ONLY_SPECIALS.contains(&name)
}

/// Whether a register name may be NAMED AT ALL, by a `"{reg}` prefix or an Ex
/// `:put`/`:yank`/`:delete` argument. vim's single owner is the reading branch
/// of `valid_yank_reg(regname, writing)` (register.c): alphanumerics (covering
/// `a`-`z`, the uppercase append forms, and the numbered ring), the read-only
/// specials, then the unnamed/blackhole/clipboard/small-delete set. Anything
/// else is E354 "Invalid register name" — vim does NOT silently alias an
/// unknown name to unnamed, so unusual characters (backtick, comma, paren, a
/// non-ASCII letter) must never reach a paste path. Ex argument parsers use
/// this to decide where a packed register token ends: a name outside the set
/// is not a register at all, and vim reports it as E488 "Trailing characters".
pub fn is_read_valid(name: char) -> bool {
    name.is_ascii_alphanumeric()
        || READ_ONLY_SPECIALS.contains(&name)
        || matches!(
            name,
            UNNAMED | BLACKHOLE | SMALL_DELETE | CLIPBOARD | SELECTION | '#'
        )
}

/// vim's message for reading a register that has nothing to paste. The
/// bulk answer E353 names the register (`"0` shows as `0`, unnamed as `"`),
/// but each file/history special has its OWN error in `get_spec_reg`
/// (register.c) because "empty" there means the underlying state is absent,
/// not the register. `=` is silent because `do_put` returns before reporting
/// when there is no expression result; the blackhole never reaches this at all
/// (it reads as an empty register — see [`Registers::get_for_paste`]).
pub fn unset_read_message(name: char) -> Option<String> {
    let message = match name {
        '%' => "E32: No file name".to_owned(),
        '#' => "E23: No alternate file".to_owned(),
        LAST_COMMAND => "E30: No previous command line".to_owned(),
        '/' => "E35: No previous regular expression".to_owned(),
        LAST_INSERT => "E29: No inserted text yet".to_owned(),
        EXPRESSION | BLACKHOLE => return None,
        other => format!(
            "E353: Nothing in register {}",
            if other == UNNAMED { '"' } else { other }
        ),
    };
    Some(message)
}

/// The paste volume ceiling shared by every repeat clamp. Counts arrive
/// unvalidated from the keyboard and `99999999p` must clamp the pasted
/// volume instead of multiplying the register into an OOM (vim dies the
/// same way; the engine refuses to).
pub(crate) const MAX_PASTE_BYTES: usize = 16 * 1024 * 1024;

/// Whether a paste that finds nothing to insert leaves VISUAL mode alive.
///
/// `nv_put_opt` (normal.c) deletes the selected text BEFORE `do_put` looks at
/// the register, so the delete always stands; what differs is the mode, because
/// the two ways `do_put` can come up empty leave through different doors:
///
/// * a file/history special (`"%`/`"#`/`"/`/`".`/`":`/`"=`) fails inside
///   `get_spec_reg`, which returns from `do_put` early and therefore skips the
///   `end:` label where `VIsual_active = FALSE` lives — the selection SURVIVES
///   (9.1 oracle: `V"#p` is still in Visual, with the line already deleted);
/// * any other empty slot reaches the E353 `goto end`, which clears Visual.
///
/// The clipboard is the exception that proves the rule: `"+`/`"*` are not
/// `get_spec_reg` cases (they are fetched before it), so an empty clipboard
/// lands on E353 and ends Visual like an ordinary register.
pub fn paste_failure_keeps_visual(name: char) -> bool {
    matches!(
        name,
        '%' | '#' | '/' | LAST_INSERT | LAST_COMMAND | EXPRESSION
    )
}

/// How many repeats of `per`-byte text stay under [`MAX_PASTE_BYTES`]. The
/// single source of truth for the paste ceiling: [`clamped_repeat`] and every
/// caller that only needs the COUNT (block/virtual repeat, `o`/`O` text
/// replication) go through this one formula, so register-side and paste-side
/// can never drift apart.
pub(crate) fn clamped_repeat_count(per: usize, count: usize) -> usize {
    count.min((MAX_PASTE_BYTES / per.max(1)).max(1))
}

/// `text.repeat(count)` under [`MAX_PASTE_BYTES`].
pub(crate) fn clamped_repeat(text: &str, count: usize) -> String {
    text.repeat(clamped_repeat_count(text.len(), count))
}

/// vim's line model: a LINEWISE register always ends with its line
/// terminator, because vim stores yanked lines (`y_array`) and the terminator
/// belongs to the line. The engine's buffer may lack a trailing newline (a
/// `noeol` final line), so slicing that line out produced a TERMINATOR-LESS
/// linewise register — vim's own `:reg` shows `def^J` where the engine showed
/// `def`, and the missing byte was papered over at every read side (`put_data`,
/// the `<C-r>` and visual-put paths).
///
/// Normalizing on the WRITE side makes the shape a register invariant instead
/// of a per-reader chore; the few read paths that synthesize linewise text on
/// their own (block replace, visual-put row glue) call this instead of
/// re-spelling `format!("{text}\n")`. An empty text is left alone: an empty
/// linewise register is what `yy` on a newline-less empty line stores, and the
/// put side renders it as one empty line (see `ops::put_data`).
pub(crate) fn ensure_linewise_terminator(mut text: String) -> String {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// Push an explicit `"+` store to the host side (`VimHost::clipboard_write`).
/// The register file has no host access, so the yank/delete funnels call this
/// right after storing; without it `"+yy` wrote a named slot that
/// [`Registers::get_for_paste`] (which reads the HOST clipboard) never saw,
/// and `"+p` pasted stale external content instead.
pub fn sync_clipboard_host(host: &mut dyn VimHost, name: Option<char>, text: &str) {
    if matches!(name, Some(CLIPBOARD | SELECTION)) {
        host.clipboard_write(text);
    }
}

impl Registers {
    pub fn get(&self, name: char) -> Option<&Register> {
        match name {
            UNNAMED => self.last.as_ref(),
            BLACKHOLE => None,
            LAST_INSERT => self.named.get(&LAST_INSERT),
            LAST_COMMAND => self.named.get(&LAST_COMMAND),
            EXPRESSION => self.named.get(&EXPRESSION),
            // `"A` reads register `a` — the uppercase spelling is the append
            // form, not a separate slot
            c if c.is_ascii_uppercase() => self.named.get(&c.to_ascii_lowercase()),
            _ => self.named.get(&name),
        }
    }

    /// `(name, register)` pairs for `:registers` listings: the unnamed
    /// register first (when set), then the named ones sorted by name.
    pub fn items(&self) -> Vec<(char, Register)> {
        let mut out: Vec<(char, Register)> =
            self.named.iter().map(|(c, r)| (*c, r.clone())).collect();
        out.sort_by_key(|(c, _)| *c);
        if let Some(r) = &self.last {
            out.insert(0, (UNNAMED, r.clone()));
        }
        out
    }

    /// Register contents for a paste, resolving the clipboard register (and
    /// the `clipboard=unnamed` behavior through the host).
    pub fn get_for_paste(&self, name: char, host: &dyn VimHost) -> Option<Register> {
        match name {
            // The blackhole reads as an EMPTY register rather than an absent
            // one — vim's `get_spec_reg` answers `""` for `_`, so `do_put`
            // gets a zero-length charwise yank. That single rule explains all
            // three observed shapes: `"_p` inserts nothing silently, `:put _`
            // lands one empty line (`:put` forces the type to linewise, and an
            // empty linewise register IS one empty line), and visual `v"_p`
            // deletes the selection and replaces it with nothing.
            BLACKHOLE => Some(Register {
                text: String::new(),
                kind: RegisterKind::Charwise,
            }),
            // `"%` is the HOST filename, read live (audit D2)
            '%' => {
                let name = host.buffer_name();
                (!name.is_empty()).then(|| Register {
                    text: name.to_owned(),
                    kind: RegisterKind::Charwise,
                })
            }
            CLIPBOARD | SELECTION => host
                .clipboard_read()
                .filter(|text| !text.is_empty())
                .map(|text| Register {
                    // vim's MAUTO rule (str_to_reg, register.c): a clipboard
                    // read is LINEWISE only when the text ENDS with a newline;
                    // interior newlines alone are charwise. Host clipboards
                    // carry no type, so this is the closest match to what a
                    // `"+y` from a terminal-pasted block produces.
                    kind: if text.ends_with('\n') {
                        RegisterKind::Linewise
                    } else {
                        RegisterKind::Charwise
                    },
                    text,
                })
                // a host whose clipboard is a no-op (or was empty at read
                // time) still gets the `"+yy` → `"+p` roundtrip through the
                // named-slot mirror that [`crate::ops`] keeps in sync — the
                // old code read ONLY the host side, so a yank into `+`
                // vanished into a slot no paste could reach
                .or_else(|| self.get(name).cloned()),
            _ => self.get(name).cloned(),
        }
    }

    /// A plain charwise named slot that never touches the unnamed mirror —
    /// the write shape shared by the search / last-insert / last-command /
    /// expression / plain-named writers (their docs say WHY no mirror).
    /// Deliberately no `write_gen` bump: the macro sync watches LETTER
    /// registers only, and a spurious bump would downgrade a synced macro
    /// from the lossless key cache to a lossy text re-parse.
    fn store_special(&mut self, name: char, text: String) {
        self.named.insert(
            name,
            Register {
                text,
                kind: RegisterKind::Charwise,
            },
        );
    }

    /// Store the last search pattern into `"/` (`@/`): a plain named slot —
    /// it must never touch the unnamed register, unlike [`Self::store`].
    pub fn store_search(&mut self, pattern: String) {
        self.store_special('/', pattern);
    }

    /// `".` — record the text the last insert session typed (audit D1;
    /// mirrors the search slot: no unnamed write).
    pub fn store_last_insert(&mut self, text: String) {
        self.store_special(LAST_INSERT, text);
    }

    /// `":` — record the last Ex command line (audit D3).
    pub fn store_last_command(&mut self, cmd: String) {
        self.store_special(LAST_COMMAND, cmd);
    }

    /// A letter register's raw text, if set (audit D4 — the macro/register
    /// unification reads it).
    pub fn named_text(&self, name: char) -> Option<String> {
        self.named.get(&name).map(|r| r.text.clone())
    }

    /// Write a letter register directly WITHOUT touching the unnamed/yank
    /// bookkeeping (the macro recorder's register mirror, audit D4b).
    pub fn store_named_plain(&mut self, name: char, text: String) {
        self.write_gen += 1;
        self.store_special(name, text);
    }

    /// `"=` — store the expression prompt's evaluated result (audit C9).
    /// Read-only through the write funnels like the other specials.
    pub fn store_expression(&mut self, text: String) {
        self.store_special(EXPRESSION, text);
    }

    pub fn store(&mut self, name: char, text: String, kind: RegisterKind) {
        self.store_ext(name, text, kind, false);
    }

    /// `unnamed_new_piece`: a DELETE append (`"Add`) points the unnamed
    /// register at the NEW piece while a YANK append (`"Ayy`) points it at
    /// the MERGED register — vim is deliberately asymmetric here (9.1
    /// oracle: `p` after `"Ayy` pastes both lines, after `"Add` only the
    /// just-deleted text — audit C8).
    pub fn store_ext(
        &mut self,
        name: char,
        text: String,
        kind: RegisterKind,
        unnamed_new_piece: bool,
    ) {
        let text = if kind == RegisterKind::Linewise {
            ensure_linewise_terminator(text)
        } else {
            text
        };
        // the generation tick lives BEHIND the blackhole guard: `"_x` writes
        // nothing, so it must not invalidate the macro=register sync marks
        // (a bumped write_gen silently demoted the next `@a` from the
        // lossless key cache to a text re-parse)
        let register = Register {
            text: text.clone(),
            kind,
        };
        if name == BLACKHOLE {
            return;
        }
        self.write_gen += 1;
        if name == UNNAMED {
            self.last = Some(register);
            return;
        }
        if name.is_ascii_uppercase() {
            self.append_to_named(name, text, kind, unnamed_new_piece);
            return;
        }
        self.named.insert(name, register.clone());
        self.last = Some(register);
    }

    /// Uppercase-register append: concatenate onto the lowercase register
    /// with vim's op_yank line model (register.c: `y_regs[n] = y_regs[n-1]`
    /// style block merge). The result TYPE is the NEW type when the new
    /// piece is LINEWISE, otherwise it is the OLD register's type (a block
    /// yank appended to a charwise register stays charwise — vim's
    /// `curr->y_type` is only overridden by a linewise new piece). When the
    /// result type is CHARWISE the old last line and the new first line are
    /// string-CONCATENATED (no separator, unless `cpo` has 'J'); otherwise
    /// the new lines are appended as separate lines. 9.1 oracle:
    ///   charwise "foo" + blockwise "a\nc" → charwise "fooa\nc"
    ///   blockwise "a\nc" + charwise "zz"  → blockwise "a\nc\nzz"
    ///
    /// The UNNAMED register points at the NEW piece for a delete append and
    /// at the MERGED register for a yank append (vim's deliberate asymmetry —
    /// audit C8).
    fn append_to_named(
        &mut self,
        name: char,
        text: String,
        kind: RegisterKind,
        unnamed_new_piece: bool,
    ) {
        let lower = name.to_ascii_lowercase();
        let (merged, merged_kind) = match self.named.get(&lower) {
            Some(existing) => {
                // linewise on the NEW side wins; otherwise the old type
                // survives (op_yank only overrides on `yanktype == MLINE`)
                let result_kind = if kind == RegisterKind::Linewise {
                    RegisterKind::Linewise
                } else {
                    existing.kind
                };
                let mut old_lines = split_register_lines(&existing.text, existing.kind);
                let new_lines = split_register_lines(&text, kind);
                if result_kind == RegisterKind::Charwise && !old_lines.is_empty() {
                    // concat the old last line with the new first line
                    let last = old_lines.pop().unwrap();
                    let first = new_lines.first().cloned().unwrap_or_default();
                    old_lines.push(format!("{last}{first}"));
                    old_lines.extend(new_lines.iter().skip(1).cloned());
                } else {
                    old_lines.extend(new_lines.iter().cloned());
                }
                (join_register_lines(&old_lines, result_kind), result_kind)
            }
            None => (text.clone(), kind),
        };
        self.named.insert(
            lower,
            Register {
                text: merged.clone(),
                kind: merged_kind,
            },
        );
        self.last = Some(if unnamed_new_piece {
            Register { text, kind }
        } else {
            Register {
                text: merged,
                kind: merged_kind,
            }
        });
    }

    /// Yank semantics: explicit register, else `"0` + unnamed.
    pub fn store_yank(&mut self, explicit: Option<char>, text: String, kind: RegisterKind) {
        match explicit {
            // `"_yy` writes NOTHING: vim keeps both the blackhole slot empty
            // and the unnamed register untouched (9.1 probe: `"_yy` then `p`
            // pastes nothing; `:h quote_`). The old fall-through re-pointed
            // `last` at the yanked text anyway, so `p` resurrected it.
            Some(BLACKHOLE) => {}
            Some(name) if name != UNNAMED => {
                self.store(name, text, kind);
                // an uppercase append re-points `last` at the MERGED register
                // inside `store`; lowercase named stores do the same — no
                // separate `last` write is needed or wanted here
            }
            _ => self.store(YANK, text, kind),
        }
    }

    /// Delete semantics: explicit register, else the numbered ring for
    /// multi-line deletes and `"-` for small deletes.
    ///
    /// `use_reg_one` (audit5 C-1..C-4): deletes whose MOTION was a special
    /// jump (`%`, `` ` ``/`'`, `/`/`?`/`n`/`N`, `{`/`}`) write the numbered
    /// ring even for a single-line charwise delete (vim op_delete's
    /// `use_reg_one` → shift_delete_registers). With an explicit named
    /// register the ring still shifts and `"1` is written, but `"-` is NOT
    /// (oracle: `"ad%` → @1 + @a, `"-` unset).
    pub fn store_delete(
        &mut self,
        explicit: Option<char>,
        text: String,
        kind: RegisterKind,
        use_reg_one: bool,
    ) {
        match explicit {
            // vim wraps the whole register-write block in
            // `if (oap->regname != '_')` (ops.c:853): a blackhole delete
            // writes NOTHING. The old path still ran the use_reg_one ring
            // shift, so `"_d%`/`"_dn`/`"_d}`a` polluted `"1`-`"9` even
            // though store_ext silently dropped the blackhole slot itself.
            Some(BLACKHOLE) => {}
            Some(name) => {
                // the ring shift condition is INDEPENDENT of the explicit
                // register name (vim op_delete: `MLINE || line_count > 1 ||
                // use_reg_one` — ops.c:870-881); only the `"-` small-delete
                // write is gated on `regname == NUL` (ops.c:885-898). The old
                // code shifted only for use_reg_one motions, so `"add`
                // skipped `"1` entirely (oracle: `"add` → @1 + @a; `"bdd`
                // twice → @2 = first line, @1 = second).
                let big = kind == RegisterKind::Linewise || text.contains('\n');
                if big || use_reg_one {
                    self.shift_numbered_ring();
                    self.store('1', text.clone(), kind);
                }
                self.store_ext(name, text, kind, true);
            }
            None => {
                let multi_line = text.contains('\n');
                let big = kind == RegisterKind::Linewise || multi_line;
                // the ring shift + `"1` and the small-delete `"-` are TWO
                // INDEPENDENT writes in op_delete — a use_reg_one small
                // delete hits BOTH (oracle: `d%` → @1 + @- + @")
                if big || use_reg_one {
                    self.shift_numbered_ring();
                    self.store('1', text.clone(), kind);
                }
                if !big {
                    self.store(SMALL_DELETE, text, kind);
                }
            }
        }
    }

    /// shift 1..8 -> 2..9, then the caller records into "1. vim's
    /// shift_delete_registers copies the WHOLE slot unconditionally
    /// (`y_regs[n] = y_regs[n-1]`): an empty source CLEARS the destination
    /// (register.c:1024). The old `if let Some` left a nonexistent source
    /// slot untouched, so a recorded macro in "2 survived a `dd` (audit
    /// E-C-2 — `q2xq` then `dd` then `"2p` must paste nothing).
    fn shift_numbered_ring(&mut self) {
        for i in (2..=9usize).rev() {
            let from = char::from(b'0' + (i - 1) as u8);
            let to = char::from(b'0' + i as u8);
            match self.named.get(&from).cloned() {
                Some(r) => {
                    self.named.insert(to, r);
                }
                None => {
                    self.named.remove(&to);
                }
            }
        }
    }
}

/// Split a register's text into vim's `y_array` line model: a linewise
/// register carries a trailing `\n` that is a terminator, not an extra empty
/// line.
fn split_register_lines(text: &str, kind: RegisterKind) -> Vec<String> {
    if kind == RegisterKind::Linewise {
        let body = text.strip_suffix('\n').unwrap_or(text);
        body.split('\n').map(|s| s.to_owned()).collect()
    } else {
        text.split('\n').map(|s| s.to_owned()).collect()
    }
}

/// Re-join register lines the way the register stores them (linewise keeps
/// the trailing terminator).
fn join_register_lines(lines: &[String], kind: RegisterKind) -> String {
    let mut out = lines.join("\n");
    if kind == RegisterKind::Linewise && !out.is_empty() {
        out.push('\n');
    }
    out
}
