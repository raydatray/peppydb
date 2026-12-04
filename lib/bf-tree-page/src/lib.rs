//! Packed slotted pages backed by caller-owned storage.
//!
//! ```
//! use bf_tree_page::{Page, RecordState};
//!
//! let mut storage = [0; 128];
//! let page = Page::init(&mut storage).unwrap();
//! page.upsert(b"30", RecordState::Insert(b"cat")).unwrap();
//! page.upsert(b"10", RecordState::Insert(b"dog")).unwrap();
//! page.upsert(b"20", RecordState::Insert(b"owl")).unwrap();
//!
//! // Reads need only a shared reference.
//! let page: &Page = page;
//! assert_eq!(page.get(b"20").unwrap().state, RecordState::Insert(b"owl"));
//!
//! // Keys are borrowed logical views; materialize them only when needed.
//! let records: Vec<_> = page
//!     .iter()
//!     .map(|record| (record.key.to_vec(), record.state.value()))
//!     .collect();
//! assert_eq!(records, vec![
//!     (b"10".to_vec(), Some(b"dog".as_slice())),
//!     (b"20".to_vec(), Some(b"owl".as_slice())),
//!     (b"30".to_vec(), Some(b"cat".as_slice())),
//! ]);
//! assert!(page.iter().all(|record| record.key.cmp_bytes(b"05").is_gt()));
//! for record in page {
//!     assert_eq!(page.get(&record.key.to_vec()), Some(record));
//! }
//! ```

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(
    clippy::undocumented_unsafe_blocks,
    clippy::multiple_unsafe_ops_per_block
)]

use std::cmp::Ordering;
use std::iter::FusedIterator;
use std::ops::Range;
use std::sync::atomic::AtomicU8;

use bf_tree_node_id::LeafId;

mod key;
mod layout;
mod merge;
mod validate;

pub use key::KeyRef;
use layout::{
    COUNT_MASK, HAS_FENCES, HEADER_BYTES, HIGH_INFINITY, LOW_INFINITY, MAX_KEY_LEN, MAX_VALUE_LEN,
    NO_LEAF, SLOT_BYTES, Slot,
};
pub use layout::{Fence, Fences, Page, RecordKind, RecordRef, RecordState};
pub use merge::{LeafSplit, Merge};
use validate::checksum;
pub use validate::{raw_header_stamps, verify_stored_checksum};

/// An operation rejected before changing any page bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PageError {
    #[error("page capacity must be a multiple of 64 from 64 through 4096 bytes")]
    InvalidCapacity,
    #[error("key must not be empty")]
    EmptyKey,
    #[error("record does not fit in an empty page")]
    RecordTooLarge,
    /// The current physical path needs more contiguous space than is available.
    #[error("page has insufficient free space for the record")]
    PageFull,
    #[error("finite page fences must satisfy lower < upper")]
    InvalidFences,
    #[error("fence slots and keys do not fit in the page")]
    FencesTooLarge,
    #[error("key is outside the page fence range")]
    KeyOutOfRange,
    #[error("range start must not exceed its end")]
    InvalidRange,
    #[error("split destination capacity must equal the source capacity")]
    CapacityMismatch,
    #[error("records cannot form two fenced pages that fit and each keep a record")]
    CannotSplit,
    /// A merge batch is unsorted or holds a clean record.
    #[error("invalid merge batch: {0}")]
    InvalidBatch(&'static str),
    /// Stored bytes failed [`Page::validate`]; the reason names the first
    /// check that failed.
    #[error("corrupt page: {0}")]
    Corrupt(&'static str),
    /// A leaf ID does not fit the page header's 32-bit `leaf` field.
    #[error("leaf ID does not fit the page header's 32-bit leaf field")]
    LeafIdTooLarge,
}

/// Whether a successful upsert created a slot, replaced an existing record, or
/// kept the existing record unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpsertOutcome {
    Inserted,
    Replaced,
    Skipped,
}

impl Page {
    /// Zero the buffer and initialize an empty unfenced page that borrows it.
    ///
    /// Invalid capacities leave the supplied buffer unchanged.
    pub fn init(bytes: &mut [u8]) -> Result<&mut Self, PageError> {
        let capacity = bytes.len();
        Self::check_capacity(capacity)?;

        bytes.fill(0);

        let page = Self::from_bytes_mut(bytes);

        // The validated capacity bounds both encoded sizes to u16.
        let header = page.header_mut();
        header.capacity.set(capacity as u16);
        header.remaining_size.set((capacity - HEADER_BYTES) as u16);
        header.leaf.set(NO_LEAF);

        Ok(page)
    }

