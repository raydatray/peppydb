use std::collections::BTreeMap;

use bf_tree_circular_buffer::{Block, CircularBuffer, Kind};
use bf_tree_node_id::LeafId;
use bf_tree_page::{Fence, Fences, Page, PageError, RecordState};

use super::*;

mod model;

/// Leaf capacity, key limit, and value limit.
type Limits = (usize, usize, usize);

fn leaf(raw: u64) -> LeafId {
    LeafId::new(raw).unwrap()
}

/// Classes 64, 128, 256, 320 for L = 512, K = 16, V = 32.
fn classes() -> SizeClasses {
    SizeClasses::derive(512, 16, 32).unwrap()
}

fn capacity(slot: &Option<Block>) -> usize {
    MiniPage::from_block(slot.as_ref().unwrap())
        .page()
        .capacity()
}

/// The leaf holds exactly `n` live blocks of the circular buffer.
fn live_blocks(buffer: &CircularBuffer) -> u64 {
    let metrics = buffer.metrics();
    metrics.allocs + metrics.reuses - metrics.frees
}

fn buffer_record(
    slot: &mut Option<Block>,
    cb: &CircularBuffer,
    classes: &SizeClasses,
    key: &[u8],
    value: &[u8],
) -> WriteOutcome {
    buffer(slot, cb, leaf(1), classes, key, RecordState::Insert(value)).unwrap()
}

fn fenced(capacity: usize, lower: &[u8], upper: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; capacity];
    let fences = Fences {
        lower: Fence::Key(lower),
        upper: Fence::Key(upper),
    };
    Page::init_with_fences(&mut bytes, fences).unwrap();
    bytes
}

fn alloc_mini(cb: &CircularBuffer, size: usize) -> Block {
    let mut block = cb.alloc(size, Kind::Mini, leaf(1)).unwrap();
    Page::init(block.as_mut()).unwrap();
    block
}

#[test]
fn the_ladder_follows_the_derived_largest_class() {
    let rows: [(Limits, &[usize]); 3] = [
        ((4096, 64, 1024), &[64, 128, 256, 512, 1024, 2048, 2688]),
        ((512, 16, 32), &[64, 128, 256, 320]),
        ((128, 8, 0), &[64]),
    ];
    for ((l, k, v), ladder) in rows {
        let classes = SizeClasses::derive(l, k, v).unwrap();
        assert_eq!(classes.as_slice(), ladder, "({l}, {k}, {v})");
        assert_eq!(classes.smallest(), ladder[0]);
        assert_eq!(classes.largest(), *ladder.last().unwrap());
        for &class in classes.as_slice() {
            assert!(classes.contains(class));
            assert!(Page::check_capacity(class).is_ok(), "class {class}");
        }
        assert!(!classes.contains(100));
    }

    // M = 64, but a maximum record needs 32 + 8 + 1 + 37 = 78 bytes.
    assert!(SizeClasses::derive(192, 1, 37).is_err());
    // Keys and values larger than the leaf.
    assert!(SizeClasses::derive(4096, 1024, 0).is_err());
    assert!(SizeClasses::derive(100, 8, 0).is_err());
}

#[test]
fn a_largest_class_that_is_a_power_of_two_is_not_repeated() {
    // 640 - 5 * 8 - 32 - 24 = 544, floor64 = 512: a power of two.
    let classes = SizeClasses::derive(640, 8, 32).unwrap();
    assert_eq!(classes.as_slice(), [64, 128, 256, 512]);
}

#[test]
fn next_and_smallest_for_at_their_boundaries() {
    let classes = SizeClasses::derive(4096, 64, 1024).unwrap();
    assert_eq!(classes.next(64), Some(128));
    assert_eq!(classes.next(2048), Some(2688));
    assert_eq!(classes.next(2688), None);
    assert_eq!(classes.next(100), None);

    assert_eq!(classes.smallest_for(1), Some(64));
    assert_eq!(classes.smallest_for(32), Some(64));
    assert_eq!(classes.smallest_for(33), Some(128));
    // A maximum default record (8 + 64 + 1024 bytes) lands in 2048.
    assert_eq!(classes.smallest_for(1096), Some(2048));
    assert_eq!(classes.smallest_for(2656), Some(2688));
    assert_eq!(classes.smallest_for(2657), None);
}

