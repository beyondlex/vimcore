//! The option subset the engine reads.
//!
//! Options are plain data on the engine (vim's "global" scope only for v1).
//! Hosts can expose `:set`-style UI later; the engine only needs the values.

/// Boolean options and their vim aliases — the single source of truth for
/// `set_boolean`, `bool_option` and the `no<name>` prefix check in the rc
/// parser (`set nonumber` must negate `number`, not parse as `Off("mber")`).
const BOOL_TABLE: &[(&str, &[&str])] = &[
    ("number", &["nu"]),
    ("relativenumber", &["rnu"]),
    ("expandtab", &["et"]),
    ("autoindent", &["ai"]),
    ("ignorecase", &["ic"]),
    ("smartcase", &["scs"]),
    ("hlsearch", &["hls"]),
    ("incsearch", &["is"]),
    ("showmode", &["smd"]),
    ("showcmd", &["sc"]),
    ("lisp", &[]),
];

/// Numeric `name=value` options and their aliases.
const VALUE_TABLE: &[(&str, &[&str])] = &[
    ("tabstop", &["ts"]),
    ("shiftwidth", &["sw"]),
    ("textwidth", &["tw"]),
    ("scrolloff", &["so"]),
];

/// Resolve `name` (canonical or alias) to the canonical boolean option name.
fn canonical_bool(name: &str) -> Option<&'static str> {
    BOOL_TABLE
        .iter()
        .find(|(canon, aliases)| *name == **canon || aliases.contains(&name))
        .map(|(canon, _)| *canon)
}

/// Resolve `name` (canonical or alias) to the canonical numeric option name.
fn canonical_value(name: &str) -> Option<&'static str> {
    VALUE_TABLE
        .iter()
        .find(|(canon, aliases)| *name == **canon || aliases.contains(&name))
        .map(|(canon, _)| *canon)
}

/// True if `name` (canonical or alias) names a boolean option. The rc parser
/// consults this before treating a leading `no` as negation.
pub fn is_bool_option(name: &str) -> bool {
    canonical_bool(name).is_some()
}

/// Split a `:set` argument in the operator forms into `(name, op, operand)`:
/// `ts+=4` → ("ts", '+', "4"), also `ts-=2` and `ts^=8`. The FIRST operator
/// occurrence wins, so `ts+=-2` is an ADD of -2 rather than a `-=` of the
/// operand behind the second operator. `None` when no operator form appears
/// (the plain `name=value` family keeps its own arm) or the name side is
/// empty. Shared by the runtime `:set` and the rc parser.
pub fn split_set_operator(arg: &str) -> Option<(&str, char, &str)> {
    for (needle, op) in [("+=", '+'), ("-=", '-'), ("^=", '^')] {
        if let Some(idx) = arg.find(needle) {
            let (name, rest) = arg.split_at(idx);
            if name.is_empty() {
                return None;
            }
            return Some((name, op, &rest[2..]));
        }
    }
    None
}

/// vim's `vim_str2nr` numeric literal with STR2NR_ALL (what
/// do_set_option_number feeds): optional leading `-` — never `+`, which is
/// why `ts=+4` stays E521 — then `0x`/`0X` hex, `0b`/`0B` binary, a
/// leading-0 OCTAL run, or decimal. A leading-0 run containing 8/9 falls
/// back to DECIMAL for the whole literal (`ts=09` → 9; `ts=010` → 8, 9.1
/// probes). The whole string must parse; overflow saturates. `None` = no
/// number (E521 at the call site).
pub fn parse_vim_number(s: &str) -> Option<i64> {
    let (neg, digits) = match s.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, s),
    };
    if digits.is_empty() {
        return None;
    }
    // overflow saturates on the MAGNITUDE; the sign is applied afterwards
    // (checked_neg guards the i64::MIN edge, which vim clamps anyway)
    let saturate = |r: Result<i64, _>| r.unwrap_or(i64::MAX);
    let n = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        saturate(i64::from_str_radix(hex, 16))
    } else if let Some(bin) = digits
        .strip_prefix("0b")
        .or_else(|| digits.strip_prefix("0B"))
    {
        if bin.is_empty() || !bin.bytes().all(|b| b == b'0' || b == b'1') {
            return None;
        }
        saturate(i64::from_str_radix(bin, 2))
    } else if digits.len() > 1 && digits.starts_with('0') {
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if digits.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            saturate(i64::from_str_radix(digits, 8))
        } else {
            // an 8 or a 9 in a 0-prefixed run: vim_str2nr re-reads the
            // whole literal as decimal
            saturate(digits.parse::<i64>())
        }
    } else {
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        saturate(digits.parse::<i64>())
    };
    Some(if neg {
        n.checked_neg().unwrap_or(i64::MIN)
    } else {
        n
    })
}

