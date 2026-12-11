//! Keystroke tries and user mappings.
//!
//! One generic prefix trie backs both the built-in command tables (per
//! phase: normal / operator-pending / visual) and user `:map`-style mappings.
//! Walking the trie key by key gives us vim's "pending keys" behavior for
//! free: an intermediate node means "waiting for more keys".

use crate::key::Key;
use std::collections::HashMap;

#[derive(Debug)]
pub struct Trie<T> {
    children: HashMap<Key, Trie<T>>,
    value: Option<T>,
}

impl<T> Default for Trie<T> {
    fn default() -> Self {
        Trie {
            children: HashMap::new(),
            value: None,
        }
    }
}

/// Result of advancing a trie walk by one key.
#[derive(Debug)]
pub enum Walk<'a, T> {
    /// A terminal node was reached.
    Hit(&'a T),
    /// An intermediate node: the engine must wait for more keys.
    Pending,
    /// No child matched.
    Miss,
}

impl<T> Trie<T> {
    pub fn insert(&mut self, keys: &[Key], value: T) {
        let mut node = self;
        for key in keys {
            node = node.children.entry(key.clone()).or_default();
        }
        node.value = Some(value);
    }

    /// Remove the value stored at exactly `keys` (leaves the path, so a
    /// longer mapping through it keeps working). Returns whether one was
    /// stored. `:unmap` goes through here.
    pub fn remove(&mut self, keys: &[Key]) -> bool {
        fn walk<T>(node: &mut Trie<T>, keys: &[Key]) -> Option<bool> {
            if keys.is_empty() {
                return Some(node.value.take().is_some());
            }
            let child = node.children.get_mut(&keys[0])?;
            let removed = walk(child, &keys[1..])?;
            // prune now-childless nodes so a redefinition does not leave a
            // dead end that would report Pending forever
            if child.value.is_none() && child.children.is_empty() {
                node.children.remove(&keys[0]);
            }
            Some(removed)
        }
        walk(self, keys).unwrap_or(false)
    }

    /// Is any value stored in this trie (including below the root)?
    pub fn is_empty(&self) -> bool {
        self.value.is_none() && self.children.is_empty()
    }

    /// The longest stored sequence that is a PREFIX of `keys`:
    /// `Some((length, value))` — one walk instead of one [`Self::get`] per
    /// prefix length (trie-miss recovery feeds this on every unmatched key).
    pub fn longest_prefix(&self, keys: &[Key]) -> Option<(usize, &T)> {
        let mut node = self;
        let mut best = None;
        for (i, key) in keys.iter().enumerate() {
            match node.children.get(key) {
                Some(child) => node = child,
                None => break,
            }
            if let Some(value) = &node.value {
                best = Some((i + 1, value));
            }
            // a leaf ends every sequence through it — nothing longer is
            // stored below (same rule as `get`'s dead-end check)
            if node.children.is_empty() {
                break;
            }
        }
        best
    }

    /// Walk from the root following `keys`. Terminal on the last key wins;
    /// anything else is reported per [`Walk`].
    pub fn get(&self, keys: &[Key]) -> Walk<'_, T> {
        let mut node = self;
        for (i, key) in keys.iter().enumerate() {
            match node.children.get(key) {
                Some(child) => node = child,
                None => return Walk::Miss,
            }
            // A terminal node with no children ends EVERY sequence passing
            // through it, so hitting one before the last key can only be a
            // dead end: e.g. for stored `gg`, the input `gxq` must Miss on
            // the `x` (waiting would never resolve — no sequence continues
            // a leaf). Leaves WITH children (a sequence that is also a
            // prefix, like `g` of `gg`) do not trip this and stay Pending.
            if i + 1 < keys.len() && node.value.is_some() && node.children.is_empty() {
                return Walk::Miss;
            }
        }
        match &node.value {
            Some(value) => Walk::Hit(value),
            None if node.children.is_empty() => Walk::Miss,
            None => Walk::Pending,
        }
    }

    /// The longest PROPER prefix of `keys` that terminates on a LEAF node,
    /// with its value. A leaf cannot wait for more keys, so when the queue
    /// continues past a complete stored sequence — a mapping RHS expansion,
    /// a macro or a `.` replay enqueued extra keys after a mapping's LHS —
    /// that mapping definitively completed mid-queue and must fire with the
    /// rest of the queue left pending. A hit with children does NOT count:
    /// it may still grow (`j` of `jk`), and the engine's builtin-vs-mapping
    /// resolution owns that ambiguity. `None` when the full queue IS the
    /// match (callers check `get` first) or nothing completed.
    pub fn longest_terminal_leaf_prefix(&self, keys: &[Key]) -> Option<(usize, &T)> {
        let mut node = self;
        for (i, key) in keys.iter().enumerate() {
            match node.children.get(key) {
                Some(child) => node = child,
                None => return None,
            }
            if node.value.is_some() && node.children.is_empty() {
                return Some((i + 1, node.value.as_ref()?));
            }
        }
        None
    }
}

