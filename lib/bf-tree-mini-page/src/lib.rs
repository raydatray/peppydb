//! Per-leaf in-memory mini-page overlay primitives (BF-Tree paper, §§3.1, 5).
//!
//! A logical leaf is a fenced durable base page plus at most one unfenced
//! mini-page whose capacity comes from [`SizeClasses`]. Clock reference bits
//! live in slot bit 15 of the underlying [`LeafNode`].
//!
//! ```
//! use std::sync::atomic::AtomicU8;
//!
//! use bf_tree_mini_page::{Apply, Lookup, MiniPage, MiniPageMut, SizeClasses};
//! use bf_tree_leaf_node::RecordState;
//!
//! let classes = SizeClasses::derive(512, 16, 32).unwrap();
//! let mut buf = vec![0u8; classes.smallest()];
//! let mut mini = MiniPageMut::init(&mut buf);
//! assert_eq!(mini.apply(b"k", RecordState::Insert(b"v")).unwrap(), Apply::Applied);
//!
//! let mini = MiniPage::from_atomic(AtomicU8::from_mut_slice(&mut buf));
//! assert_eq!(mini.lookup_marking(b"k"), Lookup::Found(b"v"));
//! ```

use std::iter::{Flatten, FusedIterator};
use std::option;
use std::sync::atomic::AtomicU8;

use bf_tree_leaf_node::{
    Iter, KeyRef, LeafError, LeafNode, Merge, RecordRef, RecordState, UpsertOutcome,
};

/// Unfenced page header size; a class of `c` bytes holds `c - HEADER_BYTES` of
/// slot and payload data.
const HEADER_BYTES: usize = 32;

/// Slot directory entry size per record.
const SLOT_BYTES: usize = 8;

/// Rejected leaf configuration from which no valid size-class ladder exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid mini-page limits: {0}")]
pub struct SizeClassesError(pub &'static str);

/// Ascending mini-page capacities: powers of two from 64 below the largest
/// class `M`, followed by `M`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeClasses(Vec<usize>);

impl SizeClasses {
    /// Derive the size-class ladder for leaves of `leaf_capacity` bytes with
    /// keys up to `max_key_len` and values up to `max_value_len`.
    ///
    /// Sets `M = floor64(leaf_capacity - 5 * max_key_len - max_value_len - 24)`,
    /// the largest mini-page whose merge with a full base page is guaranteed to
    /// fit a single two-way split (see `docs/design/bf-tree-mini-page.md`).
    /// Rejects configurations where `M < 64` or a maximum-sized record
    /// (`32 + 8 + max_key_len + max_value_len` bytes) does not fit `M`.
    pub fn derive(
        leaf_capacity: usize,
        max_key_len: usize,
        max_value_len: usize,
    ) -> Result<Self, SizeClassesError> {
        LeafNode::check_capacity(leaf_capacity)
            .map_err(|_| SizeClassesError("leaf capacity is not a valid page capacity"))?;

        let budget = max_key_len
            .checked_mul(5)
            .and_then(|keys| keys.checked_add(max_value_len))
            .and_then(|demand| demand.checked_add(24))
            .and_then(|demand| leaf_capacity.checked_sub(demand))
            .ok_or(SizeClassesError(
                "keys and values leave no room for a mini-page",
            ))?;

        let largest = budget / 64 * 64;
        if largest < 64 {
            return Err(SizeClassesError(
                "largest mini-page class is below 64 bytes",
            ));
        }

        if HEADER_BYTES + SLOT_BYTES + max_key_len + max_value_len > largest {
            return Err(SizeClassesError(
                "a maximum record does not fit the largest mini-page class",
            ));
        }

        let classes = std::iter::successors(Some(64), |class| Some(class * 2))
            .take_while(|&class| class < largest)
            .chain([largest])
            .collect();

        Ok(Self(classes))
    }

    /// Smallest class in the ladder (always 64 bytes).
    pub fn smallest(&self) -> usize {
        self.0[0]
    }

    /// Largest class `M` in the ladder.
    pub fn largest(&self) -> usize {
        *self.0.last().expect("a ladder has at least one class")
    }

    /// Next larger class after `capacity`, or `None` at `M` or for a non-class.
    pub fn next(&self, capacity: usize) -> Option<usize> {
        let index = self.0.binary_search(&capacity).ok()?;
        self.0.get(index + 1).copied()
    }

    /// Smallest class whose empty page holds `record_bytes` (slot + key +
    /// value), or `None` if no class fits.
    pub fn smallest_for(&self, record_bytes: usize) -> Option<usize> {
        self.0
            .iter()
            .copied()
            .find(|&class| class - HEADER_BYTES >= record_bytes)
    }

    /// Returns `true` if `capacity` is a class in this ladder.
    pub fn contains(&self, capacity: usize) -> bool {
        self.0.binary_search(&capacity).is_ok()
    }

    /// All classes in ascending order.
    pub fn as_slice(&self) -> &[usize] {
        &self.0
    }
}

/// Shared read view of an unfenced mini-page.
#[derive(Clone, Copy, Debug)]
pub struct MiniPage<'a>(&'a LeafNode);

/// Result of looking up a key in a [`MiniPage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup<'a> {
    /// Live value (`Insert` or `Cache`).
    Found(&'a [u8]),
    /// Known absence (`Delete` or `Phantom`); do not fall through to the base page.
    Absent,
    /// Key is not buffered; consult the base page.
    Miss,
}

impl<'a> MiniPage<'a> {
    /// View atomic bytes in place as an unfenced mini-page.
    pub fn from_atomic(bytes: &'a [AtomicU8]) -> Self {
        Self(LeafNode::from_atomic(bytes))
    }

