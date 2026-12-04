//! On-page binary layout: 32-byte `Header`, 8-byte `Slot`, vocabulary types
//! (`RecordKind`, `RecordState`, `RecordRef`, `Fence`, `Fences`), and the
//! `Page([AtomicU8])` wrapper.
//!
//! This is the only module in `bf-tree-page` that allows `unsafe` code:
//! `#[repr(transparent)]` casts between `[AtomicU8]` and `Page`, and
//! disjoint read-only borrows of the immutable header and payload regions.

#![allow(unsafe_code)]

use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicU8, Ordering};

use zerocopy::little_endian::{U16, U32, U64};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

use super::KeyRef;

pub(crate) const HEADER_BYTES: usize = 32;
pub(crate) const SLOT_BYTES: usize = 8;
pub(crate) const PREVIEW_BYTES: usize = 2;

/// Raw value of the 32-bit `leaf` field for "no leaf".
pub(crate) const NO_LEAF: u32 = u32::MAX;
/// Byte range of the `crc` field, which the checksum takes as zero.
pub(crate) const CRC_RANGE: Range<usize> = 28..32;
// Fence slot offsets that encode unbounded lower and upper fences.
pub(crate) const LOW_INFINITY: u16 = u16::MAX - 1;
pub(crate) const HIGH_INFINITY: u16 = u16::MAX;

const FLAGS_SHIFT: u32 = 12;
pub(crate) const COUNT_MASK: u16 = (1 << FLAGS_SHIFT) - 1;
pub(crate) const HAS_FENCES: u16 = 1 << (FLAGS_SHIFT + 3);

const KIND_SHIFT: u32 = 14;
const KEY_LEN_MASK: u16 = (1 << KIND_SHIFT) - 1;
pub(crate) const MAX_KEY_LEN: usize = KEY_LEN_MASK as usize;

/// Bit 15 of `ref_and_value_len` is the clock reference bit on mini-pages
/// (always zero on fenced base pages).
const REF_BIT: u16 = 1 << 15;
const VALUE_LEN_MASK: u16 = REF_BIT - 1;
pub(crate) const MAX_VALUE_LEN: usize = VALUE_LEN_MASK as usize;

/// Byte offset within an 8-byte `Slot` holding `REF_BIT` (bit 7 of byte 5).
const REF_BYTE_OFFSET: usize = 5;
const REF_BYTE_MASK: u8 = 0x80;

/// Shared two-bit record-kind encoding for base leaves and mini-pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RecordKind {
    /// A live value, or a buffered insertion in a mini-page.
    Insert = 0b00,
    /// A deletion awaiting reclamation or propagation.
    Delete = 0b01,
    /// A clean cached value.
    Cache = 0b10,
    /// A clean cached absence.
    Phantom = 0b11,
}

impl RecordKind {
    /// Whether the record is newer than the base page: `Insert` or `Delete`.
    /// Clean records (`Cache`, `Phantom`) only repeat what the base page holds.
    pub fn is_dirty(self) -> bool {
        matches!(self, Self::Insert | Self::Delete)
    }
}

/// Logical state of a stored record. Empty live values are distinct from absence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordState<'a> {
    /// A live value, or buffered insertion.
    Insert(&'a [u8]),
    /// A buffered deletion.
    Delete,
    /// A clean cached value.
    Cache(&'a [u8]),
    /// A clean cached absence.
    Phantom,
}

impl<'a> RecordState<'a> {
    /// Encoded kind corresponding to this state.
    pub fn kind(self) -> RecordKind {
        match self {
            Self::Insert(_) => RecordKind::Insert,
            Self::Delete => RecordKind::Delete,
            Self::Cache(_) => RecordKind::Cache,
            Self::Phantom => RecordKind::Phantom,
        }
    }

    /// Borrow the logical value, if this is a live record.
    pub fn value(self) -> Option<&'a [u8]> {
        match self {
            Self::Insert(value) | Self::Cache(value) => Some(value),
            Self::Delete | Self::Phantom => None,
        }
    }
}

