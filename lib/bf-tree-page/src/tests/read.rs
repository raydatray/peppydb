use super::*;

#[test]
fn lookup_worked_byte_fixture() {
    let mut storage = [0; 128];
    let page = Page::init(&mut storage).unwrap();
    page.as_mut_bytes()[0..2].copy_from_slice(&[3, 0x20]);
    // Free space: 113 - 32 header bytes - 3 slots * 8 bytes.
    page.as_mut_bytes()[4..6].copy_from_slice(&57u16.to_le_bytes());
    page.as_mut_bytes()[32..56].copy_from_slice(&[
        118, 0, 2, 0, 3, 0, b'1', b'0', // 10/dog
        113, 0, 2, 0, 3, 0, b'2', b'0', // 20/owl
        123, 0, 2, 0, 3, 0, b'3', b'0', // 30/cat
    ]);
    page.as_mut_bytes()[113..128].copy_from_slice(b"20owl10dog30cat");
    let before = page.as_bytes().to_vec();
    assert_eq!(page.len(), 3);
    assert!(!page.is_empty());
    assert_eq!(page.free_bytes(), 57);
    for (key, value) in [(b"10", b"dog"), (b"20", b"owl"), (b"30", b"cat")] {
        assert_eq!(page.get(key), Some(live(key, value)));
    }
    let expected_ptr: *const u8 = page.as_atomic()[115..].as_ptr().cast();
    assert_eq!(
        page.get(b"20").unwrap().state.value().unwrap().as_ptr(),
        expected_ptr
    );
    for key in [b"01".as_slice(), b"15", b"25", b"40", b"20\0", b""] {
        assert_eq!(page.get(key), None);
    }
    assert_eq!(page.as_bytes(), before);
}

#[test]
fn lookup_prefixes_preview_collisions_and_empty_values() {
    let mut storage = [0; 128];
    let page = Page::init(&mut storage).unwrap();
    page.as_mut_bytes()[0..2].copy_from_slice(&[4, 0]);
    // Free space: 118 - 32 header bytes - 4 slots * 8 bytes.
    page.as_mut_bytes()[4..6].copy_from_slice(&54u16.to_le_bytes());
    page.as_mut_bytes()[32..64].copy_from_slice(&[
        118, 0, 1, 0, 1, 0, 0, 0, // \0/A
        120, 0, 2, 0, 0, 0, 0, 0, // \0\0/empty
        122, 0, 2, 0, 0, 0, b'a', b'b', // ab/empty
        124, 0, 3, 0, 1, 0, b'a', b'b', // abc/Z
    ]);
    page.as_mut_bytes()[118..128].copy_from_slice(b"\0A\0\0ababcZ");
    for (key, value) in [
        (b"\0".as_slice(), b"A".as_slice()),
        (b"\0\0", b""),
        (b"ab", b""),
        (b"abc", b"Z"),
    ] {
        assert_eq!(page.get(key), Some(live(key, value)));
    }
    for key in [b"\0\0\0".as_slice(), b"a", b"abb", b"abcd", b"\xff"] {
        assert_eq!(page.get(key), None);
    }
}

#[test]
fn slot_lengths_exclude_all_kind_bits() {
    for kind in [
        RecordKind::Insert,
        RecordKind::Delete,
        RecordKind::Cache,
        RecordKind::Phantom,
    ] {
        let mut storage = [0; 128];
        let page = Page::init(&mut storage).unwrap();
        page.as_mut_bytes()[0..2].copy_from_slice(&[1, 0]);
        // Free space: 126 - 32 header bytes - 1 slot * 8 bytes.
        page.as_mut_bytes()[4..6].copy_from_slice(&86u16.to_le_bytes());
        let key_word = ((kind as u16) << 14) | 1;
        let value_word: u16 = 1;
        page.as_mut_bytes()[32..40].copy_from_slice(&[
            126,
            0,
            key_word as u8,
            (key_word >> 8) as u8,
            value_word as u8,
            (value_word >> 8) as u8,
            b'k',
            0,
        ]);
        page.as_mut_bytes()[126..128].copy_from_slice(b"kV");
        let before = page.as_bytes().to_vec();
        // Check physical lengths independently of logical absence.
        assert_eq!(page.slots()[0].key_len(), 1);
        assert_eq!(page.slots()[0].stored_key_range(0), 126..127);
        assert_eq!(page.slots()[0].value_len(), 1);
        let state = match kind {
            RecordKind::Insert => RecordState::Insert(b"V"),
            RecordKind::Delete => RecordState::Delete,
            RecordKind::Cache => RecordState::Cache(b"V"),
            RecordKind::Phantom => RecordState::Phantom,
        };
        let expected = RecordRef {
            key: KeyRef::from(b"k".as_slice()),
            state,
        };
        assert_eq!(state.kind(), kind);
        assert_eq!(page.get(b"k"), Some(expected));
        let mut iter = page.iter();
        assert_eq!(iter.len(), 1);
        assert_eq!(iter.next(), Some(expected));
        assert_eq!(iter.len(), 0);
        assert_eq!(iter.next(), None);
        assert_eq!(iter.next(), None);
        assert_eq!(page.as_bytes(), before);
    }
}

