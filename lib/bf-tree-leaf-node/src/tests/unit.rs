//! Focused unit tests for behavior outside the randomized differential model:
//! capacities, alignment, CRC/stamps, golden byte layouts, fence errors,
//! zero-copy pointer identity, `KeyRef` segmentation/`cmp_short`, preview-first
//! search, `Delete` reclamation, `upsert_if`, and concurrent `get_marking`
//! under Miri.

use bf_tree_node_id::LeafId;

use super::*;

#[test]
fn initialize_all_capacities_on_unaligned_buffers() {
    let capacities: Vec<usize> = if cfg!(miri) {
        vec![64, 128]
    } else {
        (64..=4096).step_by(64).collect()
    };
    for capacity in capacities {
        // Offset by one byte so the header's u64 fields are misaligned.
        let mut storage = vec![0xa5; capacity + 1];
        let page = LeafNode::init(&mut storage[1..]).unwrap();
        assert_eq!(page.len(), 0);
        assert!(page.is_empty());
        assert_eq!(page.capacity(), capacity);
        assert_eq!(page.free_bytes(), capacity - HEADER_BYTES);
        assert_eq!(&page.as_bytes()[0..2], &[0, 0]);
        assert_eq!(&page.as_bytes()[2..4], &(capacity as u16).to_le_bytes());
        assert_eq!(
            &page.as_bytes()[4..6],
            &((capacity - 32) as u16).to_le_bytes()
        );
        assert_eq!(&page.as_bytes()[6..8], &[0, 0]);
        assert_eq!(&page.as_bytes()[8..16], &[0; 8]);
        assert_eq!(&page.as_bytes()[16..24], &[0; 8]);
        assert_eq!(&page.as_bytes()[24..28], &[0xff; 4], "no leaf");
        assert!(page.as_bytes()[28..].iter().all(|&byte| byte == 0));
        assert_eq!(storage[0], 0xa5);
    }
}

#[test]
fn invalid_initialization_preserves_bytes() {
    for capacity in [0, 1, 16, 32, 63, 65, 96, 1000, 4095, 4097, 4160, 8192] {
        let mut storage = vec![0xa5; capacity];
        assert_eq!(
            LeafNode::init(&mut storage).err(),
            Some(LeafError::InvalidCapacity)
        );
        assert_eq!(storage, vec![0xa5; capacity]);
    }
}

#[test]
fn seal_stamps_leaf_write_seq_and_detects_any_flipped_byte() {
    let mut bytes = vec![0; 256];
    let page = LeafNode::init(&mut bytes).unwrap();
    assert_eq!(page.leaf(), None);
    for raw in [0, 1, 4096, u64::from(u32::MAX) - 1] {
        let leaf = LeafId::new(raw).unwrap();
        page.seal(leaf, 41).unwrap();
        assert_eq!(page.leaf(), Some(leaf));
        assert_eq!(page.header().write_seq.get(), 41);
    }
    let stamped = page.leaf();
    for raw in [u64::from(u32::MAX), u64::from(u32::MAX) + 1, u64::MAX - 1] {
        assert_eq!(
            page.seal(LeafId::new(raw).unwrap(), 99),
            Err(LeafError::LeafIdTooLarge)
        );
        assert_eq!(page.leaf(), stamped, "a rejected stamp changes nothing");
        assert_eq!(page.header().write_seq.get(), 41);
    }

    let unbounded = Fences {
        lower: Fence::Key(&b"a"[..]),
        upper: Fence::Unbounded,
    };
    let mut bytes = vec![0; 256];
    let page = LeafNode::init_with_fences(&mut bytes, unbounded).unwrap();
    page.upsert(b"b".as_slice(), RecordState::Insert(b"value"))
        .unwrap();
    assert!(
        !verify_stored_checksum(&page.as_bytes()),
        "a fresh page is not sealed"
    );
    page.seal(LeafId::new(7).unwrap(), 41).unwrap();
    assert!(verify_stored_checksum(&bytes));
    assert_eq!(
        raw_header_stamps(&bytes),
        Some((41, Some(LeafId::new(7).unwrap())))
    );
    assert_eq!(
        raw_header_stamps(&[0; 32]),
        Some((0, Some(LeafId::new(0).unwrap())))
    );
    assert_eq!(raw_header_stamps(&[0; 31]), None);

    // Header, slot directory, free gap, and payload bytes are all covered.
    for index in 0..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[index] ^= 0x10;
        assert!(!verify_stored_checksum(&damaged), "byte {index}");
    }
    assert!(!verify_stored_checksum(&bytes[..16]), "too short");
    assert!(!verify_stored_checksum(&[0; 256]), "a zero page fails");
}

