use std::collections::BTreeMap;
use std::sync::atomic::AtomicU8;

use bf_tree_leaf_node::{Fence, Fences, LeafError, LeafNode, RecordState};

use super::*;

/// Leaf capacity, key limit, and value limit.
type Limits = (usize, usize, usize);

fn fenced(capacity: usize, lower: &[u8], upper: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; capacity];
    let fences = Fences {
        lower: Fence::Key(lower),
        upper: Fence::Key(upper),
    };
    LeafNode::init_with_fences(&mut bytes, fences).unwrap();
    bytes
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
            assert!(LeafNode::check_capacity(class).is_ok(), "class {class}");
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
    for (key, answer, slot) in cases {
        let mut bytes = vec![0; 256];
        let page = LeafNode::init(&mut bytes).unwrap();
        page.upsert(b"a", RecordState::Insert(b"1")).unwrap();
        page.upsert(b"b", RecordState::Delete).unwrap();
        page.upsert(b"c", RecordState::Cache(b"3")).unwrap();
        page.upsert(b"d", RecordState::Phantom).unwrap();
        let mini = MiniPage::from_atomic(AtomicU8::from_mut_slice(&mut bytes));

        assert_eq!(mini.lookup_marking(key), answer);
        let set: Vec<_> = mini
            .page()
            .iter_marked()
            .enumerate()
            .filter_map(|(i, (_, marked))| marked.then_some(i))
            .collect();
        let expected: Vec<_> = slot.into_iter().collect();
        assert_eq!(set, expected, "key {key:?}");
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
            let mut mini = MiniPageMut::init(&mut bytes);
            if let Some(before) = before {
                mini.apply(b"k", before).unwrap();
            }
            let dirty_before = before.is_some_and(|b| b.kind().is_dirty());
            let skip = dirty_before && !state.kind().is_dirty();

            let result = mini.apply(b"k", state).unwrap();
            let expected = if skip {
                (Apply::SkippedDirty, before.unwrap())
            } else {
                (Apply::Applied, state)
            };
            assert_eq!(result, expected.0, "{state:?} over {before:?}");
            let stored = mini.page().get(b"k").unwrap().state;
            assert_eq!(stored.kind(), expected.1.kind());
            assert_eq!(stored.value(), expected.1.value());
            assert_eq!(mini.page().len(), 1);
        }
    }
}

#[test]
fn copy_if_keeps_matching_records_and_clears_ref_bits() {
    let mut src = vec![0; 256];
    let mut mini = MiniPageMut::init(&mut src);
    for (key, state) in [
        (&b"a"[..], RecordState::Insert(b"1")),
        (b"b", RecordState::Delete),
        (b"c", RecordState::Cache(b"hot")),
        (b"d", RecordState::Cache(b"cold")),
        (b"e", RecordState::Phantom),
    ] {
        mini.apply(key, state).unwrap();
    }
    let mini = mini.as_ref();
    assert!(!mini.is_clean());
    assert_eq!(mini.lookup_marking(b"c"), Lookup::Found(b"hot"));

    let mut dst = vec![0; 256];
    let copied = mini.copy_if(&mut dst, |record, marked| {
        record.state.kind().is_dirty() || marked
    });
    let keys: Vec<_> = copied.page().iter().map(|r| r.key.to_vec()).collect();
    assert_eq!(keys, [b"a", b"b", b"c"].map(|k| k.to_vec()));
    assert!(copied.page().iter_marked().all(|(_, marked)| !marked));

    let dirty: Vec<_> = mini.dirty().map(|r| r.key.to_vec()).collect();
    assert_eq!(dirty, [b"a".to_vec(), b"b".to_vec()]);
}

#[test]
fn scan_merges_base_and_mini_and_hides_absent_keys() {
    let mut base = fenced(512, b"a", b"z");
    let page = LeafNode::from_bytes_mut(&mut base);
    for (key, value) in [
        (&b"b"[..], &b"base"[..]),
        (b"d", b"base"),
        (b"f", b"base"),
        (b"h", b"base"),
    ] {
        page.upsert(key, RecordState::Insert(value)).unwrap();
    }

    let mut mini_bytes = vec![0; 256];
    let mut mini_mut = MiniPageMut::init(&mut mini_bytes);
    for (key, state) in [
        (&b"c"[..], RecordState::Insert(b"mini")),
        (b"d", RecordState::Delete),
        (b"f", RecordState::Cache(b"base")),
        (b"g", RecordState::Phantom),
        (b"h", RecordState::Insert(b"new")),
    ] {
        mini_mut.apply(key, state).unwrap();
    }

    let base_page = LeafNode::validate_bytes(&mut base).unwrap();
    let mini = MiniPage::from_atomic(AtomicU8::from_mut_slice(&mut mini_bytes));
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
        Err(LeafError::InvalidRange)
    ));

    // Without a mini-page, the base alone.
    assert_eq!(scan(base_page, None, None, None).unwrap().count(), 4);
}

#[test]
fn merges_apply_dirty_records_and_drop_clean_ones() {
    let mut base = fenced(512, b"a", b"z");
    let page = LeafNode::from_bytes_mut(&mut base);
    page.upsert(b"b", RecordState::Insert(b"base")).unwrap();
    page.upsert(b"d", RecordState::Insert(b"base")).unwrap();

    let mut mini_bytes = vec![0; 256];
    let mut mini_mut = MiniPageMut::init(&mut mini_bytes);
    mini_mut.apply(b"c", RecordState::Insert(b"new")).unwrap();
    mini_mut.apply(b"d", RecordState::Delete).unwrap();
    mini_mut.apply(b"e", RecordState::Cache(b"clean")).unwrap();

    let mini = MiniPage::from_atomic(AtomicU8::from_mut_slice(&mut mini_bytes));
    LeafNode::from_bytes_mut(&mut base)
        .merge_batch_in_place(mini.dirty())
        .unwrap();
    let keys: Vec<_> = LeafNode::validate_bytes(&mut base)
        .unwrap()
        .iter()
        .map(|r| r.key.to_vec())
        .collect();
    assert_eq!(keys, [b"b".to_vec(), b"c".to_vec()]);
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
        for interleave in [false, true] {
            let mut base = fenced(l, &vec![0x01; k], &vec![0x02; k]);
            let page = LeafNode::from_bytes_mut(&mut base);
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

            let mut mini_bytes = vec![0; m];
            let mut mini_mut = MiniPageMut::init(&mut mini_bytes);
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
                if mini_mut
                    .apply(&key, RecordState::Insert(&new_value))
                    .is_err()
                {
                    break;
                }
                oracle.insert(key, new_value.clone());
                index += 1;
            }
            assert!(index > 0, "the largest class holds a maximum record");

            let mini = MiniPage::from_atomic(AtomicU8::from_mut_slice(&mut mini_bytes));
            let mut right = vec![0; l];
            let mut all = Vec::new();
            assert_eq!(
                LeafNode::from_bytes_mut(&mut base).merge_batch_in_place(mini.dirty()),
                Err(LeafError::NodeFull)
            );
            {
                let split = LeafNode::from_bytes_mut(&mut base)
                    .merge_batch_split(&mut right, mini.dirty())
                    .unwrap_or_else(|e| panic!("({l}, {k}, {v}): {e}"));
                all.extend(
                    split
                        .right
                        .iter()
                        .map(|r| (r.key.to_vec(), r.state.value().unwrap().to_vec())),
                );
            }
            let mut left: Vec<_> = LeafNode::validate_bytes(&mut base)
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
        }
    }
}
