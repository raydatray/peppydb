use super::*;

#[test]
fn initialize_fence_profiles_at_every_capacity_and_borrow_only_storage() {
    let profiles: [Fences<&[u8]>; 6] = [
        Fences {
            lower: Fence::Unbounded,
            upper: Fence::Unbounded,
        },
        Fences {
            lower: Fence::Key(b""),
            upper: Fence::Unbounded,
        },
        Fences {
            lower: Fence::Unbounded,
            upper: Fence::Key(b""),
        },
        Fences {
            lower: Fence::Key(b"a"),
            upper: Fence::Unbounded,
        },
        Fences {
            lower: Fence::Unbounded,
            upper: Fence::Key(b"z"),
        },
        Fences {
            lower: Fence::Key(b"a"),
            upper: Fence::Key(b"z"),
        },
    ];
    let capacities: Vec<usize> = if cfg!(miri) {
        vec![64, 128]
    } else {
        (64..=4096).step_by(64).collect()
    };
    for capacity in capacities {
        for fences in profiles {
            let mut storage = vec![0xa5; capacity + 1];
            let page = {
                let lower = match fences.lower {
                    Fence::Key(key) => Some(key.to_vec()),
                    _ => None,
                };
                let upper = match fences.upper {
                    Fence::Key(key) => Some(key.to_vec()),
                    _ => None,
                };
                Page::init_with_fences(
                    &mut storage[1..],
                    Fences {
                        lower: lower.as_deref().map_or(Fence::Unbounded, Fence::Key),
                        upper: upper.as_deref().map_or(Fence::Unbounded, Fence::Key),
                    },
                )
                .unwrap()
            };
            assert_eq!(page.fences(), Some(logical(fences)));
            assert_eq!(read_u16(page.as_bytes(), 0), 0x8002);
            assert!(page.is_empty());
            assert_eq!(page.iter().len(), 0);
            let payload: usize = [fences.lower, fences.upper]
                .iter()
                .map(|fence| match fence {
                    Fence::Key(key) => key.len(),
                    _ => 0,
                })
                .sum();
            assert_eq!(page.free_bytes(), capacity - 48 - payload);
            assert_eq!(page.reclaimable_bytes(), 0);
            for (index, fence) in [fences.lower, fences.upper].into_iter().enumerate() {
                let slot = 32 + 8 * index;
                match fence {
                    Fence::Unbounded => {
                        assert_eq!(read_u16(page.as_bytes(), slot), u16::MAX - 1 + index as u16);
                        assert_eq!(&page.as_bytes()[slot + 2..slot + 8], &[0; 6]);
                    }
                    Fence::Key(key) => {
                        let offset = usize::from(read_u16(page.as_bytes(), slot));
                        assert!(offset <= capacity);
                        assert_eq!(&page.as_bytes()[offset..offset + key.len()], key);
                        assert_eq!(read_u16(page.as_bytes(), slot + 2) as usize, key.len());
                        assert_eq!(read_u16(page.as_bytes(), slot + 4), 0);
                        assert_eq!(
                            &page.as_bytes()[slot + 6..slot + 8],
                            &[
                                key.first().copied().unwrap_or(0),
                                key.get(1).copied().unwrap_or(0)
                            ]
                        );
                    }
                }
            }
            assert_eq!(page.compact(), 0);
            assert_eq!(page.fences(), Some(logical(fences)));
            assert_eq!(storage[0], 0xa5);
        }
    }
}

