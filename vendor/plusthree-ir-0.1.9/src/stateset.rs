//! [`StateSet`]: a bitset of [`StateId`]s.

use alloc::boxed::Box;
use alloc::vec;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::ops::Range;

use crate::StateId;

const INLINE_WORDS: usize = 2;

/// A set of states, stored as a bitset indexed by [`StateId`].
///
/// Up to 128 states fit in two inline `u64` words. Inserting a larger id moves
/// the set to the heap. Use [`StateSet::with_capacity`] with the machine's
/// state count to allocate once up front, so later operations never allocate.
///
/// Iteration is in ascending id order, which is document (entry) order.
/// Iterate with `.rev()` for exit order.
///
/// Equality and hashing are by content: an inline set and a heap set with the
/// same members are equal.
pub struct StateSet {
    repr: Repr,
}

enum Repr {
    Inline([u64; INLINE_WORDS]),
    Heap(Box<[u64]>),
}

#[inline]
fn word_of(id: u32) -> usize {
    (id / 64) as usize
}

#[inline]
fn bit_of(id: u32) -> u64 {
    1u64 << (id % 64)
}

/// Bits `lo..hi` of one word, where `0 <= lo < hi <= 64`.
#[inline]
fn mask(lo: u32, hi: u32) -> u64 {
    let upper = if hi == 64 { u64::MAX } else { (1u64 << hi) - 1 };
    upper & !((1u64 << lo) - 1)
}

/// Bits `0..n` of a word, for any `n`.
#[inline]
fn below(n: u32) -> u64 {
    if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }
}

/// Bits `0..n` of the two inline words as one `u128`, for any `n`.
#[inline]
fn below128(n: u32) -> u128 {
    if n >= 128 {
        u128::MAX
    } else {
        (1u128 << n) - 1
    }
}

#[inline]
fn wide(w: &[u64; 2]) -> u128 {
    w[0] as u128 | (w[1] as u128) << 64
}

#[inline]
fn narrow(x: u128) -> [u64; 2] {
    [x as u64, (x >> 64) as u64]
}

/// The bits of `range` (clamped to `0..128`) in two words.
#[inline]
fn range_mask2(range: Range<u32>) -> [u64; 2] {
    narrow(below128(range.end) & !below128(range.start))
}

impl StateSet {
    /// An empty set with inline storage.
    pub const fn new() -> Self {
        StateSet {
            repr: Repr::Inline([0; INLINE_WORDS]),
        }
    }

    /// An empty set that can hold ids `0..states` without reallocating.
    pub fn with_capacity(states: usize) -> Self {
        let words = states.div_ceil(64);
        if words <= INLINE_WORDS {
            Self::new()
        } else {
            StateSet {
                repr: Repr::Heap(vec![0; words].into_boxed_slice()),
            }
        }
    }

    #[inline]
    fn words(&self) -> &[u64] {
        match &self.repr {
            Repr::Inline(w) => w,
            Repr::Heap(w) => w,
        }
    }

    #[inline]
    fn words_mut(&mut self) -> &mut [u64] {
        match &mut self.repr {
            Repr::Inline(w) => w,
            Repr::Heap(w) => w,
        }
    }

    /// Grow storage to at least `n` words.
    fn reserve_words(&mut self, n: usize) {
        if n <= self.words().len() {
            return;
        }
        let mut grown = vec![0; n].into_boxed_slice();
        let old = self.words();
        grown[..old.len()].copy_from_slice(old);
        self.repr = Repr::Heap(grown);
    }

    /// Whether `id` is in the set.
    #[inline]
    pub fn contains(&self, id: StateId) -> bool {
        self.words()
            .get(word_of(id.0))
            .is_some_and(|w| w & bit_of(id.0) != 0)
    }

    /// Add `id`. Returns whether it was newly added.
    #[inline]
    pub fn insert(&mut self, id: StateId) -> bool {
        let w = word_of(id.0);
        if let Repr::Inline(words) = &mut self.repr
            && w < INLINE_WORDS
        {
            let new = words[w] & bit_of(id.0) == 0;
            words[w] |= bit_of(id.0);
            return new;
        }
        self.reserve_words(w + 1);
        let word = &mut self.words_mut()[w];
        let new = *word & bit_of(id.0) == 0;
        *word |= bit_of(id.0);
        new
    }

