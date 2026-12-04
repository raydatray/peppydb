use std::cmp::Ordering;
use std::iter::FusedIterator;
use std::ops::Range;

use super::layout::PREVIEW_BYTES;
#[cfg(test)]
use super::layout::Slot;
use super::{KeyRef, Page, PageError, RecordKind, RecordRef, RecordState};

impl Page {
    /// Borrow a stored record for a nonempty key, or `None` on a page miss.
    ///
    /// Tombstones and phantoms return `Some` with their explicit absence state.
    /// Reads leave all bytes unchanged.
    pub fn get(&self, key: &[u8]) -> Result<Option<RecordRef<'_>>, PageError> {
        self.check_key(key)?;

        Ok(self.search(key).ok().map(|index| self.record_at(index)))
    }

    /// [`Page::get`] for a key that a validated route brought to this page,
    /// so it is nonempty and inside the fences by construction: skips the
    /// fence check, which debug builds still assert.
    pub fn get_routed(&self, key: &[u8]) -> Option<RecordRef<'_>> {
        debug_assert_eq!(self.check_key(key), Ok(()), "a routed key is in range");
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
    pub fn iter_marked(&self) -> impl Iterator<Item = (RecordRef<'_>, bool)> + '_ {
        let start = self.record_start();
        (0..self.len()).map(move |index| (self.record_at(index), self.is_referenced(start + index)))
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

    /// Record index of a stored key (fences excluded), or `None` on a miss.
    /// Rejects empty and out-of-range keys like [`Page::get`].
    pub fn find_index(&self, key: &[u8]) -> Result<Option<usize>, PageError> {
        self.check_key(key)?;

        Ok(self.search(key).ok())
    }

    /// The record at `index` in key order. Panics if `index >= self.len()`.
    pub fn record_at(&self, index: usize) -> RecordRef<'_> {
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

    /// `Ok(index)` if `key` is stored, else `Err(insertion index)`.
    ///
    /// Every record key starts with the prefix, so strip it once, then
    /// binary-search the stored suffixes. A key without the prefix sorts
    /// before or after every record.
    pub(super) fn search(&self, key: &[u8]) -> Result<usize, usize> {
        let prefix = self.prefix();
        match key.strip_prefix(prefix) {
            Some(query) => {
                let query_word = preview_word(query);
                let start = self.record_start();
                let mut low = 0;
                let mut high = self.len();
                while low < high {
                    let mid = low + (high - low) / 2;
                    let slot_index = start + mid;
                    match self.compare_slot(slot_index, query, query_word) {
                        Ordering::Less => low = mid + 1,
                        Ordering::Greater => high = mid,
                        Ordering::Equal => return Ok(mid),
                    }
                }
                Err(low)
            }
            None if key < prefix => Err(0),
            None => Err(self.len()),
        }
    }

    /// Compare slot `slot_index`'s stored suffix with `query`, whose preview
    /// word is `query_word`, computed once per search. Compares the zero-padded
    /// previews as integers and loads the stored suffix only on a tie. See
    /// [`padded_word`] for why a strict inequality orders the full suffixes.
    ///
    /// [`padded_word`]: crate::key::padded_word
    fn compare_slot(&self, slot_index: usize, query: &[u8], query_word: u16) -> Ordering {
        u16::from_be_bytes(self.slot_preview(slot_index))
            .cmp(&query_word)
            .then_with(|| {
                let slot = self.slot(slot_index);
                self.payload_slice(self.suffix_range(&slot)).cmp(query)
            })
    }

    /// Compare one decoded slot with `query`.
    #[cfg(test)]
    pub(super) fn compare_suffix(&self, slot: &Slot, query: &[u8]) -> Ordering {
        u16::from_be_bytes(slot.preview)
            .cmp(&preview_word(query))
            .then_with(|| self.payload_slice(self.suffix_range(slot)).cmp(query))
    }
}

/// A suffix's first `PREVIEW_BYTES` bytes, zero-padded, as a slot stores
/// them, read as a big-endian integer.
fn preview_word(suffix: &[u8]) -> u16 {
    let mut preview = [0; PREVIEW_BYTES];
    let len = suffix.len().min(PREVIEW_BYTES);
    preview[..len].copy_from_slice(&suffix[..len]);
    u16::from_be_bytes(preview)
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