#[test]
fn lookup_marking_answers_per_kind_and_marks_exactly_the_hit_slot() {
    let cases = [
        (&b"a"[..], Lookup::Found(b"1"), Some(0)),
        (b"b", Lookup::Absent, Some(1)),
        (b"c", Lookup::Found(b"3"), Some(2)),
        (b"d", Lookup::Absent, Some(3)),
        (b"e", Lookup::Miss, None),
        (b"", Lookup::Miss, None),
    ];
    let cb = CircularBuffer::new(2048, &[256], 0).unwrap();
    for (key, answer, slot) in cases {
        let mut block = alloc_mini(&cb, 256);
        let page = Page::from_bytes_mut(block.as_mut());
        page.upsert(b"a", RecordState::Insert(b"1")).unwrap();
        page.upsert(b"b", RecordState::Delete).unwrap();
        page.upsert(b"c", RecordState::Cache(b"3")).unwrap();
        page.upsert(b"d", RecordState::Phantom).unwrap();
        let mini = MiniPage::from_block(&block);

        assert_eq!(mini.lookup_marking(key), answer);
        let set: Vec<_> = mini
            .page()
            .iter_marked()
            .enumerate()
            .filter_map(|(i, (_, marked))| marked.then_some(i))
            .collect();
        let expected: Vec<_> = slot.into_iter().collect();
        assert_eq!(set, expected, "key {key:?}");
        cb.free(block);
    }
}

#[test]
fn apply_follows_the_record_table_cell_by_cell() {
    let incoming = [
        RecordState::Insert(b"new"),
        RecordState::Delete,
        RecordState::Cache(b"new"),
        RecordState::Phantom,
    ];
    let buffered = [
        None,
        Some(RecordState::Insert(b"old")),
        Some(RecordState::Delete),
        Some(RecordState::Cache(b"old")),
        Some(RecordState::Phantom),
    ];
    for state in incoming {
        for before in buffered {
            let mut bytes = vec![0; 256];
            let page = Page::init(&mut bytes).unwrap();
            if let Some(before) = before {
                apply(page, b"k", before).unwrap();
            }
            let dirty_before = before.is_some_and(|b| b.kind().is_dirty());
            let skip = dirty_before && !state.kind().is_dirty();

            let result = apply(page, b"k", state).unwrap();
            let expected = if skip {
                (WriteOutcome::SkippedDirty, before.unwrap())
            } else {
                (WriteOutcome::Buffered, state)
            };
            assert_eq!(result, expected.0, "{state:?} over {before:?}");
            let stored = page.get(b"k").unwrap().state;
            assert_eq!(stored.kind(), expected.1.kind());
            assert_eq!(stored.value(), expected.1.value());
            assert_eq!(page.len(), 1);
        }
    }
}

#[test]
fn relocate_keeps_dirty_and_hot_clean_records_and_clears_ref_bits() {
    let cb = CircularBuffer::new(4096, &[256], 0).unwrap();
    let mut block = alloc_mini(&cb, 256);
    let page = Page::from_bytes_mut(block.as_mut());
    for (key, state) in [
        (&b"a"[..], RecordState::Insert(b"1")),
        (b"b", RecordState::Delete),
        (b"c", RecordState::Cache(b"hot")),
        (b"d", RecordState::Cache(b"cold")),
        (b"e", RecordState::Phantom),
    ] {
        apply(page, key, state).unwrap();
    }
    assert!(!MiniPage::from_block(&block).is_clean());
    assert_eq!(
        MiniPage::from_block(&block).lookup_marking(b"c"),
        Lookup::Found(b"hot")
    );

    let old_addr = block.addr();
    assert!(relocate(&mut block, &cb, leaf(1)));
    assert_ne!(block.addr(), old_addr);

    let mini = MiniPage::from_block(&block);
    let keys: Vec<_> = mini.page().iter().map(|r| r.key.to_vec()).collect();
    assert_eq!(keys, [b"a", b"b", b"c"].map(|k| k.to_vec()));
    assert!(mini.page().iter_marked().all(|(_, marked)| !marked));

    let dirty: Vec<_> = mini.dirty().map(|r| r.key.to_vec()).collect();
    assert_eq!(dirty, [b"a".to_vec(), b"b".to_vec()]);

    // When the circular buffer is full, relocate returns false and leaves the block intact.
    let filler: Vec<_> = std::iter::from_fn(|| cb.alloc(256, Kind::Mini, leaf(9))).collect();
    let addr = block.addr();
    assert!(!relocate(&mut block, &cb, leaf(1)));
    assert_eq!(block.addr(), addr);

    filler.into_iter().for_each(|b| cb.free(b));
    cb.free(block);
    assert_eq!(cb.used(), 0);
}