    /// Remove `id`. Returns whether it was present.
    #[inline]
    pub fn remove(&mut self, id: StateId) -> bool {
        match self.words_mut().get_mut(word_of(id.0)) {
            Some(word) => {
                let had = *word & bit_of(id.0) != 0;
                *word &= !bit_of(id.0);
                had
            }
            None => false,
        }
    }

    /// Remove every member, keeping the storage.
    #[inline]
    pub fn clear(&mut self) {
        match &mut self.repr {
            Repr::Inline(w) => *w = [0; INLINE_WORDS],
            Repr::Heap(w) => w.fill(0),
        }
    }

    /// Whether the set has no members.
    #[inline]
    pub fn is_empty(&self) -> bool {
        if let Repr::Inline(a) = &self.repr {
            return a[0] | a[1] == 0;
        }
        self.words().iter().all(|&w| w == 0)
    }

    /// The number of members.
    pub fn len(&self) -> usize {
        self.words().iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Calls `f(word_index, mask)` for each word overlapping `range`, clamped
    /// to `limit` words.
    fn for_range(range: Range<u32>, limit: usize, mut f: impl FnMut(usize, u64)) {
        if range.start >= range.end {
            return;
        }
        let first = word_of(range.start);
        let last = word_of(range.end - 1);
        for w in first..=last.min(limit.saturating_sub(1)) {
            let lo = if w == first { range.start % 64 } else { 0 };
            let hi = if w == last {
                (range.end - 1) % 64 + 1
            } else {
                64
            };
            f(w, mask(lo, hi));
        }
    }

    /// Add every id in `range`.
    pub fn insert_range(&mut self, range: Range<u32>) {
        if range.start >= range.end {
            return;
        }
        self.reserve_words(word_of(range.end - 1) + 1);
        let words = self.words_mut();
        Self::for_range(range, words.len(), |w, m| words[w] |= m);
    }

    /// Remove every id in `range`.
    pub fn remove_range(&mut self, range: Range<u32>) {
        let words = self.words_mut();
        Self::for_range(range, words.len(), |w, m| words[w] &= !m);
    }

    /// Keep only the members inside `range`.
    pub fn retain_range(&mut self, range: Range<u32>) {
        let (start, end) = (range.start, range.end.max(range.start));
        let words = self.words_mut();
        let len = words.len() as u32 * 64;
        Self::for_range(0..start.min(len), words.len(), |w, m| words[w] &= !m);
        Self::for_range(end.min(len)..len, words.len(), |w, m| words[w] &= !m);
    }

    /// Whether any member lies in `range`.
    pub fn intersects_range(&self, range: Range<u32>) -> bool {
        let words = self.words();
        let mut hit = false;
        Self::for_range(range, words.len(), |w, m| hit |= words[w] & m != 0);
        hit
    }

    /// Add every member of `other`.
    #[inline]
    pub fn union_with(&mut self, other: &StateSet) {
        if let (Repr::Inline(a), Repr::Inline(b)) = (&mut self.repr, &other.repr) {
            for i in 0..INLINE_WORDS {
                a[i] |= b[i];
            }
            return;
        }
        self.union_with_slow(other);
    }

    #[inline(never)]
    fn union_with_slow(&mut self, other: &StateSet) {
        let theirs = other.words();
        let used = theirs.iter().rposition(|&w| w != 0).map_or(0, |i| i + 1);
        self.reserve_words(used);
        for (a, b) in self.words_mut().iter_mut().zip(&theirs[..used]) {
            *a |= b;
        }
    }

    /// Keep only the members also in `other`.
    pub fn intersect_with(&mut self, other: &StateSet) {
        let theirs = other.words();
        for (i, a) in self.words_mut().iter_mut().enumerate() {
            *a &= theirs.get(i).copied().unwrap_or(0);
        }
    }

    /// Remove every member of `other`.
    #[inline]
    pub fn difference_with(&mut self, other: &StateSet) {
        if let (Repr::Inline(a), Repr::Inline(b)) = (&mut self.repr, &other.repr) {
            a[0] &= !b[0];
            a[1] &= !b[1];
            return;
        }
        self.difference_with_slow(other);
    }

    #[inline(never)]
    fn difference_with_slow(&mut self, other: &StateSet) {
        for (a, b) in self.words_mut().iter_mut().zip(other.words()) {
            *a &= !b;
        }
    }

    /// Whether the two sets share a member.
    #[inline]
    pub fn intersects(&self, other: &StateSet) -> bool {
        if let (Repr::Inline(a), Repr::Inline(b)) = (&self.repr, &other.repr) {
            return (a[0] & b[0]) | (a[1] & b[1]) != 0;
        }
        self.intersects_slow(other)
    }

    #[inline(never)]
    fn intersects_slow(&self, other: &StateSet) -> bool {
        self.words()
            .iter()
            .zip(other.words())
            .any(|(a, b)| a & b != 0)
    }

    /// Whether every member of `self` is in `other`.
    pub fn is_subset(&self, other: &StateSet) -> bool {
        self.words()
            .iter()
            .enumerate()
            .all(|(i, a)| a & !other.words().get(i).copied().unwrap_or(0) == 0)
    }

    /// Add the members of `other` that lie in `range`.
    #[inline]
    pub fn union_with_range(&mut self, other: &StateSet, range: Range<u32>) {
        if let (Repr::Inline(a), Repr::Inline(b)) = (&mut self.repr, &other.repr) {
            let m = range_mask2(range);
            a[0] |= b[0] & m[0];
            a[1] |= b[1] & m[1];
            return;
        }
        self.union_with_range_slow(other, range);
    }

    #[inline(never)]
    fn union_with_range_slow(&mut self, other: &StateSet, range: Range<u32>) {
        let theirs = other.words();
        if range.start >= range.end {
            return;
        }
        self.reserve_words(theirs.len().min(word_of(range.end - 1) + 1));
        let words = self.words_mut();
        Self::for_range(range, theirs.len().min(words.len()), |w, m| {
            words[w] |= theirs[w] & m
        });
    }

    /// Make `self` the members of both `a` and `b`, reusing its storage.
    #[inline]
    pub fn assign_intersection(&mut self, a: &StateSet, b: &StateSet) {
        if let (Repr::Inline(s), Repr::Inline(a), Repr::Inline(b)) =
            (&mut self.repr, &a.repr, &b.repr)
        {
            s[0] = a[0] & b[0];
            s[1] = a[1] & b[1];
            return;
        }
        self.clone_from(a);
        self.intersect_with(b);
    }

    /// The smallest member of both sets that is `>= from`.
    #[inline]
    pub fn first_common_from(&self, other: &StateSet, from: u32) -> Option<StateId> {
        if let (Repr::Inline(a), Repr::Inline(b)) = (&self.repr, &other.repr) {
            let x = wide(a) & wide(b) & !below128(from);
            return (x != 0).then(|| StateId(x.trailing_zeros()));
        }
        self.first_common_from_slow(other, from)
    }

    #[inline(never)]
    fn first_common_from_slow(&self, other: &StateSet, from: u32) -> Option<StateId> {
        let (a, b) = (self.words(), other.words());
        let n = a.len().min(b.len());
        let mut w = word_of(from);
        if w >= n {
            return None;
        }
        let mut bits = a[w] & b[w] & !below(from % 64);
        loop {
            if bits != 0 {
                return Some(StateId(w as u32 * 64 + bits.trailing_zeros()));
            }
            w += 1;
            if w >= n {
                return None;
            }
            bits = a[w] & b[w];
        }
    }

    /// The largest member of both sets that is `< before`.
    #[inline]
    pub fn last_common_before(&self, other: &StateSet, before: u32) -> Option<StateId> {
        if let (Repr::Inline(a), Repr::Inline(b)) = (&self.repr, &other.repr) {
            let x = wide(a) & wide(b) & below128(before);
            return (x != 0).then(|| StateId(127 - x.leading_zeros()));
        }
        self.last_common_before_slow(other, before)
    }

    #[inline(never)]
    fn last_common_before_slow(&self, other: &StateSet, before: u32) -> Option<StateId> {
        let (a, b) = (self.words(), other.words());
        let n = a.len().min(b.len());
        if before == 0 || n == 0 {
            return None;
        }
        let last = before - 1;
        let (mut w, mut bits) = if word_of(last) >= n {
            (n - 1, a[n - 1] & b[n - 1])
        } else {
            let w = word_of(last);
            (w, a[w] & b[w] & below(last % 64 + 1))
        };
        loop {
            if bits != 0 {
                return Some(StateId(w as u32 * 64 + 63 - bits.leading_zeros()));
            }
            if w == 0 {
                return None;
            }
            w -= 1;
            bits = a[w] & b[w];
        }
    }

    /// Remove the members of `other` that are `>= from`.
    #[inline]
    pub fn difference_with_from(&mut self, other: &StateSet, from: u32) {
        if let (Repr::Inline(a), Repr::Inline(b)) = (&mut self.repr, &other.repr) {
            *a = narrow(wide(a) & !(wide(b) & !below128(from)));
            return;
        }
        self.difference_with_from_slow(other, from);
    }

    #[inline(never)]
    fn difference_with_from_slow(&mut self, other: &StateSet, from: u32) {
        let theirs = other.words();
        let mine = self.words_mut();
        let w = word_of(from);
        for i in w..mine.len().min(theirs.len()) {
            let m = if i == w { !below(from % 64) } else { u64::MAX };
            mine[i] &= !(theirs[i] & m);
        }
    }

    /// Members of both sets, ascending.
    #[inline]
    pub fn intersection<'a>(&'a self, other: &'a StateSet) -> Intersection<'a> {
        let (a, b) = (self.words(), other.words());
        let n = a.len().min(b.len());
        Intersection {
            a: &a[..n],
            b: &b[..n],
            w: 0,
            bits: if n > 0 { a[0] & b[0] } else { 0 },
        }
    }

    /// The smallest member.
    pub fn first(&self) -> Option<StateId> {
        self.iter().next()
    }

    /// The largest member.
    pub fn last(&self) -> Option<StateId> {
        self.iter().next_back()
    }

    /// Members in ascending order. Reverse it for descending order.
    #[inline]
    pub fn iter(&self) -> Iter<'_> {
        Iter::new(self.words())
    }

