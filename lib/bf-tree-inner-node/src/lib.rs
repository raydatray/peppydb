//! Packed inner (routing) nodes backed by caller-owned storage.
//!
//! A node with `n` strictly increasing, nonempty separators stores `n + 1`
//! children. The first child has its own header field; every separator stores
//! its right child. All children of one node have the same kind.
//!
//! ```
//! use bf_tree_inner_node::InnerNode;
//! use bf_tree_node_id::{ChildRef, LeafId};
//!
//! let leaf = |raw| ChildRef::Leaf(LeafId::new(raw).unwrap());
//!
//! let mut storage = [0; 128];
//! let node = InnerNode::init(&mut storage, leaf(0)).unwrap();
//! node.try_insert(b"t", leaf(2)).unwrap();
//! node.try_insert(b"m", leaf(1)).unwrap();
//!
//! // Keys below "m" route to the first child; equality routes right.
//! let node: &InnerNode = node;
//! assert_eq!(node.child_count(), 3);
//! assert_eq!(node.route(b"a"), leaf(0));
//! assert_eq!(node.route(b"m"), leaf(1));
//! assert_eq!(node.route(b"zebra"), leaf(2));
//!
//! let separators: Vec<_> = node.iter().map(|entry| entry.key.to_vec()).collect();
//! assert_eq!(separators, [b"m".to_vec(), b"t".to_vec()]);
//! ```

use std::cmp::Ordering;
use std::iter::FusedIterator;
use std::ops::Range;

use zerocopy::little_endian::U64;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

use bf_tree_leaf_node::KeyRef;
use bf_tree_node_id::{ChildRef, InnerId};

mod layout;

use layout::{
    CAPACITY_STEP, CHILD_BYTES, Header, INLINE_KEY_BYTES, INNER_CHILDREN, LEAF_CHILDREN,
    MAX_CAPACITY, MAX_SLOTS, MIN_CAPACITY, NO_INNER_ID, SLOT_BYTES, Slot, compute_checksum,
    decode_child, encode_kind, inline_word, is_valid_raw_child, stored_parts, tail_len,
};
pub use layout::{HEADER_BYTES, entry_size};

/// An operation rejected before changing any node bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InnerError {
    #[error("node capacity must be a multiple of 64 from 64 through 4096 bytes")]
    InvalidCapacity,
    #[error("split destination capacity must equal the source capacity")]
    CapacityMismatch,
    #[error("separator key must not be empty")]
    EmptyKey,
    #[error("child kind differs from the node's children")]
    ChildKindMismatch,
    #[error("separator does not fit in an empty node")]
    SeparatorTooLarge,
    #[error("separator already exists in the node")]
    DuplicateSeparator,
    #[error("node has insufficient free space for the separator")]
    NodeFull,
    #[error("entries cannot form two nodes that fit and each keep a separator")]
    CannotSplit,
    #[error("inner node ID exceeds the 32-bit storage header")]
    InnerIdTooLarge,
    #[error("inner node bytes fail structural validation")]
    CorruptNode,
}

/// A borrowed separator and the child to its right.
///
/// `key.prefix()` is the separator's inline bytes and `key.suffix()` its tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeparatorRef<'n> {
    pub key: KeyRef<'n>,
    pub right_child: ChildRef,
}

/// An inner node viewed in place over caller-owned bytes of any alignment.
///
/// Mutating methods assume the bytes came from [`InnerNode::init`] and this
/// type's operations. Shared-reference methods never panic or read outside the
/// buffer for any bytes, although their results are meaningless for bytes that
/// no valid node contains; use [`InnerNode::validate`] before trusting
/// external bytes.
#[derive(Debug, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct InnerNode {
    header: Header,
    data: [u8],
}

