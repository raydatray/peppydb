//! Merging a sorted batch of dirty records into a fenced base page, in place
//! or by splitting into two fenced pages.
//!
//! The merged sequence is the page's records with the batch applied: an
//! `Insert` adds or replaces a key, and a `Delete` removes it (a no-op for a
//! key the page does not hold). The output holds only `Insert` records.

use std::fmt::Debug;
use std::iter::{FusedIterator, Peekable};

use super::layout::{HEADER_BYTES, SLOT_BYTES};
use super::{Fence, Fences, KeyRef, LeafError, LeafNode, RecordKind, RecordRef};

/// The result of [`LeafNode::merge_batch_split`].
#[derive(Debug)]
pub struct LeafSplit<'r> {
    /// The full key of the right output's first record. It is the right
    /// output's lower fence, the left output's upper fence, and the separator
    /// that the parent routes on.
    pub separator: Vec<u8>,
    /// The right output, initialized in the caller's storage.
    pub right: &'r mut LeafNode,
}

/// Two sorted record sequences in key order. On an equal key the record from
/// `newer` is yielded and the one from `older` is skipped.
pub struct Merge<A, B>
where
    A: Iterator,
    B: Iterator,
{
    older: Peekable<A>,
    newer: Peekable<B>,
}

impl<A, B> Merge<A, B>
where
    A: Iterator,
    B: Iterator,
{
    pub fn new(older: A, newer: B) -> Self {
        Self {
            older: older.peekable(),
            newer: newer.peekable(),
        }
    }
}

impl<A, B> Clone for Merge<A, B>
where
    A: Iterator + Clone,
    B: Iterator + Clone,
    A::Item: Clone,
    B::Item: Clone,
{
    fn clone(&self) -> Self {
        Self {
            older: self.older.clone(),
            newer: self.newer.clone(),
        }
    }
}

impl<A, B> Debug for Merge<A, B>
where
    A: Iterator + Debug,
    B: Iterator + Debug,
    A::Item: Debug,
    B::Item: Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Merge")
            .field("older", &self.older)
            .field("newer", &self.newer)
            .finish()
    }
}

impl<'a, 'b, A, B> Iterator for Merge<A, B>
where
    'b: 'a,
    A: Iterator<Item = RecordRef<'a>>,
    B: Iterator<Item = RecordRef<'b>>,
{
    type Item = RecordRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let Some(newer) = self.newer.peek() else {
            return self.older.next();
        };

        match self.older.peek() {
            Some(older) if older.key < newer.key => self.older.next(),
            Some(older) => {
                if older.key == newer.key {
                    self.older.next();
                }

                self.newer.next()
            }
            None => self.newer.next(),
        }
    }
}

impl<'a, 'b, A, B> FusedIterator for Merge<A, B>
where
    'b: 'a,
    A: FusedIterator<Item = RecordRef<'a>>,
    B: FusedIterator<Item = RecordRef<'b>>,
{
}

/// Both outputs of a split, built before either page changes.
struct SplitImages {
    left: [u8; 4096],
    right: [u8; 4096],
    separator: Vec<u8>,
}