    /// Words with trailing zero words trimmed, the canonical content.
    fn trimmed(&self) -> &[u64] {
        let words = self.words();
        let used = words.iter().rposition(|&w| w != 0).map_or(0, |i| i + 1);
        &words[..used]
    }
}

impl Default for StateSet {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for StateSet {
    fn clone(&self) -> Self {
        StateSet {
            repr: match &self.repr {
                Repr::Inline(w) => Repr::Inline(*w),
                Repr::Heap(w) => Repr::Heap(w.clone()),
            },
        }
    }

    /// Reuses `self`'s storage when it is large enough.
    #[inline]
    fn clone_from(&mut self, source: &Self) {
        if let (Repr::Inline(a), Repr::Inline(b)) = (&mut self.repr, &source.repr) {
            *a = *b;
            return;
        }
        self.clone_from_slow(source);
    }
}

impl StateSet {
    #[inline(never)]
    fn eq_slow(&self, other: &Self) -> bool {
        self.trimmed() == other.trimmed()
    }

    #[inline(never)]
    fn clone_from_slow(&mut self, source: &Self) {
        let theirs = source.trimmed();
        if self.words().len() >= theirs.len() {
            let mine = self.words_mut();
            mine[..theirs.len()].copy_from_slice(theirs);
            mine[theirs.len()..].fill(0);
        } else {
            *self = source.clone();
        }
    }
}

impl PartialEq for StateSet {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        if let (Repr::Inline(a), Repr::Inline(b)) = (&self.repr, &other.repr) {
            return a == b;
        }
        self.eq_slow(other)
    }
}