#[test]
fn scan_merges_base_and_mini_and_hides_absent_keys() {
    let mut base = fenced(512, b"a", b"z");
    let page = Page::from_bytes_mut(&mut base);
    for (key, value) in [
        (&b"b"[..], &b"base"[..]),
        (b"d", b"base"),
        (b"f", b"base"),
        (b"h", b"base"),
    ] {
        page.upsert(key, RecordState::Insert(value)).unwrap();
    }

    let cb = CircularBuffer::new(1024, &[256], 0).unwrap();
    let mut block = alloc_mini(&cb, 256);
    let mini_page = Page::from_bytes_mut(block.as_mut());
    for (key, state) in [
        (&b"c"[..], RecordState::Insert(b"mini")),
        (b"d", RecordState::Delete),
        (b"f", RecordState::Cache(b"base")),
        (b"g", RecordState::Phantom),
        (b"h", RecordState::Insert(b"new")),
    ] {
        apply(mini_page, key, state).unwrap();
    }

    let base_page = Page::validate_bytes(&mut base).unwrap();
    let mini = MiniPage::from_block(&block);
    let all: Vec<_> = scan(base_page, Some(mini), None, None)
        .unwrap()
        .map(|(k, v)| (k.to_vec(), v.to_vec()))
        .collect();
    let expected = [
        (b"b", &b"base"[..]),
        (b"c", b"mini"),
        (b"f", b"base"),
        (b"h", b"new"),
    ]
    .map(|(k, v)| (k.to_vec(), v.to_vec()));
    assert_eq!(all, expected);

    // Bounds apply to both sides.
    let bounded: Vec<_> = scan(base_page, Some(mini), Some(b"c"), Some(b"g"))
        .unwrap()
        .map(|(k, _)| k.to_vec())
        .collect();
    assert_eq!(bounded, [b"c".to_vec(), b"f".to_vec()]);
    assert!(matches!(
        scan(base_page, Some(mini), Some(b"g"), Some(b"c")),
        Err(PageError::InvalidRange)
    ));

    // Without a mini-page, the base alone.
    assert_eq!(scan(base_page, None, None, None).unwrap().count(), 4);
    cb.free(block);
}

#[test]
fn merges_apply_dirty_records_and_drop_clean_ones() {
    let mut base = fenced(512, b"a", b"z");
    let page = Page::from_bytes_mut(&mut base);
    page.upsert(b"b", RecordState::Insert(b"base")).unwrap();
    page.upsert(b"d", RecordState::Insert(b"base")).unwrap();

    let cb = CircularBuffer::new(1024, &[256], 0).unwrap();
    let mut block = alloc_mini(&cb, 256);
    let mini_page = Page::from_bytes_mut(block.as_mut());
    apply(mini_page, b"c", RecordState::Insert(b"new")).unwrap();
    apply(mini_page, b"d", RecordState::Delete).unwrap();
    apply(mini_page, b"e", RecordState::Cache(b"clean")).unwrap();

    let mini = MiniPage::from_block(&block);
    Page::from_bytes_mut(&mut base)
        .merge_batch_in_place(mini.dirty())
        .unwrap();
    let keys: Vec<_> = Page::validate_bytes(&mut base)
        .unwrap()
        .iter()
        .map(|r| r.key.to_vec())
        .collect();
    assert_eq!(keys, [b"b".to_vec(), b"c".to_vec()]);
    cb.free(block);
}

/// Keys of length `len` that sort between the fences `[0x01; len]` and
/// `[0x02; len]`, so the fences share no prefix: the worst case for fence
/// bytes.
fn worst_case_key(index: usize, len: usize) -> Vec<u8> {
    let mut key = vec![0x01; len];
    key[1] = 0x80;
    let bytes = (index as u64).to_be_bytes();
    let tail = (len - 2).min(8);
    key[len - tail..].copy_from_slice(&bytes[8 - tail..]);
    key
}