/// A record borrowed from a page, with its exact state.
///
/// The key is a logical view: it may borrow a page prefix and a stored suffix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordRef<'p> {
    pub key: KeyRef<'p>,
    pub state: RecordState<'p>,
}

/// A page bound. A finite empty key is distinct from an unbounded endpoint.
///
/// [`Page::init_with_fences`] accepts full keys as `Fence<&[u8]>`;
/// [`Page::fences`] returns logical views as `Fence<KeyRef>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fence<K> {
    /// Negative infinity for a lower fence; positive infinity for an upper fence.
    Unbounded,
    Key(K),
}

/// Lower-inclusive, upper-exclusive page bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fences<K> {
    pub lower: Fence<K>,
    pub upper: Fence<K>,
}

impl<K> Fence<K> {
    pub(crate) fn key(self) -> Option<K> {
        match self {
            Self::Unbounded => None,
            Self::Key(key) => Some(key),
        }
    }

    pub(crate) fn map<T>(self, f: impl FnOnce(K) -> T) -> Fence<T> {
        match self {
            Self::Unbounded => Fence::Unbounded,
            Self::Key(key) => Fence::Key(f(key)),
        }
    }
}

/// Page header at bytes `0..HEADER_BYTES`.
#[derive(Debug, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub(crate) struct Header {
    /// Slot count in the low 12 bits; flags in the high 4 bits.
    pub(crate) count_and_flags: U16,
    /// Total page length in bytes.
    pub(crate) capacity: U16,
    /// Contiguous free bytes between the slot directory and the payloads.
    pub(crate) remaining_size: U16,
    /// Length of the key prefix stored once in the low fence and omitted from
    /// the high fence and every record. Zero unless both fences are finite.
    pub(crate) prefix_len: U16,
    /// Reserved bytes, always zero.
    pub(crate) reserved: U64,
    /// The write sequence of the tree write-through that stored this page;
    /// zero in pages never stored.
    pub(crate) write_seq: U64,
    /// The `LeafId` a stored base page belongs to, or `NO_LEAF`. Stamped by
    /// the tree when it writes the page to the store.
    pub(crate) leaf: U32,
    /// CRC32C of the whole page with this field taken as zero. Sealed by the
    /// tree when it writes the page to the store.
    pub(crate) crc: U32,
}

const _: () = assert!(size_of::<Header>() == HEADER_BYTES);

/// One entry in the sorted slot directory, which follows the header.
#[derive(Clone, Copy, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub(crate) struct Slot {
    /// Page-relative offset of the stored key bytes; the value follows them.
    pub(crate) offset: U16,
    /// Record kind in the high 2 bits; logical key length in the low 14 bits.
    pub(crate) kind_and_key_len: U16,
    /// Clock reference bit in bit 15 (mini-pages only); value length in the low 15 bits.
    pub(crate) ref_and_value_len: U16,
    /// First `PREVIEW_BYTES` stored key bytes, zero-padded for shorter stored keys.
    pub(crate) preview: [u8; PREVIEW_BYTES],
}

const _: () = assert!(size_of::<Slot>() == SLOT_BYTES);

impl Slot {
    /// Encode an entry that omits the first `omitted` key bytes.
    /// Preflight must bound both lengths.
    pub(crate) fn new(
        offset: u16,
        key: KeyRef<'_>,
        omitted: usize,
        value_len: u16,
        kind: RecordKind,
    ) -> Self {
        let stored = key.skip(omitted);
        let preview = Self::preview_bytes(stored);

        Self {
            offset: U16::new(offset),
            kind_and_key_len: U16::new(Self::pack_kind_and_key_len(kind, key.len() as u16)),
            ref_and_value_len: U16::new(value_len),
            preview,
        }
    }

