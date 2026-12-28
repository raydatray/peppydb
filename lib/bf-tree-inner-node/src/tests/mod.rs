use super::*;
use bf_tree_node_id::{InnerId, LeafId};

mod model;

// Tests decode raw byte offsets rather than `Header` and `Slot`, so they
// check the structs against the documented format independently.
fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn leaf(raw: u64) -> ChildRef {
    ChildRef::Leaf(LeafId::new(raw).unwrap())
}

fn inner(raw: u64) -> ChildRef {
    ChildRef::Inner(InnerId::new(raw).unwrap())
}

/// Entry bytes from the documented rule: slot, tail beyond four inline bytes,
/// and an eight-byte child.
fn entry_bytes(key: &[u8]) -> usize {
    8 + key.len().saturating_sub(4) + 8
}

fn separators(node: &InnerNode) -> Vec<(Vec<u8>, ChildRef)> {
    node.iter()
        .map(|entry| (entry.key.to_vec(), entry.right_child))
        .collect()
}

/// Encode a node from the documented format, independent of production code.
/// Payloads are placed from the end of the buffer in entry order.
fn fixture(capacity: usize, first: ChildRef, entries: &[(&[u8], ChildRef)]) -> Vec<u8> {
    let mut bytes = vec![0; capacity];
    let mut end = capacity;
    for (index, &(key, child)) in entries.iter().enumerate() {
        let tail = key.get(4..).unwrap_or_default();
        end -= tail.len() + 8;
        bytes[end..end + tail.len()].copy_from_slice(tail);
        bytes[end + tail.len()..end + tail.len() + 8].copy_from_slice(&child.raw().to_le_bytes());

        let slot = HEADER_BYTES + 8 * index;
        bytes[slot..slot + 2].copy_from_slice(&(end as u16).to_le_bytes());
        bytes[slot + 2..slot + 4].copy_from_slice(&(key.len() as u16).to_le_bytes());
        let inline = key.len().min(4);
        bytes[slot + 4..slot + 4 + inline].copy_from_slice(&key[..inline]);
    }

    let free = end - HEADER_BYTES - 8 * entries.len();
    bytes[0..2].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    bytes[2..4].copy_from_slice(&(capacity as u16).to_le_bytes());
    bytes[4..6].copy_from_slice(&(free as u16).to_le_bytes());
    bytes[6..8].copy_from_slice(&u16::from(!first.is_leaf()).to_le_bytes());
    bytes[8..16].copy_from_slice(&first.raw().to_le_bytes());
    bytes[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
    bytes[20..24].copy_from_slice(&0u32.to_le_bytes());
    bytes
}

fn view(bytes: &[u8]) -> &InnerNode {
    InnerNode::ref_from_bytes(bytes).unwrap()
}

/// Reference routing: the number of separators less than or equal to `key`.
fn model_route(separators: &[&[u8]], key: &[u8]) -> usize {
    separators
        .iter()
        .filter(|separator| **separator <= key)
        .count()
}

/// Build a leaf-child node whose separator `i` has right child `leaf(raw_i)`.
fn build<'a>(storage: &'a mut [u8], entries: &[(&[u8], u64)]) -> &'a mut InnerNode {
    let node = InnerNode::init(storage, leaf(0)).unwrap();
    for &(key, raw) in entries {
        node.try_insert(key, leaf(raw)).unwrap();
    }
    node
}

// --- Layout & initialization ---

#[test]
fn initialize_all_capacities_on_unaligned_buffers() {
    for capacity in (64..=4096).step_by(64) {
        for (first, kind) in [(leaf(0x0102_0304_0506_0708), 0), (inner(u64::MAX - 1), 1)] {
            // Offset by one byte so the header's u64 field is misaligned.
            let mut storage = vec![0xa5; capacity + 1];
            let node = InnerNode::init(&mut storage[1..], first).unwrap();
            assert_eq!(node.len(), 0);
            assert!(node.is_empty());
            assert_eq!(node.child_count(), 1);
            assert_eq!(node.capacity(), capacity);
            assert_eq!(node.free_bytes(), capacity - HEADER_BYTES);
            assert_eq!(node.inner_id(), None);

            let bytes = node.as_bytes();
            assert_eq!(read_u16(bytes, 0), 0);
            assert_eq!(usize::from(read_u16(bytes, 2)), capacity);
            assert_eq!(usize::from(read_u16(bytes, 4)), capacity - HEADER_BYTES);
            assert_eq!(read_u16(bytes, 6), kind);
            assert_eq!(read_u64(bytes, 8), first.raw());
            assert_eq!(bytes[16..20], u32::MAX.to_le_bytes());
            assert_eq!(bytes[20..24], [0; 4]);
            assert!(bytes[HEADER_BYTES..].iter().all(|&byte| byte == 0));
            assert!(InnerNode::validate(bytes).is_ok());
            assert_eq!(storage[0], 0xa5);
        }
    }
}