    /// Initialize an empty fenced page, copying finite bounds into its storage.
    ///
    /// With two finite bounds, the page stores their longest common prefix once,
    /// as the start of the full low fence, and omits it from the high fence and
    /// every ordinary record. Every key in `[lower, upper)` shares that prefix.
    /// Unbounded or one-sided pages use an empty prefix.
    ///
    /// Checks capacity, finite bound ordering, then compressed fence storage
    /// size before changing any bytes. The returned page borrows only `bytes`.
    pub fn init_with_fences<'b>(
        bytes: &'b mut [u8],
        fences: Fences<&[u8]>,
    ) -> Result<&'b mut Self, PageError> {
        Self::init_fenced(
            bytes,
            Fences {
                lower: fences.lower.map(KeyRef::from),
                upper: fences.upper.map(KeyRef::from),
            },
        )
    }

    pub fn check_capacity(capacity: usize) -> Result<(), PageError> {
        if !(64..=4096).contains(&capacity) || !capacity.is_multiple_of(64) {
            return Err(PageError::InvalidCapacity);
        }

        Ok(())
    }

    /// Number of records, including tombstones and phantoms but not fences.
    pub fn len(&self) -> usize {
        self.slot_count() - self.record_start()
    }

    /// Whether the page contains no records.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total buffer length in bytes, including the header.
    pub fn capacity(&self) -> usize {
        usize::from(self.header().capacity.get())
    }

    /// The leaf this stored base page belongs to, or `None`. Only pages the
    /// tree has written to its store carry one.
    pub fn leaf(&self) -> Option<LeafId> {
        match self.header().leaf.get() {
            NO_LEAF => None,
            raw => LeafId::new(u64::from(raw)),
        }
    }

    /// Borrow the page's structural bounds, or `None` on an unfenced page.
    pub fn fences(&self) -> Option<Fences<KeyRef<'_>>> {
        if self.record_start() == 0 {
            return None;
        }

        // Check for infinity sentinels before slicing.
        let prefix = self.prefix();
        let decode = |index, infinity, omitted| {
            let prefix = &prefix[..omitted];
            let slot = self.slot(index);

            if slot.offset.get() == infinity {
                return Fence::Unbounded;
            }

            let suffix = slot.stored_key_range(prefix.len());
            Fence::Key(KeyRef::new(prefix, self.payload_slice(suffix)))
        };

        Some(Fences {
            lower: decode(0, LOW_INFINITY, 0),
            upper: decode(1, HIGH_INFINITY, prefix.len()),
        })
    }

    /// Borrow a stored record for `key`, or `None` on a miss (including empty
    /// or out-of-range keys).
    ///
    /// Tombstones and phantoms return `Some` with their explicit absence state.
    /// Reads leave all bytes unchanged.
    pub fn get(&self, key: &[u8]) -> Option<RecordRef<'_>> {
        if key.is_empty() {
            return None;
        }

        self.search(key).ok().map(|index| self.record_at(index))
    }

    /// Look up `key` on a mini-page and set its slot's clock reference bit on a
    /// hit. An empty key or miss returns `None`.
    pub fn get_marking(&self, key: &[u8]) -> Option<RecordRef<'_>> {
        if key.is_empty() {
            return None;
        }

        let index = self.search(key).ok()?;
        self.mark_ref(self.record_start() + index);

        Some(self.record_at(index))
    }

    /// Borrow all record states in lexicographic key order without allocation.
    pub fn iter(&self) -> Iter<'_> {
        Iter {
            page: self,
            indices: 0..self.len(),
        }
    }

    /// Borrow all records in key order alongside each slot's clock reference bit.
    pub fn iter_marked(&self) -> IterMarked<'_> {
        IterMarked {
            page: self,
            start: self.record_start(),
            indices: 0..self.len(),
        }
    }

    /// Borrow records in `[start, end)` using two lower-bound searches.
    ///
    /// `None` is unbounded; an empty byte slice is a finite bound. Equal bounds
    /// yield an empty iterator; reversed bounds return [`PageError::InvalidRange`].
    /// Bounds may extend beyond page fences. The result borrows only the page,
    /// includes every record state, and takes `O(log n + output)` comparisons.
    pub fn range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> Result<Iter<'_>, PageError> {
        if let (Some(start), Some(end)) = (start, end)
            && start > end
        {
            return Err(PageError::InvalidRange);
        }

        let bound = |key: &[u8]| self.search(key).unwrap_or_else(|index| index);
        let start = start.map_or(0, bound);
        let end = end.map_or(self.len(), bound);

        Ok(Iter {
            page: self,
            indices: start..end,
        })
    }

    /// Insert or replace `key` using existing storage and the contiguous free
    /// gap.
    ///
    /// Deleting an existing entry clears its value length so compaction can
    /// reclaim the old value bytes. Smaller replacements leave holes; growing
    /// ones allocate a complete new payload. No path compacts implicitly, and
    /// every error preserves the complete page image.
    pub fn upsert(
        &mut self,
        key: &[u8],
        state: RecordState<'_>,
    ) -> Result<UpsertOutcome, PageError> {
        self.upsert_if(key, state, |_| true)
    }

    /// Insert `key` if absent, or replace it when `should_replace(existing_kind)`
    /// returns `true`. Returns [`UpsertOutcome::Skipped`] without mutating the
    /// page when an existing entry is kept.
    pub fn upsert_if(
        &mut self,
        key: &[u8],
        state: RecordState<'_>,
        should_replace: impl FnOnce(RecordKind) -> bool,
    ) -> Result<UpsertOutcome, PageError> {
        let needed = self.record_size(key, state)?;
        let record = match self.search(key) {
            Ok(record) => record,
            Err(record) => {
                self.insert_at(record, KeyRef::from(key), state)?;
                return Ok(UpsertOutcome::Inserted);
            }
        };
        let index = record + self.record_start();

        let mut slot = self.slot(index);
        if !should_replace(slot.kind()) {
            return Ok(UpsertOutcome::Skipped);
        }

        let value = state.value().unwrap_or_default();
        if value.len() <= slot.value_len() {
            let start = self.suffix_range(&slot).end;
            self.as_bytes_mut()[start..start + value.len()].copy_from_slice(value);

            slot.set_value_len(value.len() as u16);
        } else {
            let payload_len = needed - SLOT_BYTES;
            let free = self.free_bytes();
            if payload_len > free {
                return Err(PageError::PageFull);
            }

            let end = HEADER_BYTES + self.slot_count() * SLOT_BYTES + free;
            let offset = end - payload_len;
            let suffix = &key[self.prefix_len()..];
            let value_start = offset + suffix.len();
            let bytes = self.as_bytes_mut();
            bytes[offset..value_start].copy_from_slice(suffix);
            bytes[value_start..end].copy_from_slice(value);

            slot.offset.set(offset as u16);
            slot.set_value_len(value.len() as u16);

            self.header_mut()
                .remaining_size
                .set((free - payload_len) as u16);
        }
        slot.set_kind(state.kind());
        self.slots_mut()[index] = slot;

        Ok(UpsertOutcome::Replaced)
    }

    /// Physically erase a stored entry of any kind and return whether it existed.
    ///
    /// Use this only on a complete base or full page. On a mini-page, erasing a
    /// key lets reads fall through to an older copy on the base page; buffer
    /// [`RecordState::Delete`] with [`Page::upsert`] instead.
    ///
    /// Frees the slot immediately; the payload becomes reclaimable by [`Page::compact`].
    pub fn remove(&mut self, key: &[u8]) -> Result<bool, PageError> {
        self.check_key(key)?;

        let Ok(index) = self.search(key) else {
            return Ok(false);
        };

        let index = index + self.record_start();
        let count = self.slot_count();
        self.slots_mut().copy_within(index + 1..count, index);
        let free = self.free_bytes();
        let header = self.header_mut();
        let flags = header.count_and_flags.get() & !COUNT_MASK;

        header.count_and_flags.set(flags | (count - 1) as u16);
        header.remaining_size.set((free + SLOT_BYTES) as u16);

        Ok(true)
    }

    /// Pack every stored payload and return the bytes recovered into the gap.
    /// Returns `0` immediately without copying when no holes exist.
    ///
    /// Preserves all record states, slot reference bits, and header metadata.
    /// Uses one bounded 4096-byte scratch image, without heap allocation. No
    /// pending write is applied and no records are discarded.
    pub fn compact(&mut self) -> usize {
        let recovered = self.reclaimable_bytes();
        if recovered == 0 {
            return 0;
        }

        let capacity = self.capacity();

        let mut scratch = [0; 4096];
        scratch[..HEADER_BYTES].copy_from_slice(&self.as_bytes_mut()[..HEADER_BYTES]);

        let destination = Page::from_bytes_mut(&mut scratch[..capacity]);

        self.pack_payloads_into(destination);
        self.as_bytes_mut()
            .copy_from_slice(destination.as_bytes_mut());

        recovered
    }

    /// Stamp `leaf` and `write_seq` into the header and store the page's
    /// CRC32C checksum. Rejects leaf IDs beyond 32 bits without mutating the
    /// page. Call as the last mutation before writing a base page to the store.
    pub fn seal(&mut self, leaf: LeafId, write_seq: u64) -> Result<(), PageError> {
        let raw = u32::try_from(leaf.raw())
            .ok()
            .filter(|&raw| raw != NO_LEAF)
            .ok_or(PageError::LeafIdTooLarge)?;

        let header = self.header_mut();
        header.leaf.set(raw);
        header.write_seq.set(write_seq);

        let crc = checksum(self.as_bytes_mut());
        self.header_mut().crc.set(crc);

        Ok(())
    }

    pub(crate) fn init_fenced<'b>(
        bytes: &'b mut [u8],
        fences: Fences<KeyRef<'_>>,
    ) -> Result<&'b mut Self, PageError> {
        Self::check_capacity(bytes.len())?;

        let prefix_len = Self::fence_prefix_len(fences)?;

        // The low fence stores its full key; the high fence omits the prefix.
        let lower_len = fences.lower.key().map_or(0, KeyRef::len);
        let upper_len = fences.upper.key().map_or(0, KeyRef::len);
        if lower_len > MAX_KEY_LEN || upper_len > MAX_KEY_LEN {
            return Err(PageError::FencesTooLarge);
        }

        let upper_stored = upper_len - prefix_len;
        let needed = 2 * SLOT_BYTES + lower_len + upper_stored;
        if needed > bytes.len() - HEADER_BYTES {
            return Err(PageError::FencesTooLarge);
        }

        // Validation is complete; from here on, the buffer changes.
        let page = Self::init(bytes)?;
        let capacity = page.capacity();
        let header = page.header_mut();
        header.count_and_flags.set(HAS_FENCES | 2);
        // The fit check bounds the prefix by the capacity.
        header.prefix_len.set(prefix_len as u16);
        header
            .remaining_size
            .set((capacity - HEADER_BYTES - needed) as u16);

        // Fence payloads sit at the end of the page: low fence last, high just below.
        let lower_offset = capacity - lower_len;
        let upper_offset = lower_offset - upper_stored;
        page.install_fence(0, fences.lower, lower_offset);
        page.install_fence(1, fences.upper, upper_offset);

        Ok(page)
    }

    /// Append a pre-validated, strictly-ordered record to the end of this page
    /// in `O(1)` time without searching. Used by merge/split rebuilds.
    pub(crate) fn push_record(&mut self, record: RecordRef<'_>) {
        self.insert_at(self.len(), record.key, record.state)
            .expect("selection budgeted every record");
    }

    /// The record at `index` in key order. Panics if `index >= self.len()`.
    pub(crate) fn record_at(&self, index: usize) -> RecordRef<'_> {
        assert!(index < self.len(), "record index out of bounds");

        let slot = self.slot(self.record_start() + index);
        let suffix = self.suffix_range(&slot);
        let value = suffix.end..suffix.end + slot.value_len();

        let state = match slot.kind() {
            RecordKind::Insert => RecordState::Insert(self.payload_slice(value)),
            RecordKind::Delete => RecordState::Delete,
            RecordKind::Cache => RecordState::Cache(self.payload_slice(value)),
            RecordKind::Phantom => RecordState::Phantom,
        };

        RecordRef {
            key: KeyRef::new(self.prefix(), self.payload_slice(suffix)),
            state,
        }
    }

    /// Space available to a single ordinary record, including its slot.
    pub(crate) fn record_capacity(&self) -> usize {
        let fence_bytes: usize = (0..self.record_start())
            .map(|index| SLOT_BYTES + self.payload_range(index).map_or(0, |payload| payload.len()))
            .sum();

        self.capacity() - HEADER_BYTES - fence_bytes
    }

    /// Bytes for a new slot, stored suffix, and value. After `check_key`, the
    /// key starts with the prefix, so the suffix length cannot underflow.
    pub(crate) fn record_size<'k>(
        &self,
        key: impl Into<KeyRef<'k>>,
        state: RecordState<'_>,
    ) -> Result<usize, PageError> {
        let key = key.into();
        self.check_key(key)?;

        let value_len = state.value().map_or(0, <[u8]>::len);
        if key.len() > MAX_KEY_LEN || value_len > MAX_VALUE_LEN {
            return Err(PageError::RecordTooLarge);
        }

        let size = SLOT_BYTES + (key.len() - self.prefix_len()) + value_len;
        if size > self.record_capacity() {
            return Err(PageError::RecordTooLarge);
        }

        Ok(size)
    }

    /// Unreachable payload bytes, excluding the contiguous free gap.
    pub(crate) fn reclaimable_bytes(&self) -> usize {
        let reachable: usize = (0..self.slot_count())
            .filter_map(|index| self.payload_range(index))
            .map(|payload| payload.len())
            .sum();

        self.capacity()
            - HEADER_BYTES
            - self.slot_count() * SLOT_BYTES
            - reachable
            - self.free_bytes()
    }

    /// The longest common prefix of two finite fences, or 0 if either is unbounded.
    fn fence_prefix_len(fences: Fences<KeyRef<'_>>) -> Result<usize, PageError> {
        let (Fence::Key(lower), Fence::Key(upper)) = (fences.lower, fences.upper) else {
            return Ok(0);
        };

        if lower >= upper {
            return Err(PageError::InvalidFences);
        }

        Ok(lower
            .bytes()
            .zip(upper.bytes())
            .take_while(|(a, b)| a == b)
            .count())
    }

    /// Store fence `index` (0 = low, 1 = high): copy its stored bytes to `offset`
    /// and write its slot. Requires the header's fence flag, count, and prefix.
    fn install_fence(&mut self, index: usize, fence: Fence<KeyRef<'_>>, offset: usize) {
        let (sentinel, omitted) = match index {
            0 => (LOW_INFINITY, 0),
            _ => (HIGH_INFINITY, self.prefix_len()),
        };

        let slot = match fence {
            Fence::Unbounded => {
                Slot::new(sentinel, KeyRef::new(b"", b""), 0, 0, RecordKind::Insert)
            }
            Fence::Key(key) => {
                let stored = key.skip(omitted);
                stored.copy_into(&mut self.as_bytes_mut()[offset..offset + stored.len()]);

                Slot::new(offset as u16, key, omitted, 0, RecordKind::Insert)
            }
        };

        self.slots_mut()[index] = slot;
    }

    /// Reject empty and out-of-range keys. Out-of-range keys are errors, not misses.
    pub(crate) fn check_key<'k>(&self, key: impl Into<KeyRef<'k>>) -> Result<(), PageError> {
        let key = key.into();
        if key.is_empty() {
            return Err(PageError::EmptyKey);
        }

        if let Some(fences) = self.fences()
            && (fences.lower.key().is_some_and(|lower| key < lower)
                || fences.upper.key().is_some_and(|upper| key >= upper))
        {
            return Err(PageError::KeyOutOfRange);
        }

        Ok(())
    }

    /// `Ok(index)` if `key` is stored, else `Err(insertion index)`.
    pub(crate) fn search(&self, key: &[u8]) -> Result<usize, usize> {
        let prefix = self.prefix();
        match key.strip_prefix(prefix) {
            Some(query) => {
                let query_word = u16::from_be_bytes(Slot::preview_bytes(query));

                self.record_slot_chunks()
                    .binary_search_by(|raw| self.compare_slot(raw, query, query_word))
            }
            None if key < prefix => Err(0),
            None => Err(self.len()),
        }
    }

    fn compare_slot(
        &self,
        raw: &[AtomicU8; SLOT_BYTES],
        query: &[u8],
        query_word: u16,
    ) -> Ordering {
        u16::from_be_bytes(Slot::preview_from_atomic(raw))
            .cmp(&query_word)
            .then_with(|| {
                let slot = Slot::from_atomic(raw);
                self.payload_slice(self.suffix_range(&slot)).cmp(query)
            })
    }

    fn insert_at(
        &mut self,
        index: usize,
        key: KeyRef<'_>,
        state: RecordState<'_>,
    ) -> Result<(), PageError> {
        let count = self.slot_count();
        let index = index + self.record_start();
        let omitted = self.prefix_len();
        let suffix = key.skip(omitted);
        let value = state.value().unwrap_or_default();
        let payload_len = suffix.len() + value.len();
        let needed = SLOT_BYTES + payload_len;

        let free = self.free_bytes();
        if needed > free {
            return Err(PageError::PageFull);
        }

        let payload_start = HEADER_BYTES + count * SLOT_BYTES + free;
        let offset = payload_start - payload_len;
        let value_start = offset + suffix.len();

        let bytes = self.as_bytes_mut();
        suffix.copy_into(&mut bytes[offset..value_start]);
        bytes[value_start..payload_start].copy_from_slice(value);

        let slots = self.slots_mut_with_len(count + 1);
        slots.copy_within(index..count, index + 1);
        slots[index] = Slot::new(
            offset as u16,
            key,
            omitted,
            value.len() as u16,
            state.kind(),
        );

        let header = self.header_mut();
        let flags = header.count_and_flags.get() & !COUNT_MASK;
        header.count_and_flags.set(flags | (count + 1) as u16);
        header.remaining_size.set((free - needed) as u16);

        Ok(())
    }

    fn pack_payloads_into(&self, destination: &mut Page) {
        let mut end = self.capacity();
        let count = self.slot_count();

        for index in 0..count {
            let mut packed = self.slot(index);

            if let Some(payload) = self.payload_range(index) {
                let len = payload.len();
                end -= len;
                destination.as_bytes_mut()[end..end + len]
                    .copy_from_slice(self.payload_slice(payload));

                packed.offset.set(end as u16);
            }

            destination.slots_mut()[index] = packed;
        }

        destination
            .header_mut()
            .remaining_size
            .set((end - HEADER_BYTES - count * SLOT_BYTES) as u16);
    }

    #[cfg(test)]
    pub(crate) fn write_seq(&self) -> u64 {
        self.header().write_seq.get()
    }

    #[cfg(test)]
    pub(crate) fn compare_suffix(&self, slot: &Slot, query: &[u8]) -> Ordering {
        u16::from_be_bytes(slot.preview)
            .cmp(&u16::from_be_bytes(Slot::preview_bytes(query)))
            .then_with(|| self.payload_slice(self.suffix_range(slot)).cmp(query))
    }
}

