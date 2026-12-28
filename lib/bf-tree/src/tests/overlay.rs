//! Reads, scans, and flush through hand-built mini-pages over flushed base
//! pages. Each test flushes its puts first, so that the base page holds them
//! and the leaf has no mini-page when the fixture installs one.

use bf_tree_leaf_node::RecordState;

use super::*;

fn small() -> Tree {
    Tree::in_memory(config(256, 128, 8, 16)).unwrap()
}

fn leaf0() -> LeafId {
    LeafId::new(0).unwrap()
}

#[test]
fn reads_hit_the_mini_page_and_fall_back_to_the_base() {
    let tree = small();
    for key in [&b"a"[..], b"b", b"c"] {
        tree.put(key, b"base").unwrap();
    }
    tree.checkpoint().unwrap();
    tree.leaves
        .install_mini(
            leaf0(),
            &[
                (b"b", RecordState::Insert(b"mini")),
                (b"c", RecordState::Delete),
                (b"d", RecordState::Insert(b"new")),
            ],
        )
        .unwrap();
    assert_eq!(tree.buffered_leaves(), 1);

    assert_eq!(tree.get(b"a"), Ok(Some(b"base".to_vec())), "miss: base");
    assert_eq!(tree.get(b"b"), Ok(Some(b"mini".to_vec())), "mini wins");
    assert_eq!(tree.get(b"c"), Ok(None), "tombstone hides the base");
    assert_eq!(tree.get(b"d"), Ok(Some(b"new".to_vec())));
    assert_eq!(tree.get(b"e"), Ok(None));
    assert_eq!(tree.check_invariants(), Ok(()));

    let all: Vec<_> = tree.iter().collect::<Result<_, _>>().unwrap();
    let expected = [(&b"a"[..], &b"base"[..]), (b"b", b"mini"), (b"d", b"new")]
        .map(|(k, v)| (k.to_vec(), v.to_vec()));
    assert_eq!(all, expected);

    let mut visited = Vec::new();
    tree.scan_with(Some(b"b"), Some(b"d"), |key, value| {
        visited.push((key.to_vec(), value.to_vec()));
        std::ops::ControlFlow::Continue(())
    })
    .unwrap();
    assert_eq!(visited, [(b"b".to_vec(), b"mini".to_vec())]);
}

#[test]
fn flush_merges_in_place_and_keeps_every_write_after_reopen() {
    let tree = small();
    tree.put(b"a", b"base").unwrap();
    tree.put(b"c", b"base").unwrap();
    tree.checkpoint().unwrap();
    tree.leaves
        .install_mini(
            leaf0(),
            &[
                (b"b", RecordState::Insert(b"new")),
                (b"c", RecordState::Delete),
            ],
        )
        .unwrap();
    let used = tree.circular_buffer_used();
    assert!(used > 0);

    tree.checkpoint().unwrap();
    assert_eq!(tree.buffered_leaves(), 0);
    assert_eq!(tree.circular_buffer_used(), 0);
    assert_eq!(tree.leaf_count(), 1, "the merge fit in place");

    let reopened = Tree::open(tree.into_store()).unwrap();
    let all: Vec<_> = reopened.iter().collect::<Result<_, _>>().unwrap();
    let expected =
        [(&b"a"[..], &b"base"[..]), (b"b", b"new")].map(|(k, v)| (k.to_vec(), v.to_vec()));
    assert_eq!(all, expected);
    assert_eq!(reopened.check_invariants(), Ok(()));
}

#[test]
fn flush_splits_a_leaf_whose_merge_does_not_fit() {
    let tree = small();
    let key = |i: u8| [b'k', i];
    // 256 - 32 header - 16 fence slots = 208 bytes; 8 records of
    // 8 + 2 + 12 = 22 bytes fill 176 of them.
    for i in 0..8 {
        tree.put(&key(i * 2), &[1; 12]).unwrap();
    }
    tree.checkpoint().unwrap();
    assert_eq!(tree.leaf_count(), 1);
    assert_eq!(tree.buffered_leaves(), 0);
    // Four more (88 bytes) do not fit the base: the merge must split.
    let values: Vec<[u8; 12]> = (0..4).map(|i| [2 + i; 12]).collect();
    let records: Vec<(Vec<u8>, &[u8])> = (0..4)
        .map(|i| (key(i * 2 + 1).to_vec(), values[i as usize].as_slice()))
        .collect();
    let refs: Vec<_> = records
        .iter()
        .map(|(k, v)| (k.as_slice(), RecordState::Insert(v)))
        .collect();
    tree.leaves.install_mini(leaf0(), &refs).unwrap();

    tree.checkpoint().unwrap();
    assert_eq!(tree.leaf_count(), 2, "the merge split");
    assert_eq!(tree.height(), 2);
    assert_eq!(tree.buffered_leaves(), 0);
    assert_eq!(tree.check_invariants(), Ok(()));
    for i in 0..8 {
        assert_eq!(tree.get(&key(i * 2)), Ok(Some(vec![1; 12])));
    }
    for (k, v) in &records {
        assert_eq!(tree.get(k), Ok(Some(v.to_vec())));
    }

    let reopened = Tree::open(tree.into_store()).unwrap();
    assert_eq!(reopened.iter().count(), 12);
    assert_eq!(reopened.check_invariants(), Ok(()));
}

