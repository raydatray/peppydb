use super::layout::{COUNT_MASK, HEADER_BYTES, MAX_KEY_LEN, MAX_VALUE_LEN, SLOT_BYTES, Slot};
use super::{KeyRef, Page, PageError, RecordKind, RecordRef, RecordState};

impl Page {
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
                self.insert_at(record, KeyRef::from(key), state, needed)?;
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

    /// Append a pre-validated, strictly-ordered record to the end of this page
    /// in `O(1)` time without searching. Used by merge/split rebuilds.
    pub(crate) fn push_record(&mut self, record: RecordRef<'_>) {
        let value_len = record.state.value().map_or(0, <[u8]>::len);
        let needed = SLOT_BYTES + (record.key.len() - self.prefix_len()) + value_len;
        self.insert_at(self.len(), record.key, record.state, needed)
            .expect("selection budgeted every record");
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

    fn insert_at(
        &mut self,
        index: usize,
        key: KeyRef<'_>,
        state: RecordState<'_>,
        needed: usize,
    ) -> Result<(), PageError> {
        let count = self.slot_count();
        let index = index + self.record_start();
        let value = state.value().unwrap_or_default();

        let free = self.free_bytes();
        if needed > free {
            return Err(PageError::PageFull);
        }

        // Capacity is at most 4096: preflight also bounds lengths and offsets
        // to their slot bit fields, and the count to fewer than 512 records.
        let payload_start = HEADER_BYTES + count * SLOT_BYTES + free;
        let offset = payload_start - (needed - SLOT_BYTES);
        let omitted = self.prefix_len();
        let suffix = key.skip(omitted);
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

    /// Physically forget a stored entry of any kind; return whether it existed.
    ///
    /// This is not a logical deletion: callers must retain unapplied tombstones.
    /// Its slot becomes free immediately; its payload becomes reclaimable space.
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
}

/// Whether a successful upsert created a slot, replaced an existing record, or
/// kept the existing record unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpsertOutcome {
    Inserted,
    Replaced,
    Skipped,
}