/// Defaults for `:set {name}&` — mirrors [`Options::default`]. Keep the two
/// in sync (a drift makes `ts&` reset to a non-default value).
const VALUE_DEFAULTS: &[(&str, usize)] = &[
    ("tabstop", 4),
    ("shiftwidth", 4),
    ("textwidth", 78),
    ("scrolloff", 4),
];

#[derive(Clone, Debug)]
pub struct Options {
    pub number: bool,
    pub relativenumber: bool,
    pub scrolloff: usize,
    pub tabstop: usize,
    pub shiftwidth: usize,
    pub textwidth: usize,
    pub expandtab: bool,
    pub autoindent: bool,
    pub ignorecase: bool,
    pub smartcase: bool,
    pub hlsearch: bool,
    pub incsearch: bool,
    pub showmode: bool,
    pub showcmd: bool,
    /// `'lisp'` — the built-in indent rule `=` uses without a filetype
    pub lisp: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            number: false,
            relativenumber: false,
            scrolloff: 4,
            tabstop: 4,
            shiftwidth: 4,
            textwidth: 78,
            expandtab: true,
            autoindent: false,
            ignorecase: true,
            smartcase: true,
            hlsearch: true,
            incsearch: true,
            showmode: true,
            lisp: false,
            showcmd: true,
        }
    }
}

impl Options {
    /// Case sensitivity for a query, honoring `ignorecase` + `smartcase`.
    pub fn case_insensitive_for(&self, query: &str) -> bool {
        self.ignorecase && !(self.smartcase && query.chars().any(|c| c.is_uppercase()))
    }

    /// `:set <name>` / `:set no<name>` support for boolean options.
    pub fn set_boolean(&mut self, name: &str, value: bool) -> bool {
        let Some(canon) = canonical_bool(name) else {
            return false;
        };
        match canon {
            "number" => self.number = value,
            "relativenumber" => self.relativenumber = value,
            "expandtab" => self.expandtab = value,
            "autoindent" => self.autoindent = value,
            "ignorecase" => self.ignorecase = value,
            "smartcase" => self.smartcase = value,
            "hlsearch" => self.hlsearch = value,
            "incsearch" => self.incsearch = value,
            "showmode" => self.showmode = value,
            "showcmd" => self.showcmd = value,
            "lisp" => self.lisp = value,
            _ => unreachable!("BOOL_TABLE and this match are out of sync"),
        }
        true
    }

    /// Current value of a boolean option (`:set name!` toggling).
    pub fn bool_option(&self, name: &str) -> Option<bool> {
        match canonical_bool(name)? {
            "number" => Some(self.number),
            "relativenumber" => Some(self.relativenumber),
            "expandtab" => Some(self.expandtab),
            "autoindent" => Some(self.autoindent),
            "ignorecase" => Some(self.ignorecase),
            "smartcase" => Some(self.smartcase),
            "hlsearch" => Some(self.hlsearch),
            "incsearch" => Some(self.incsearch),
            "showmode" => Some(self.showmode),
            "showcmd" => Some(self.showcmd),
            "lisp" => Some(self.lisp),
            _ => unreachable!("BOOL_TABLE and this match are out of sync"),
        }
    }

