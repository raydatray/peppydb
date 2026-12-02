use zerocopy::FromBytes;

use bf_tree_circular_buffer::Block;
use bf_tree_page::{Page, PageError, RecordRef, RecordState, UpsertOutcome};

use super::RefBits;

/// Shared read view of an unfenced mini-page overlaying a base leaf.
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
    /// View bytes that hold a mini-page. Panics if they are too short for a
    /// page header.
    pub fn from_bytes(bytes: &'a [u8]) -> Self {
        Self(Page::ref_from_bytes(bytes).expect("mini-page bytes hold a page header"))
    }

    /// View a circular-buffer block that holds a mini-page.
    pub fn from_block(block: &'a Block) -> Self {
        Self::from_bytes(block.as_ref())
    }

    pub fn page(self) -> &'a Page {
        self.0
    }

    /// Look up `key` with one search and mark its reference bit on a hit.
    /// An empty key is a `Miss`.
    pub fn lookup_marking(self, refs: &RefBits, key: &[u8]) -> Lookup<'a> {
        let Ok(Some(index)) = self.0.find_index(key) else {
            return Lookup::Miss;
        };
        refs.mark(index);
        match self.0.record_at(index).state {
            RecordState::Insert(value) | RecordState::Cache(value) => Lookup::Found(value),
            RecordState::Delete | RecordState::Phantom => Lookup::Absent,
        }
    }

    /// Rebuild into `dst`. With `discard_cold_clean`, `Cache` and `Phantom`
    /// records whose bit is clear are dropped. The caller starts the copy with
    /// clear bits. Panics if the kept records do not fit `dst`; callers copy
    /// into a class at least as large as the content.
    pub fn copy_into<'d>(
        self,
        refs: &RefBits,
        dst: &'d mut [u8],
        discard_cold_clean: bool,
    ) -> MiniPageMut<'d> {
        let copy = MiniPageMut::init(dst);
        let mut key = Vec::new();
        for (index, record) in self.0.iter().enumerate() {
            if discard_cold_clean && !record.state.kind().is_dirty() && !refs.is_set(index) {
                continue;
            }
            key.clear();
            key.extend(record.key.bytes());
            copy.0
                .try_insert_record(&key, record.state)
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
    /// Initialize an empty mini-page over `bytes`. Panics unless
    /// `bytes.len()` is a legal page capacity, as every size class is.
    pub fn init(bytes: &'a mut [u8]) -> Self {
        Self(Page::init(bytes).expect("size classes are legal capacities"))
    }

    pub fn from_bytes_mut(bytes: &'a mut [u8]) -> Self {
        Self(Page::mut_from_bytes(bytes).expect("mini-page bytes hold a page header"))
    }

    pub fn from_block(block: &'a mut Block) -> Self {
        Self::from_bytes_mut(block.as_mut())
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

    /// Insert or replace a record, keeping reference bit `i` with slot `i`.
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
    pub fn apply(
        &mut self,
        refs: &mut RefBits,
        key: &[u8],
        state: RecordState<'_>,
    ) -> Result<Apply, PageError> {
        if let Some(index) = self.0.find_index(key)?
            && self.0.record_at(index).state.kind().is_dirty()
            && !state.kind().is_dirty()
        {
            return Ok(Apply::SkippedDirty);
        }

        let (outcome, index) = self.0.upsert_indexed(key, state)?;
        if outcome == UpsertOutcome::Inserted {
            refs.insert(index);
        }
        Ok(Apply::Applied)
    }

    /// Pack the payloads; slot positions, and so reference bits, are kept.
    pub fn compact(&mut self) -> usize {
        self.0.compact()
    }
}

/// One mini-page's storage: its circular-buffer block and the reference
/// bits beside it.
#[derive(Debug)]
pub struct Mini {
    pub block: Block,
    pub refs: Box<RefBits>,
}

impl Mini {
    /// Initialize `block` as an empty mini-page.
    pub fn new(mut block: Block) -> Self {
        MiniPageMut::init(block.as_mut());
        Self {
            block,
            refs: Box::default(),
        }
    }

    pub fn as_ref(&self) -> MiniPage<'_> {
        MiniPage::from_block(&self.block)
    }

    pub fn page(&self) -> &Page {
        self.as_ref().page()
    }

    pub fn lookup_marking(&self, key: &[u8]) -> Lookup<'_> {
        self.as_ref().lookup_marking(&self.refs, key)
    }

    pub fn apply(&mut self, key: &[u8], state: RecordState<'_>) -> Result<Apply, PageError> {
        MiniPageMut::from_block(&mut self.block).apply(&mut self.refs, key, state)
    }

    pub fn compact(&mut self) -> usize {
        MiniPageMut::from_block(&mut self.block).compact()
    }

    /// Copy into `dst`, as [`MiniPage::copy_into`], and clear its bits.
    pub fn copy_into(&self, dst: &mut Mini, discard_cold_clean: bool) {
        self.as_ref()
            .copy_into(&self.refs, dst.block.as_mut(), discard_cold_clean);
        dst.refs.clear();
    }
}
