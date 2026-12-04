use std::cmp::Ordering;

/// A borrowed logical key stored as a leading prefix slice followed by a suffix.
///
/// The parts may borrow disjoint regions: a compressed page's shared prefix and
/// a record's suffix, or an inner separator's inline bytes and its tail.
/// Equality and ordering use the logical concatenated bytes, so the split point
/// never affects a comparison: `"ab" + "c"` equals `"a" + "bc"`. Accessors
/// return slices with the borrowed lifetime `'p`, not the lifetime of the view
/// value.
///
/// ```
/// use bf_tree_page::KeyRef;
///
/// let key = KeyRef::from(b"acct/123".as_slice());
/// assert_eq!(key.len(), 8);
/// assert!(key.cmp_bytes(b"acct/2").is_lt());
/// assert_eq!(key.to_vec(), b"acct/123");
/// ```
#[derive(Clone, Copy, Debug)]
pub struct KeyRef<'p> {
    prefix: &'p [u8],
    suffix: &'p [u8],
}

impl<'p> KeyRef<'p> {
    pub fn new(prefix: &'p [u8], suffix: &'p [u8]) -> Self {
        Self { prefix, suffix }
    }

    pub fn prefix(self) -> &'p [u8] {
        self.prefix
    }

    pub fn suffix(self) -> &'p [u8] {
        self.suffix
    }

    pub fn len(self) -> usize {
        self.prefix.len() + self.suffix.len()
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    pub fn bytes(self) -> impl DoubleEndedIterator<Item = u8> + Clone + 'p {
        self.prefix
            .iter()
            .copied()
            .chain(self.suffix.iter().copied())
    }

    /// Compare the logical key with a contiguous key lexicographically.
    pub fn cmp_bytes(self, other: &[u8]) -> Ordering {
        let (head, tail) = other.split_at(self.prefix.len().min(other.len()));
        // A prefix longer than `other` compares greater on a tie, as required.
        cmp_short(self.prefix, head).then_with(|| cmp_short(self.suffix, tail))
    }

    pub fn to_vec(self) -> Vec<u8> {
        [self.prefix, self.suffix].concat()
    }

    /// Drop the first `omitted` bytes without allocating.
    pub(crate) fn skip(self, omitted: usize) -> Self {
        if omitted <= self.prefix.len() {
            Self::new(&self.prefix[omitted..], self.suffix)
        } else {
            Self::new(b"", &self.suffix[omitted - self.prefix.len()..])
        }
    }

    /// Copy all logical bytes into `dst`, whose length must equal `self.len()`.
    pub(crate) fn copy_into(self, dst: &mut [u8]) {
        let p = self.prefix.len();
        dst[..p].copy_from_slice(self.prefix);
        dst[p..].copy_from_slice(self.suffix);
    }
}

/// Lexicographic order of two byte strings. When the common length is at
/// most 8, compares it as one big-endian `u64` and then the lengths, with
/// no out-of-line `memcmp`; longer strings use slice order.
#[inline]
pub(crate) fn cmp_short(a: &[u8], b: &[u8]) -> Ordering {
    let common = a.len().min(b.len());
    if common > 8 {
        return a.cmp(b);
    }
    padded_word(&a[..common])
        .cmp(&padded_word(&b[..common]))
        .then(a.len().cmp(&b.len()))
}

/// Up to 8 bytes as a big-endian `u64`, zero-padded on the right. For two
/// strings, a strict inequality of their words is their lexicographic
/// order: at the first differing byte either both bytes are real, or the
/// padded one ends a shorter string that is a prefix of the other.
#[inline]
fn padded_word(bytes: &[u8]) -> u64 {
    let mut word = [0; 8];
    word[..bytes.len()].copy_from_slice(bytes);
    u64::from_be_bytes(word)
}

impl<'p> From<&'p [u8]> for KeyRef<'p> {
    /// View a contiguous key with an empty prefix.
    fn from(key: &'p [u8]) -> Self {
        Self::new(b"", key)
    }
}

impl PartialEq for KeyRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.cmp(other).is_eq()
    }
}

impl Eq for KeyRef<'_> {}

impl PartialOrd for KeyRef<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KeyRef<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        if other.prefix.is_empty() {
            self.cmp_bytes(other.suffix)
        } else if self.prefix.is_empty() {
            other.cmp_bytes(self.suffix).reverse()
        } else {
            self.bytes().cmp(other.bytes())
        }
    }
}