impl Eq for StateSet {}

impl Hash for StateSet {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.trimmed().hash(state);
    }
}

impl fmt::Debug for StateSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter().map(|s| s.0)).finish()
    }
}

impl FromIterator<StateId> for StateSet {
    fn from_iter<I: IntoIterator<Item = StateId>>(iter: I) -> Self {
        let mut set = StateSet::new();
        set.extend(iter);
        set
    }
}

impl Extend<StateId> for StateSet {
    fn extend<I: IntoIterator<Item = StateId>>(&mut self, iter: I) {
        for id in iter {
            self.insert(id);
        }
    }
}

impl<'a> IntoIterator for &'a StateSet {
    type Item = StateId;
    type IntoIter = Iter<'a>;
    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

/// Iterator over a [`StateSet`] in ascending order; double-ended.
#[derive(Clone)]
pub struct Iter<'a> {
    words: &'a [u64],
    /// The front word and its members not yet returned.
    lo: usize,
    lo_bits: u64,
    /// The back word and its members not yet returned. When `lo == hi`
    /// both refer to the same word and are kept equal. Done when `lo > hi`.
    hi: usize,
    hi_bits: u64,
}

impl<'a> Iter<'a> {
    #[inline]
    fn new(words: &'a [u64]) -> Self {
        match words {
            [] => Iter {
                words,
                lo: 1,
                lo_bits: 0,
                hi: 0,
                hi_bits: 0,
            },
            [.., last] => Iter {
                words,
                lo: 0,
                lo_bits: words[0],
                hi: words.len() - 1,
                hi_bits: *last,
            },
        }
    }
}