    /// `:set name=value` for numeric options. Values are capped: tabstop and
    /// shiftwidth feed `" ".repeat(n)`-shaped indent synthesis (insert Tab,
    /// `>>`), and a typo like `:set sw=99999999999` must not hand the host a
    /// gigabyte allocation. 1e6 columns is far past any real use; vim caps
    /// these options at 2^31-1 instead (documented divergence).
    ///
    /// Errors carry vim's message: `ts=0` is E487 "Argument must be
    /// positive" (audit5 A-13 — the engine silently accepted tabstop=0 and
    /// every column computation then leaned on `.max(1)`), and a tabstop
    /// past its ceiling is E474 "Invalid argument" instead of a silent clamp
    /// to another value (audit5 A-14). `sw=0`/`tw=0` stay legal like vim.
    ///
    /// Parsing follows vim's `do_set` grammar exactly: an optional leading
    /// `-` then digits, with the WHOLE string consumed — so a leading `+`
    /// (`:set ts=+4`) or any other stray byte is E521, not a silently
    /// accepted value (the old `parse::<usize>` read `+4` as `4`). A NEGATIVE
    /// value is E487 "must be positive" for every one of these options
    /// (9.1 probes: `:set sw=-1`/`tw=-1`/`so=-1` all E487, and `-0` counts as
    /// 0, so `:set ts=-0` E487s while `:set sw=-0` is accepted). The message
    /// quotes the name AS TYPED (alias or canonical), like vim
    /// (`:set tabstop=-1` → "tabstop=-1", `:set ts=-1` → "ts=-1").
    pub fn set_value(&mut self, name: &str, value: &str) -> Result<(), String> {
        let display = format!("{name}={value}");
        self.set_value_displayed(name, value, &display)
    }

    /// [`Options::set_value`] with the error quoting decoupled from the
    /// `name=value` pair: the operator forms must quote the WHOLE argument
    /// (`E487: Argument must be positive: ts-=10`, 9.1 PTY probe).
    fn set_value_displayed(
        &mut self,
        name: &str,
        value: &str,
        display: &str,
    ) -> Result<(), String> {
        const MAX_OPTION_VALUE: usize = 1_000_000;
        // vim's real ceiling for 'tabstop' is 9999 (E474 past it: 9.1 probe
        // `:set ts=10000`); the other numeric options accept very large
        // values, so the engine keeps its own 1e6 safety cap for them
        // (documented divergence — no allocation rides on those).
        const MAX_TABSTOP: usize = 9999;
        let Some(canon) = canonical_value(name) else {
            return Err(format!("E518: Unknown option: {name}"));
        };
        // vim's do_set_option_number parses with vim_str2nr (STR2NR_ALL):
        // hex `0x10`/`0X10` → 16, binary `0b101` → 5, a leading-0 run is
        // OCTAL (`ts=010` → 8) UNLESS it contains 8/9, which makes the whole
        // literal decimal (`ts=09` → 9). Whole string must parse:
        // `+4`/`4x`/`4.5`/`` → E521 (a leading `+` is not a str2nr sign —
        // kept as the documented E521 divergence).
        let Some(n) = parse_vim_number(value) else {
            return Err(format!("E521: Number required after =: {display}"));
        };
        // saturate an overflowing digit string on the correct SIDE of zero:
        // vim reports E487 for a huge negative; a huge POSITIVE errors E474
        // only for 'tabstop' — the other numerics clamp to MAX_OPTION_VALUE
        // (a deliberate divergence: vim accepts up to 2^31 for sw/tw/so)
        if n < 0 {
            return Err(format!("E487: Argument must be positive: {display}"));
        }
        let v = n as usize;
        if canon == "tabstop" {
            if v == 0 {
                return Err(format!("E487: Argument must be positive: {display}"));
            }
            if v > MAX_TABSTOP {
                return Err(format!("E474: Invalid argument: {display}"));
            }
        }
        let v = v.min(MAX_OPTION_VALUE);
        match canon {
            "tabstop" => self.tabstop = v,
            "shiftwidth" => self.shiftwidth = v,
            "textwidth" => self.textwidth = v,
            "scrolloff" => self.scrolloff = v,
            _ => unreachable!("VALUE_TABLE and this match are out of sync"),
        }
        Ok(())
    }

