//! A single leaf's mini-page: the in-memory overlay that buffers writes and
//! caches records above the leaf's base page (BF-Tree paper, §§3.1, 5).
//!
//! A logical leaf is a fenced base page plus at most one mini-page. The
//! mini-page is unfenced, may hold any record kind, and has a capacity from a
//! ladder of size classes. It lives in a block of the circular buffer, with
//! per-slot clock reference bits stored directly in slot bit 15.

use std::iter::{Flatten, FusedIterator};
use std::option;

use bf_tree_circular_buffer::{Block, CircularBuffer, Kind};
use bf_tree_node_id::LeafId;
use bf_tree_page::{Iter, KeyRef, Merge, Page, PageError, RecordRef, RecordState, UpsertOutcome};

/// Page header bytes; an empty unfenced page of capacity `c` holds `c - 32`
/// record bytes.
const HEADER_BYTES: usize = 32;

/// Slot directory bytes per record.
const SLOT_BYTES: usize = 8;

/// Leaf limits from which no size-class ladder can be derived.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid mini-page limits: {0}")]
pub struct SizeClassesError(pub &'static str);

/// Mini-page capacities, ascending: powers of two from 64 below the largest
/// class `M`, then `M`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeClasses(Vec<usize>);

impl SizeClasses {
    /// The ladder for leaves of capacity `leaf_capacity` with keys up to
    /// `max_key_len` and values up to `max_value_len` bytes.
    ///
    /// `M = floor64(L - 5K - V - 24)`, the largest mini-page whose merge with
    /// a full base page always fits one two-way split (see the admission
    /// proof in docs/design/bf-tree-mini-page.md). Requires `M >= 64` and a
    /// maximum record, `32 + 8 + K + V` bytes with the page header, to fit
    /// in `M`.
    pub fn derive(
        leaf_capacity: usize,
        max_key_len: usize,
        max_value_len: usize,
    ) -> Result<Self, SizeClassesError> {
        Page::check_capacity(leaf_capacity)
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

    /// The smallest class (64 bytes).
    pub fn smallest(&self) -> usize {
        self.0[0]
    }

    /// The largest class, `M`.
    pub fn largest(&self) -> usize {
        *self.0.last().expect("a ladder has at least one class")
    }

    /// Whether `capacity` is a member of this ladder.
    pub fn contains(&self, capacity: usize) -> bool {
        self.0.binary_search(&capacity).is_ok()
    }

    pub fn as_slice(&self) -> &[usize] {
        &self.0
    }

    /// The class after `capacity`, or `None` at `M` or for a non-class.
    fn next(&self, capacity: usize) -> Option<usize> {
        let index = self.0.binary_search(&capacity).ok()?;
        self.0.get(index + 1).copied()
    }

    /// The smallest class whose empty page holds `record_bytes` (slot, key,
    /// and value), or `None` if no class does.
    fn smallest_for(&self, record_bytes: usize) -> Option<usize> {
        self.0
            .iter()
            .copied()
            .find(|&class| class - HEADER_BYTES >= record_bytes)
    }
}

/// Shared read view of an unfenced mini-page backed by atomic bytes.
#[derive(Clone, Copy, Debug)]
pub struct MiniPage<'a>(&'a Page);

/// The answer a mini-page gives for a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup<'a> {
    /// A live value: `Insert` or `Cache`.
    Found(&'a [u8]),
    /// A known absence: `Delete` or `Phantom`.
    Absent,
    /// Not buffered; the base page decides.
    Miss,
}

impl<'a> MiniPage<'a> {
    /// View a circular-buffer block that holds a mini-page.
    pub fn from_block(block: &'a Block) -> Self {
        Self(Page::from_atomic(block.as_atomic_bytes()))
    }

    pub fn page(self) -> &'a Page {
        self.0
    }

    /// Look up `key` with one search and set its slot's clock reference bit on
    /// a hit. An empty key is a `Miss`.
    pub fn lookup_marking(self, key: &[u8]) -> Lookup<'a> {
        let Some(record) = self.0.get_marking(key) else {
            return Lookup::Miss;
        };
        match record.state {
            RecordState::Insert(value) | RecordState::Cache(value) => Lookup::Found(value),
            RecordState::Delete | RecordState::Phantom => Lookup::Absent,
        }
    }

    /// `Insert` and `Delete` records in key order: the batch a merge applies.
    pub fn dirty(self) -> impl Iterator<Item = RecordRef<'a>> + Clone {
        self.0
            .iter()
            .filter(|record| record.state.kind().is_dirty())
    }

    /// Whether the mini-page holds no dirty records, so freeing it loses
    /// nothing and requires no disk I/O.
    pub fn is_clean(self) -> bool {
        self.dirty().next().is_none()
    }
}

/// Live `(key, value)` pairs in `[start, end)` from `base` overlaid with
/// `mini`: the mini-page wins an equal key, and `Delete` or `Phantom` hide
/// their keys. Bounds follow [`Page::range`].
pub fn scan<'a>(
    base: &'a Page,
    mini: Option<MiniPage<'a>>,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> Result<Scan<'a>, PageError> {
    let base = base.range(start, end)?;
    let mini = mini.map(|mini| mini.0.range(start, end)).transpose()?;

    Ok(Scan(Merge::new(base, mini.into_iter().flatten())))
}

/// Live `(key, value)` pairs of a logical leaf in key order. Created by [`scan`].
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

