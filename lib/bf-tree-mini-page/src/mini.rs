use std::sync::atomic::AtomicU8;

use bf_tree_circular_buffer::Block;
use bf_tree_page::{Page, PageError, RecordRef, RecordState, UpsertOutcome};

/// Shared read view of an unfenced mini-page backed by atomic bytes.
#[derive(Clone, Copy, Debug)]
pub struct MiniPage<'a>(&'a Page);

/// Exclusive mutable view of an unfenced mini-page.
#[derive(Debug)]
pub struct MiniPageMut<'a>(&'a mut Page);

/// What [`MiniPageMut::apply`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    Applied,
    /// A clean record arrived for a key with a dirty record, which is newer
    /// than the base page; the dirty record stays.
    SkippedDirty,
}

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
    /// View atomic bytes that hold a mini-page.
    pub fn from_atomic(bytes: &'a [AtomicU8]) -> Self {
        Self(Page::from_atomic(bytes))
    }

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

    /// Rebuild into `dst`. With `discard_cold_clean`, `Cache` and `Phantom`
    /// records whose reference bit is clear are dropped. The copy starts with
    /// clear reference bits. Panics if the kept records do not fit `dst`.
    pub fn copy_into<'d>(self, dst: &'d mut [u8], discard_cold_clean: bool) -> MiniPageMut<'d> {
        let copy = MiniPageMut::init(dst);
        for (record, referenced) in self.0.iter_marked() {
            if discard_cold_clean && !record.state.kind().is_dirty() && !referenced {
                continue;
            }
            // Mini-pages are unfenced (empty prefix), so `suffix()` is the full key.
            debug_assert!(record.key.prefix().is_empty());
            copy.0
                .upsert(record.key.suffix(), record.state)
                .expect("the destination holds the kept records");
        }
        copy
    }

    /// `Insert` and `Delete` records in key order: the batch a merge applies.
    pub fn dirty(self) -> impl Iterator<Item = RecordRef<'a>> + Clone {
        self.0
            .iter()
            .filter(|record| record.state.kind().is_dirty())
    }
}

impl<'a> MiniPageMut<'a> {
    /// Initialize an empty mini-page over `bytes`. Panics unless `bytes.len()`
    /// is a legal page capacity, as every size class is.
    pub fn init(bytes: &'a mut [u8]) -> Self {
        Self(Page::init(bytes).expect("size classes are legal capacities"))
    }

    /// View mutable bytes that hold a mini-page.
    pub fn from_bytes(bytes: &'a mut [u8]) -> Self {
        Self(Page::from_bytes_mut(bytes))
    }

    /// View a circular-buffer block mutably as a mini-page.
    pub fn from_block(block: &'a mut Block) -> Self {
        Self(Page::from_bytes_mut(block.as_mut()))
    }

    pub fn as_ref(&self) -> MiniPage<'_> {
        MiniPage(self.0)
    }

    pub fn page(&self) -> &Page {
        self.0
    }

    #[cfg(test)]
    pub(crate) fn page_mut(&mut self) -> &mut Page {
        self.0
    }

    /// Insert or replace a record.
    ///
    /// | Incoming | Nothing buffered | Dirty buffered | Clean buffered |
    /// | --- | --- | --- | --- |
    /// | `Insert(v)` | Insert | Replace | Replace |
    /// | `Delete` | Key-only tombstone | Replace | Replace |
    /// | `Cache(v)`, `Phantom` | Insert | `SkippedDirty` | Replace |
    ///
    /// A `Delete` of an unbuffered key leaves a tombstone, because the base
    /// page may hold the key. Returns `PageFull` or `RecordTooLarge` with the
    /// page unchanged; it never compacts or grows.
    pub fn apply(&mut self, key: &[u8], state: RecordState<'_>) -> Result<Apply, PageError> {
        let incoming_dirty = state.kind().is_dirty();
        match self.0.upsert_if(key, state, |existing| {
            incoming_dirty || !existing.is_dirty()
        })? {
            UpsertOutcome::Inserted | UpsertOutcome::Replaced => Ok(Apply::Applied),
            UpsertOutcome::Skipped => Ok(Apply::SkippedDirty),
        }
    }

    /// Pack the payloads; slot positions and reference bits are preserved.
    pub fn compact(&mut self) -> usize {
        self.0.compact()
    }
}