#[test]
fn fence_initialization_errors_preserve_input_and_precedence() {
    let large = vec![b'z'; 4096];
    for (capacity, lower, upper, error) in [
        (
            63,
            b"z".as_slice(),
            b"a".as_slice(),
            PageError::InvalidCapacity,
        ),
        (64, b"a", b"a", PageError::InvalidFences),
        (64, b"z", b"a", PageError::InvalidFences),
        (64, b"", b"", PageError::InvalidFences),
        (64, b"a", large.as_slice(), PageError::FencesTooLarge),
        (4096, b"a", large.as_slice(), PageError::FencesTooLarge),
    ] {
        let mut storage = vec![0xa5; capacity];
        assert_eq!(
            Page::init_with_fences(
                &mut storage,
                Fences {
                    lower: Fence::Key(lower),
                    upper: Fence::Key(upper)
                }
            )
            .err(),
            Some(error)
        );
        assert_eq!(storage, vec![0xa5; capacity]);
    }
    let mut storage = [0; 64];
    let page = Page::init_with_fences(
        &mut storage,
        Fences {
            lower: Fence::Key(b"a"),
            upper: Fence::Key(&[b'z'; 15]),
        },
    )
    .unwrap();
    assert_eq!(page.free_bytes(), 0);
    let before = page.as_bytes().to_vec();
    assert_eq!(
        page.upsert(b"b", RecordState::Insert(b"")),
        Err(PageError::RecordTooLarge)
    );
    assert_eq!(page.as_bytes(), before);
}

#[test]
fn all_point_operations_enforce_half_open_fences_before_size() {
    let mut storage = [0; 64];
    let page = Page::init_with_fences(
        &mut storage,
        Fences {
            lower: Fence::Key(b"a"),
            upper: Fence::Key(b"z"),
        },
    )
    .unwrap();
    assert_eq!(page.free_bytes(), 14);
    assert_eq!(
        &page.as_bytes()[32..48],
        &[63, 0, 1, 0, 0, 0, b'a', 0, 62, 0, 1, 0, 0, 0, b'z', 0]
    );
    page.upsert(b"a", RecordState::Insert(b"12345")).unwrap();
    assert_eq!(page.free_bytes(), 0);
    assert_eq!(page.len(), 1);
    assert_eq!(page.get(b"a"), Some(live(b"a", b"12345")));
    assert_eq!(page.get(b"b"), None);
    for (key, error) in [
        (b"".as_slice(), PageError::EmptyKey),
        (b"\0", PageError::KeyOutOfRange),
        (b"z", PageError::KeyOutOfRange),
        (b"zz", PageError::KeyOutOfRange),
    ] {
        let before = page.as_bytes().to_vec();
        assert_eq!(page.get(key), None);
        assert_eq!(page.upsert(key, RecordState::Insert(&[0; 64])), Err(error));
        assert_eq!(page.upsert(key, RecordState::Delete), Err(error));
        assert_eq!(page.upsert(key, RecordState::Cache(&[0; 64])), Err(error));
        assert_eq!(page.remove(key), Err(error));
        assert_eq!(page.as_bytes(), before);
    }
    let before = page.as_bytes().to_vec();
    assert_eq!(
        page.upsert(b"a", RecordState::Insert(&[0; 6])),
        Err(PageError::RecordTooLarge)
    );
    assert_eq!(
        page.upsert(b"b", RecordState::Insert(b"")),
        Err(PageError::PageFull)
    );
    assert_eq!(page.as_bytes(), before);
    page.upsert(b"a", RecordState::Delete).unwrap();
    let fences: Fences<&[u8]> = Fences {
        lower: Fence::Key(b"a"),
        upper: Fence::Key(b"z"),
    };
    assert_eq!(page.compact(), 5);
    assert_eq!(page.fences(), Some(logical(fences)));
    assert_eq!(page.get(b"a").unwrap().state, RecordState::Delete);
    assert_eq!(page.remove(b"a"), Ok(true));
    assert!(page.is_empty());
    assert_eq!(page.reclaimable_bytes(), 1);
    assert_eq!(page.compact(), 1);
    assert_eq!(page.free_bytes(), 14);
    assert_eq!(page.fences(), Some(logical(fences)));
}