    pub(crate) fn from_bytes(bytes: [u8; SLOT_BYTES]) -> Self {
        FromBytes::read_from_bytes(&bytes).expect("SLOT_BYTES matches Slot")
    }

    pub(crate) fn from_atomic(raw: &[AtomicU8; SLOT_BYTES]) -> Self {
        let mut bytes = [0; SLOT_BYTES];
        for (dst, src) in bytes.iter_mut().zip(raw) {
            *dst = src.load(Ordering::Relaxed);
        }
        Self::from_bytes(bytes)
    }

    pub(crate) fn preview_from_atomic(raw: &[AtomicU8; SLOT_BYTES]) -> [u8; PREVIEW_BYTES] {
        [
            raw[6].load(Ordering::Relaxed),
            raw[7].load(Ordering::Relaxed),
        ]
    }

    /// Logical key length, including prefix bytes that are not stored.
    pub(crate) fn key_len(&self) -> usize {
        usize::from(self.kind_and_key_len.get() & KEY_LEN_MASK)
    }

    /// Stored key bytes, which omit the first `omitted` logical bytes.
    /// Callers must exclude infinite fences first.
    pub(crate) fn stored_key_range(&self, omitted: usize) -> Range<usize> {
        let start = usize::from(self.offset.get());

        start..start + self.key_len() - omitted
    }

    pub(crate) fn value_len(&self) -> usize {
        usize::from(self.ref_and_value_len.get() & VALUE_LEN_MASK)
    }

    pub(crate) fn kind(&self) -> RecordKind {
        match self.kind_and_key_len.get() >> KIND_SHIFT {
            0 => RecordKind::Insert,
            1 => RecordKind::Delete,
            2 => RecordKind::Cache,
            3 => RecordKind::Phantom,
            _ => unreachable!("two-bit record kind"),
        }
    }

    /// Whether the clock reference bit is set.
    pub(crate) fn ref_bit(&self) -> bool {
        self.ref_and_value_len.get() & REF_BIT != 0
    }

    /// First `PREVIEW_BYTES` of a stored suffix, zero-padded on the right.
    pub(crate) fn preview_bytes<'k>(stored: impl Into<KeyRef<'k>>) -> [u8; PREVIEW_BYTES] {
        let mut preview = [0; PREVIEW_BYTES];
        for (dst, byte) in preview.iter_mut().zip(stored.into().bytes()) {
            *dst = byte;
        }

        preview
    }

    pub(crate) fn set_kind(&mut self, kind: RecordKind) {
        let key_len = self.kind_and_key_len.get() & KEY_LEN_MASK;
        self.kind_and_key_len
            .set(Self::pack_kind_and_key_len(kind, key_len));
    }

    /// Update the value length while preserving the slot's reference bit.
    pub(crate) fn set_value_len(&mut self, length: u16) {
        let ref_bit = self.ref_and_value_len.get() & REF_BIT;
        self.ref_and_value_len.set(ref_bit | length);
    }

    /// Pack a 2-bit `RecordKind` into bits `14..16` and `key_len` into bits `0..14`.
    fn pack_kind_and_key_len(kind: RecordKind, key_len: u16) -> u16 {
        ((kind as u16) << KIND_SHIFT) | key_len
    }
}

/// A leaf-level page viewed in place over caller-owned atomic bytes: the 32-byte
/// header followed by the sorted slot directory, free gap, and downward-growing
/// payloads. It is the base type for base leaf pages, full-page caches, and
/// mini-pages. Any buffer alignment works.
///
/// Backing the view with `[AtomicU8]` makes concurrent reader updates to slot
/// bit 15 (`ref_bit`, via [`Page::get_marking`]) sound under a shared leaf lock
/// while header and payload regions stay read-only.
#[repr(transparent)]
pub struct Page([AtomicU8]);