#[test]
fn worked_examples_match_golden_bytes() {
    // Unfenced insert layout.
    let mut storage = [0; 128];
    let page = LeafNode::init(&mut storage).unwrap();
    page.upsert(b"30".as_slice(), RecordState::Insert(b"cat"))
        .unwrap();
    page.upsert(b"10".as_slice(), RecordState::Insert(b"dog"))
        .unwrap();
    page.upsert(b"20".as_slice(), RecordState::Insert(b"owl"))
        .unwrap();
    assert_eq!(page.len(), 3);
    assert_eq!(page.free_bytes(), 57);
    assert_eq!(
        &page.as_bytes()[32..56],
        &[
            118, 0, 2, 0, 3, 0, b'1', b'0', 113, 0, 2, 0, 3, 0, b'2', b'0', 123, 0, 2, 0, 3, 0,
            b'3', b'0',
        ]
    );
    assert_eq!(&page.as_bytes()[113..], b"20owl10dog30cat");

    // Prefix-compressed fenced layout.
    let mut storage = [0; 128];
    let page = LeafNode::init_with_fences(
        &mut storage,
        Fences {
            lower: Fence::Key(b"acct/100"),
            upper: Fence::Key(b"acct/200"),
        },
    )
    .unwrap();
    assert_eq!(read_u16(page.as_bytes(), 6), 5);
    assert_eq!(
        &page.as_bytes()[32..48],
        &[
            120, 0, 8, 0, 0, 0, b'a', b'c', // low fence: full key
            117, 0, 8, 0, 0, 0, b'2', b'0', // high fence: suffix preview
        ]
    );
    assert_eq!(&page.as_bytes()[117..], b"200acct/100");
    page.upsert(b"acct/123".as_slice(), RecordState::Insert(b"x"))
        .unwrap();
    page.upsert(b"acct/150".as_slice(), RecordState::Insert(b"y"))
        .unwrap();
    assert_eq!(page.free_bytes(), 45);
    assert_eq!(&page.as_bytes()[109..117], b"150y123x");
}

#[test]
fn fence_initialization_errors_and_empty_upper_fence() {
    let cases: [(usize, Fences<&[u8]>, LeafError); 5] = [
        (
            63,
            Fences {
                lower: Fence::Key(b"b"),
                upper: Fence::Key(b"a"),
            },
            LeafError::InvalidCapacity,
        ),
        (
            64,
            Fences {
                lower: Fence::Key(b"a"),
                upper: Fence::Key(b"a"),
            },
            LeafError::InvalidFences,
        ),
        (
            64,
            Fences {
                lower: Fence::Key(b"b"),
                upper: Fence::Key(b"a"),
            },
            LeafError::InvalidFences,
        ),
        (
            64,
            Fences {
                lower: Fence::Key(&[b'a'; 17]),
                upper: Fence::Unbounded,
            },
            LeafError::FencesTooLarge,
        ),
        (
            64,
            Fences {
                lower: Fence::Key(&[b'a'; 10]),
                upper: Fence::Key(&[b'b'; 7]),
            },
            LeafError::FencesTooLarge,
        ),
    ];
    for (capacity, fences, error) in cases {
        let mut storage = vec![0x5a; capacity];
        assert_eq!(
            LeafNode::init_with_fences(&mut storage, fences).err(),
            Some(error)
        );
        assert_eq!(storage, vec![0x5a; capacity]);
    }

    // Finite empty upper fence accepts no nonempty key.
    let mut storage = [0; 64];
    let page = LeafNode::init_with_fences(
        &mut storage,
        Fences {
            lower: Fence::Unbounded,
            upper: Fence::Key(b""),
        },
    )
    .unwrap();
    assert_eq!(page.get(b"a"), None);
    assert_eq!(
        page.upsert(b"a".as_slice(), RecordState::Insert(b"")),
        Err(LeafError::KeyOutOfRange)
    );
}

#[test]
fn logical_views_borrow_the_page_rather_than_the_view() {
    let mut storage = [0; 128];
    let page = LeafNode::init_with_fences(
        &mut storage,
        Fences {
            lower: Fence::Key(b"acct/100"),
            upper: Fence::Key(b"acct/200"),
        },
    )
    .unwrap();
    page.upsert(b"acct/123".as_slice(), RecordState::Insert(b"v"))
        .unwrap();
    let page: &LeafNode = page;
    let (lower, upper, record) = {
        let fences = page.fences().unwrap();
        let (Fence::Key(lower), Fence::Key(upper)) = (fences.lower, fences.upper) else {
            panic!("finite fences");
        };
        let record = page.get(b"acct/123").unwrap();
        (lower.suffix(), upper.suffix(), record.key.suffix())
    };
    let base: *const u8 = page.as_atomic().as_ptr().cast();
    let end = base.wrapping_add(page.as_atomic().len());
    for part in [lower, upper, record] {
        assert!((base..end).contains(&part.as_ptr()));
    }
    assert_eq!(
        page.fences(),
        Some(logical(Fences {
            lower: Fence::Key(b"acct/100"),
            upper: Fence::Key(b"acct/200"),
        }))
    );
}