/// The admission rule: a full base page plus a full largest-class mini-page
/// of maximum records merges in place or with one two-way split, in every
/// test configuration, and never returns `CannotSplit`.
#[test]
fn a_full_base_and_a_full_largest_mini_page_always_merge() {
    for (l, k, v) in [
        (4096, 64, 1024),
        (512, 16, 32),
        (128, 8, 0),
        (1024, 32, 100),
    ] {
        let classes = SizeClasses::derive(l, k, v).unwrap();
        let m = classes.largest();
        let cb = CircularBuffer::new((m * 4).next_power_of_two(), &[m], 0).unwrap();
        for interleave in [false, true] {
            let mut base = fenced(l, &vec![0x01; k], &vec![0x02; k]);
            let page = Page::from_bytes_mut(&mut base);
            let value = vec![0xbb; v];
            let mut oracle = BTreeMap::new();
            let mut index = 0;
            loop {
                let key = worst_case_key(if interleave { index * 2 } else { index }, k);
                if page.upsert(&key, RecordState::Insert(&value)).is_err() {
                    break;
                }
                oracle.insert(key, value.clone());
                index += 1;
            }

            let mut block = alloc_mini(&cb, m);
            let mini_page = Page::from_bytes_mut(block.as_mut());
            let new_value = vec![0xcc; v];
            let mut index = 0;
            loop {
                let key = worst_case_key(
                    if interleave {
                        index * 2 + 1
                    } else {
                        10_000 + index
                    },
                    k,
                );
                if apply(mini_page, &key, RecordState::Insert(&new_value)).is_err() {
                    break;
                }
                oracle.insert(key, new_value.clone());
                index += 1;
            }
            assert!(index > 0, "the largest class holds a maximum record");

            let mini = MiniPage::from_block(&block);
            let mut right = vec![0; l];
            let mut all = Vec::new();
            assert_eq!(
                Page::from_bytes_mut(&mut base).merge_batch_in_place(mini.dirty()),
                Err(PageError::PageFull)
            );
            {
                let split = Page::from_bytes_mut(&mut base)
                    .merge_batch_split(&mut right, mini.dirty())
                    .unwrap_or_else(|e| panic!("({l}, {k}, {v}): {e}"));
                all.extend(
                    split
                        .right
                        .iter()
                        .map(|r| (r.key.to_vec(), r.state.value().unwrap().to_vec())),
                );
            }
            let mut left: Vec<_> = Page::validate_bytes(&mut base)
                .unwrap()
                .iter()
                .map(|r| (r.key.to_vec(), r.state.value().unwrap().to_vec()))
                .collect();
            left.extend(all);
            assert_eq!(
                left,
                oracle.into_iter().collect::<Vec<_>>(),
                "({l}, {k}, {v})"
            );
            cb.free(block);
        }
    }
}

#[test]
fn writes_climb_the_ladder_and_end_in_needs_merge() {
    let cb = CircularBuffer::new(4096, classes().as_slice(), 0).unwrap();
    let classes = classes();
    let mut slot = None;
    let mut seen = Vec::new();
    let mut outcome = WriteOutcome::Buffered;
    for i in 0..100u8 {
        outcome = buffer_record(&mut slot, &cb, &classes, &[b'k', i], &[i; 20]);
        if outcome == WriteOutcome::NeedsMerge {
            break;
        }
        assert_eq!(outcome, WriteOutcome::Buffered);
        if seen.last() != Some(&capacity(&slot)) {
            seen.push(capacity(&slot));
        }
        assert_eq!(live_blocks(&cb), 1);
    }
    assert_eq!(outcome, WriteOutcome::NeedsMerge);
    assert_eq!(seen, [64, 128, 256, 320]);
    assert_eq!(capacity(&slot), classes.largest());

    let block = slot.take().unwrap();
    let mini = MiniPage::from_block(&block);
    let count = mini.page().len();
    assert!(count > 0);
    for i in 0..count as u8 {
        assert!(matches!(mini.lookup_marking(&[b'k', i]), Lookup::Found(_)));
    }
    cb.free(block);
    assert_eq!(cb.used(), 0);
}

#[test]
fn compaction_is_chosen_when_holes_suffice() {
    let cb = CircularBuffer::new(4096, classes().as_slice(), 0).unwrap();
    let classes = classes();
    let mut slot = None;
    // Fill the 64-byte class's 32 record bytes: 8 + 1 + 14 and 8 + 1 + 0.
    buffer_record(&mut slot, &cb, &classes, b"a", &[1; 14]);
    buffer_record(&mut slot, &cb, &classes, b"b", &[]);
    assert_eq!(capacity(&slot), 64);
    // Shrinking "a" leaves a 14-byte hole. Growing it again needs a fresh
    // 7-byte payload, which only compaction can provide.
    buffer_record(&mut slot, &cb, &classes, b"a", &[]);
    buffer_record(&mut slot, &cb, &classes, b"a", &[2; 6]);
    assert_eq!(capacity(&slot), 64, "compacted, not grown");
    assert_eq!(live_blocks(&cb), 1);
    cb.free(slot.take().unwrap());
}

