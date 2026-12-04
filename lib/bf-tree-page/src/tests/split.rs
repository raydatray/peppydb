use super::prefix::compressed_fixture;
use super::*;
use crate::merge::{Merge, choose_split};

type Owned = (Vec<u8>, RecordKind, Option<Vec<u8>>);

fn owned(page: &Page) -> Vec<Owned> {
    page.iter()
        .map(|record| {
            (
                record.key.to_vec(),
                record.state.kind(),
                record.state.value().map(<[u8]>::to_vec),
            )
        })
        .collect()
}

fn owned_fences(page: &Page) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let fences = page.fences().unwrap();
    let own = |fence: Fence<KeyRef<'_>>| match fence {
        Fence::Unbounded => None,
        Fence::Key(key) => Some(key.to_vec()),
    };
    (own(fences.lower), own(fences.upper))
}

fn lcp(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// Packed size of a fenced page from the documented formula, computed
/// independently of the production split code.
fn packed_size(lower: Option<&[u8]>, upper: Option<&[u8]>, records: &[Owned]) -> usize {
    let prefix = match (lower, upper) {
        (Some(lower), Some(upper)) => lcp(lower, upper),
        _ => 0,
    };
    let fences = 16 + lower.map_or(0, <[u8]>::len) + upper.map_or(0, |upper| upper.len() - prefix);
    let records: usize = records
        .iter()
        .map(|(key, _, value)| 8 + key.len() - prefix + value.as_ref().map_or(0, Vec::len))
        .sum();
    32 + fences + records
}

/// Score every split point exhaustively; return `(index, left, right)`.
fn expected_split(
    lower: Option<&[u8]>,
    upper: Option<&[u8]>,
    records: &[Owned],
    capacity: usize,
) -> Option<(usize, usize, usize)> {
    (1..records.len())
        .map(|index| {
            let key = records[index].0.as_slice();
            let left = packed_size(lower, Some(key), &records[..index]);
            let right = packed_size(Some(key), upper, &records[index..]);
            (index, left, right)
        })
        .filter(|&(_, left, right)| left <= capacity && right <= capacity)
        .min_by_key(|&(index, left, right)| (left.max(right), left.abs_diff(right), index))
}

fn fences<'a>(lower: Option<&'a [u8]>, upper: Option<&'a [u8]>) -> Fences<&'a [u8]> {
    Fences {
        lower: lower.map_or(Fence::Unbounded, Fence::Key),
        upper: upper.map_or(Fence::Unbounded, Fence::Key),
    }
}

/// Split `page` with a one-record batch and check the outputs against the
/// independent calculator, the fences, and record conservation under the
/// merge rules: the batch record replaces an equal key, a `Delete` removes
/// its key, and only `Insert` records survive. Return the separator and the
/// right output's bytes.
fn split_and_check(page: &mut Page, key: &[u8], state: RecordState<'_>) -> (Vec<u8>, Vec<u8>) {
    let capacity = page.capacity();
    let (lower, upper) = owned_fences(page);
    let mut expected = owned(page);
    let position = expected.partition_point(|record| record.0.as_slice() < key);
    let pending = (
        key.to_vec(),
        state.kind(),
        state.value().map(<[u8]>::to_vec),
    );
    if expected.get(position).is_some_and(|record| record.0 == key) {
        expected[position] = pending;
    } else {
        expected.insert(position, pending);
    }
    expected.retain(|record| record.1 == RecordKind::Insert);
    let (index, left_used, right_used) =
        expected_split(lower.as_deref(), upper.as_deref(), &expected, capacity).unwrap();

    let mut right_storage = vec![0xa5; capacity];
    let batch = [RecordRef {
        key: KeyRef::from(key),
        state,
    }];
    let split = page
        .merge_batch_split(&mut right_storage, batch.into_iter())
        .unwrap();
    assert_eq!(split.separator, expected[index].0);
    assert_eq!(owned(page), expected[..index]);
    assert_eq!(owned(split.right), expected[index..]);
    assert_eq!(owned_fences(page), (lower, Some(split.separator.clone())));
    assert_eq!(
        owned_fences(split.right),
        (Some(split.separator.clone()), upper)
    );
    assert_eq!(page.capacity() - page.free_bytes(), left_used);
    assert_eq!(
        split.right.capacity() - split.right.free_bytes(),
        right_used
    );
    assert_eq!(page.reclaimable_bytes(), 0);
    assert_eq!(split.right.reclaimable_bytes(), 0);
    (split.separator, right_storage)
}

/// A one-record batch for direct calls to `merge_batch_split`.
fn one<'a>(key: &'a [u8], state: RecordState<'a>) -> impl Iterator<Item = RecordRef<'a>> + Clone {
    [RecordRef {
        key: KeyRef::from(key),
        state,
    }]
    .into_iter()
}

#[test]
fn pending_record_before_inside_or_after_existing_records() {
    for pending in [&b"a"[..], b"c", b"e", b"g", b"i"] {
        let mut storage = [0; 256];
        let page = Page::init_with_fences(&mut storage, fences(None, None)).unwrap();
        for key in [b"b", b"d", b"f", b"h"] {
            page.upsert(key, RecordState::Insert(b"value")).unwrap();
        }
        let (separator, _) = split_and_check(page, pending, RecordState::Insert(b"value"));
        // Equal sizes split the five records 2 + 3 or 3 + 2; ties favor the
        // smaller fence, which belongs to the lower index.
        assert!(page.len() == 2 || page.len() == 3, "{pending:?}");
        assert!(KeyRef::from(separator.as_slice()) > page.iter().last().unwrap().key);
    }
}

#[test]
fn separator_is_right_lower_fence_and_routes_agree() {
    let mut storage = [0; 128];
    let page = Page::init_with_fences(&mut storage, fences(Some(b"a"), Some(b"z"))).unwrap();
    for key in [b"b", b"d", b"f"] {
        page.upsert(key, RecordState::Insert(&[0; 12])).unwrap();
    }
    let mut right_storage = [0; 128];
    let split = page
        .merge_batch_split(&mut right_storage, one(b"e", RecordState::Insert(&[0; 12])))
        .unwrap();
    let separator = split.separator.clone();
    // Every key routes to exactly the side whose fences accept it.
    for key in [&b"a"[..], b"b", b"c", b"d", b"dz", b"e", b"f", b"y"] {
        let right = key >= separator.as_slice();
        assert_eq!(page.check_key(key).is_ok(), !right, "{key:?}");
        assert_eq!(split.right.check_key(key).is_ok(), right, "{key:?}");
    }
    assert_eq!(
        split.right.check_key(b"z".as_slice()),
        Err(PageError::KeyOutOfRange)
    );
}

#[test]
fn prefixes_are_recomputed_for_each_output() {
    // The source fences share nothing, so the page stores no prefix.
    let mut storage = [0; 256];
    let page = Page::init_with_fences(&mut storage, fences(Some(b"k"), Some(b"l"))).unwrap();
    assert_eq!(read_u16(page.as_bytes(), 6), 0);
    for key in [&b"kaaa1"[..], b"kaaa2", b"kbbb1", b"kbbb2"] {
        page.upsert(key, RecordState::Insert(b"v")).unwrap();
    }
    let (separator, _) = split_and_check(page, b"kaaa3", RecordState::Insert(b"v"));
    assert_eq!(separator, b"kbbb1");
    // Left `[k, kbbb1)` shares `k`; right `[kbbb1, l)` shares nothing.
    assert_eq!(read_u16(page.as_bytes(), 6), 1);

    // A source that under-uses its fence prefix still yields full output prefixes.
    let records = [
        (&b"acct/120"[..], RecordState::Insert(b"x")),
        (b"acct/130", RecordState::Insert(b"x")),
        (b"acct/170", RecordState::Insert(b"x")),
    ];
    for stored_prefix in [0, 3, 5] {
        let mut storage = [0; 128];
        let page = compressed_fixture(
            &mut storage,
            b"acct/100",
            b"acct/200",
            stored_prefix,
            &records,
        );
        let mut right_storage = [0; 128];
        let split = page
            .merge_batch_split(
                &mut right_storage,
                one(b"acct/180", RecordState::Insert(b"x")),
            )
            .unwrap();
        assert_eq!(split.separator, b"acct/170");
        // `[acct/100, acct/170)` shares `acct/1`; `[acct/170, acct/200)` shares `acct/`.
        assert_eq!(read_u16(page.as_bytes(), 6), 6);
        assert_eq!(read_u16(split.right.as_bytes(), 6), 5);
    }
}

#[test]
fn non_insert_records_are_dropped_and_header_metadata_is_inherited() {
    let mut storage = [0; 256];
    let page = Page::init_with_fences(&mut storage, fences(Some(b"a"), None)).unwrap();
    let states = [
        (b"b", RecordState::Insert(b"live")),
        (b"c", RecordState::Delete),
        (b"d", RecordState::Cache(b"cached")),
        (b"e", RecordState::Phantom),
        (b"f", RecordState::Insert(b"")),
    ];
    for (key, state) in states {
        page.upsert(key, state).unwrap();
    }
    page.upsert(b"f", RecordState::Insert(b"retained")).unwrap();
    page.upsert(b"f", RecordState::Delete).unwrap();
    page.as_mut_bytes()[16..32].fill(0x5a);

    let (separator, right) = split_and_check(page, b"g", RecordState::Insert(b"new"));
    // Only the `Insert` records `b` and `g` survive the merge.
    assert_eq!(separator, b"g");
    assert_eq!(
        owned(page),
        [(b"b".to_vec(), RecordKind::Insert, Some(b"live".to_vec()))]
    );
    let mut right = right;
    let right_page = Page::validate_bytes(&mut right).unwrap();
    assert_eq!(
        owned(right_page),
        [(b"g".to_vec(), RecordKind::Insert, Some(b"new".to_vec()))]
    );
    assert_eq!(&page.as_bytes()[8..16], [0; 8]);
    assert_eq!(&page.as_bytes()[16..28], [0x5a; 12]);
    assert_eq!(&page.as_bytes()[28..32], [0; 4]);
    assert_eq!(&right[8..16], [0; 8]);
    assert_eq!(&right[16..28], [0x5a; 12]);
    assert_eq!(&right[28..32], [0; 4]);
}

#[test]
fn an_existing_key_in_the_batch_replaces_the_record() {
    let mut storage = [0; 128];
    let page = Page::init_with_fences(&mut storage, fences(Some(b"b"), Some(b"y"))).unwrap();
    for key in [b"c", b"e", b"g"] {
        page.upsert(key, RecordState::Insert(b"old")).unwrap();
    }
    let (_, right) = split_and_check(page, b"e", RecordState::Insert(b"replacement"));
    let mut right = right;
    let right = Page::validate_bytes(&mut right).unwrap();
    let values: Vec<_> = owned(page)
        .into_iter()
        .chain(owned(right))
        .filter(|record| record.0 == b"e")
        .map(|record| record.2)
        .collect();
    assert_eq!(values, [Some(b"replacement".to_vec())]);
}

#[test]
fn a_delete_in_the_batch_removes_its_key() {
    let mut storage = [0; 128];
    let page = Page::init_with_fences(&mut storage, fences(None, None)).unwrap();
    for key in [b"b", b"d", b"f", b"h"] {
        page.upsert(key, RecordState::Insert(b"value")).unwrap();
    }
    split_and_check(page, b"d", RecordState::Delete);
    assert_eq!(page.get(b"d"), None);
}

#[test]
fn errors_follow_precedence_and_preserve_both_buffers() {
    let mut storage = [0; 128];
    let page = Page::init_with_fences(&mut storage, fences(Some(b"b"), Some(b"y"))).unwrap();
    page.upsert(b"c", RecordState::Insert(b"1")).unwrap();
    page.upsert(b"x", RecordState::Insert(b"2")).unwrap();
    let snapshot = page.as_bytes().to_vec();
    let too_large = [7; 128];
    let clean = PageError::InvalidBatch("batch holds a clean record");

    let cases: [(usize, &[u8], RecordState<'_>, PageError); 9] = [
        (96, b"", RecordState::Phantom, PageError::InvalidCapacity),
        (64, b"", RecordState::Phantom, PageError::CapacityMismatch),
        (128, b"", RecordState::Phantom, PageError::EmptyKey),
        (128, b"a", RecordState::Phantom, PageError::KeyOutOfRange),
        (
            128,
            b"y",
            RecordState::Insert(b""),
            PageError::KeyOutOfRange,
        ),
        (
            128,
            b"d",
            RecordState::Insert(&too_large),
            PageError::RecordTooLarge,
        ),
        (128, b"d", RecordState::Cache(b"v"), clean),
        (128, b"c", RecordState::Phantom, clean),
        (
            128,
            b"c",
            RecordState::Cache(&too_large),
            PageError::RecordTooLarge,
        ),
    ];
    for (capacity, key, state, error) in cases {
        let mut right_storage = vec![0xa5; capacity];
        let result = page.merge_batch_split(&mut right_storage, one(key, state));
        assert_eq!(result.err(), Some(error), "{key:?} {state:?}");
        assert_eq!(page.as_bytes(), snapshot);
        assert_eq!(right_storage, vec![0xa5; capacity]);
    }

    // Batch checks see every record, and run before the split.
    let unsorted = [live(b"e", b""), live(b"d", b"")];
    let mut right_storage = [0xa5; 128];
    let result = page.merge_batch_split(&mut right_storage, unsorted.iter().copied());
    assert_eq!(
        result.err(),
        Some(PageError::InvalidBatch(
            "batch keys are not strictly increasing"
        ))
    );
    assert_eq!(page.as_bytes(), snapshot);
    assert_eq!(right_storage, [0xa5; 128]);

    // An unfenced page has no bounds to divide.
    let mut storage = [0; 128];
    let page = Page::init(&mut storage).unwrap();
    page.upsert(b"a", RecordState::Insert(b"1")).unwrap();
    let snapshot = page.as_bytes().to_vec();
    let mut right_storage = [0xa5; 128];
    let result = page.merge_batch_split(&mut right_storage, one(b"b", RecordState::Insert(b"")));
    assert_eq!(result.err(), Some(PageError::InvalidFences));
    assert_eq!(page.as_bytes(), snapshot);
    assert_eq!(right_storage, [0xa5; 128]);
}

#[test]
fn cannot_split_one_record_or_oversized_outputs() {
    // A single merged record cannot leave a record on each side.
    let mut storage = [0; 64];
    let page = Page::init_with_fences(&mut storage, fences(None, None)).unwrap();
    let mut right_storage = [0xa5; 64];
    let result = page.merge_batch_split(&mut right_storage, one(b"a", RecordState::Insert(b"")));
    assert_eq!(result.err(), Some(PageError::CannotSplit));
    assert_eq!(right_storage, [0xa5; 64]);

    // Long keys make the only candidate's right output exceed 64 bytes.
    let mut storage = [0; 64];
    let page = Page::init_with_fences(&mut storage, fences(None, None)).unwrap();
    page.upsert(&[b'a'; 8], RecordState::Insert(b"")).unwrap();
    let snapshot = page.as_bytes().to_vec();
    let result = page.merge_batch_split(
        &mut right_storage,
        one(&[b'b'; 8], RecordState::Insert(b"")),
    );
    // Right output: 32 + 16 + 8 (low fence) + 8 + 8 = 72 bytes.
    assert_eq!(result.err(), Some(PageError::CannotSplit));
    assert_eq!(page.as_bytes(), snapshot);
    assert_eq!(right_storage, [0xa5; 64]);

    // Replacing the only record still leaves one record.
    let mut storage = [0; 64];
    let page = Page::init_with_fences(&mut storage, fences(None, None)).unwrap();
    page.upsert(b"a", RecordState::Insert(b"1")).unwrap();
    let snapshot = page.as_bytes().to_vec();
    let result = page.merge_batch_split(&mut right_storage, one(b"a", RecordState::Insert(b"2")));
    assert_eq!(result.err(), Some(PageError::CannotSplit));
    assert_eq!(page.as_bytes(), snapshot);
    assert_eq!(right_storage, [0xa5; 64]);
}

#[test]
fn merge_orders_pending_records_and_replaces_equal_keys() {
    let mut storage = [0; 256];
    let page = Page::init_with_fences(&mut storage, fences(Some(b"a"), Some(b"z"))).unwrap();
    for key in [b"b", b"d", b"f"] {
        page.upsert(key, RecordState::Insert(b"old")).unwrap();
    }
    let pending = [
        live(b"a", b"new"),
        live(b"d", b"new"),
        live(b"e", b"new"),
        live(b"y", b"new"),
    ];
    let merged: Vec<_> = Merge::new(page.iter(), pending.iter().copied())
        .map(|record| (record.key.to_vec(), record.state))
        .collect();
    let expected: Vec<(Vec<u8>, RecordState<'_>)> = [
        (b"a", b"new"),
        (b"b", b"old"),
        (b"d", b"new"),
        (b"e", b"new"),
        (b"f", b"old"),
        (b"y", b"new"),
    ]
    .iter()
    .map(|&(key, value)| (key.to_vec(), RecordState::Insert(value.as_slice())))
    .collect();
    assert_eq!(merged, expected);

    // A batch can drive the same selector as a single pending record.
    let fences = page.fences().unwrap();
    let index = choose_split(
        Merge::new(page.iter(), pending.iter().copied()),
        fences,
        0,
        256,
    )
    .map(|(index, _)| index);
    assert_eq!(index, Some(3));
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
    // Each profile: fences and the shared start of every generated key.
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
                let page = Page::init_with_fences(&mut storage, fences(lower, upper)).unwrap();
                let max_value = capacity / 16;
                let (key, value) = loop {
                    let suffix: Vec<u8> = (0..1 + next(8)).map(|_| b'a' + next(3) as u8).collect();
                    let key = [start, suffix.as_slice()].concat();
                    let value = vec![next(256) as u8; next(max_value)];
                    match page.upsert(&key, RecordState::Insert(&value)) {
                        Ok(_) => {}
                        Err(PageError::PageFull) => break (key, value),
                        Err(error) => panic!("{error}"),
                    }
                };
                // Mostly insert the new key; sometimes replace or delete an
                // existing record instead.
                let existing = page.iter().nth(next(page.len())).unwrap().key.to_vec();
                match next(4) {
                    0 if page.len() >= 3 => split_and_check(page, &existing, RecordState::Delete),
                    1 => split_and_check(page, &existing, RecordState::Insert(&value)),
                    _ => split_and_check(page, &key, RecordState::Insert(&value)),
                };
            }
        }
    }
}

#[test]
fn merge_interleaves_sorted_sides_and_the_newer_side_wins_equal_keys() {
    let older = [live(b"a", b"old"), live(b"c", b"old"), live(b"e", b"old")];
    let newer = [
        RecordRef {
            key: KeyRef::from(b"c".as_slice()),
            state: RecordState::Delete,
        },
        live(b"d", b"new"),
        live(b"e", b"new"),
        live(b"f", b"new"),
    ];
    let merged: Vec<_> = Merge::new(older.iter().copied(), newer.iter().copied())
        .map(|record| (record.key.to_vec(), record.state))
        .collect();
    assert_eq!(
        merged,
        [
            (b"a".to_vec(), RecordState::Insert(b"old")),
            (b"c".to_vec(), RecordState::Delete),
            (b"d".to_vec(), RecordState::Insert(b"new")),
            (b"e".to_vec(), RecordState::Insert(b"new")),
            (b"f".to_vec(), RecordState::Insert(b"new")),
        ]
    );

    // Either side may be empty.
    assert_eq!(Merge::new(older.iter().copied(), [].into_iter()).count(), 3);
    assert_eq!(Merge::new([].into_iter(), newer.iter().copied()).count(), 4);
}