#[test]
fn finite_empty_upper_fence_accepts_no_nonempty_records() {
    let mut storage = [0; 64];
    let page = Page::init_with_fences(
        &mut storage,
        Fences {
            lower: Fence::Unbounded,
            upper: Fence::Key(b""),
        },
    )
    .unwrap();
    assert_eq!(page.get(b"a"), None);
    assert_eq!(
        page.upsert(b"a", RecordState::Insert(b"")),
        Err(PageError::KeyOutOfRange)
    );
    let mut storage = [0; 64];
    let page = Page::init(&mut storage).unwrap();
    assert_eq!(page.fences(), None);
}

#[test]
fn logical_views_borrow_the_page_rather_than_the_view() {
    let mut storage = [0; 128];
    let page = Page::init_with_fences(
        &mut storage,
        Fences {
            lower: Fence::Key(b"acct/100"),
            upper: Fence::Key(b"acct/200"),
        },
    )
    .unwrap();
    page.upsert(b"acct/123", RecordState::Insert(b"v")).unwrap();
    let page: &Page = page;
    let (lower, upper, record) = {
        // Each view is a temporary; the returned slices borrow only `page`.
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
    // Fences compare with full-key inputs by logical bytes.
    let Some(fences) = page.fences() else {
        panic!("fenced page");
    };
    assert_eq!(
        fences,
        logical(Fences {
            lower: Fence::Key(b"acct/100"),
            upper: Fence::Key(b"acct/200"),
        })
    );
    let Fence::Key(upper) = fences.upper else {
        panic!("finite upper fence");
    };
    assert!(upper.cmp_bytes(b"acct/200").is_eq());
    assert!(upper.cmp_bytes(b"acct/2").is_gt());
    assert_eq!(upper.to_vec(), b"acct/200");
}

#[test]
fn worked_example_initializes_a_compressed_page_with_golden_bytes() {
    let mut storage = [0; 128];
    let page = Page::init_with_fences(
        &mut storage,
        Fences {
            lower: Fence::Key(b"acct/100"),
            upper: Fence::Key(b"acct/200"),
        },
    )
    .unwrap();
    assert_eq!(read_u16(page.as_bytes(), 6), 5);
    assert_eq!(page.free_bytes(), 128 - 48 - 8 - 3);
    assert_eq!(
        &page.as_bytes()[32..48],
        &[
            120, 0, 8, 0, 0, 0, b'a', b'c', // low fence: full key and preview
            117, 0, 8, 0, 0, 0, b'2', b'0', // high fence: full length, suffix preview
        ]
    );
    assert_eq!(&page.as_bytes()[117..], b"200acct/100");
    page.upsert(b"acct/123", RecordState::Insert(b"x")).unwrap();
    page.upsert(b"acct/150", RecordState::Insert(b"y")).unwrap();
    assert_eq!(page.free_bytes(), 45);
    let records = [
        (b"acct/123".as_slice(), RecordState::Insert(b"x")),
        (b"acct/150", RecordState::Insert(b"y")),
    ];
    let mut expected = [0; 128];
    super::prefix::compressed_fixture(&mut expected, b"acct/100", b"acct/200", 5, &records);
    assert_eq!(page.as_bytes(), expected);
    // The same records without compression leave 30 free bytes: 15 are saved.
    let mut uncompressed = [0; 128];
    let full =
        super::prefix::compressed_fixture(&mut uncompressed, b"acct/100", b"acct/200", 0, &records);
    assert_eq!(page.free_bytes() - full.free_bytes(), 15);
    assert_eq!(&page.as_bytes()[109..117], b"150y123x");
}

#[test]
fn constructor_selects_the_longest_common_fence_prefix() {
    let cases: [(Fences<&[u8]>, usize); 10] = [
        (
            Fences {
                lower: Fence::Key(b"a"),
                upper: Fence::Key(b"b"),
            },
            0,
        ),
        (
            Fences {
                lower: Fence::Key(b"ab"),
                upper: Fence::Key(b"ac"),
            },
            1,
        ),
        (
            Fences {
                lower: Fence::Key(b"abc"),
                upper: Fence::Key(b"abd"),
            },
            2,
        ),
        (
            Fences {
                lower: Fence::Key(b"abc"),
                upper: Fence::Key(b"abcd"),
            },
            3,
        ),
        (
            Fences {
                lower: Fence::Key(b"acct/100"),
                upper: Fence::Key(b"acct/200"),
            },
            5,
        ),
        (
            Fences {
                lower: Fence::Key(b""),
                upper: Fence::Key(b"a"),
            },
            0,
        ),
        (
            Fences {
                lower: Fence::Key(b"abc"),
                upper: Fence::Unbounded,
            },
            0,
        ),
        (
            Fences {
                lower: Fence::Unbounded,
                upper: Fence::Key(b"abc"),
            },
            0,
        ),
        (
            Fences {
                lower: Fence::Unbounded,
                upper: Fence::Unbounded,
            },
            0,
        ),
        (
            Fences {
                lower: Fence::Key(b"\0\0\x01"),
                upper: Fence::Key(b"\0\0\x02\0"),
            },
            2,
        ),
    ];
    for (fences, prefix_len) in cases {
        for capacity in [64, 4096] {
            let mut storage = vec![0xa5; capacity];
            let page = Page::init_with_fences(&mut storage, fences).unwrap();
            let bytes = page.as_bytes();
            assert_eq!(usize::from(read_u16(&bytes, 6)), prefix_len);
            let mut stored = 0;
            for (index, fence, omitted) in [(0, fences.lower, 0), (1, fences.upper, prefix_len)] {
                let slot = 32 + 8 * index;
                let Fence::Key(key) = fence else {
                    assert_eq!(read_u16(&bytes, slot), u16::MAX - 1 + index as u16);
                    continue;
                };
                let offset = usize::from(read_u16(&bytes, slot));
                let suffix = &key[omitted..];
                assert_eq!(usize::from(read_u16(&bytes, slot + 2)), key.len());
                assert_eq!(&bytes[offset..offset + suffix.len()], suffix);
                assert_eq!(
                    &bytes[slot + 6..slot + 8],
                    &[
                        suffix.first().copied().unwrap_or(0),
                        suffix.get(1).copied().unwrap_or(0)
                    ]
                );
                stored += suffix.len();
            }
            assert_eq!(page.free_bytes(), capacity - 48 - stored);
            assert_eq!(page.fences(), Some(logical(fences)));
            assert_eq!(page.reclaimable_bytes(), 0);
            assert_eq!(page.compact(), 0);
            assert_eq!(page.fences(), Some(logical(fences)));
        }
    }
}

#[test]
fn fences_that_fit_only_after_compression_are_accepted_exactly() {
    // A 64-byte page has 16 bytes for fence keys after the header and slots.
    let lower = b"xxxxxxxxxxxxxxa".as_slice();
    let mut storage = [0xa5; 64];
    let fences = Fences {
        lower: Fence::Key(lower),
        upper: Fence::Key(b"xxxxxxxxxxxxxxb"),
    };
    let page = Page::init_with_fences(&mut storage, fences).unwrap();
    assert_eq!(page.free_bytes(), 0);
    assert_eq!(page.prefix(), &lower[..14]);
    assert_eq!(page.fences(), Some(logical(fences)));
    let before = page.as_bytes().to_vec();
    assert_eq!(
        page.upsert(b"xxxxxxxxxxxxxxab", RecordState::Insert(b"")),
        Err(PageError::RecordTooLarge)
    );
    assert_eq!(page.as_bytes(), before);
    for (lower, upper) in [
        (
            b"xxxxxxxxxxxxxxxa".as_slice(),
            b"xxxxxxxxxxxxxxxb".as_slice(),
        ),
        (b"xxxxxxxxxxxxxxa", b"xxxxxxxxxxxxxxbb"),
    ] {
        let mut storage = [0xa5; 64];
        assert_eq!(
            Page::init_with_fences(
                &mut storage,
                Fences {
                    lower: Fence::Key(lower),
                    upper: Fence::Key(upper),
                },
            )
            .err(),
            Some(PageError::FencesTooLarge)
        );
        assert_eq!(storage, [0xa5; 64]);
    }
}