    /// Bytes a single record occupies in an unfenced mini-page (slot + key +
    /// value).
    pub fn record_bytes(key: &[u8], state: RecordState<'_>) -> usize {
        SLOT_BYTES + key.len() + state.value().map_or(0, <[u8]>::len)
    }

    /// Underlying unfenced [`LeafNode`].
    pub fn page(self) -> &'a LeafNode {
        self.0
    }

    /// Look up `key` and atomically set its slot's clock reference bit on a
    /// hit. Safe under a shared leaf lock; returns [`Lookup::Miss`] for an
    /// empty key.
    pub fn lookup_marking(self, key: &[u8]) -> Lookup<'a> {
        let Some(record) = self.0.get_marking(key) else {
            return Lookup::Miss;
        };

        match record.state {
            RecordState::Insert(value) | RecordState::Cache(value) => Lookup::Found(value),
            RecordState::Delete | RecordState::Phantom => Lookup::Absent,
        }
    }

    /// Dirty records (`Insert` and `Delete`) in key order, suitable as the
    /// batch passed to [`LeafNode::merge_batch_in_place`] or
    /// [`LeafNode::merge_batch_split`].
    pub fn dirty(self) -> impl Iterator<Item = RecordRef<'a>> + Clone {
        self.0
            .iter()
            .filter(|record| record.state.kind().is_dirty())
    }

    /// Returns `true` if the mini-page holds no dirty records, so freeing it
    /// loses nothing and needs no disk I/O.
    pub fn is_clean(self) -> bool {
        self.dirty().next().is_none()
    }

    /// Initialize `dst` as an unfenced mini-page containing every record of
    /// `self` matched by `keep(record, referenced)`, with clear clock reference
    /// bits.
    pub fn copy_if<'d>(
        self,
        dst: &'d mut [u8],
        keep: impl Fn(RecordRef<'_>, bool) -> bool,
    ) -> MiniPageMut<'d> {
        let copy = MiniPageMut::init(dst);

        for (record, _) in self
            .0
            .iter_marked()
            .filter(|&(record, marked)| keep(record, marked))
        {
            // Mini-pages are unfenced (empty prefix), so `suffix()` is the full key.
            debug_assert!(record.key.prefix().is_empty());

            copy.0
                .upsert(record.key.suffix(), record.state)
                .expect("the destination holds the kept records");
        }

        copy
    }
}

/// Exclusive mutable view of an unfenced mini-page.
#[derive(Debug)]
pub struct MiniPageMut<'a>(&'a mut LeafNode);

/// Outcome of [`MiniPageMut::apply`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    /// Record was inserted or replaced in the mini-page.
    Applied,
    /// Clean record (`Cache` or `Phantom`) was ignored because a dirty record
    /// already exists for the same key.
    SkippedDirty,
}

impl<'a> MiniPageMut<'a> {
    /// Initialize an empty unfenced mini-page over `bytes`. Panics unless
    /// `bytes.len()` is a valid page capacity, as every size class is.
    pub fn init(bytes: &'a mut [u8]) -> Self {
        Self(LeafNode::init(bytes).expect("size classes are legal capacities"))
    }

    /// View mutable bytes in place as an unfenced mini-page.
    pub fn from_bytes(bytes: &'a mut [u8]) -> Self {
        Self(LeafNode::from_bytes_mut(bytes))
    }

    /// Shared read view of this mini-page.
    pub fn as_ref(&self) -> MiniPage<'_> {
        MiniPage(self.0)
    }

    /// Underlying unfenced [`LeafNode`].
    pub fn page(&self) -> &LeafNode {
        self.0
    }

    /// Insert or replace one record, keeping dirty records when a clean record
    /// arrives for the same key.
    pub fn apply(&mut self, key: &[u8], state: RecordState<'_>) -> Result<Apply, LeafError> {
        let incoming_dirty = state.kind().is_dirty();

        match self.0.upsert_if(key, state, |existing| {
            incoming_dirty || !existing.is_dirty()
        })? {
            UpsertOutcome::Inserted | UpsertOutcome::Replaced => Ok(Apply::Applied),
            UpsertOutcome::Skipped => Ok(Apply::SkippedDirty),
        }
    }

    /// Reclaim dead payload holes in place, preserving slot order and clock
    /// reference bits.
    pub fn compact(&mut self) -> usize {
        self.0.compact()
    }
}

/// Iterate live `(key, value)` pairs in `[start, end)` from `base` overlaid
/// with `mini`.
///
/// The mini-page wins equal keys, and `Delete` or `Phantom` records hide their
/// keys. Bound semantics follow [`LeafNode::range`].
pub fn scan<'a>(
    base: &'a LeafNode,
    mini: Option<MiniPage<'a>>,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> Result<Scan<'a>, LeafError> {
    let base = base.range(start, end)?;
    let mini = mini.map(|mini| mini.0.range(start, end)).transpose()?;

    Ok(Scan(Merge::new(base, mini.into_iter().flatten())))
}

/// Live `(key, value)` pairs of a logical leaf in key order, created by [`scan`].
#[derive(Clone, Debug)]
pub struct Scan<'a>(Merge<Iter<'a>, Flatten<option::IntoIter<Iter<'a>>>>);

impl<'a> Iterator for Scan<'a> {
    type Item = (KeyRef<'a>, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        self.0
            .by_ref()
            .find_map(|record| record.state.value().map(|value| (record.key, value)))
    }
}

impl FusedIterator for Scan<'_> {}

#[cfg(test)]
mod tests;
