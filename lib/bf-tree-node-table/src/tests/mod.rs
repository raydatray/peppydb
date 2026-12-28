use bf_tree_store::Superblock;
use bf_tree_store_mem::MemStore;

use super::layout::{CRC_OFFSET, HEADER_BYTES, page_crc};
use super::*;

fn mem_store(page_size: usize) -> MemStore {
    let sb = Superblock {
        page_size,
        inner_capacity: page_size,
        max_key_len: 1,
        max_value_len: 0,
    };
    MemStore::new(sb).unwrap()
}

fn page(n: u64) -> PageNumber {
    PageNumber::new(n).unwrap()
}

#[test]
fn empty_table_round_trips_with_zero_pages() {
    let store = mem_store(64);
    let mut table = NodeTable::empty(64);
    let pending = table.flush(&store, 0, &[], |_| unreachable!()).unwrap();
    assert_eq!(pending.root, None);
    assert_eq!(pending.written().count(), 0);
    assert_eq!(table.replaced_by(&pending).count(), 0);
    table.apply(pending);

    let loaded = NodeTable::load(&store, None).unwrap();
    assert!(loaded.entries.is_empty());
    assert!(loaded.table_pages.is_empty());
}

#[test]
fn grows_through_levels_0_1_and_2_on_64_byte_pages() {
    // On 64-byte pages: fanout = (64 - 24) / 8 = 5.
    // Level 0: <= 5 entries; Level 1: 6..=25 entries; Level 2: 26..=125 entries.
    let store = mem_store(64);
    assert_eq!(slots_per_page(64), 5);
    let mut table = NodeTable::empty(64);

    let mut entries: Vec<Option<PageNumber>> = Vec::new();
    for target_len in [1, 5, 6, 25, 26, 40] {
        while entries.len() < target_len {
            let idx = entries.len();
            entries.push((idx % 7 != 3).then(|| page(1000 + idx as u64)));
        }
        let pending = table
            .flush(&store, entries.len(), &[], |id| entries[id])
            .unwrap();
        let root = pending.root;
        let replaced: Vec<_> = table.replaced_by(&pending).collect();
        table.apply(pending);
        for old in replaced {
            store.free(old).unwrap();
        }

        let loaded = NodeTable::load(&store, root).unwrap();
        assert_eq!(loaded.entries, entries, "len={target_len}");
        assert_eq!(loaded.table.root(), root);
    }
}

#[test]
fn incremental_update_reads_and_rewrites_only_dirty_chunk_and_supports_rollback() {
    // 40 entries on 64 B pages (fanout=5): 8 level-0 chunks, 2 level-1 dirs, 1 level-2 root.
    let store = mem_store(64);
    let mut table = NodeTable::empty(64);
    let mut entries: Vec<Option<PageNumber>> = (0..40).map(|i| Some(page(100 + i))).collect();
    let init = table
        .flush(&store, entries.len(), &[], |id| entries[id])
        .unwrap();
    assert_eq!(init.written().count(), 8 + 2 + 1);
    table.apply(init);
    let committed_root = table.root();

    // No-op flush writes 0 pages and never invokes `entry_at`.
    let noop = table
        .flush(&store, entries.len(), &[], |_| panic!("should not read"))
        .unwrap();
    assert_eq!(noop.written().count(), 0);
    assert_eq!(table.replaced_by(&noop).count(), 0);
    assert_eq!(noop.root, committed_root);

    // Updating 1 entry in chunk 2 reads ONLY chunk 2 (IDs 10..15) and writes 3 pages.
    entries[12] = Some(page(9999));
    let aborted = table
        .flush(&store, entries.len(), &[12 / 5], |id| {
            assert!((10..15).contains(&id), "unexpected read of clean id {id}");
            entries[id]
        })
        .unwrap();
    assert_eq!(aborted.written().count(), 3);
    assert_eq!(table.replaced_by(&aborted).count(), 3);
    // Dropping `PendingFlush` without calling `apply` leaves `table` at the old root.
    drop(aborted);
    assert_eq!(table.root(), committed_root);

    let pending = table
        .flush(&store, entries.len(), &[12 / 5], |id| {
            assert!((10..15).contains(&id));
            entries[id]
        })
        .unwrap();
    let root = pending.root;
    let replaced: Vec<_> = table.replaced_by(&pending).collect();
    table.apply(pending);
    for old in replaced {
        store.free(old).unwrap();
    }

    let loaded = NodeTable::load(&store, root).unwrap();
    assert_eq!(loaded.entries, entries);
    assert_eq!(loaded.table_pages.len(), 11);
}