#[test]
fn golden_header_bytes() {
    let mut storage = [0xa5; 64];
    InnerNode::init(&mut storage, inner(0x1122_3344_5566_7788)).unwrap();
    assert_eq!(
        storage[..HEADER_BYTES],
        [
            0, 0, // count
            64, 0, // capacity
            40, 0, // remaining_size
            1, 0, // children_kind: inner
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // first_child
            0xff, 0xff, 0xff, 0xff, // inner_id: none
            0, 0, 0, 0, // crc
        ]
    );
}

#[test]
fn invalid_initialization_preserves_bytes() {
    for capacity in [0, 1, 15, 16, 32, 63, 65, 96, 1000, 4095, 4097, 4160, 8192] {
        let mut storage = vec![0xa5; capacity];
        assert_eq!(
            InnerNode::init(&mut storage, leaf(1)).err(),
            Some(InnerError::InvalidCapacity)
        );
        assert_eq!(storage, vec![0xa5; capacity]);
    }
}

#[test]
fn errors_implement_std_error_with_messages() {
    let cases = [
        (
            InnerError::InvalidCapacity,
            "node capacity must be a multiple of 64 from 64 through 4096 bytes",
        ),
        (InnerError::EmptyKey, "separator key must not be empty"),
        (
            InnerError::NodeFull,
            "node has insufficient free space for the separator",
        ),
        (
            InnerError::CannotSplit,
            "entries cannot form two nodes that fit and each keep a separator",
        ),
        (
            InnerError::CorruptNode,
            "inner node bytes fail structural validation",
        ),
    ];
    for (error, message) in cases {
        let error: &dyn std::error::Error = &error;
        assert_eq!(error.to_string(), message);
    }
}

#[test]
fn counts_are_clamped_to_the_buffer() {
    let mut storage = [0xff; 64];
    let node = InnerNode::ref_from_bytes(&storage[..]).unwrap();
    // 40 data bytes hold at most five slots.
    assert_eq!(node.len(), 5);
    assert_eq!(node.child_count(), 6);

    storage[..2].copy_from_slice(&3u16.to_le_bytes());
    let node = InnerNode::ref_from_bytes(&storage[..]).unwrap();
    assert_eq!(node.len(), 3);
}

#[test]
fn seal_stamps_inner_id_and_crc_and_detects_bit_flips() {
    let mut storage = [0; 128];
    let node = InnerNode::init(&mut storage, leaf(1)).unwrap();
    node.try_insert(b"mid", leaf(2)).unwrap();
    assert_eq!(node.inner_id(), None);

    let id = InnerId::new(42).unwrap();
    node.seal(id).unwrap();
    assert_eq!(node.inner_id(), Some(id));
    assert!(InnerNode::verify_checksum(node.as_bytes()));
    assert!(InnerNode::validate(node.as_bytes()).is_ok());

    // Any bit flip invalidates the checksum.
    for byte_idx in [0, 10, 16, 20, 24, 120, 127] {
        let mut flipped = storage;
        flipped[byte_idx] ^= 0x01;
        assert!(
            !InnerNode::verify_checksum(&flipped),
            "bit flip at {byte_idx} was not detected"
        );
    }

    // Truncated buffer fails checksum cleanly.
    assert!(!InnerNode::verify_checksum(&storage[..16]));

    // IDs beyond u32::MAX - 1 are rejected without mutating bytes.
    let before = storage;
    let node = InnerNode::mut_from_bytes(&mut storage).unwrap();
    assert_eq!(
        node.seal(InnerId::new(u64::from(u32::MAX)).unwrap()),
        Err(InnerError::InnerIdTooLarge)
    );
    assert_eq!(node.as_bytes(), &before);
}