    /// `:set {name}{op}{operand}` for `op` in `+`/`-`/`^` (the `+=`/`-=`/`^=`
    /// spellings of option.c do_set's OP_ADDING/OP_REMOVING/OP_PREPENDING).
    /// The OPERAND is a full signed vim number: `ts+=-2` subtracts 2,
    /// `ts^=0x2` multiplies by 2 (9.1 probes). Numerics compute on the
    /// current value and re-validate through the plain-set rules — a
    /// negative OUTCOME is E487 quoting the whole argument (9.1: `ts-=10`
    /// from 8 → `E487: Argument must be positive: ts-=10`). A boolean option
    /// takes no value in any form → E474 (9.1: `:set ic+=1` →
    /// `E474: Invalid argument: ic+=1`).
    pub fn apply_set_operator(
        &mut self,
        name: &str,
        op: char,
        operand: &str,
        display: &str,
    ) -> Result<(), String> {
        if self.bool_option(name).is_some() {
            return Err(format!("E474: Invalid argument: {display}"));
        }
        let Some(canon) = canonical_value(name) else {
            return Err(format!("E518: Unknown option: {name}"));
        };
        let Some(delta) = parse_vim_number(operand) else {
            return Err(format!("E521: Number required after =: {display}"));
        };
        let cur = self.value_of(canon) as i64;
        let new = match op {
            '+' => cur.saturating_add(delta),
            '-' => cur.saturating_sub(delta),
            '^' => cur.saturating_mul(delta),
            _ => unreachable!("split_set_operator only yields +-^"),
        };
        self.set_value_displayed(name, &new.to_string(), display)
    }

    /// True when `name` (canonical or alias) names a numeric option —
    /// `:set ts` (bare, no `=`) must QUERY it, not try a boolean set.
    pub fn is_value_option(&self, name: &str) -> bool {
        canonical_value(name).is_some()
    }

    /// `:set {name}&` — reset a numeric option to its default.
    /// False when the name is unknown.
    pub fn reset_value(&mut self, name: &str) -> bool {
        let Some(canon) = canonical_value(name) else {
            return false;
        };
        let Some((_, default)) = VALUE_DEFAULTS.iter().find(|(n, _)| *n == canon) else {
            return false;
        };
        match canon {
            "tabstop" => self.tabstop = *default,
            "shiftwidth" => self.shiftwidth = *default,
            "textwidth" => self.textwidth = *default,
            "scrolloff" => self.scrolloff = *default,
            _ => unreachable!("VALUE_TABLE and this match are out of sync"),
        }
        true
    }

    /// `:set {bool}&` — reset a boolean option to its default (audit H1;
    /// the `&` suffix used to fall through to E518 for booleans because only
    /// the numeric reset existed). False when the name is unknown.
    pub fn reset_boolean(&mut self, name: &str) -> bool {
        let Some(canon) = canonical_bool(name) else {
            return false;
        };
        let defaults = Options::default();
        match canon {
            "number" => self.number = defaults.number,
            "relativenumber" => self.relativenumber = defaults.relativenumber,
            "expandtab" => self.expandtab = defaults.expandtab,
            "autoindent" => self.autoindent = defaults.autoindent,
            "ignorecase" => self.ignorecase = defaults.ignorecase,
            "smartcase" => self.smartcase = defaults.smartcase,
            "hlsearch" => self.hlsearch = defaults.hlsearch,
            "incsearch" => self.incsearch = defaults.incsearch,
            "showmode" => self.showmode = defaults.showmode,
            "showcmd" => self.showcmd = defaults.showcmd,
            "lisp" => self.lisp = defaults.lisp,
            _ => unreachable!("BOOL_TABLE and this match are out of sync"),
        }
        true
    }

