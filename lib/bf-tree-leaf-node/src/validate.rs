use std::sync::atomic::AtomicU8;

use bf_tree_node_id::LeafId;
use zerocopy::FromBytes;

use super::layout::{
    COUNT_MASK, CRC_RANGE, HAS_FENCES, HEADER_BYTES, HIGH_INFINITY, Header, LOW_INFINITY, NO_LEAF,
    SLOT_BYTES, Slot,
};
use super::{Fence, LeafError, LeafNode, RecordKind};

impl LeafNode {
    /// Check atomic bytes of unknown provenance and view them as a page.
    ///
    /// This is the single entry point for stored or in-slab bytes. It never
    /// panics or reads outside `bytes`, and it accepts exactly the images that
    /// this crate's page operations produce, fenced or not:
    ///
    /// - the capacity is legal and equals the buffer length;
    /// - only known flags are set, reserved header bytes are zero, and the
    ///   slot directory and free gap fit;
    /// - every payload lies after the free gap, inside the buffer, and
    ///   nonempty payloads do not overlap;
    /// - fences, if present, are well formed, ordered, and consistent with
    ///   the stored prefix length;
    /// - record keys are nonempty, strictly increasing, inside the fences,
    ///   their slot previews match the stored bytes, and absence records carry
    ///   no value;
    /// - fenced pages never have a slot's clock reference bit set.
    ///
    /// The returned page keeps the ordinary trusted-bytes contract, so every
    /// other method may rely on these checks. It costs one pass over the slot
    /// directory plus a sort of the payload ranges.
    pub fn validate(bytes: &[AtomicU8]) -> Result<&Self, LeafError> {
        let corrupt = LeafError::Corrupt;
        let capacity = bytes.len();
        Self::check_capacity(capacity).map_err(|_| corrupt("illegal capacity"))?;

        let page = Self::from_atomic(bytes);
        page.check_header_common(capacity)?;

        let count = page.slot_count();
        let directory_end = HEADER_BYTES + count * SLOT_BYTES;
        if directory_end > capacity {
            return Err(corrupt("slot directory does not fit"));
        }

        let gap_end = directory_end + page.free_bytes();
        if gap_end > capacity {
            return Err(corrupt("free gap does not fit"));
        }

        page.check_fence_slots()?;

        let prefix_len = page.prefix_len();
        let mut payloads = Vec::with_capacity(count);
        let record_start = page.record_start();
        let is_fenced = record_start != 0;

        for index in 0..count {
            let slot = page.slot(index);
            let is_fence = index < record_start;
            let infinity = [LOW_INFINITY, HIGH_INFINITY][index.min(1)];
            if is_fence && slot.offset.get() == infinity {
                continue;
            }

            let omitted = if is_fence && index == 0 {
                0
            } else {
                prefix_len
            };
            if slot.key_len() < omitted {
                return Err(corrupt("key shorter than the page prefix"));
            }

            if !is_fence && slot.key_len() == 0 {
                return Err(corrupt("empty record key"));
            }

            if !is_fence
                && matches!(slot.kind(), RecordKind::Delete | RecordKind::Phantom)
                && slot.value_len() != 0
            {
                return Err(corrupt("absence record carries a value"));
            }

            let payload = page
                .payload_range(index)
                .expect("finite slots have a payload range");
            if payload.start < gap_end || payload.end > capacity {
                return Err(corrupt("payload outside the payload area"));
            }

            if is_fenced && slot.ref_bit() {
                return Err(corrupt("ref bit is set on a fenced page"));
            }

            if !is_fence {
                let stored = page.payload_slice(slot.stored_key_range(omitted));
                if slot.preview != Slot::preview_bytes(stored) {
                    return Err(corrupt("slot preview differs from the stored key"));
                }
            }

            // An empty payload (a key equal to the prefix with an empty
            // value) may start where its neighbour starts; it overlaps nothing.
            if !payload.is_empty() {
                payloads.push(payload);
            }
        }

        payloads.sort_unstable_by_key(|payload| payload.start);
        if payloads.windows(2).any(|pair| pair[0].end > pair[1].start) {
            return Err(corrupt("payloads overlap"));
        }

        page.check_prefix_and_fence_order()?;
        page.check_record_order()?;

        Ok(page)
    }

    /// Convenience wrapper over [`LeafNode::validate`] for a caller-owned mutable
    /// byte buffer.
    pub fn validate_bytes(bytes: &mut [u8]) -> Result<&Self, LeafError> {
        Self::validate(AtomicU8::from_mut_slice(bytes))
    }

    /// Check, in O(1), that bytes look like a page this process wrote for a
    /// tree of page size `capacity`: the capacity matches, only known flags
    /// are set, fences are present, and the slot directory and free gap fit.
    ///
    /// This is the cheap check for pages read back after
    /// [`LeafNode::validate`] accepted the store at open. It never panics, but it
    /// does not prove the full trusted-bytes contract.
    pub fn check_header(bytes: &mut [u8], capacity: usize) -> Result<&mut Self, LeafError> {
        let corrupt = LeafError::Corrupt;
        if bytes.len() != capacity {
            return Err(corrupt("buffer length differs from the page size"));
        }

        Self::check_capacity(capacity).map_err(|_| corrupt("illegal capacity"))?;

        let page = Self::from_bytes_mut(bytes);
        let flags = page.check_header_common(capacity)?;
        if flags & HAS_FENCES == 0 || page.slot_count() < 2 {
            return Err(corrupt("page has no fences"));
        }

        let gap_end = HEADER_BYTES + page.slot_count() * SLOT_BYTES + page.free_bytes();
        if gap_end > capacity {
            return Err(corrupt("slot directory and free gap do not fit"));
        }

        Ok(page)
    }