impl LeafNode {
    /// Rebuild this fenced page with `batch` applied. Returns
    /// [`LeafError::NodeFull`], with the page unchanged, if the result does
    /// not fit. An empty batch leaves the page unchanged.
    pub fn merge_batch_in_place<'b>(
        &mut self,
        batch: impl Iterator<Item = RecordRef<'b>> + Clone,
    ) -> Result<(), LeafError> {
        self.check_batch(batch.clone())?;
        if batch.clone().next().is_none() {
            return Ok(());
        }
        if self.merged_size(batch.clone()) > self.record_capacity() {
            return Err(LeafError::NodeFull);
        }

        let capacity = self.capacity();
        let mut image = [0; 4096];
        let fences = self.fences().expect("check_batch checked the fences");
        self.build_output(&mut image[..capacity], fences, self.merged(batch));
        self.as_bytes_mut().copy_from_slice(&image[..capacity]);

        Ok(())
    }

    /// Split this fenced page with `batch` applied. `self` becomes the left
    /// output with fences `[lower, separator)` and `right` the right output
    /// with `[separator, upper)`; each output gets the prefix its fences
    /// imply. The separator is the full key of the right output's first
    /// record, each output keeps at least one record, and the split point
    /// balances used bytes. Both outputs inherit this page's `leaf` and
    /// `write_seq` metadata and clear `crc` to zero.
    /// Errors, including [`LeafError::CannotSplit`], leave both buffers
    /// unchanged.
    pub fn merge_batch_split<'r, 'b>(
        &mut self,
        right: &'r mut [u8],
        batch: impl Iterator<Item = RecordRef<'b>> + Clone,
    ) -> Result<LeafSplit<'r>, LeafError> {
        self.check_split_storage(right)?;
        self.check_batch(batch.clone())?;

        let images = self.split_images(self.merged(batch))?;

        Ok(self.commit_split(right, images))
    }

    /// The page's records with `batch` applied, `Insert` records only.
    fn merged<'s, 'b>(
        &'s self,
        batch: impl Iterator<Item = RecordRef<'b>> + Clone,
    ) -> impl Iterator<Item = RecordRef<'s>> + Clone
    where
        'b: 's,
    {
        Merge::new(self.iter(), batch).filter(|record| record.state.kind() == RecordKind::Insert)
    }

    /// Record bytes (slots, stored suffixes, values) of the merged page.
    fn merged_size<'b>(&self, batch: impl Iterator<Item = RecordRef<'b>> + Clone) -> usize {
        let prefix = self.prefix_len();

        self.merged(batch)
            .map(|record| unprefixed_size(&record) - prefix)
            .sum()
    }

    /// Check a batch in one pass without allocating: the page is fenced, and
    /// every record has a nonempty in-range key, fits an empty page, is dirty,
    /// and comes after the previous one.
    fn check_batch<'b>(&self, batch: impl Iterator<Item = RecordRef<'b>>) -> Result<(), LeafError> {
        if self.fences().is_none() {
            return Err(LeafError::InvalidFences);
        }

        let mut previous: Option<KeyRef<'b>> = None;
        for record in batch {
            self.record_size(record.key, record.state)?;

            if !record.state.kind().is_dirty() {
                return Err(LeafError::InvalidBatch("batch holds a clean record"));
            }

            if previous.is_some_and(|previous| previous >= record.key) {
                return Err(LeafError::InvalidBatch(
                    "batch keys are not strictly increasing",
                ));
            }

            previous = Some(record.key);
        }

        Ok(())
    }

    fn check_split_storage(&self, right_storage: &[u8]) -> Result<(), LeafError> {
        Self::check_capacity(right_storage.len())?;

        if right_storage.len() != self.capacity() {
            return Err(LeafError::CapacityMismatch);
        }

        Ok(())
    }

    fn split_images<'a>(
        &self,
        mut records: impl Iterator<Item = RecordRef<'a>> + Clone,
    ) -> Result<SplitImages, LeafError> {
        let capacity = self.capacity();
        let fences = self.fences().expect("caller checked the fences");
        let (index, sep) = choose_split(records.clone(), fences, self.prefix_len(), capacity)
            .ok_or(LeafError::CannotSplit)?;

        let mut images = SplitImages {
            left: [0; 4096],
            right: [0; 4096],
            separator: sep.to_vec(),
        };
        let sep = Fence::Key(sep);
        let left_fences = Fences {
            lower: fences.lower,
            upper: sep,
        };
        let right_fences = Fences {
            lower: sep,
            upper: fences.upper,
        };
        self.build_output(
            &mut images.left[..capacity],
            left_fences,
            records.by_ref().take(index),
        );
        self.build_output(&mut images.right[..capacity], right_fences, records);

        Ok(images)
    }

    fn commit_split<'r>(
        &mut self,
        right_storage: &'r mut [u8],
        images: SplitImages,
    ) -> LeafSplit<'r> {
        let capacity = self.capacity();
        self.as_bytes_mut()
            .copy_from_slice(&images.left[..capacity]);
        right_storage.copy_from_slice(&images.right[..capacity]);
        let right = LeafNode::from_bytes_mut(right_storage);

        LeafSplit {
            separator: images.separator,
            right,
        }
    }

    fn build_output<'a>(
        &self,
        image: &mut [u8],
        fences: Fences<KeyRef<'_>>,
        records: impl Iterator<Item = RecordRef<'a>>,
    ) {
        let page = LeafNode::init_fenced(image, fences).expect("selection budgeted the fences");

        for record in records {
            page.push_record(record);
        }

        let src = self.header();
        let dst = page.header_mut();
        dst.write_seq.set(src.write_seq.get());
        dst.leaf.set(src.leaf.get());
    }
}