#[test]
fn lookup_empty_page_and_empty_key() {
    let mut storage = [0; 64];
    let page = Page::init(&mut storage).unwrap();
    let before = page.as_bytes().to_vec();
    assert_eq!(page.get(b"missing"), None);
    assert_eq!(page.get(b""), None);
    assert_eq!(page.as_bytes(), before);
}

#[test]
fn iterate_empty_page() {
    let mut storage = [0; 64];
    let page: &Page = Page::init(&mut storage).unwrap();
    let mut iter = page.iter();
    assert_eq!(iter.len(), 0);
    assert_eq!(iter.next(), None);
    assert_eq!(iter.next(), None);
    assert_eq!(IntoIterator::into_iter(page).count(), 0);
}

#[test]
fn iterate_borrowed_records_in_key_order() {
    let records = [
        (b"\0".as_slice(), b"".as_slice()),
        (b"\0\0", b"zero"),
        (b"ab", b"short"),
        (b"abc", b""),
        (b"abcd", b"long"),
        (b"\xff", b"\0"),
    ];
    for order in [[0, 1, 2, 3, 4, 5], [5, 4, 3, 2, 1, 0], [2, 5, 1, 4, 0, 3]] {
        let mut storage = [0; 128];
        let page = Page::init(&mut storage).unwrap();
        for index in order {
            let (key, value) = records[index];
            page.upsert(key, RecordState::Insert(value)).unwrap();
        }
        let page: &Page = page;
        let before = page.as_bytes().to_vec();
        let mut iter = page.iter();
        for (index, &(key, value)) in records.iter().enumerate() {
            assert_eq!(iter.len(), records.len() - index);
            let actual = iter.next().unwrap();
            assert_eq!(actual, live(key, value));
            let offset = usize::from(read_u16(page.as_bytes(), 32 + index * 8));
            assert_eq!(actual.key.prefix(), b"");
            let expected_ptr: *const u8 = page.as_atomic()[offset..].as_ptr().cast();
            assert_eq!(actual.key.suffix().as_ptr(), expected_ptr);
            assert_eq!(
                actual.state.value().unwrap().as_ptr(),
                page.get(key).unwrap().state.value().unwrap().as_ptr()
            );
        }
        assert_eq!(iter.len(), 0);
        assert_eq!(iter.next(), None);
        assert_eq!(iter.next(), None);
        let mut expected = records.iter().map(|&(key, value)| live(key, value));
        for record in page {
            assert_eq!(Some(record), expected.next());
        }
        assert_eq!(expected.next(), None);
        assert_eq!(page.as_bytes(), before);
    }
}

#[test]
fn bounded_iteration_matches_ordered_filtering_with_and_without_fences() {
    let keys = [
        b"\0".as_slice(),
        b"\0\0",
        b"a",
        b"ab",
        b"abc",
        b"abd",
        b"b",
        b"\xff",
    ];
    let bounds = [
        None,
        Some(b"".as_slice()),
        Some(b"\0"),
        Some(b"\0\0"),
        Some(b"aa"),
        Some(b"ab"),
        Some(b"abc"),
        Some(b"abcd"),
        Some(b"z"),
        Some(b"\xff"),
        Some(b"\xff\xff"),
    ];
    for fenced in [false, true] {
        let mut storage = [0; 256];
        let page = if fenced {
            Page::init_with_fences(
                &mut storage,
                Fences {
                    lower: Fence::Key(b"a"),
                    upper: Fence::Key(b"z"),
                },
            )
            .unwrap()
        } else {
            Page::init(&mut storage).unwrap()
        };
        let mut model = BTreeMap::new();
        for (index, key) in keys.into_iter().enumerate() {
            if fenced && !(b"a".as_slice()..b"z").contains(&key) {
                continue;
            }
            let state = [
                RecordState::Insert(b""),
                RecordState::Delete,
                RecordState::Cache(b"value"),
                RecordState::Phantom,
            ][index % 4];
            page.upsert(key, state).unwrap();
            model.insert(
                key,
                RecordRef {
                    key: KeyRef::from(key),
                    state,
                },
            );
        }
        let before = page.as_bytes().to_vec();
        for start in bounds {
            for end in bounds {
                if start.zip(end).is_some_and(|(start, end)| start > end) {
                    assert_eq!(page.range(start, end).err(), Some(PageError::InvalidRange));
                    continue;
                }
                let expected: Vec<_> = model
                    .values()
                    .copied()
                    .filter(|record| {
                        start.is_none_or(|start| record.key.cmp_bytes(start).is_ge())
                            && end.is_none_or(|end| record.key.cmp_bytes(end).is_lt())
                    })
                    .collect();
                let mut actual = page.range(start, end).unwrap();
                assert_eq!(actual.len(), expected.len());
                for (index, record) in expected.iter().enumerate() {
                    assert_eq!(
                        actual.size_hint(),
                        (expected.len() - index, Some(expected.len() - index))
                    );
                    assert_eq!(actual.next(), Some(*record));
                }
                assert_eq!(actual.len(), 0);
                assert_eq!(actual.next(), None);
                assert_eq!(actual.next(), None);
            }
        }
        let unbounded: Vec<_> = page.range(None, None).unwrap().collect();
        let all: Vec<_> = page.iter().collect();
        assert_eq!(unbounded, all);
        assert_eq!(page.as_bytes(), before);
        // Output lifetime is independent of the query's allocated storage.
        let records = {
            let start = b"a".to_vec();
            let end = b"z".to_vec();
            page.range(Some(&start), Some(&end)).unwrap()
        };
        assert_eq!(records.count(), 5);
    }
}

