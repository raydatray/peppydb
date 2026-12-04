use super::Page;
use super::layout::{HEADER_BYTES, SLOT_BYTES};

impl Page {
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

    /// Copy raw slots and payloads into `destination`, which must already hold
    /// this page's header.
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
}