impl Page {
    /// View a trusted slice of atomic bytes as a [`Page`]. Panics if shorter
    /// than a page header.
    pub fn from_atomic(bytes: &[AtomicU8]) -> &Self {
        assert!(bytes.len() >= HEADER_BYTES, "buffer holds no page header");

        let ptr = bytes as *const [AtomicU8] as *const Self;

        // SAFETY: `Page` is `#[repr(transparent)]` over `[AtomicU8]`.
        unsafe { &*ptr }
    }

    /// View a trusted mutable slice of atomic bytes as a [`Page`]. Panics if
    /// shorter than a page header.
    pub fn from_atomic_mut(bytes: &mut [AtomicU8]) -> &mut Self {
        assert!(bytes.len() >= HEADER_BYTES, "buffer holds no page header");

        let ptr = bytes as *mut [AtomicU8] as *mut Self;

        // SAFETY: `Page` is `#[repr(transparent)]` over `[AtomicU8]`.
        unsafe { &mut *ptr }
    }

    /// View a trusted mutable byte slice as a [`Page`]. Panics if shorter than
    /// a page header.
    pub fn from_bytes_mut(bytes: &mut [u8]) -> &mut Self {
        Self::from_atomic_mut(AtomicU8::from_mut_slice(bytes))
    }

    /// Underlying atomic byte slice.
    pub fn as_atomic(&self) -> &[AtomicU8] {
        &self.0
    }