#[test]
fn ranges_on_empty_pages_obey_bound_ordering_only() {
    let mut storage = [0; 64];
    let page = Page::init_with_fences(
        &mut storage,
        Fences {
            lower: Fence::Unbounded,
            upper: Fence::Key(b""),
        },
    )
    .unwrap();
    for (start, end) in [
        (None, None),
        (Some(b"".as_slice()), None),
        (None, Some(b"".as_slice())),
        (Some(b"a".as_slice()), Some(b"a".as_slice())),
        (Some(b"a".as_slice()), Some(b"z".as_slice())),
    ] {
        assert_eq!(page.range(start, end).unwrap().len(), 0);
    }
    assert_eq!(
        page.range(Some(b"z"), Some(b"a")).err(),
        Some(PageError::InvalidRange)
    );
}

#[cfg(not(miri))]
#[test]
fn preview_comparisons_match_full_key_ordering() {
    let mut keys: Vec<_> = (0..=255).map(|byte| vec![byte]).collect();
    for first in [0, 1, 0x7f, 0x80, 0xfe, 0xff] {
        for second in [0, 1, 0x80, 0xff] {
            keys.extend([
                vec![first, second],
                vec![first, second, 0],
                vec![first, second, 1, 0xff],
            ]);
        }
    }
    keys.sort();
    let mut storage = [0; 4096];
    let page = Page::init(&mut storage).unwrap();
    for key in keys.iter().rev() {
        page.upsert(key, RecordState::Insert(b"")).unwrap();
    }
    let mut queries = keys.clone();
    queries.extend([vec![], vec![0; 8], vec![0xff; 8], b"abcd".to_vec()]);
    let before = page.as_bytes().to_vec();
    let slots = page.slots();
    for (slot, stored) in slots.iter().zip(&keys) {
        for query in &queries {
            assert_eq!(
                page.compare_suffix(slot, query),
                stored.cmp(query),
                "{stored:?} vs {query:?}"
            );
        }
    }
    for query in &queries {
        assert_eq!(page.search(query), keys.binary_search(query), "{query:?}");
        if !query.is_empty() {
            assert_eq!(
                page.get(query),
                keys.iter()
                    .find(|key| *key == query)
                    .map(|key| live(key, b""))
            );
        }
    }
    assert_eq!(page.as_bytes(), before);
}

#[test]
fn unequal_previews_do_not_access_payloads() {
    let mut storage = [0; 64];
    let page = Page::init(&mut storage).unwrap();
    page.upsert(b"ab", RecordState::Insert(b"")).unwrap();
    let mut slot = page.slots()[0];
    // An invalid offset in a local slot makes an accidental payload read panic.
    // The page itself still satisfies the trusted-byte invariant.
    slot.offset.set(u16::MAX);
    assert!(page.compare_suffix(&slot, b"aa").is_gt());
    assert!(page.compare_suffix(&slot, b"ac").is_lt());
}

#[test]
fn routed_lookups_match_checked_ones() {
    let mut bytes = vec![0; 256];
    let page = Page::init_with_fences(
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
    let page = Page::init(&mut bytes).unwrap();
    for i in 0..16u8 {
        page.upsert(&[b'k', i], RecordState::Cache(&[i; 8]))
            .unwrap();
    }
    let page: &Page = page;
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