#[test]
fn into_store_without_flush_loses_buffered_records() {
    let tree = small();
    tree.put(b"a", b"base").unwrap();
    tree.checkpoint().unwrap();
    tree.leaves
        .install_mini(leaf0(), &[(b"b", RecordState::Insert(b"buffered"))])
        .unwrap();
    let reopened = Tree::open(tree.into_store()).unwrap();
    assert_eq!(reopened.get(b"a"), Ok(Some(b"base".to_vec())));
    assert_eq!(reopened.get(b"b"), Ok(None));
}

#[test]
fn a_fixture_applies_into_the_mini_page_a_put_created() {
    let tree = small();
    tree.put(b"a", b"put").unwrap();
    assert_eq!(tree.buffered_leaves(), 1);
    tree.leaves
        .install_mini(
            leaf0(),
            &[
                (b"b", RecordState::Insert(b"fixture")),
                (b"a", RecordState::Delete),
            ],
        )
        .unwrap();
    assert_eq!(tree.buffered_leaves(), 1, "the same mini-page");
    assert_eq!(tree.get(b"a"), Ok(None));
    assert_eq!(tree.get(b"b"), Ok(Some(b"fixture".to_vec())));
    assert_eq!(tree.check_invariants(), Ok(()));

    tree.checkpoint().unwrap();
    let all: Vec<_> = tree.iter().collect::<Result<_, _>>().unwrap();
    assert_eq!(all, [(b"b".to_vec(), b"fixture".to_vec())]);
}

#[test]
fn buffer_single_jump_growth_and_atomicity() {
    use super::super::leaf_frames::{Locked, Residency, WriteOutcome};

    // Classes: 64, 128, 256, 320 (L = 512, K = 16, V = 32 -> M = 320, payload <= 288).
    let config = TreeConfig {
        leaf_capacity: 512,
        inner_capacity: 512,
        max_key_len: 16,
        max_value_len: 32,
        circular_buffer_bytes: 4096,
        ..TreeConfig::default()
    };
    let store = Box::new(MemStore::new((&config).into()).unwrap());
    let tree = Tree::create(config, store).unwrap();
    let cap = |tree: &Tree| -> usize {
        let leaf = tree.leaves.read(leaf0()).unwrap();
        match leaf.residency() {
            Residency::Mini(mini) => mini.page().capacity(),
            _ => panic!("expected mini-page"),
        }
    };

    // Start in 64 B class, then insert a 159 B record: jumps straight to 256 B in 1 alloc.
    {
        let mut leaf = tree.leaves.write(leaf0()).unwrap();
        tree.leaves
            .buffer(&mut leaf, b"a", RecordState::Insert(&[1; 4]))
            .unwrap();
    }
    assert_eq!(cap(&tree), 64);
    let allocs_before = tree.leaves.circular_buffer.metrics().allocs;
    {
        let mut leaf = tree.leaves.write(leaf0()).unwrap();
        let outcome = tree
            .leaves
            .buffer(&mut leaf, b"b", RecordState::Insert(&[2; 150]))
            .unwrap();
        assert_eq!(outcome, Some(WriteOutcome::Buffered));
    }
    assert_eq!(cap(&tree), 256);
    assert_eq!(
        tree.leaves.circular_buffer.metrics().allocs - allocs_before,
        1
    );

    // Clean record over an already-dirty key skips without growing even when large.
    let allocs_before = tree.leaves.circular_buffer.metrics().allocs;
    {
        let mut leaf = tree.leaves.write(leaf0()).unwrap();
        let outcome = tree
            .leaves
            .buffer(&mut leaf, b"a", RecordState::Cache(&[9; 240]))
            .unwrap();
        assert_eq!(outcome, Some(WriteOutcome::SkippedDirty));
    }
    assert_eq!(cap(&tree), 256);
    assert_eq!(tree.leaves.circular_buffer.metrics().allocs, allocs_before);

    // Record whose kept_other + record > M - 32 (288) returns NeedsMerge from 256 B
    // with zero allocations and leaves the mini-page intact.
    let allocs_before = tree.leaves.circular_buffer.metrics().allocs;
    {
        let mut leaf = tree.leaves.write(leaf0()).unwrap();
        let outcome = tree
            .leaves
            .buffer(&mut leaf, b"c", RecordState::Insert(&[3; 150]))
            .unwrap();
        assert_eq!(outcome, Some(WriteOutcome::NeedsMerge));
    }
    assert_eq!(cap(&tree), 256);
    assert_eq!(tree.leaves.circular_buffer.metrics().allocs, allocs_before);
}