/// What [`buffer`] did with a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Buffered,
    /// A clean record met a dirty one for the same key; nothing changed.
    SkippedDirty,
    /// The mini-page is at the largest class and full. Nothing changed; the
    /// caller merges it into the base page and buffers again.
    NeedsMerge,
}

/// A record [`buffer`] could not take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BufferError {
    /// The circular buffer has no room. The leaf's logical content is
    /// unchanged.
    #[error("circular buffer is full")]
    Full,
    #[error(transparent)]
    Page(#[from] PageError),
}

/// Buffer one record in the leaf's mini-page, creating and growing it as
/// needed.
///
/// A missing mini-page is allocated at the smallest class that holds the
/// record. A full one is compacted when that frees enough room, and
/// otherwise copied into the next class, dropping cold clean records. At the
/// largest class the result is [`WriteOutcome::NeedsMerge`].
pub fn buffer(
    slot: &mut Option<Block>,
    circular_buffer: &CircularBuffer,
    leaf: LeafId,
    classes: &SizeClasses,
    key: &[u8],
    state: RecordState<'_>,
) -> Result<WriteOutcome, BufferError> {
    if key.is_empty() {
        return Err(PageError::EmptyKey.into());
    }
    let record = record_bytes(key, state);
    let first_class = classes
        .smallest_for(record)
        .ok_or(PageError::RecordTooLarge)?;

    let fresh = slot.is_none();
    if fresh {
        let mut block = circular_buffer
            .alloc(first_class, Kind::Mini, leaf)
            .ok_or(BufferError::Full)?;
        Page::init(block.as_mut()).expect("size classes are legal capacities");
        *slot = Some(block);
    }

    loop {
        let block = slot.as_mut().expect("the slot holds a mini-page");
        let page = Page::from_bytes_mut(block.as_mut());
        let error = match apply(page, key, state) {
            Ok(outcome) => return Ok(outcome),
            Err(error) => error,
        };

        match error {
            // Holes can make room without a copy.
            PageError::PageFull if page.compact() > 0 => {}
            // `RecordTooLarge` means the record does not fit even an empty page
            // of this class; only growth helps.
            PageError::PageFull | PageError::RecordTooLarge => {
                let capacity = page.capacity();
                let Some(next) = classes.next(capacity) else {
                    return Ok(WriteOutcome::NeedsMerge);
                };
                // Allocate before taking the old mini-page out, so a full
                // circular buffer leaves the slot intact.
                let mut grown = circular_buffer
                    .alloc(next, Kind::Mini, leaf)
                    .ok_or(BufferError::Full)?;
                let src = Page::from_atomic(
                    slot.as_ref()
                        .expect("the slot holds a mini-page")
                        .as_atomic_bytes(),
                );
                copy_if(src, grown.as_mut(), |record, marked| {
                    record.state.kind().is_dirty() || marked
                });
                let old = slot.replace(grown).expect("the slot held a mini-page");
                circular_buffer.free(old);
            }
            error => {
                if fresh {
                    let old = slot.take().expect("allocated above");
                    circular_buffer.free(old);
                }
                return Err(error.into());
            }
        }
    }
}

/// Copy a mini-page into a fresh same-size block at the tail of
/// `circular_buffer`, dropping unreferenced clean records and clearing
/// reference bits. Returns `false` (leaving `slot` unchanged) if the circular
/// buffer has no room.
pub fn relocate(slot: &mut Block, circular_buffer: &CircularBuffer, leaf: LeafId) -> bool {
    let Some(mut fresh) = circular_buffer.alloc(slot.as_ref().len(), Kind::Mini, leaf) else {
        return false;
    };
    let src = Page::from_atomic(slot.as_atomic_bytes());
    copy_if(src, fresh.as_mut(), |record, marked| {
        record.state.kind().is_dirty() || marked
    });
    let old = std::mem::replace(slot, fresh);
    circular_buffer.free(old);
    true
}

fn record_bytes(key: &[u8], state: RecordState<'_>) -> usize {
    SLOT_BYTES + key.len() + state.value().map_or(0, <[u8]>::len)
}

/// Insert or replace one record in an unfenced mini-page, keeping dirty
/// records when a clean record arrives for the same key.
fn apply(page: &mut Page, key: &[u8], state: RecordState<'_>) -> Result<WriteOutcome, PageError> {
    let incoming_dirty = state.kind().is_dirty();
    match page.upsert_if(key, state, |existing| {
        incoming_dirty || !existing.is_dirty()
    })? {
        UpsertOutcome::Inserted | UpsertOutcome::Replaced => Ok(WriteOutcome::Buffered),
        UpsertOutcome::Skipped => Ok(WriteOutcome::SkippedDirty),
    }
}

/// Initialize `dst` as an unfenced mini-page containing every record of `src`
/// matched by `keep(record, referenced)`, with clear reference bits.
fn copy_if<'d>(
    src: &Page,
    dst: &'d mut [u8],
    keep: impl Fn(RecordRef<'_>, bool) -> bool,
) -> &'d mut Page {
    let copy = Page::init(dst).expect("size classes are legal capacities");
    for (record, marked) in src.iter_marked() {
        if keep(record, marked) {
            // Mini-pages are unfenced (empty prefix), so `suffix()` is the full key.
            debug_assert!(record.key.prefix().is_empty());
            copy.upsert(record.key.suffix(), record.state)
                .expect("the destination holds the kept records");
        }
    }
    copy
}

#[cfg(test)]
mod tests;