/// Growth by any amount, from any size, with any one chunk also changed: the
/// table reads back, and exactly the pages that it no longer uses are replaced.
#[test]
fn every_growth_keeps_the_entries_and_replaces_exactly_the_stale_pages() {
    // Four levels on 64-byte pages need more than 125 entries.
    let entry = |id: usize, salt: u64| (id % 7 != 3).then(|| page(1000 * salt + id as u64));
    for old_len in 0..=131 {
        for new_len in [0, 1, 4, 5, 6, 24, 25, 26, 131].map(|by| old_len + by) {
            let store = mem_store(64);
            let mut table = NodeTable::empty(64);
            let mut entries: Vec<_> = (0..old_len).map(|id| entry(id, 1)).collect();
            let first = table.flush(&store, old_len, &[], |id| entries[id]).unwrap();
            let mut live: HashSet<_> = first.written().collect();
            table.apply(first);

            let changed = (old_len > 0).then_some(old_len / 2);
            entries.extend((old_len..new_len).map(|id| entry(id, 1)));
            if let Some(id) = changed {
                entries[id] = entry(id, 2);
            }
            let dirty: Vec<_> = changed.map(|id| id / 5).into_iter().collect();
            let required = table.required_chunks(new_len, &dirty);
            let pending = table
                .flush(&store, new_len, &dirty, |id| {
                    assert!(required.contains(&(id / 5)), "read a clean chunk");
                    entries[id]
                })
                .unwrap();
            for old in table.replaced_by(&pending) {
                assert!(live.remove(&old), "replaced twice, or never used");
            }
            live.extend(pending.written());
            let root = pending.root;
            table.apply(pending);

            let loaded = NodeTable::load(&store, root).unwrap();
            assert_eq!(loaded.entries, entries, "{old_len} to {new_len}");
            assert_eq!(loaded.table.levels, table.levels);
            assert_eq!(loaded.table_pages.into_iter().collect::<HashSet<_>>(), live);
        }
    }
}

#[test]
fn load_rejects_corrupt_crc_magic_and_cycles() {
    let store = mem_store(64);
    let mut table = NodeTable::empty(64);
    let entries: Vec<Option<PageNumber>> = (0..12).map(|i| Some(page(50 + i))).collect();
    let pending = table
        .flush(&store, entries.len(), &[], |id| entries[id])
        .unwrap();
    let root = pending.root.unwrap();
    table.apply(pending);

    // Flip a byte in the root page -> CRC mismatch.
    let mut buf = AlignedBuf::zeroed(64);
    store.read(root, &mut buf).unwrap();
    let orig = buf.as_slice().to_vec();
    buf.as_mut_slice()[30] ^= 0x01;
    store.write(root, &buf).unwrap();
    assert_eq!(
        NodeTable::load(&store, Some(root)).err(),
        Some(NodeTableError::Corrupt("table page checksum mismatch"))
    );

    // Corrupt magic with valid recomputed CRC -> magic mismatch.
    buf.as_mut_slice().copy_from_slice(&orig);
    buf.as_mut_slice()[0..4].copy_from_slice(b"NOPE");
    let crc = page_crc(buf.as_slice());
    buf.as_mut_slice()[CRC_OFFSET..HEADER_BYTES].copy_from_slice(&crc.to_le_bytes());
    store.write(root, &buf).unwrap();
    assert_eq!(
        NodeTable::load(&store, Some(root)).err(),
        Some(NodeTableError::Corrupt("table page magic mismatch"))
    );

    // Point directory child 0 back to root -> cycle rejected.
    buf.as_mut_slice().copy_from_slice(&orig);
    buf.as_mut_slice()[HEADER_BYTES..HEADER_BYTES + 8].copy_from_slice(&root.raw().to_le_bytes());
    let crc = page_crc(buf.as_slice());
    buf.as_mut_slice()[CRC_OFFSET..HEADER_BYTES].copy_from_slice(&crc.to_le_bytes());
    store.write(root, &buf).unwrap();
    assert_eq!(
        NodeTable::load(&store, Some(root)).err(),
        Some(NodeTableError::Corrupt(
            "table contains a duplicate or cyclic page reference"
        ))
    );
}

#[test]
fn encode_fresh_table_matches_load() {
    let store = mem_store(64);
    let entries: Vec<Option<PageNumber>> = (0..33)
        .map(|i| (i % 5 != 2).then(|| page(500 + i)))
        .collect();
    for _ in 0..4 {
        store.alloc().unwrap();
    }
    let (root, pages) = encode_fresh_table(64, &entries, 4).unwrap();
    for buf in &pages {
        let p = store.alloc().unwrap();
        store.write(p, buf).unwrap();
    }
    let loaded = NodeTable::load(&store, root).unwrap();
    assert_eq!(loaded.entries, entries);
    assert_eq!(loaded.table_pages.len(), pages.len());
}