impl InnerNode {
    /// Zero the buffer and initialize a node with one child and no separators.
    /// The first child fixes the kind of every later child. An invalid capacity
    /// leaves the buffer unchanged.
    pub fn init(bytes: &mut [u8], first: ChildRef) -> Result<&mut Self, InnerError> {
        let capacity = bytes.len();
        Self::check_capacity(capacity)?;

        bytes.fill(0);

        let node = Self::mut_from_bytes(bytes).expect("capacity holds the header");

        // The validated capacity bounds both encoded sizes to u16.
        node.header.capacity.set(capacity as u16);
        node.header
            .remaining_size
            .set((capacity - HEADER_BYTES) as u16);
        node.header.children_kind.set(encode_kind(first));
        node.header.first_child.set(first.raw());
        node.header.inner_id.set(NO_INNER_ID);
        node.header.crc.set(0);

        Ok(node)
    }

    /// Verify the stored CRC32C checksum over `bytes` (with bytes `20..24`
    /// taken as zero). Returns `false` if `bytes` is shorter than the header
    /// or the stored checksum does not match.
    pub fn verify_checksum(bytes: &[u8]) -> bool {
        let Some((header, _)) = Header::ref_from_prefix(bytes).ok() else {
            return false;
        };

        header.crc.get() == compute_checksum(bytes)
    }

    /// Validate untrusted bytes and view them as an [`InnerNode`].
    ///
    /// Rejects invalid buffer lengths with [`InnerError::InvalidCapacity`] and
    /// any structural invariant violation (header mismatch, unknown child kind,
    /// reserved child ID, out-of-bounds or overlapping payloads, nonzero inline
    /// padding, empty key, or unsorted separators) with [`InnerError::CorruptNode`].
    pub fn validate(bytes: &[u8]) -> Result<&Self, InnerError> {
        let capacity = bytes.len();
        Self::check_capacity(capacity)?;

        let node = Self::ref_from_bytes(bytes).expect("capacity holds the header");

        if usize::from(node.header.capacity.get()) != capacity {
            return Err(InnerError::CorruptNode);
        }

        let kind = node.header.children_kind.get();
        if kind != LEAF_CHILDREN && kind != INNER_CHILDREN {
            return Err(InnerError::CorruptNode);
        }

        if !is_valid_raw_child(node.header.first_child.get()) {
            return Err(InnerError::CorruptNode);
        }

        let count = usize::from(node.header.count.get());
        let free = usize::from(node.header.remaining_size.get());
        if count > MAX_SLOTS {
            return Err(InnerError::CorruptNode);
        }

        let dir_end = HEADER_BYTES + count * SLOT_BYTES;
        let payload_start = dir_end.checked_add(free).ok_or(InnerError::CorruptNode)?;
        if payload_start > capacity {
            return Err(InnerError::CorruptNode);
        }

        if count == 0 {
            if payload_start != capacity {
                return Err(InnerError::CorruptNode);
            }

            return Ok(node);
        }

        let slots = node.slots();
        let mut ranges = [(0u16, 0u16); MAX_SLOTS];
        let mut prev_key: Option<KeyRef<'_>> = None;
        for (index, slot) in slots.iter().enumerate() {
            let key_len = slot.key_len();
            if key_len == 0 || entry_size(key_len) > capacity - HEADER_BYTES {
                return Err(InnerError::CorruptNode);
            }

            let inline_len = key_len.min(INLINE_KEY_BYTES);
            if slot.inline_key[inline_len..].iter().any(|&byte| byte != 0) {
                return Err(InnerError::CorruptNode);
            }

            let offset = usize::from(slot.offset.get());
            let tail = tail_len(key_len);
            let child_start = offset.checked_add(tail).ok_or(InnerError::CorruptNode)?;
            let end = child_start
                .checked_add(CHILD_BYTES)
                .ok_or(InnerError::CorruptNode)?;
            if offset < payload_start || end > capacity {
                return Err(InnerError::CorruptNode);
            }

            let raw_child = U64::ref_from_bytes(&bytes[child_start..end])
                .expect("child range is eight bytes")
                .get();

            if !is_valid_raw_child(raw_child) {
                return Err(InnerError::CorruptNode);
            }

            let key = KeyRef::new(&slot.inline_key[..inline_len], &bytes[offset..child_start]);
            if let Some(prev) = prev_key
                && prev.cmp(&key) != Ordering::Less
            {
                return Err(InnerError::CorruptNode);
            }

            prev_key = Some(key);
            ranges[index] = (offset as u16, end as u16);
        }

        let active = &mut ranges[..count];
        active.sort_unstable_by_key(|&(start, _)| start);
        if usize::from(active[0].0) != payload_start
            || usize::from(active[count - 1].1) != capacity
            || active.windows(2).any(|pair| pair[0].1 != pair[1].0)
        {
            return Err(InnerError::CorruptNode);
        }

        Ok(node)
    }

