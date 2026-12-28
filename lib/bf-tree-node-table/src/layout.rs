//! Binary layout of a node-table page: header, page-number slots, and their
//! encoding and checks.

use zerocopy::little_endian::{U32, U64};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

use bf_tree_store::{AlignedBuf, PageNumber};

use super::NodeTableError;

const CHUNK_MAGIC: [u8; 4] = *b"PTCK";
const DIR_MAGIC: [u8; 4] = *b"PTDR";
/// The slot of an ID that has no page.
const NO_PAGE: u64 = u64::MAX;

pub(super) const HEADER_BYTES: usize = size_of::<TablePageHeader>();
pub(super) const CRC_OFFSET: usize = HEADER_BYTES - 4;

const _: () = assert!(HEADER_BYTES == 24);

/// Page header at bytes `0..HEADER_BYTES`. The slots follow it.
#[derive(Debug, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct TablePageHeader {
    /// `CHUNK_MAGIC` or `DIR_MAGIC`, as `level` requires.
    magic: [u8; 4],
    /// 0 for a chunk, whose slots hold the pages of IDs. Higher for a directory,
    /// whose slots hold the table pages one level below.
    level: U32,
    /// Slots in use.
    slot_count: U32,
    /// Total logical entries in the table (stored on the root page; 0 below).
    total_entries: U64,
    /// CRC32C of the entire page with bytes `20..24` taken as zero.
    crc: U32,
}

/// The contents of a table page that passed its checks.
pub(super) struct DecodedTablePage {
    pub(super) level: u32,
    pub(super) total_entries: u64,
    pub(super) slots: Vec<u64>,
}

/// Number of `U64` slots that fit in one table page of `page_size` bytes.
pub fn slots_per_page(page_size: usize) -> usize {
    (page_size - HEADER_BYTES) / size_of::<U64>()
}

/// Build a sealed table page. The level decides whether it is a chunk or a
/// directory.
pub(super) fn encode_table_page(
    page_size: usize,
    level: u32,
    total_entries: u64,
    slots: impl ExactSizeIterator<Item = Option<PageNumber>>,
) -> AlignedBuf {
    let mut buf = AlignedBuf::zeroed(page_size);
    let bytes = buf.as_mut_slice();
    let (header, rest) =
        TablePageHeader::mut_from_prefix(bytes).expect("page_size holds table header");
    header.magic = magic(level);
    header.level.set(level);
    header.slot_count.set(slots.len() as u32);
    header.total_entries.set(total_entries);
    header.crc.set(0);

    let (slot_slice, _): (&mut [U64], _) =
        FromBytes::mut_from_prefix_with_elems(rest, slots.len()).expect("slots fit in table page");
    for (slot, page) in slot_slice.iter_mut().zip(slots) {
        slot.set(page.map_or(NO_PAGE, PageNumber::raw));
    }

    let crc = page_crc(bytes);
    let (header, _) =
        TablePageHeader::mut_from_prefix(bytes).expect("page_size holds table header");
    header.crc.set(crc);

    buf
}

/// Check a table page's checksum, magic, and slot count, and read it.
pub(super) fn decode_table_page(
    bytes: &[u8],
    fanout: usize,
) -> Result<DecodedTablePage, NodeTableError> {
    let (header, rest) = TablePageHeader::ref_from_prefix(bytes)
        .map_err(|_| NodeTableError::Corrupt("table page shorter than header"))?;

    if header.crc.get() != page_crc(bytes) {
        return Err(NodeTableError::Corrupt("table page checksum mismatch"));
    }

    let level = header.level.get();
    if header.magic != magic(level) {
        return Err(NodeTableError::Corrupt("table page magic mismatch"));
    }

    let slot_count = header.slot_count.get() as usize;
    if slot_count == 0 || slot_count > fanout {
        return Err(NodeTableError::Corrupt(
            "table page slot_count out of range",
        ));
    }

    let (raw_slots, _): (&[U64], _) = FromBytes::ref_from_prefix_with_elems(rest, slot_count)
        .map_err(|_| NodeTableError::Corrupt("table page truncated"))?;

    Ok(DecodedTablePage {
        level,
        total_entries: header.total_entries.get(),
        slots: raw_slots.iter().map(|slot| slot.get()).collect(),
    })
}

pub(super) fn page_crc(bytes: &[u8]) -> u32 {
    let crc = crc32c::crc32c(&bytes[..CRC_OFFSET]);
    let crc = crc32c::crc32c_append(crc, &[0; 4]);

    crc32c::crc32c_append(crc, &bytes[HEADER_BYTES..])
}

fn magic(level: u32) -> [u8; 4] {
    if level == 0 { CHUNK_MAGIC } else { DIR_MAGIC }
}