/// Which mapping table applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModeClass {
    Normal,
    Visual,
    Insert,
}

/// A user mapping's right-hand side. `noremap` mappings expand WITHOUT
/// re-consulting the mapping table (vim's `:noremap` family); `map` mappings
/// re-resolve recursively, bounded by the engine's key guard.
#[derive(Clone, Debug)]
pub struct Mapping {
    pub rhs: Vec<Key>,
    pub noremap: bool,
}

/// User mappings (`:map` / `:noremap` families).
#[derive(Default)]
pub struct Keymaps {
    tables: HashMap<ModeClass, Trie<Mapping>>,
}

impl Keymaps {
    pub fn map(&mut self, class: ModeClass, from: &[Key], to: Vec<Key>, noremap: bool) {
        self.tables
            .entry(class)
            .or_default()
            .insert(from, Mapping { rhs: to, noremap });
    }

    pub fn map_str(&mut self, class: ModeClass, from: &str, to: &str) {
        self.map_str_noremap(class, from, to, false);
    }

    pub fn map_str_noremap(&mut self, class: ModeClass, from: &str, to: &str, noremap: bool) {
        self.map(
            class,
            &crate::key::parse_key_sequence(from),
            crate::key::parse_key_sequence(to),
            noremap,
        );
    }

    /// `:unmap`/`:nunmap`/`:vunmap`/`:iunmap`: drop the mapping whose LHS is
    /// `from`. Returns whether one existed (vim reports E31 for a missing
    /// one).
    pub fn unmap_str(&mut self, class: ModeClass, from: &str) -> bool {
        let keys = crate::key::parse_key_sequence(from);
        self.tables
            .get_mut(&class)
            .is_some_and(|table| table.remove(&keys))
    }

    /// Whether `class` has ANY mapping installed — the first half of vim's
    /// `:map` listing header (`No mapping found` when false).
    pub fn has_any(&self, class: ModeClass) -> bool {
        self.tables
            .get(&class)
            .is_some_and(|table| !table.is_empty())
    }

    pub fn table(&self, class: ModeClass) -> Option<&Trie<Mapping>> {
        self.tables.get(&class)
    }
}

/// Resolution of the pending input queue against the mapping table.
#[derive(Debug)]
pub enum MappingMatch {
    /// A full mapping matched `used` keys; replay `expansion`.
    Match {
        used: usize,
        expansion: Vec<Key>,
        noremap: bool,
    },
    /// The queue is a proper prefix of a mapping: keep waiting.
    Waiting,
    /// No mapping is involved; process input normally.
    None,
}

pub fn lookup(table: Option<&Trie<Mapping>>, queue: &[Key]) -> MappingMatch {
    let Some(table) = table else {
        return MappingMatch::None;
    };
    if queue.is_empty() {
        return MappingMatch::None;
    }
    match table.get(queue) {
        Walk::Hit(mapping) => MappingMatch::Match {
            used: queue.len(),
            expansion: mapping.rhs.clone(),
            noremap: mapping.noremap,
        },
        Walk::Pending => MappingMatch::Waiting,
        Walk::Miss => {
            // Miss = the whole queue cannot grow into any mapping. Shorter
            // suffixes are the callers' concern: keys were fed one at a
            // time, so a waitable prefix was already reported as Waiting on
            // an earlier feed — and a mapping that becomes complete mid-
            // queue surfaces via the engine's combined-trie check.
            //
            // One case the full-queue miss hides: a LEAF mapping that
            // completed with keys still queued behind it (an expansion, a
            // macro or a `.` replay enqueued several keys at once). The
            // engine used to fall through, processing the mapping's keys as
            // literals — vim replays `:imap q ax` (with `a`→`jk`) by firing
            // each mapping as the queue passes it. Fire the leaf hit and
            // leave the rest queued.
            if let Some((used, mapping)) = table.longest_terminal_leaf_prefix(queue) {
                return MappingMatch::Match {
                    used,
                    expansion: mapping.rhs.clone(),
                    noremap: mapping.noremap,
                };
            }
            MappingMatch::None
        }
    }
}