    pub fn check_capacity(capacity: usize) -> Result<(), InnerError> {
        if !(MIN_CAPACITY..=MAX_CAPACITY).contains(&capacity)
            || !capacity.is_multiple_of(CAPACITY_STEP)
        {
            return Err(InnerError::InvalidCapacity);
        }

        Ok(())
    }

    /// Number of separators, excluding the first child. The stored count is
    /// clamped to the slots that fit in the buffer.
    pub fn len(&self) -> usize {
        usize::from(self.header.count.get()).min(self.data.len() / SLOT_BYTES)
    }

    /// Whether the node has no separators; it still has its first child.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn child_count(&self) -> usize {
        self.len() + 1
    }

    pub fn capacity(&self) -> usize {
        usize::from(self.header.capacity.get())
    }

    /// The owning inner-node ID stamped by [`InnerNode::seal`], if any.
    pub fn inner_id(&self) -> Option<InnerId> {
        let raw = self.header.inner_id.get();

        (raw != NO_INNER_ID).then(|| InnerId::new(u64::from(raw)).expect("u32 is not reserved"))
    }

    pub fn first_child(&self) -> ChildRef {
        decode_child(
            self.header.children_kind.get(),
            self.header.first_child.get(),
        )
    }

    /// Index 0 is the first child; index `i > 0` is the right child of
    /// separator `i - 1`.
    pub fn child_at(&self, index: usize) -> Option<ChildRef> {
        match index.checked_sub(1) {
            None => Some(self.first_child()),
            Some(separator) => self
                .slots()
                .get(separator)
                .map(|slot| self.right_child(slot)),
        }
    }

    /// Choose the child whose range contains `key`.
    ///
    /// A key equal to a separator routes to that separator's right child. Any
    /// byte slice is a valid query, including an empty one.
    pub fn route(&self, key: &[u8]) -> ChildRef {
        // Compare the zero-padded inline bytes as integers; read the tail
        // only on a tie (a strict inequality of zero-padded words orders the full keys).
        let query_word = inline_word(key);
        let index = self.slots().partition_point(|slot| {
            u32::from_be_bytes(slot.inline_key)
                .cmp(&query_word)
                .then_with(|| self.key_of(slot).cmp_bytes(key))
                .is_le()
        });

        self.child_at(index).expect("routing position has a child")
    }

    /// Borrow every separator and its right child in key order without
    /// allocation. The first child is excluded; see [`InnerNode::first_child`].
    pub fn iter(&self) -> Iter<'_> {
        Iter {
            node: self,
            indices: 0..self.len(),
        }
    }

    /// Insert a distinct, nonempty separator and the child to its right.
    ///
    /// The child left of the new separator, and every other entry, stay
    /// unchanged. Every error leaves all bytes unchanged; on
    /// [`InnerError::NodeFull`], see [`InnerNode::split_with_insert`].
    pub fn try_insert(&mut self, key: &[u8], right: ChildRef) -> Result<(), InnerError> {
        let needed = self.check_separator(key, right)?;
        let index = self
            .search(key)
            .err()
            .ok_or(InnerError::DuplicateSeparator)?;
        if needed > self.free_bytes() {
            return Err(InnerError::NodeFull);
        }

        self.insert_at(
            index,
            SeparatorRef {
                key: stored_parts(key),
                right_child: right,
            },
        );

        Ok(())
    }

    /// Split this node's separators plus one pending separator into two nodes,
    /// returning the promoted separator key for the parent.
    ///
    /// `self` keeps the separators before the promoted key and `right_storage`
    /// receives those after it, with the promoted separator's right child as
    /// its first child. Each side keeps at least one separator, and the split
    /// point balances used bytes. Errors, including [`InnerError::CannotSplit`],
    /// leave both buffers unchanged. The split neither allocates a node ID nor
    /// updates a parent.
    pub fn split_with_insert(
        &mut self,
        right_storage: &mut [u8],
        key: &[u8],
        right_child: ChildRef,
    ) -> Result<Vec<u8>, InnerError> {
        Self::check_capacity(right_storage.len())?;

        let capacity = self.capacity();
        if right_storage.len() != capacity {
            return Err(InnerError::CapacityMismatch);
        }

        self.check_separator(key, right_child)?;
        let position = self
            .search(key)
            .err()
            .ok_or(InnerError::DuplicateSeparator)?;

        let pending = SeparatorRef {
            key: stored_parts(key),
            right_child,
        };
        let count = self.len() + 1;
        let entry = |index: usize| match index.cmp(&position) {
            Ordering::Less => self.separator_at(index),
            Ordering::Equal => pending,
            Ordering::Greater => self.separator_at(index - 1),
        };

        let sizes = (0..count).map(|index| entry_size(entry(index).key.len()));
        let promoted = choose_promotion(sizes, capacity).ok_or(InnerError::CannotSplit)?;

        // `entry` borrows from `self`, which becomes the left output, so build
        // the left half in a stack scratch image and write the right half
        // directly into `right_storage`.
        let mut left_image = [0; MAX_CAPACITY];
        let separator = entry(promoted).key.to_vec();

        let left = InnerNode::init(&mut left_image[..capacity], self.first_child())
            .expect("source capacity is valid");
        for index in 0..promoted {
            left.insert_at(index, entry(index));
        }

        let right = InnerNode::init(right_storage, entry(promoted).right_child)
            .expect("right storage capacity is valid");
        for (at, index) in (promoted + 1..count).enumerate() {
            right.insert_at(at, entry(index));
        }

        self.as_mut_bytes().copy_from_slice(&left_image[..capacity]);

        Ok(separator)
    }

    /// Stamp `id` into the header and store the node's CRC32C checksum.
    ///
    /// Call only when serializing a dirty node to disk; in-memory operations
    /// leave `crc` zeroed. Rejects IDs beyond `u32::MAX - 1` without mutating
    /// the node.
    pub fn seal(&mut self, id: InnerId) -> Result<(), InnerError> {
        let raw = u32::try_from(id.raw())
            .ok()
            .filter(|&raw| raw != NO_INNER_ID)
            .ok_or(InnerError::InnerIdTooLarge)?;

        self.header.inner_id.set(raw);

        let crc = compute_checksum(self.as_bytes());
        self.header.crc.set(crc);

        Ok(())
    }

    fn free_bytes(&self) -> usize {
        usize::from(self.header.remaining_size.get())
    }

    fn slots(&self) -> &[Slot] {
        let (slots, _): (&[Slot], _) =
            FromBytes::ref_from_prefix_with_elems(&self.data, self.len())
                .expect("length is clamped to the buffer");

        slots
    }

    fn separator_at(&self, index: usize) -> SeparatorRef<'_> {
        let slot = &self.slots()[index];

        SeparatorRef {
            key: self.key_of(slot),
            right_child: self.right_child(slot),
        }
    }

    /// `slot` must borrow this node's directory so that the inline bytes share
    /// the node's lifetime.
    fn key_of<'n>(&'n self, slot: &'n Slot) -> KeyRef<'n> {
        let tail = slot.tail_range(self.as_bytes().len());

        KeyRef::new(slot.inline(), &self.as_bytes()[tail])
    }

    /// Decode a slot's right child; a truncated ID decodes as raw zero.
    fn right_child(&self, slot: &Slot) -> ChildRef {
        let bytes = self.as_bytes();
        let start = slot.child_offset().min(bytes.len());
        let raw = U64::ref_from_prefix(&bytes[start..]).map_or(0, |(raw, _)| raw.get());

        decode_child(self.header.children_kind.get(), raw)
    }

    /// Check a new separator's key and child; return its entry size.
    fn check_separator(&self, key: &[u8], child: ChildRef) -> Result<usize, InnerError> {
        if key.is_empty() {
            return Err(InnerError::EmptyKey);
        }

        if encode_kind(child) != self.header.children_kind.get() {
            return Err(InnerError::ChildKindMismatch);
        }

        // A slice is at most `isize::MAX` bytes, so the size cannot overflow.
        // The budget bounds the key length to the u16 slot field.
        let needed = entry_size(key.len());
        if needed > self.capacity().saturating_sub(HEADER_BYTES) {
            return Err(InnerError::SeparatorTooLarge);
        }

        Ok(needed)
    }

    fn search(&self, key: &[u8]) -> Result<usize, usize> {
        self.slots()
            .binary_search_by(|slot| self.key_of(slot).cmp_bytes(key))
    }

    /// Store `separator` at directory position `index`, shifting later slots.
    ///
    /// The caller must have checked order, kind, and space. The key's prefix
    /// must hold exactly its inline bytes, as from `stored_parts`.
    fn insert_at(&mut self, index: usize, separator: SeparatorRef<'_>) {
        let count = self.len();
        let free = self.free_bytes();
        let tail = separator.key.suffix();
        let needed = entry_size(separator.key.len());

        // Capacity is at most 4096, which bounds the offset, key length, and
        // count to u16.
        let payload_start = HEADER_BYTES + count * SLOT_BYTES + free;
        let offset = payload_start - (needed - SLOT_BYTES);
        let child_start = offset + tail.len();

        let bytes = self.as_mut_bytes();
        bytes[offset..child_start].copy_from_slice(tail);
        bytes[child_start..payload_start]
            .copy_from_slice(&separator.right_child.raw().to_le_bytes());

        let (slots, _): (&mut [Slot], _) =
            FromBytes::mut_from_prefix_with_elems(&mut self.data, count + 1)
                .expect("preflight reserved space for the new slot");
        slots.copy_within(index..count, index + 1);
        slots[index] = Slot::new(offset as u16, separator.key);

        self.header.count.set((count + 1) as u16);
        self.header.remaining_size.set((free - needed) as u16);
    }
}