    /// Header invariants shared by [`LeafNode::validate`] and [`LeafNode::check_header`].
    /// Returns the masked header flag bits.
    fn check_header_common(&self, capacity: usize) -> Result<u16, LeafError> {
        let corrupt = LeafError::Corrupt;
        if self.capacity() != capacity {
            return Err(corrupt("capacity field differs from the buffer length"));
        }

        let flags = self.header().count_and_flags.get() & !COUNT_MASK;
        if flags & !HAS_FENCES != 0 {
            return Err(corrupt("unknown header flags"));
        }

        if self.header().reserved.get() != 0 {
            return Err(corrupt("reserved header bytes are nonzero"));
        }

        Ok(flags)
    }

    /// With fences, the first two slots must be the fence pair; each fence is
    /// either its infinity sentinel with no key, or a finite key with no value.
    fn check_fence_slots(&self) -> Result<(), LeafError> {
        let corrupt = LeafError::Corrupt;
        if self.record_start() == 0 {
            if self.prefix_len() != 0 {
                return Err(corrupt("prefix on an unfenced page"));
            }

            return Ok(());
        }

        if self.slot_count() < 2 {
            return Err(corrupt("fenced page has fewer than two slots"));
        }

        let check = |slot: Slot, infinity: u16| {
            if slot.value_len() != 0 {
                return Err(corrupt("fence slot carries a value"));
            }

            if slot.offset.get() == infinity && slot.key_len() != 0 {
                return Err(corrupt("unbounded fence has a key length"));
            }

            Ok(())
        };

        let lower = self.slot(0);
        check(lower, LOW_INFINITY)?;
        check(self.slot(1), HIGH_INFINITY)?;

        // `prefix()` reads the prefix from the low fence's payload, so the
        // prefix must be a finite low fence's leading bytes.
        let prefix_len = self.prefix_len();
        if prefix_len != 0 && (lower.offset.get() == LOW_INFINITY || lower.key_len() < prefix_len) {
            return Err(corrupt("prefix longer than the lower fence"));
        }

        Ok(())
    }

    /// Finite fences must be ordered; a page with an unbounded fence has no
    /// prefix. The high fence decodes as the low fence's prefix plus its own
    /// suffix, so both fences share the prefix by construction.
    fn check_prefix_and_fence_order(&self) -> Result<(), LeafError> {
        let corrupt = LeafError::Corrupt;
        let Some(fences) = self.fences() else {
            return Ok(());
        };

        match (fences.lower, fences.upper) {
            (Fence::Key(lower), Fence::Key(upper)) if lower >= upper => {
                Err(corrupt("fences are not ordered"))
            }
            (Fence::Key(_), Fence::Key(_)) => Ok(()),
            _ if self.prefix_len() != 0 => Err(corrupt("prefix with an unbounded fence")),
            _ => Ok(()),
        }
    }

    /// Records must be strictly increasing and inside the fences.
    fn check_record_order(&self) -> Result<(), LeafError> {
        let corrupt = LeafError::Corrupt;
        if !self.iter().is_sorted_by(|a, b| a.key < b.key) {
            return Err(corrupt("record keys are not strictly increasing"));
        }

        // Sorted records make the first and last keys sufficient.
        if let (Some(fences), Some(last)) = (self.fences(), self.len().checked_sub(1)) {
            let first = self.record_at(0).key;
            let last = self.record_at(last).key;
            if let Fence::Key(lower) = fences.lower
                && first < lower
            {
                return Err(corrupt("record below the lower fence"));
            }

            if let Fence::Key(upper) = fences.upper
                && last >= upper
            {
                return Err(corrupt("record at or above the upper fence"));
            }
        }

        Ok(())
    }
}

/// Whether `bytes`, a stored page that may be damaged, carries a matching
/// checksum. Reads only the `crc` field and the bytes, never the capacity, so
/// it is safe on any buffer of at least `HEADER_BYTES` bytes.
pub fn verify_stored_checksum(bytes: &[u8]) -> bool {
    let Some(stored) = bytes.get(CRC_RANGE) else {
        return false;
    };

    u32::from_le_bytes(stored.try_into().expect("four bytes")) == checksum(bytes)
}

/// The write sequence and leaf stamp from the raw header of stored bytes that
/// may be damaged, without any check: `(write_seq, leaf)`. `None` if `bytes`
/// is shorter than a header. A zero header reads as `(0, Some(LeafId(0)))`.
pub fn raw_header_stamps(bytes: &[u8]) -> Option<(u64, Option<LeafId>)> {
    let (header, _) = Header::ref_from_prefix(bytes).ok()?;
    let leaf = match header.leaf.get() {
        NO_LEAF => None,
        raw => LeafId::new(u64::from(raw)),
    };

    Some((header.write_seq.get(), leaf))
}

/// CRC32C of `bytes` with the `crc` field taken as zero.
pub(crate) fn checksum(bytes: &[u8]) -> u32 {
    let crc = crc32c::crc32c(&bytes[..CRC_RANGE.start]);
    let crc = crc32c::crc32c_append(crc, &[0; 4]);
    crc32c::crc32c_append(crc, &bytes[CRC_RANGE.end..])
}