#[test]
fn a_record_too_large_for_the_class_grows_without_compacting() {
    let cb = CircularBuffer::new(4096, classes().as_slice(), 0).unwrap();
    let classes = classes();
    let mut slot = None;
    buffer_record(&mut slot, &cb, &classes, b"a", &[1]);
    assert_eq!(capacity(&slot), 64);
    // 8 + 16 + 32 = 56 bytes: too large for an empty 64-byte page (32).
    buffer_record(&mut slot, &cb, &classes, &[b'z'; 16], &[2; 32]);
    assert_eq!(capacity(&slot), 128);
    assert_eq!(live_blocks(&cb), 1);
    cb.free(slot.take().unwrap());
}

#[test]
fn a_full_circular_buffer_leaves_records_and_capacity_unchanged() {
    let classes = classes();
    let cb = CircularBuffer::new(1024, classes.as_slice(), 0).unwrap();
    let mut slot = None;
    buffer_record(&mut slot, &cb, &classes, b"a", &[1; 7]);
    buffer_record(&mut slot, &cb, &classes, b"b", &[1; 7]);
    let filler: Vec<_> = std::iter::from_fn(|| cb.alloc(64, Kind::Mini, leaf(9))).collect();

    let result = buffer(
        &mut slot,
        &cb,
        leaf(1),
        &classes,
        b"c",
        RecordState::Insert(&[1; 7]),
    );
    assert_eq!(result, Err(BufferError::Full));
    assert_eq!(capacity(&slot), 64);
    let mini = MiniPage::from_block(slot.as_ref().unwrap());
    assert_eq!(mini.page().len(), 2);
    assert_eq!(mini.lookup_marking(b"c"), Lookup::Miss);

    // Without a mini-page, a failed first allocation leaves the slot empty.
    let mut empty = None;
    let result = buffer(
        &mut empty,
        &cb,
        leaf(2),
        &classes,
        b"x",
        RecordState::Delete,
    );
    assert_eq!(result, Err(BufferError::Full));
    assert!(empty.is_none());

    filler.into_iter().for_each(|block| cb.free(block));
    cb.free(slot.take().unwrap());
}

#[test]
fn invalid_records_fail_before_any_allocation() {
    let classes = classes();
    let cb = CircularBuffer::new(4096, classes.as_slice(), 0).unwrap();
    let mut slot = None;
    let empty = buffer(&mut slot, &cb, leaf(1), &classes, b"", RecordState::Delete);
    assert_eq!(empty, Err(BufferError::Page(PageError::EmptyKey)));
    let huge = buffer(
        &mut slot,
        &cb,
        leaf(1),
        &classes,
        b"k",
        RecordState::Insert(&[0; 400]),
    );
    assert_eq!(huge, Err(BufferError::Page(PageError::RecordTooLarge)));
    assert!(slot.is_none());
    assert_eq!(cb.metrics().allocs, 0);
}

#[test]
fn growth_drops_cold_clean_records_and_keeps_dirty_ones() {
    let classes = classes();
    let cb = CircularBuffer::new(4096, classes.as_slice(), 0).unwrap();
    let mut slot = None;
    let cache = |slot: &mut Option<Block>, key: &[u8]| {
        buffer(
            slot,
            &cb,
            leaf(1),
            &classes,
            key,
            RecordState::Cache(&[3; 7]),
        )
        .unwrap()
    };
    cache(&mut slot, b"cold");
    cache(&mut slot, b"hot");
    assert!(MiniPage::from_block(slot.as_ref().unwrap()).is_clean());
    MiniPage::from_block(slot.as_ref().unwrap()).lookup_marking(b"hot");
    // A dirty record that needs more room forces growth.
    buffer_record(&mut slot, &cb, &classes, b"dirty", &[4; 20]);
    assert_eq!(capacity(&slot), 128);
    let mini = MiniPage::from_block(slot.as_ref().unwrap());
    assert!(!mini.is_clean());
    assert_eq!(mini.lookup_marking(b"cold"), Lookup::Miss);
    assert!(matches!(mini.lookup_marking(b"hot"), Lookup::Found(_)));
    assert!(matches!(mini.lookup_marking(b"dirty"), Lookup::Found(_)));
    cb.free(slot.take().unwrap());
}