impl<'n> IntoIterator for &'n InnerNode {
    type Item = SeparatorRef<'n>;
    type IntoIter = Iter<'n>;

    fn into_iter(self) -> Iter<'n> {
        self.iter()
    }
}

/// Borrowed separators of an [`InnerNode`] in key order.
///
/// Created by [`InnerNode::iter`] or by iterating over `&InnerNode`.
#[derive(Clone, Debug)]
pub struct Iter<'n> {
    node: &'n InnerNode,
    indices: Range<usize>,
}

impl<'n> Iterator for Iter<'n> {
    type Item = SeparatorRef<'n>;

    fn next(&mut self) -> Option<Self::Item> {
        self.indices
            .next()
            .map(|index| self.node.separator_at(index))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.indices.size_hint()
    }
}

impl ExactSizeIterator for Iter<'_> {}

impl FusedIterator for Iter<'_> {}

/// Choose the promotion index for entries with the given sizes, or `None`.
///
/// Promoting index `p` leaves entries `0..p` on the left and `p + 1..` on the
/// right. Both endpoints are excluded so that each output keeps an entry.
/// Candidates whose outputs exceed `capacity` are discarded; the rest are
/// scored by `(max used, used difference, p)`.
fn choose_promotion(sizes: impl Iterator<Item = usize> + Clone, capacity: usize) -> Option<usize> {
    let count = sizes.clone().count();
    let total: usize = sizes.clone().sum();

    sizes
        .enumerate()
        .scan(0, |before, (index, size)| {
            let left = HEADER_BYTES + *before;
            *before += size;

            Some((index, left, HEADER_BYTES + total - *before))
        })
        .filter(|&(index, left, right)| {
            index > 0 && index + 1 < count && left <= capacity && right <= capacity
        })
        .min_by_key(|&(index, left, right)| (left.max(right), left.abs_diff(right), index))
        .map(|(index, ..)| index)
}

#[cfg(test)]
mod tests;