#[test]
fn key_ref_segmentation_and_cmp_short() {
    let key = b"acct/12345";
    let views: Vec<_> = (0..=key.len())
        .map(|split| KeyRef::new(&key[..split], &key[split..]))
        .collect();
    for a in &views {
        assert_eq!(a.len(), key.len());
        assert_eq!(a.to_vec(), key);
        assert_eq!(a.cmp_bytes(key), std::cmp::Ordering::Equal);
        for b in &views {
            assert_eq!(a, b);
            assert_eq!(a.cmp(b), std::cmp::Ordering::Equal);
        }
    }

    let mut seed = 0x5eed_cafe_1234_5678u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let trials = if cfg!(miri) { 200 } else { 20_000 };
    for _ in 0..trials {
        let len_a = (next() % 12) as usize;
        let len_b = (next() % 12) as usize;
        let a: Vec<u8> = (0..len_a).map(|_| (next() % 4) as u8).collect();
        let b: Vec<u8> = (0..len_b).map(|_| (next() % 4) as u8).collect();
        assert_eq!(
            KeyRef::from(a.as_slice()).cmp_bytes(&b),
            a.as_slice().cmp(b.as_slice())
        );
    }
}

#[test]
fn unequal_previews_do_not_access_payloads() {
    let mut storage = [0; 128];
    let page = LeafNode::init(&mut storage).unwrap();
    page.upsert(b"ab".as_slice(), RecordState::Insert(b""))
        .unwrap();
    // Out-of-bounds offset would panic if `search` touched the payload.
    page.as_bytes_mut()[32..34].copy_from_slice(&4000u16.to_le_bytes());
    assert_eq!(page.get(b"aa"), None);
    assert_eq!(page.get(b"ac"), None);
}

#[test]
fn out_of_range_and_empty_gets_return_none() {
    let mut bytes = vec![0; 256];
    let page = LeafNode::init_with_fences(
        &mut bytes,
        Fences {
            lower: Fence::Key(&b"b"[..]),
            upper: Fence::Key(&b"m"[..]),
        },
    )
    .unwrap();
    for key in [&b"b"[..], b"c", b"dd", b"k"] {
        page.upsert(key, RecordState::Insert(key)).unwrap();
    }
    for key in [&b""[..], b"a", b"bb", b"e", b"m", b"z"] {
        assert_eq!(page.get(key), None, "{key:?}");
    }
    for key in [&b"b"[..], b"c", b"dd", b"k"] {
        assert_eq!(page.get(key), Some(live(key, key)), "{key:?}");
    }
}

#[test]
fn concurrent_get_marking_is_data_race_free() {
    let mut bytes = vec![0; 512];
    let page = LeafNode::init(&mut bytes).unwrap();
    for i in 0..16u8 {
        page.upsert([b'k', i].as_slice(), RecordState::Cache(&[i; 8]))
            .unwrap();
    }
    let page: &LeafNode = page;
    std::thread::scope(|scope| {
        for thread in 0..4u8 {
            scope.spawn(move || {
                for i in 0..16u8 {
                    let key = [b'k', (i + thread) % 16];
                    let rec = page.get_marking(&key).unwrap();
                    assert_eq!(rec.state, RecordState::Cache(&[key[1]; 8]));
                }
                for (rec, _) in page.iter_marked() {
                    assert_eq!(rec.key.len(), 2);
                }
            });
        }
    });
    assert!(page.iter_marked().all(|(_, marked)| marked));
}

#[test]
fn deletion_clears_value_len_and_compaction_reclaims_it() {
    let mut storage = [0; 64];
    let page = LeafNode::init(&mut storage).unwrap();
    page.upsert(b"k".as_slice(), RecordState::Insert(&[7; 23]))
        .unwrap();
    assert_eq!(page.compact(), 0);
    assert_eq!(
        page.upsert(b"k".as_slice(), RecordState::Delete),
        Ok(UpsertOutcome::Replaced)
    );
    assert_eq!(read_u16(page.as_bytes(), 36), 0);
    assert_eq!(page.compact(), 23);
    assert_eq!(page.free_bytes(), 23);
    assert_eq!(page.compact(), 0);
    assert_eq!(page.get(b"k").unwrap().state, RecordState::Delete);
}

#[test]
fn upsert_if_skips_and_push_record_accepts_split_key_ref() {
    let mut storage = [0; 128];
    let page = LeafNode::init(&mut storage).unwrap();
    let split_key = KeyRef::new(b"acct/", b"42");
    page.push_record(RecordRef {
        key: split_key,
        state: RecordState::Insert(b"dirty"),
    });
    let before = page.as_bytes();
    assert_eq!(
        page.upsert_if(b"acct/42", RecordState::Cache(b"clean"), |k| !k.is_dirty()),
        Ok(UpsertOutcome::Skipped)
    );
    assert_eq!(page.as_bytes(), before);
    assert_eq!(
        page.upsert_if(b"acct/42", RecordState::Insert(b"updated"), |_| true),
        Ok(UpsertOutcome::Replaced)
    );
    assert_eq!(
        page.get(b"acct/42").unwrap().state,
        RecordState::Insert(b"updated")
    );
}