impl Iterator for Iter<'_> {
    type Item = StateId;

    #[inline]
    fn next(&mut self) -> Option<StateId> {
        loop {
            if self.lo > self.hi {
                return None;
            }
            let bits = self.lo_bits;
            if bits != 0 {
                self.lo_bits = bits & (bits - 1);
                if self.lo == self.hi {
                    self.hi_bits = self.lo_bits;
                }
                return Some(StateId(self.lo as u32 * 64 + bits.trailing_zeros()));
            }
            self.lo += 1;
            self.lo_bits = match self.lo.cmp(&self.hi) {
                core::cmp::Ordering::Less => self.words[self.lo],
                core::cmp::Ordering::Equal => self.hi_bits,
                core::cmp::Ordering::Greater => return None,
            };
        }
    }
}

impl DoubleEndedIterator for Iter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<StateId> {
        loop {
            if self.lo > self.hi {
                return None;
            }
            let bits = self.hi_bits;
            if bits != 0 {
                let top = 63 - bits.leading_zeros();
                self.hi_bits = bits & !(1u64 << top);
                if self.lo == self.hi {
                    self.lo_bits = self.hi_bits;
                }
                return Some(StateId(self.hi as u32 * 64 + top));
            }
            if self.hi == self.lo {
                self.lo = self.hi + 1;
                return None;
            }
            self.hi -= 1;
            self.hi_bits = if self.hi == self.lo {
                self.lo_bits
            } else {
                self.words[self.hi]
            };
        }
    }
}

/// Iterator over the members of two [`StateSet`]s, ascending; see
/// [`StateSet::intersection`].
#[derive(Clone)]
pub struct Intersection<'a> {
    a: &'a [u64],
    b: &'a [u64],
    /// The current word.
    w: usize,
    /// Its members not yet returned.
    bits: u64,
}

impl Iterator for Intersection<'_> {
    type Item = StateId;

    #[inline]
    fn next(&mut self) -> Option<StateId> {
        while self.bits == 0 {
            self.w += 1;
            if self.w >= self.a.len() {
                return None;
            }
            self.bits = self.a[self.w] & self.b[self.w];
        }
        let id = self.w as u32 * 64 + self.bits.trailing_zeros();
        self.bits &= self.bits - 1;
        Some(StateId(id))
    }
}