    /// Exclusive plain-byte access to the page buffer.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        AtomicU8::get_mut_slice(&mut self.0)
    }

    /// Borrow the 32-byte header. Header bytes are never mutated under `&Page`.
    pub(crate) fn header(&self) -> &Header {
        let head = &self.0[..HEADER_BYTES];
        let ptr: *const u8 = head.as_ptr().cast();

        // SAFETY: `AtomicU8` has the same size and alignment (1) as `u8`. The
        // header occupies `[0..HEADER_BYTES)`, strictly disjoint from the slot
        // directory, and is never mutated while `&self` is shared.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, HEADER_BYTES) };

        Header::ref_from_bytes(bytes).expect("HEADER_BYTES matches Header")
    }

    /// Read slot `index` (counting fences) by value using relaxed atomic loads.
    pub(crate) fn slot(&self, index: usize) -> Slot {
        let start = HEADER_BYTES + index * SLOT_BYTES;
        let (chunks, _) = self.0[start..start + SLOT_BYTES].as_chunks();
        Slot::from_atomic(&chunks[0])
    }

    /// The record slot directory as 8-byte atomic chunks (excluding fences).
    pub(crate) fn record_slot_chunks(&self) -> &[[AtomicU8; SLOT_BYTES]] {
        let start = HEADER_BYTES + self.record_start() * SLOT_BYTES;
        let end = HEADER_BYTES + self.slot_count() * SLOT_BYTES;
        let (chunks, _) = self.0[start..end].as_chunks();
        chunks
    }

    /// Whether the clock reference bit is set on slot `index` (counting fences).
    pub(crate) fn is_referenced(&self, index: usize) -> bool {
        let byte = &self.0[HEADER_BYTES + index * SLOT_BYTES + REF_BYTE_OFFSET];
        byte.load(Ordering::Relaxed) & REF_BYTE_MASK != 0
    }

    /// Borrow a payload slice in `[directory_end..capacity)`.
    ///
    /// Callers must pass a range strictly outside the slot directory (which
    /// every valid page's fences and record payloads satisfy).
    pub(crate) fn payload_slice(&self, range: Range<usize>) -> &[u8] {
        debug_assert!(
            range.start >= HEADER_BYTES + self.slot_count() * SLOT_BYTES,
            "payload range {range:?} overlaps slot directory"
        );

        let slice = &self.0[range];
        let ptr: *const u8 = slice.as_ptr().cast();

        // SAFETY: `AtomicU8` has the same size and alignment (1) as `u8`.
        // `range` lies in the payload area (disjoint from the slot directory),
        // and no payload byte is ever mutated while `&self` is shared.
        unsafe { std::slice::from_raw_parts(ptr, slice.len()) }
    }

    pub(crate) fn free_bytes(&self) -> usize {
        usize::from(self.header().remaining_size.get())
    }

    pub(crate) fn slot_count(&self) -> usize {
        usize::from(self.header().count_and_flags.get() & COUNT_MASK)
    }

    pub(crate) fn record_start(&self) -> usize {
        if self.header().count_and_flags.get() & HAS_FENCES != 0 {
            return 2;
        }

        0
    }

    pub(crate) fn prefix_len(&self) -> usize {
        usize::from(self.header().prefix_len.get())
    }

    /// Reads the low fence's payload directly, because `fences()` needs the
    /// prefix to decode the high fence. A nonzero prefix implies a finite low
    /// fence, so this never treats a sentinel as an offset.
    pub(crate) fn prefix(&self) -> &[u8] {
        let len = self.prefix_len();
        if len == 0 {
            return &[];
        }

        let start = usize::from(self.slot(0).offset.get());
        self.payload_slice(start..start + len)
    }

    /// Stored suffix of an ordinary record or finite high fence.
    pub(crate) fn suffix_range(&self, slot: &Slot) -> Range<usize> {
        slot.stored_key_range(self.prefix_len())
    }

    /// Stored key and value bytes of slot `index`, counting fence slots, or
    /// `None` for an infinite fence.
    pub(crate) fn payload_range(&self, index: usize) -> Option<Range<usize>> {
        let slot = self.slot(index);

        let omitted = match (self.record_start(), index) {
            (2, 0) if slot.offset.get() == LOW_INFINITY => return None,
            (2, 1) if slot.offset.get() == HIGH_INFINITY => return None,
            (2, 0) => 0,
            _ => self.prefix_len(),
        };

        let key = slot.stored_key_range(omitted);

        Some(key.start..key.end + slot.value_len())
    }

    /// Borrow the 32-byte header mutably under `&mut self`.
    pub(crate) fn header_mut(&mut self) -> &mut Header {
        let (header, _) =
            Header::mut_from_prefix(self.as_bytes_mut()).expect("page buffer holds the header");

        header
    }

    /// Borrow the active slot directory mutably under `&mut self`.
    pub(crate) fn slots_mut(&mut self) -> &mut [Slot] {
        let count = self.slot_count();
        self.slots_mut_with_len(count)
    }

    /// Borrow the first `count` slots mutably under `&mut self`.
    pub(crate) fn slots_mut_with_len(&mut self, count: usize) -> &mut [Slot] {
        let data = &mut self.as_bytes_mut()[HEADER_BYTES..];
        let (slots, _): (&mut [Slot], _) = FromBytes::mut_from_prefix_with_elems(data, count)
            .expect("slot directory fits the page");

        slots
    }

    /// Set the clock reference bit on slot `index` (counting fences).
    /// Reads first so repeated hits avoid dirtying the cache line.
    pub(crate) fn mark_ref(&self, index: usize) {
        let byte = &self.0[HEADER_BYTES + index * SLOT_BYTES + REF_BYTE_OFFSET];
        if byte.load(Ordering::Relaxed) & REF_BYTE_MASK == 0 {
            byte.fetch_or(REF_BYTE_MASK, Ordering::Relaxed);
        }
    }
}

impl fmt::Debug for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Page")
            .field("capacity", &self.capacity())
            .field("len", &self.len())
            .field("free_bytes", &self.free_bytes())
            .finish()
    }
}

#[cfg(test)]
impl Page {
    pub(crate) fn as_bytes(&self) -> Vec<u8> {
        self.0
            .iter()
            .map(|byte| byte.load(Ordering::Relaxed))
            .collect()
    }

    pub(crate) fn as_mut_bytes(&mut self) -> &mut [u8] {
        self.as_bytes_mut()
    }

    pub(crate) fn slots(&self) -> Vec<Slot> {
        (0..self.slot_count()).map(|i| self.slot(i)).collect()
    }
}
