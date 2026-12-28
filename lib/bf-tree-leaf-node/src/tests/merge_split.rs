//! Batch merge and split tests: error precedence, metadata inheritance,
//! fence/prefix recomputation, randomized merge oracle, and split-calculator
//! verification.

use bf_tree_node_id::LeafId;

use super::*;
use crate::merge::choose_split;

fn dead(key: &[u8]) -> RecordRef<'_> {
    RecordRef {
        key: KeyRef::from(key),
        state: RecordState::Delete,
    }
}

fn fences<'a>(lower: Option<&'a [u8]>, upper: Option<&'a [u8]>) -> Fences<&'a [u8]> {
    Fences {
        lower: lower.map_or(Fence::Unbounded, Fence::Key),
        upper: upper.map_or(Fence::Unbounded, Fence::Key),
    }
}

fn contents(page: &LeafNode) -> Vec<(Vec<u8>, Vec<u8>)> {
    page.iter()
        .map(|record| {
            assert_eq!(
                record.state.kind(),
                RecordKind::Insert,
                "outputs hold only Insert"
            );
            (record.key.to_vec(), record.state.value().unwrap().to_vec())
        })
        .collect()
}

fn base(capacity: usize, lower: &[u8], upper: &[u8], keys: &[&[u8]]) -> Vec<u8> {
    let mut bytes = vec![0; capacity];
    let page = LeafNode::init_with_fences(&mut bytes, fences(Some(lower), Some(upper))).unwrap();
    for &key in keys {
        page.upsert(key, RecordState::Insert(b"base")).unwrap();
    }
    bytes
}

#[test]
fn merges_apply_deletes_ignore_missing_and_keep_empty_batch_unchanged() {
    let mut bytes = base(256, b"a", b"z", &[b"b", b"d", b"f"]);
    let page = LeafNode::from_bytes_mut(&mut bytes);
    // Leave a hole; an empty batch must leave the page untouched.
    page.upsert(b"b".as_slice(), RecordState::Insert(b"x"))
        .unwrap();
    let before = bytes.clone();
    LeafNode::from_bytes_mut(&mut bytes)
        .merge_batch_in_place([].into_iter())
        .unwrap();
    assert_eq!(bytes, before);

    let batch = [
        live(b"c", b"new"),
        dead(b"d"),
        dead(b"e"),
        live(b"f", b"new"),
    ];
    let page = LeafNode::from_bytes_mut(&mut bytes);
    page.merge_batch_in_place(batch.iter().copied()).unwrap();
    assert_eq!(
        contents(page),
        [
            (b"b".to_vec(), b"x".to_vec()),
            (b"c".to_vec(), b"new".to_vec()),
            (b"f".to_vec(), b"new".to_vec()),
        ]
    );
    LeafNode::validate_bytes(&mut bytes).unwrap();
}