impl<'p> IntoIterator for &'p Page {
    type Item = RecordRef<'p>;
    type IntoIter = Iter<'p>;

    fn into_iter(self) -> Iter<'p> {
        self.iter()
    }
}

/// Borrowed records of a [`Page`] in lexicographic key order, including absence.
///
/// Created by [`Page::iter`], [`Page::range`], or by iterating over `&Page`.
#[derive(Clone, Debug)]
pub struct Iter<'p> {
    page: &'p Page,
    indices: Range<usize>,
}

impl<'p> Iterator for Iter<'p> {
    type Item = RecordRef<'p>;

    fn next(&mut self) -> Option<Self::Item> {
        self.indices.next().map(|index| self.page.record_at(index))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.indices.size_hint()
    }
}

impl ExactSizeIterator for Iter<'_> {}

impl FusedIterator for Iter<'_> {}

/// Borrowed records of a [`Page`] alongside each slot's clock reference bit.
///
/// Created by [`Page::iter_marked`].
#[derive(Clone, Debug)]
pub struct IterMarked<'p> {
    page: &'p Page,
    start: usize,
    indices: Range<usize>,
}

impl<'p> Iterator for IterMarked<'p> {
    type Item = (RecordRef<'p>, bool);

    fn next(&mut self) -> Option<Self::Item> {
        self.indices.next().map(|index| {
            (
                self.page.record_at(index),
                self.page.is_referenced(self.start + index),
            )
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.indices.size_hint()
    }
}

impl ExactSizeIterator for IterMarked<'_> {}

impl FusedIterator for IterMarked<'_> {}

#[cfg(test)]
mod tests;