/// Bytes a record occupies with an empty page prefix: its slot, full key, and
/// logical value. Absence states store no value.
fn unprefixed_size(record: &RecordRef<'_>) -> usize {
    SLOT_BYTES + record.key.len() + record.state.value().map_or(0, <[u8]>::len)
}

/// Fence slot and payload bytes: the lower fence stores its full key, the upper
/// fence its suffix after `prefix`, and an unbounded fence no payload.
fn fence_bytes(lower: Fence<KeyRef<'_>>, upper: Fence<KeyRef<'_>>, prefix: usize) -> usize {
    let lower = match lower {
        Fence::Unbounded => 0,
        Fence::Key(key) => key.len(),
    };
    let upper = match upper {
        Fence::Unbounded => 0,
        Fence::Key(key) => key.len() - prefix,
    };

    2 * SLOT_BYTES + lower + upper
}

/// The prefix that fences `[lower, upper)` imply: their longest common prefix,
/// or zero if either is unbounded. Both keys already share `known` bytes.
fn implied_prefix(lower: Fence<KeyRef<'_>>, upper: Fence<KeyRef<'_>>, known: usize) -> usize {
    let (Fence::Key(lower), Fence::Key(upper)) = (lower, upper) else {
        return 0;
    };

    let shared = lower
        .bytes()
        .skip(known)
        .zip(upper.bytes().skip(known))
        .take_while(|(a, b)| a == b)
        .count();

    known + shared
}

/// Choose the index and key of the first right-output record, or `None`.
///
/// Splitting at `j` keeps records `0..j` on the left with fences
/// `[lower, key_j)` and `j..` on the right with `[key_j, upper)`. Both
/// endpoints are excluded so each output keeps a record. Candidates whose
/// outputs exceed `capacity` are discarded; the rest are scored by
/// `(max used, used difference, j)`.
pub(crate) fn choose_split<'a>(
    records: impl Iterator<Item = RecordRef<'a>> + Clone,
    fences: Fences<KeyRef<'_>>,
    known: usize,
    capacity: usize,
) -> Option<(usize, KeyRef<'a>)> {
    let (count, total) = records.clone().fold((0, 0), |(count, total), record| {
        (count + 1, total + unprefixed_size(&record))
    });

    records
        .enumerate()
        .scan(0, |before, (index, record)| {
            let left_raw = *before;
            *before += unprefixed_size(&record);

            Some((index, record.key, left_raw))
        })
        .filter(|&(index, ..)| index > 0)
        .map(|(index, key, left_raw)| {
            let fence = Fence::Key(key);
            let left_prefix = implied_prefix(fences.lower, fence, known);
            let right_prefix = implied_prefix(fence, fences.upper, known);
            let left = HEADER_BYTES + fence_bytes(fences.lower, fence, left_prefix) + left_raw
                - left_prefix * index;
            let right = HEADER_BYTES + fence_bytes(fence, fences.upper, right_prefix) + total
                - left_raw
                - right_prefix * (count - index);

            (index, key, left, right)
        })
        .filter(|&(_, _, left, right)| left <= capacity && right <= capacity)
        .min_by_key(|&(index, _, left, right)| (left.max(right), left.abs_diff(right), index))
        .map(|(index, key, ..)| (index, key))
}