#[test]
fn invalid_batches_and_split_errors_preserve_buffers() {
    let mut bytes = base(256, b"b", b"y", &[b"c"]);
    let before = bytes.clone();
    let cases: [(&[RecordRef<'_>], LeafError); 5] = [
        (
            &[live(b"d", b"1"), live(b"c", b"1")],
            LeafError::InvalidBatch("batch keys are not strictly increasing"),
        ),
        (
            &[live(b"d", b"1"), dead(b"d")],
            LeafError::InvalidBatch("batch keys are not strictly increasing"),
        ),
        (&[live(b"a", b"1")], LeafError::KeyOutOfRange),
        (&[live(b"", b"1")], LeafError::EmptyKey),
        (
            &[RecordRef {
                key: KeyRef::from(b"d".as_slice()),
                state: RecordState::Cache(b"1"),
            }],
            LeafError::InvalidBatch("batch holds a clean record"),
        ),
    ];
    for (batch, error) in cases {
        let page = LeafNode::from_bytes_mut(&mut bytes);
        assert_eq!(page.merge_batch_in_place(batch.iter().copied()), Err(error));
        let mut right = [0xa5; 256];
        assert_eq!(
            page.merge_batch_split(&mut right, batch.iter().copied())
                .unwrap_err(),
            error
        );
        assert_eq!(bytes, before);
        assert_eq!(right, [0xa5; 256]);
    }

    // Wrong destination capacity and unfenced source.
    let mut wrong_right = [0xa5; 128];
    assert_eq!(
        LeafNode::from_bytes_mut(&mut bytes)
            .merge_batch_split(&mut wrong_right, [live(b"d", b"1")].into_iter())
            .unwrap_err(),
        LeafError::CapacityMismatch
    );
    assert_eq!(wrong_right, [0xa5; 128]);

    let mut unfenced = vec![0; 256];
    let page = LeafNode::init(&mut unfenced).unwrap();
    assert_eq!(
        page.merge_batch_in_place([live(b"a", b"1")].into_iter()),
        Err(LeafError::InvalidFences)
    );

    // Cannot split a single surviving record.
    let mut one = base(128, b"a", b"z", &[b"b"]);
    let mut right = [0xa5; 128];
    assert_eq!(
        LeafNode::from_bytes_mut(&mut one)
            .merge_batch_split(&mut right, [live(b"b", b"2")].into_iter())
            .unwrap_err(),
        LeafError::CannotSplit
    );
    assert_eq!(right, [0xa5; 128]);
}

#[test]
fn split_outputs_inherit_leaf_and_write_seq_and_clear_checksum() {
    let mut left = vec![0; 128];
    let mut right = vec![0; 128];
    let page = LeafNode::init_with_fences(&mut left, fences(None, None)).unwrap();
    for key in [&b"a"[..], b"b", b"c"] {
        page.upsert(key, RecordState::Insert(b"0123456789"))
            .unwrap();
    }
    let leaf = LeafId::new(3).unwrap();
    page.seal(leaf, 41).unwrap();
    page.upsert(b"a".as_slice(), RecordState::Insert(b""))
        .unwrap();
    page.compact();
    assert_eq!(
        page.header().write_seq.get(),
        41,
        "compaction keeps write_seq"
    );

    let split = page
        .merge_batch_split(&mut right, [live(b"d", b"0123456789")].into_iter())
        .unwrap();
    assert_eq!(split.right.leaf(), Some(leaf));
    assert_eq!(split.right.header().write_seq.get(), 41);
    assert_eq!(page.header().write_seq.get(), 41);
    assert_eq!(&split.right.as_bytes()[28..32], &[0; 4]);
    assert_eq!(&page.as_bytes()[28..32], &[0; 4]);
    assert!(!verify_stored_checksum(&split.right.as_bytes()));
    assert!(!verify_stored_checksum(&page.as_bytes()));
}

#[test]
fn prefixes_are_recomputed_and_separator_tiles_fences() {
    let mut bytes = base(128, b"a", b"z", &[b"b", b"c"]);
    let value = [b'v'; 24];
    let batch = [live(b"d", &value), live(b"e", &value), live(b"f", &value)];
    let page = LeafNode::from_bytes_mut(&mut bytes);
    assert_eq!(
        page.merge_batch_in_place(batch.iter().copied()),
        Err(LeafError::NodeFull)
    );

    let mut right = vec![0; 128];
    let split = page
        .merge_batch_split(&mut right, batch.iter().copied())
        .unwrap();
    let separator = split.separator.clone();
    let mut all = contents(page);
    all.extend(contents(split.right));
    let keys: Vec<_> = all.iter().map(|(key, _)| key.clone()).collect();
    assert_eq!(keys, [b"b", b"c", b"d", b"e", b"f"].map(|k| k.to_vec()));

    let left_fences = page.fences().unwrap();
    assert_eq!(left_fences.lower, Fence::Key(KeyRef::from(b"a".as_slice())));
    assert_eq!(
        left_fences.upper,
        Fence::Key(KeyRef::from(separator.as_slice()))
    );
    let right_page = LeafNode::validate_bytes(&mut right).unwrap();
    let right_fences = right_page.fences().unwrap();
    assert_eq!(
        right_fences.lower,
        Fence::Key(KeyRef::from(separator.as_slice()))
    );
    assert_eq!(
        right_fences.upper,
        Fence::Key(KeyRef::from(b"z".as_slice()))
    );
    LeafNode::validate_bytes(&mut bytes).unwrap();

    // Recomputed prefixes shrink both outputs when fences share a prefix.
    let mut bytes = vec![0; 256];
    let page = LeafNode::init_with_fences(&mut bytes, fences(Some(b"k"), Some(b"l"))).unwrap();
    assert_eq!(read_u16(page.as_bytes(), 6), 0);
    for key in [&b"k00"[..], b"k01", b"k90", b"k91"] {
        page.upsert(key, RecordState::Insert(b"v")).unwrap();
    }
    let mut right = vec![0; 256];
    page.merge_batch_split(&mut right, [live(b"k92", b"v")].into_iter())
        .unwrap();
    assert_eq!(read_u16(page.as_bytes(), 6), 1);
    assert_eq!(read_u16(&right, 6), 0);
}

#[test]
fn merges_agree_with_a_map() {
    let mut seed = 99u64;
    let mut next = move |bound: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % bound
    };

    let rounds = if cfg!(miri) { 10 } else { 500 };
    for round in 0..rounds {
        let capacity = [128, 256, 512][round % 3];
        let mut bytes = vec![0; capacity];
        let page = LeafNode::init_with_fences(&mut bytes, fences(Some(b"k"), Some(b"kz"))).unwrap();
        let mut oracle = BTreeMap::new();
        for _ in 0..next(12) {
            let key = vec![b'k', b'a' + next(20) as u8];
            let value = vec![b'b'; next(8) as usize];
            if page
                .upsert(key.as_slice(), RecordState::Insert(&value))
                .is_ok()
            {
                oracle.insert(key, value);
            }
        }

        let mut batch_keys: Vec<Vec<u8>> = (0..next(10))
            .map(|_| vec![b'k', b'a' + next(20) as u8])
            .collect();
        batch_keys.sort();
        batch_keys.dedup();
        let values: Vec<Vec<u8>> = batch_keys
            .iter()
            .map(|_| vec![b'n'; next(12) as usize])
            .collect();
        let deletes: Vec<bool> = batch_keys.iter().map(|_| next(3) == 0).collect();
        let batch: Vec<_> = batch_keys
            .iter()
            .zip(&values)
            .zip(&deletes)
            .map(
                |((key, value), &delete)| {
                    if delete { dead(key) } else { live(key, value) }
                },
            )
            .collect();
        for ((key, value), &delete) in batch_keys.iter().zip(&values).zip(&deletes) {
            if delete {
                oracle.remove(key);
            } else {
                oracle.insert(key.clone(), value.clone());
            }
        }
        let expected: Vec<_> = oracle.into_iter().collect();

        let page = LeafNode::from_bytes_mut(&mut bytes);
        match page.merge_batch_in_place(batch.iter().copied()) {
            Ok(()) => {
                assert_eq!(contents(page), expected, "round {round}");
                if !batch.is_empty() {
                    let fence_bytes = capacity - page.record_capacity();
                    let records: usize = expected
                        .iter()
                        .map(|(key, value)| 8 + key.len() - 1 + value.len())
                        .sum();
                    assert_eq!(page.capacity() - page.free_bytes(), fence_bytes + records);
                }
                LeafNode::validate_bytes(&mut bytes).unwrap();
            }
            Err(LeafError::NodeFull) => {
                let mut right = vec![0; capacity];
                match page.merge_batch_split(&mut right, batch.iter().copied()) {
                    Ok(split) => {
                        let mut all = contents(page);
                        all.extend(contents(split.right));
                        assert_eq!(all, expected, "round {round}");
                        LeafNode::validate_bytes(&mut bytes).unwrap();
                        LeafNode::validate_bytes(&mut right).unwrap();
                    }
                    Err(LeafError::CannotSplit) => {}
                    Err(error) => panic!("round {round}: {error}"),
                }
            }
            Err(error) => panic!("round {round}: {error}"),
        }
    }
}

#[test]
fn random_pages_split_exactly_as_the_calculator_predicts() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move |bound: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % bound as u64) as usize
    };
    type Profile = (Option<&'static [u8]>, Option<&'static [u8]>, &'static [u8]);
    let profiles: [Profile; 5] = [
        (None, None, b"k"),
        (Some(b"k"), None, b"k"),
        (None, Some(b"l"), b"k"),
        (Some(b"k"), Some(b"l"), b"k"),
        (Some(b"user/"), Some(b"user/\xff"), b"user/"),
    ];
    let (capacities, rounds): (&[usize], usize) = if cfg!(miri) {
        (&[128], 1)
    } else {
        (&[128, 256, 512, 4096], 40)
    };
    let profiles_slice = if cfg!(miri) {
        &profiles[..2]
    } else {
        &profiles[..]
    };
    for &capacity in capacities {
        for &(lower, upper, start) in profiles_slice {
            for _ in 0..rounds {
                let mut storage = vec![0; capacity];
                let page = LeafNode::init_with_fences(&mut storage, fences(lower, upper)).unwrap();
                let max_value = capacity / 16;
                let (key, value) = loop {
                    let suffix: Vec<u8> = (0..1 + next(8)).map(|_| b'a' + next(3) as u8).collect();
                    let key = [start, suffix.as_slice()].concat();
                    let value = vec![next(256) as u8; next(max_value)];
                    match page.upsert(key.as_slice(), RecordState::Insert(&value)) {
                        Ok(_) => {}
                        Err(LeafError::NodeFull) => break (key, value),
                        Err(error) => panic!("{error}"),
                    }
                };
                let pending = [live(&key, &value)];
                let (expected, merged_len) = {
                    let merged: Vec<_> = Merge::new(page.iter(), pending.iter().copied()).collect();
                    let expected = choose_split(
                        merged.iter().copied(),
                        page.fences().unwrap(),
                        page.prefix_len(),
                        capacity,
                    )
                    .map(|(index, sep)| (index, sep.to_vec()));
                    (expected, merged.len())
                };
                let mut right = vec![0; capacity];
                let result = page.merge_batch_split(&mut right, pending.into_iter());
                match expected {
                    Some((index, expected_sep)) => {
                        let split = result.unwrap();
                        assert_eq!(split.separator, expected_sep);
                        assert_eq!(page.len(), index);
                        assert_eq!(split.right.len(), merged_len - index);
                    }
                    None => assert_eq!(result.unwrap_err(), LeafError::CannotSplit),
                }
            }
        }
    }
}