    fn value_of(&self, canon: &str) -> usize {
        match canon {
            "tabstop" => self.tabstop,
            "shiftwidth" => self.shiftwidth,
            "textwidth" => self.textwidth,
            "scrolloff" => self.scrolloff,
            _ => unreachable!("VALUE_TABLE and this match are out of sync"),
        }
    }

    /// `:set name?` feedback in vim's rendering: two-space indent, then
    /// `ignorecase` / `noignorecase` / `tabstop=4` (9.1: `:set ts?` prints
    /// `  tabstop=8` — audit H2; the bare unpadded form was engine-shaped).
    /// The `no` spelling queries too and reports the option's REAL state —
    /// `:set noic?` prints `ignorecase` when 'ignorecase' is ON (9.1 probe:
    /// the prefix never inverts the shown value; the old `negated` flag
    /// printed the opposite, audit8 A-1). `None` when the name is unknown.
    pub fn describe(&self, name: &str) -> Option<String> {
        let describe_bool = |name: &str| -> Option<String> {
            let canon = canonical_bool(name)?;
            let on = self.bool_option(name)?;
            Some(if on {
                format!("  {canon}")
            } else {
                format!("  no{canon}")
            })
        };
        if let Some(text) = describe_bool(name) {
            return Some(text);
        }
        // `no{bool}` is a valid query spelling of `{bool}?`; and the prefix
        // simply resolves away for a VALUE option too — `:set notabstop?`
        // prints the tabstop state (9.1 probe with `ts=6`: "  tabstop=6",
        // audit8 A-6; the engine reported an unknown option)
        if let Some(stripped) = name.strip_prefix("no") {
            if let Some(text) = describe_bool(stripped) {
                return Some(text);
            }
            if let Some(canon) = canonical_value(stripped) {
                return Some(format!("  {}={}", canon, self.value_of(canon)));
            }
            return None;
        }
        let canon = canonical_value(name)?;
        Some(format!("  {}={}", canon, self.value_of(canon)))
    }

    /// `:set all&` — reset EVERY option to ITS default. The reset target is
    /// this engine's own default set (`VALUE_TABLE`, deliberately diverging
    /// from vim on e.g. tabstop=4) — vim 9.1 resets ts to 8, audit8 A-2
    /// pinned the engine's choice of its own defaults; the engine used to
    /// LIST the options instead of resetting them.
    pub fn reset_all(&mut self) {
        let defaults = Options::default();
        self.number = defaults.number;
        self.relativenumber = defaults.relativenumber;
        self.expandtab = defaults.expandtab;
        self.autoindent = defaults.autoindent;
        self.ignorecase = defaults.ignorecase;
        self.smartcase = defaults.smartcase;
        self.hlsearch = defaults.hlsearch;
        self.incsearch = defaults.incsearch;
        self.showmode = defaults.showmode;
        self.showcmd = defaults.showcmd;
        self.lisp = defaults.lisp;
        self.tabstop = defaults.tabstop;
        self.shiftwidth = defaults.shiftwidth;
        self.textwidth = defaults.textwidth;
        self.scrolloff = defaults.scrolloff;
    }

    /// `:set` with no arguments: every option, rendered like [`describe`].
    pub fn describe_all(&self) -> Vec<String> {
        let mut out: Vec<String> = BOOL_TABLE
            .iter()
            .filter_map(|(canon, _)| self.describe(canon))
            .collect();
        out.extend(
            VALUE_TABLE
                .iter()
                .filter_map(|(canon, _)| self.describe(canon)),
        );
        out
    }
}