// --- Validation ---

#[test]
fn validate_accepts_valid_nodes_and_rejects_bad_capacity() {
    let empty = fixture(64, inner(0), &[]);
    assert!(InnerNode::validate(&empty).is_ok());

    let populated = fixture(
        128,
        leaf(10),
        &[(b"ab", leaf(11)), (b"abcdef", leaf(12)), (b"z", leaf(13))],
    );
    let node = InnerNode::validate(&populated).unwrap();
    assert_eq!(node.len(), 3);
    assert_eq!(node.route(b"abcdef"), leaf(12));

    for bad_len in [0, 16, 63, 96, 4160] {
        assert_eq!(
            InnerNode::validate(&vec![0; bad_len]).err(),
            Some(InnerError::InvalidCapacity)
        );
    }
}

#[test]
fn validate_rejects_corrupt_headers_and_slots() {
    let valid = fixture(
        128,
        leaf(10),
        &[(b"ab", leaf(11)), (b"abcdef", leaf(12)), (b"z", leaf(13))],
    );

    // Header capacity mismatch.
    let mut bytes = valid.clone();
    bytes[2..4].copy_from_slice(&64u16.to_le_bytes());
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Unknown children kind.
    let mut bytes = valid.clone();
    bytes[6..8].copy_from_slice(&2u16.to_le_bytes());
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Reserved first_child.
    let mut bytes = valid.clone();
    bytes[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Empty node with wrong remaining_size.
    let mut bytes = fixture(64, leaf(0), &[]);
    bytes[4..6].copy_from_slice(&32u16.to_le_bytes());
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Remaining size leaves unowned gap in payload area.
    let mut bytes = valid.clone();
    let free = read_u16(&bytes, 4);
    bytes[4..6].copy_from_slice(&(free - 1).to_le_bytes());
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Count exceeds maximum slots.
    let mut bytes = valid.clone();
    bytes[0..2].copy_from_slice(&300u16.to_le_bytes());
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Zero key length in slot 0.
    let mut bytes = valid.clone();
    bytes[HEADER_BYTES + 2..HEADER_BYTES + 4].copy_from_slice(&0u16.to_le_bytes());
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Nonzero padding byte in inline_key of short key "ab" (slot 0).
    let mut bytes = valid.clone();
    bytes[HEADER_BYTES + 7] = 1;
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Out-of-bounds payload offset in slot 0.
    let mut bytes = valid.clone();
    bytes[HEADER_BYTES..HEADER_BYTES + 2].copy_from_slice(&126u16.to_le_bytes());
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Reserved right_child ID in slot 0.
    let mut bytes = valid.clone();
    let child_off = usize::from(read_u16(&bytes, HEADER_BYTES));
    bytes[child_off..child_off + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Overlapping payloads (slot 2 points at slot 0's payload).
    let mut bytes = valid.clone();
    let slot0_off = read_u16(&bytes, HEADER_BYTES);
    bytes[HEADER_BYTES + 16..HEADER_BYTES + 18].copy_from_slice(&slot0_off.to_le_bytes());
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Unsorted separators (swap slot 0 and slot 1).
    let mut bytes = valid.clone();
    let mut slot0 = [0u8; 8];
    let mut slot1 = [0u8; 8];
    slot0.copy_from_slice(&bytes[HEADER_BYTES..HEADER_BYTES + 8]);
    slot1.copy_from_slice(&bytes[HEADER_BYTES + 8..HEADER_BYTES + 16]);
    bytes[HEADER_BYTES..HEADER_BYTES + 8].copy_from_slice(&slot1);
    bytes[HEADER_BYTES + 8..HEADER_BYTES + 16].copy_from_slice(&slot0);
    assert_eq!(
        InnerNode::validate(&bytes).err(),
        Some(InnerError::CorruptNode)
    );

    // Duplicate separators.
    let dup = fixture(128, leaf(0), &[(b"dup", leaf(1)), (b"dup", leaf(2))]);
    assert_eq!(
        InnerNode::validate(&dup).err(),
        Some(InnerError::CorruptNode)
    );
}

// --- Reads & routing ---

#[test]
fn route_partitions_queries_with_right_on_equality() {
    let bytes = fixture(128, leaf(10), &[(b"m", leaf(11)), (b"t", leaf(12))]);
    let node = view(&bytes);

    let cases: [(&[u8], usize); 9] = [
        (b"", 0),
        (b"a", 0),
        (b"l\xff", 0),
        (b"m", 1),
        (b"m\0", 1),
        (b"s", 1),
        (b"t", 2),
        (b"z", 2),
        (b"\xff\xff\xff\xff\xff", 2),
    ];
    for (key, index) in cases {
        let child = leaf(10 + index as u64);
        assert_eq!(node.route(key), child, "{key:?}");
    }
}

#[test]
fn node_without_separators_routes_to_its_first_child() {
    let bytes = fixture(64, inner(0), &[]);
    let node = view(&bytes);
    for key in [&b""[..], b"a", b"\xff\xff\xff\xff\xff\xff"] {
        assert_eq!(node.route(key), inner(0));
    }
    assert_eq!(node.iter().len(), 0);
}

#[test]
fn short_keys_and_four_byte_collisions_route_by_full_bytes() {
    let separators: [&[u8]; 10] = [
        b"\0", b"ab", b"abc", b"abc\0", b"abcd", b"abcd\0", b"abcdA", b"abcdAB", b"abce", b"b",
    ];
    let entries: Vec<_> = separators
        .iter()
        .zip(1..)
        .map(|(key, raw)| (*key, inner(raw)))
        .collect();
    let bytes = fixture(512, inner(0), &entries);
    let node = view(&bytes);

    let mut queries: Vec<Vec<u8>> = separators.iter().map(|key| key.to_vec()).collect();
    for key in separators {
        queries.push([key, b"\0"].concat());
        queries.push([key, b"\xff"].concat());
        queries.push(key[..key.len() - 1].to_vec());
    }
    queries.extend([b"".to_vec(), b"abcc\xff\xff".to_vec(), b"abcdAA".to_vec()]);

    for query in queries {
        let index = model_route(&separators, &query);
        assert_eq!(node.route(&query), inner(index as u64), "{query:?}");
    }
}

#[test]
fn iteration_borrows_inline_and_tail_parts() {
    let entries: [(&[u8], ChildRef); 3] = [
        (b"ab", leaf(1)),
        (b"abcd", leaf(u64::MAX - 1)),
        (b"abcdefgh", leaf(0)),
    ];
    let bytes = fixture(128, leaf(9), &entries);
    let node = view(&bytes);
    let directory = bytes[HEADER_BYTES..HEADER_BYTES + 24].as_ptr_range();
    let payloads = bytes[HEADER_BYTES + 24..].as_ptr_range();

    let iter = node.iter();
    assert_eq!(iter.len(), 3);
    for (separator, (key, child)) in iter.zip(entries) {
        assert_eq!(separator.key.to_vec(), key);
        assert_eq!(separator.key.prefix(), &key[..key.len().min(4)]);
        assert_eq!(separator.key.suffix(), key.get(4..).unwrap_or_default());
        assert_eq!(separator.right_child, child);
        assert!(directory.contains(&separator.key.prefix().as_ptr()));
        if !separator.key.suffix().is_empty() {
            assert!(payloads.contains(&separator.key.suffix().as_ptr()));
        }
    }

    let mut iter = node.into_iter();
    iter.by_ref().for_each(drop);
    assert_eq!(iter.next(), None);
    assert_eq!(iter.next(), None);
}

#[test]
fn child_access_covers_every_index_and_stops_after_the_last() {
    let bytes = fixture(128, inner(100), &[(b"k1", inner(101)), (b"k2", inner(102))]);
    let node = view(&bytes);
    assert_eq!(node.first_child(), inner(100));
    assert_eq!(node.child_count(), 3);
    for index in 0..3 {
        assert_eq!(node.child_at(index), Some(inner(100 + index as u64)));
    }
    assert_eq!(node.child_at(3), None);
    assert_eq!(node.child_at(usize::MAX), None);
}

/// Deterministic xorshift generator, so failures reproduce.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// Exercise every `&self` method; the bytes may be arbitrary.
fn read_everything(node: &InnerNode, queries: &[&[u8]]) {
    let _ = (node.is_empty(), node.capacity(), node.free_bytes());
    let _ = node.first_child();
    for index in 0..node.child_count() + 2 {
        let _ = node.child_at(index);
    }
    for query in queries {
        let _ = node.route(query);
    }
    let iter = node.iter();
    assert_eq!(iter.len(), node.len());
    for separator in iter {
        let _ = (separator.key.to_vec(), separator.key.cmp_bytes(b"abcde"));
    }
}

#[test]
fn reads_are_total_over_random_bytes() {
    let queries: [&[u8]; 5] = [b"", b"a", b"abcd", b"abcde\xff", &[0xff; 64]];
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let lengths: Vec<usize> = [24, 25, 31, 32, 63, 64, 100, 128, 4096].into();
    for &length in &lengths {
        for _ in 0..200 {
            let mut bytes: Vec<u8> = (0..length).map(|_| rng.next() as u8).collect();
            // Bias some slot fields toward the buffer end to stress clamping.
            if length > 32 && rng.below(2) == 0 {
                let slot = HEADER_BYTES + 8 * rng.below((length - HEADER_BYTES) / 8);
                let offset = (length - rng.below(16)) as u16;
                bytes[slot..slot + 2].copy_from_slice(&offset.to_le_bytes());
            }
            read_everything(view(&bytes), &queries);
        }
    }
}

#[test]
fn reads_are_total_over_adversarial_bytes() {
    let queries: [&[u8]; 3] = [b"", b"\xff\xff\xff\xff\xff", b"\0"];
    for length in [24, 64, 4096] {
        for fill in [0x00, 0x80, 0xff] {
            read_everything(view(&vec![fill; length]), &queries);
        }

        // A count claiming every slot, each pointing at the final byte with a
        // maximal key length.
        let mut bytes = vec![0; length];
        bytes[0..2].copy_from_slice(&u16::MAX.to_le_bytes());
        for slot in (HEADER_BYTES..length.saturating_sub(7)).step_by(8) {
            bytes[slot..slot + 2].copy_from_slice(&((length - 1) as u16).to_le_bytes());
            bytes[slot + 2..slot + 4].copy_from_slice(&u16::MAX.to_le_bytes());
        }
        read_everything(view(&bytes), &queries);
    }
}

#[test]
fn reserved_and_unknown_stored_values_decode_without_panicking() {
    let mut bytes = fixture(64, leaf(1), &[]);
    bytes[6..8].copy_from_slice(&7u16.to_le_bytes());
    bytes[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    assert_eq!(view(&bytes).first_child(), inner(u64::MAX - 1));
}

// --- Writes ---

#[test]
fn insert_at_every_position_preserves_neighbors() {
    let keys: [&[u8]; 4] = [b"b", b"dddd", b"ffffff", b"h"];
    let probes: [&[u8]; 5] = [b"a", b"c", b"e", b"g", b"i"];
    for (position, probe) in probes.into_iter().enumerate() {
        let mut storage = [0; 256];
        let node = InnerNode::init(&mut storage, leaf(0)).unwrap();
        for (key, raw) in keys.iter().zip(1..) {
            node.try_insert(key, leaf(raw)).unwrap();
        }
        let before = separators(node);

        node.try_insert(probe, leaf(99)).unwrap();

        let mut expected = before;
        expected.insert(position, (probe.to_vec(), leaf(99)));
        assert_eq!(separators(node), expected);
        assert_eq!(node.first_child(), leaf(0));
        // The child left of the new separator is unchanged.
        assert_eq!(node.route(probe), leaf(99));
        let left = position.checked_sub(1).map_or(0, |index| index as u64 + 1);
        assert_eq!(node.child_at(position), Some(leaf(left)));
    }
}

#[test]
fn reverse_and_interleaved_insertion_orders_sort_separators() {
    let mut keys: Vec<Vec<u8>> = (0..40u8).map(|i| vec![b'k', i / 7, i % 7, i]).collect();
    keys.extend((0..10u8).map(|i| vec![b'k', i]));
    let mut storage = [0; 4096];
    let node = InnerNode::init(&mut storage, inner(0)).unwrap();
    for (key, raw) in keys.iter().rev().zip(1..) {
        node.try_insert(key, inner(raw)).unwrap();
    }

    let stored: Vec<_> = node.iter().map(|entry| entry.key.to_vec()).collect();
    keys.sort();
    assert_eq!(stored, keys);
    let used: usize = keys.iter().map(|key| entry_bytes(key)).sum();
    assert_eq!(node.free_bytes(), 4096 - HEADER_BYTES - used);
}

#[test]
fn short_and_long_keys_use_documented_space() {
    let mut storage = [0; 512];
    let node = InnerNode::init(&mut storage, leaf(0)).unwrap();
    let keys: [&[u8]; 7] = [
        b"\0",
        b"ab",
        b"abc",
        b"abcd",
        b"abcde",
        &[b'x'; 40],
        b"\0\0",
    ];
    let mut used = 0;
    for (key, raw) in keys.into_iter().zip(1..) {
        node.try_insert(key, leaf(raw)).unwrap();
        used += entry_bytes(key);
        assert_eq!(node.free_bytes(), 512 - HEADER_BYTES - used);
    }
    assert_eq!(node.len(), keys.len());
}

#[test]
fn exact_fits_and_full_nodes() {
    // A 64-byte node has 40 entry bytes: one 28-byte key fills it exactly.
    let mut storage = [0; 64];
    let node = InnerNode::init(&mut storage, leaf(0)).unwrap();
    assert_eq!(
        node.try_insert(&[b'k'; 29], leaf(1)),
        Err(InnerError::SeparatorTooLarge)
    );
    node.try_insert(&[b'k'; 28], leaf(1)).unwrap();
    assert_eq!(node.free_bytes(), 0);
    assert_eq!(node.try_insert(b"a", leaf(2)), Err(InnerError::NodeFull));

    // Two 20-byte entries (8-byte keys) also fill 40 bytes exactly.
    let node = InnerNode::init(&mut storage, leaf(0)).unwrap();
    for (key, raw) in [b"aaaaaaaa", b"bbbbbbbb"].into_iter().zip(1..) {
        node.try_insert(key, leaf(raw)).unwrap();
    }
    assert_eq!(node.free_bytes(), 0);
    assert_eq!(node.try_insert(b"c", leaf(3)), Err(InnerError::NodeFull));
}

#[test]
fn write_errors_follow_precedence_and_preserve_bytes() {
    let mut storage = [0; 64];
    let node = InnerNode::init(&mut storage, leaf(0)).unwrap();
    for (key, raw) in [b"aaaaaaaa", b"bbbbbbbb"].into_iter().zip(1..) {
        node.try_insert(key, leaf(raw)).unwrap();
    }
    let snapshot = node.as_bytes().to_vec();

    let too_large = [b'z'; 29];
    let cases: [(&[u8], ChildRef, InnerError); 6] = [
        (b"", inner(1), InnerError::EmptyKey),
        (b"", leaf(1), InnerError::EmptyKey),
        (&too_large, inner(1), InnerError::ChildKindMismatch),
        (&too_large, leaf(1), InnerError::SeparatorTooLarge),
        (b"bbbbbbbb", leaf(9), InnerError::DuplicateSeparator),
        (b"d", leaf(9), InnerError::NodeFull),
    ];
    for (key, child, error) in cases {
        assert_eq!(node.try_insert(key, child), Err(error), "{key:?}");
        assert_eq!(node.as_bytes(), snapshot);
    }
}

// --- Splits ---

/// Check that a parent holding only the promoted separator, over the two
/// outputs, routes every query to the child the unsplit sequence chooses.
fn assert_composed_routing(
    first: ChildRef,
    expected: &[(Vec<u8>, ChildRef)],
    left: &InnerNode,
    separator: &[u8],
    right: &InnerNode,
) {
    let mut queries: Vec<Vec<u8>> = vec![b"".to_vec(), vec![0xff; 80]];
    for (key, _) in expected {
        queries.push(key.clone());
        queries.push([key.as_slice(), b"\0"].concat());
        queries.push(key[..key.len() - 1].to_vec());
    }
    for query in queries {
        let unsplit = expected
            .iter()
            .rev()
            .find(|(key, _)| key.as_slice() <= query.as_slice())
            .map_or(first, |&(_, child)| child);
        let side = if query.as_slice() < separator {
            left
        } else {
            right
        };
        assert_eq!(side.route(&query), unsplit, "{query:?}");
    }
}

#[test]
fn pending_entry_before_inside_or_after_existing_entries() {
    let existing: [(&[u8], u64); 4] = [(b"b", 1), (b"d", 2), (b"f", 3), (b"h", 4)];
    for pending in [&b"a"[..], b"c", b"e", b"g", b"i"] {
        let mut storage = [0; 128];
        let mut right_storage = [0xa5; 128];
        let node = build(&mut storage, &existing);

        let mut expected = separators(node);
        let position = expected.partition_point(|(key, _)| key.as_slice() < pending);
        expected.insert(position, (pending.to_vec(), leaf(99)));

        let separator = node
            .split_with_insert(&mut right_storage, pending, leaf(99))
            .unwrap();
        let right = view(&right_storage);
        // Equal sizes: the count midpoint wins.
        assert_eq!(separator, expected[2].0);
        assert_eq!(right.first_child(), expected[2].1);
        assert_eq!(separators(right), expected[3..]);
        assert_composed_routing(leaf(0), &expected, node, &separator, right);

        assert_eq!(node.first_child(), leaf(0));
        assert_eq!(separators(node), expected[..2]);
        assert_eq!(node.free_bytes(), 128 - HEADER_BYTES - 32);
        assert_eq!(right.free_bytes(), 128 - HEADER_BYTES - 32);
        assert_eq!(right.capacity(), 128);
        assert!(InnerNode::validate(node.as_bytes()).is_ok());
        assert!(InnerNode::validate(right.as_bytes()).is_ok());
    }
}

#[test]
fn promote_the_pending_key() {
    let mut storage = [0; 64];
    let mut right_storage = [0; 64];
    let node = build(&mut storage, &[(b"aaaa", 1), (b"cccc", 2)]);
    let separator = node
        .split_with_insert(&mut right_storage, b"bbbb", leaf(9))
        .unwrap();
    let right = view(&right_storage);

    assert_eq!(separator, b"bbbb");
    assert_eq!(right.first_child(), leaf(9));
    assert_eq!(separators(right), [(b"cccc".to_vec(), leaf(2))]);
    assert_eq!(separators(node), [(b"aaaa".to_vec(), leaf(1))]);
    assert_eq!(node.child_count(), 2);
    assert_eq!(right.child_count(), 2);
}

#[test]
fn byte_skewed_keys_choose_the_smaller_maximum() {
    // Entry sizes [56, 16, 16, 16] fill a 128-byte node (24 + 104 = 128).
    let long = [b'a'; 44];
    let mut storage = [0; 128];
    let mut right_storage = [0; 128];
    let node = build(&mut storage, &[(&long, 1), (b"b", 2), (b"c", 3), (b"d", 4)]);
    assert_eq!(node.free_bytes(), 0);
    assert_eq!(node.try_insert(b"e", leaf(5)), Err(InnerError::NodeFull));

    let separator = node
        .split_with_insert(&mut right_storage, b"e", leaf(5))
        .unwrap();
    let right = view(&right_storage);
    // Promoting "b" leaves 80 and 72 used bytes; the midpoint "c" leaves 96/56.
    assert_eq!(separator, b"b");
    assert_eq!(node.free_bytes(), 128 - 80);
    assert_eq!(right.free_bytes(), 128 - 72);
    assert_eq!(right.first_child(), leaf(2));
}

#[test]
fn candidate_scoring_excludes_endpoints_and_oversized_outputs() {
    let choose = |sizes: &[usize], capacity| choose_promotion(sizes.iter().copied(), capacity);
    assert_eq!(choose(&[], 128), None);
    assert_eq!(choose(&[16, 16], 128), None);
    assert_eq!(choose(&[16, 16, 16], 128), Some(1));
    assert_eq!(choose(&[56, 16, 16, 16, 16], 128), Some(1));
    // Ties on the maximum break toward the smaller difference, then the index.
    assert_eq!(choose(&[16, 16, 16, 16], 128), Some(1));
    assert_eq!(choose(&[16, 32, 16, 16, 32], 256), Some(2));
    // Every candidate overflows a side.
    assert_eq!(choose(&[40, 40, 40, 40], 64), None);
}

#[test]
fn too_few_separators_cannot_split() {
    // One 28-byte key fills a 64-byte node; two separators cannot split.
    let mut storage = [0; 64];
    let mut right_storage = [0xa5; 64];
    let node = build(&mut storage, &[(&[b'k'; 28], 1)]);
    let snapshot = node.as_bytes().to_vec();
    assert_eq!(
        node.split_with_insert(&mut right_storage, b"a", leaf(2))
            .err(),
        Some(InnerError::CannotSplit)
    );
    assert_eq!(node.as_bytes(), snapshot);
    assert_eq!(right_storage, [0xa5; 64]);

    let node = InnerNode::init(&mut storage, leaf(0)).unwrap();
    assert_eq!(
        node.split_with_insert(&mut right_storage, b"a", leaf(2))
            .err(),
        Some(InnerError::CannotSplit)
    );
}

#[test]
fn split_errors_follow_precedence_and_preserve_both_buffers() {
    let mut storage = [0; 128];
    let node = build(&mut storage, &[(b"b", 1), (b"d", 2), (b"f", 3)]);
    let snapshot = node.as_bytes().to_vec();

    let too_large = [b'z'; 93];
    let cases: [(usize, &[u8], ChildRef, InnerError); 8] = [
        (96, b"", inner(1), InnerError::InvalidCapacity),
        (4160, b"c", leaf(1), InnerError::InvalidCapacity),
        (64, b"", inner(1), InnerError::CapacityMismatch),
        (256, b"c", leaf(1), InnerError::CapacityMismatch),
        (128, b"", inner(1), InnerError::EmptyKey),
        (128, &too_large, inner(1), InnerError::ChildKindMismatch),
        (128, &too_large, leaf(1), InnerError::SeparatorTooLarge),
        (128, b"d", leaf(1), InnerError::DuplicateSeparator),
    ];
    for (capacity, key, child, error) in cases {
        let mut right_storage = vec![0xa5; capacity];
        assert_eq!(
            node.split_with_insert(&mut right_storage, key, child).err(),
            Some(error)
        );
        assert_eq!(node.as_bytes(), snapshot);
        assert_eq!(right_storage, vec![0xa5; capacity]);
    }
}

#[test]
fn split_before_the_node_is_full() {
    let mut storage = [0; 4096];
    let mut right_storage = [0; 4096];
    let node = InnerNode::init(&mut storage, inner(0)).unwrap();
    for raw in 1..=10u64 {
        node.try_insert(&[b'k', raw as u8], inner(raw)).unwrap();
    }
    let separator = node
        .split_with_insert(&mut right_storage, b"k\x0b", inner(11))
        .unwrap();
    let right = view(&right_storage);
    assert_eq!(separator, b"k\x06");
    assert_eq!(node.len() + right.len() + 1, 11);
    assert_eq!(right.first_child(), inner(6));
}

#[test]
fn half_budget_admission_always_splits() {
    // Every entry fits within half the payload budget, so a full node with at
    // least two separators always splits with one pending entry.
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move |bound: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % bound as u64) as usize
    };
    for capacity in [64, 128, 256, 512] {
        let max_key = (capacity - HEADER_BYTES) / 2 - 16 + 4;
        for _ in 0..200 {
            let mut storage = vec![0; capacity];
            let mut right_storage = vec![0; capacity];
            let node = InnerNode::init(&mut storage, leaf(0)).unwrap();
            let mut entries = Vec::new();
            let pending = loop {
                let key: Vec<u8> = (0..1 + next(max_key)).map(|_| next(4) as u8).collect();
                assert!(entry_bytes(&key) <= (capacity - HEADER_BYTES) / 2);
                match node.try_insert(&key, leaf(entries.len() as u64 + 1)) {
                    Ok(()) => entries.push(key),
                    Err(InnerError::DuplicateSeparator) => {}
                    Err(InnerError::NodeFull) => break key,
                    Err(error) => panic!("{error}"),
                }
            };
            assert!(node.len() >= 2);
            node.split_with_insert(&mut right_storage, &pending, leaf(1000))
                .unwrap();
            let right = view(&right_storage);
            assert!(!node.is_empty() && !right.is_empty());
            assert_eq!(node.len() + right.len(), entries.len());
        }
    }
}
