//! Concurrent mark ownership, separate from the allocator's object-start map
//! and the header's stop-the-world mark bit.
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct ConcurrentMarkBits {
    words: Box<[AtomicU64]>,
}

impl ConcurrentMarkBits {
    pub(super) fn new(objects: usize) -> Self {
        Self {
            words: (0..objects.div_ceil(64))
                .map(|_| AtomicU64::new(0))
                .collect(),
        }
    }
    pub(super) fn words_ptr(&self) -> *mut AtomicU64 {
        self.words.as_ptr().cast_mut()
    }
    /// Only the first claimant may publish this object's trace job.
    pub(super) fn claim(&self, index: usize) -> bool {
        let bit = 1u64 << (index % 64);
        let word = &self.words[index / 64];
        if word.load(Ordering::Acquire) & bit != 0 {
            return false;
        }
        word.fetch_or(bit, Ordering::AcqRel) & bit == 0
    }
    pub(super) fn contains(&self, index: usize) -> bool {
        self.words
            .get(index / 64)
            .is_some_and(|word| word.load(Ordering::Acquire) & (1u64 << (index % 64)) != 0)
    }
    /// Whether all starts in a sealed extent are marked. O(bitmap words).
    pub(super) fn contains_all(&self, starts: &Self) -> bool {
        self.words.len() == starts.words.len()
            && self
                .words
                .iter()
                .zip(starts.words.iter())
                .all(|(marks, starts)| {
                    let starts = starts.load(Ordering::Acquire);
                    marks.load(Ordering::Acquire) & starts == starts
                })
    }
    pub(super) fn word_count(&self) -> usize {
        self.words.len()
    }
    pub(super) fn clear(&self) {
        for word in &self.words {
            word.store(0, Ordering::Release);
        }
    }
    /// Clear only with exclusive access to this map, including all atomic words.
    /// Shared readers/writers must use the atomic `clear` path instead.
    pub(super) fn clear_exclusive(&mut self) {
        for word in &mut self.words {
            *word.get_mut() = 0;
        }
    }
    pub(super) fn set(&self, index: usize) {
        if let Some(word) = self.words.get(index / 64) {
            word.fetch_or(1u64 << (index % 64), Ordering::Release);
        }
    }
    /// Set under stopped collection with all bitmap writers quiescent. Keep
    /// atomic publication for readers, but avoid a locked RMW per copied object.
    pub(super) fn set_stopped(&self, index: usize) {
        if let Some(word) = self.words.get(index / 64) {
            word.store(
                word.load(Ordering::Relaxed) | (1u64 << (index % 64)),
                Ordering::Release,
            );
        }
    }
    /// Merge starts while the caller exclusively owns this map's writer role.
    /// Readers may still acquire-load words; publish each completed batch once.
    pub(super) fn merge_word_stopped(&self, index: usize, bits: u64) {
        let word = &self.words[index];
        word.store(word.load(Ordering::Relaxed) | bits, Ordering::Release);
    }

    pub(super) fn unset(&self, index: usize) {
        if let Some(word) = self.words.get(index / 64) {
            word.fetch_and(!(1u64 << (index % 64)), Ordering::Release);
        }
    }
    /// Remove a bit while retaining atomic publication to concurrent readers.
    ///
    /// # Safety
    /// The caller must exclude every other writer of this bitmap word until return.
    /// Quarantined old sweep holds the heap lock and has retired all LAB writers.
    pub(super) unsafe fn unset_exclusive(&self, index: usize) {
        if let Some(word) = self.words.get(index / 64) {
            word.store(
                word.load(Ordering::Relaxed) & !(1u64 << (index % 64)),
                Ordering::Release,
            );
        }
    }
    /// First set bit at/after index in its current word. A sweep caller
    /// advances to the next word on None, retaining that cursor across yields.
    pub(super) fn first_in_word(&self, index: usize) -> Option<usize> {
        let word_index = index / 64;
        let bits = self.words.get(word_index)?.load(Ordering::Acquire) & (u64::MAX << (index % 64));
        (bits != 0).then(|| word_index * 64 + bits.trailing_zeros() as usize)
    }
    /// Highest set index in `[floor, index]`: O((index - floor) / 64 + 1).
    pub(super) fn last_set_in(&self, floor: usize, index: usize) -> Option<usize> {
        if floor > index {
            return None;
        }
        let mut word_index = index / 64;
        // Keep bits at or below `index` within its word.
        let mut mask = u64::MAX >> (63 - index % 64);
        loop {
            let word = self
                .words
                .get(word_index)
                .map_or(0, |word| word.load(Ordering::Acquire))
                & mask;
            if word != 0 {
                let found = word_index * 64 + 63 - word.leading_zeros() as usize;
                return (found >= floor).then_some(found);
            }
            if word_index == 0 || word_index * 64 <= floor {
                return None;
            }
            word_index -= 1;
            mask = u64::MAX;
        }
    }
    /// Visit set bits directly, without resumable iterator state per object.
    pub(super) fn try_for_each_set<E>(
        &self,
        mut visit: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<(), E> {
        for (word_index, word) in self.words.iter().enumerate() {
            let mut bits = word.load(Ordering::Acquire);
            while bits != 0 {
                let index = word_index * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                visit(index)?;
            }
        }
        Ok(())
    }
    /// Enumerate set indices without allocating a snapshot: O(words + set bits).
    pub(super) fn iter_set(&self) -> impl Iterator<Item = usize> + '_ {
        self.words
            .iter()
            .enumerate()
            .flat_map(|(word_index, word)| {
                let mut bits = word.load(Ordering::Acquire);
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let index = word_index * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    Some(index)
                })
            })
    }

    /// Visit set indices in ascending order: O(words + set bits).
    pub(super) fn for_each_set(&self, mut visit: impl FnMut(usize)) {
        for index in self.iter_set() {
            visit(index);
        }
    }
    pub(super) fn count(&self) -> usize {
        self.words
            .iter()
            .map(|word| word.load(Ordering::Acquire).count_ones() as usize)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn exclusive_clear_covers_partial_and_multiple_words() {
        for count in [0, 1, 63, 64, 65, 4096, 32768] {
            let mut bits = ConcurrentMarkBits::new(count);
            for index in 0..count {
                bits.set(index);
            }
            assert_eq!(bits.count(), count);
            bits.clear_exclusive();
            assert_eq!(bits.count(), 0);
            for index in 0..count {
                assert!(!bits.contains(index));
            }
        }
    }

    #[test]
    fn stopped_sets_preserve_neighbours_across_words() {
        for count in [1, 63, 64, 65, 4096] {
            let bits = ConcurrentMarkBits::new(count);
            for i in (0..count).step_by(2) {
                bits.set(i);
            }
            for i in (1..count).step_by(2) {
                bits.set_stopped(i);
                bits.set_stopped(i);
            }
            assert_eq!(bits.count(), count);
            for i in 0..count {
                assert!(bits.contains(i));
                assert!(!bits.claim(i));
            }
        }
    }

    #[test]
    fn for_each_set_visits_ascending_indices_across_words() {
        for objects in [1, 63, 64, 65, 4096] {
            let bits = ConcurrentMarkBits::new(objects);
            let expected: Vec<_> = (0..objects)
                .filter(|i| i % 3 == 0 || i % 64 == 63)
                .collect();
            for &index in &expected {
                bits.set(index);
            }
            let mut seen = Vec::new();
            bits.for_each_set(|index| seen.push(index));
            assert_eq!(seen, expected);
            assert_eq!(bits.iter_set().collect::<Vec<_>>(), expected);
            seen.clear();
            bits.try_for_each_set(|index| {
                seen.push(index);
                Ok::<_, ()>(())
            })
            .unwrap();
            assert_eq!(seen, expected);
            seen.clear();
            let stop = expected[expected.len() / 2];
            assert_eq!(
                bits.try_for_each_set(|index| {
                    seen.push(index);
                    if index == stop { Err(index) } else { Ok(()) }
                }),
                Err(stop)
            );
            assert_eq!(seen, expected[..=expected.len() / 2]);
        }
    }

    #[test]
    fn concurrent_claims_have_exactly_one_owner_across_word_boundaries() {
        for objects in [1, 63, 64, 65, 4096] {
            let bits = Arc::new(ConcurrentMarkBits::new(objects));
            let start = Arc::new(Barrier::new(8));
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    let (bits, start) = (bits.clone(), start.clone());
                    std::thread::spawn(crate::runtime::serving(move || {
                        start.wait();
                        (0..objects).filter(|&index| bits.claim(index)).count()
                    }))
                })
                .collect();
            assert_eq!(
                workers
                    .into_iter()
                    .map(|h| h.join().unwrap())
                    .sum::<usize>(),
                objects
            );
            assert_eq!(bits.count(), objects);
            assert_eq!(bits.words.len(), objects.div_ceil(64));
            for index in 0..objects {
                assert!(bits.contains(index));
                assert!(!bits.claim(index));
            }
        }
    }
    #[test]
    fn exclusive_removal_publishes_to_readers_and_preserves_neighbors() {
        for words in [1, 4, 16] {
            let bits = Arc::new(ConcurrentMarkBits::new(words * 64));
            for index in 0..words * 64 {
                bits.set(index);
            }
            let removed: Vec<_> = (0..words * 64)
                .filter(|index| index % 64 == 0 || index % 64 == 31 || index % 64 == 63)
                .collect();
            let (tx, rx) = std::sync::mpsc::channel();
            let (ack_tx, ack_rx) = std::sync::mpsc::channel();
            let reader_bits = bits.clone();
            let reader = std::thread::spawn(move || {
                while let Ok(index) = rx.recv() {
                    assert!(!reader_bits.contains(index));
                    assert!(reader_bits.contains(index / 64 * 64 + 32));
                    ack_tx.send(()).unwrap();
                }
            });
            for &index in &removed {
                // SAFETY: This thread is the sole bitmap writer; the other thread only reads.
                unsafe { bits.unset_exclusive(index) };
                tx.send(index).unwrap();
                ack_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
            }
            drop(tx);
            reader.join().unwrap();
            assert_eq!(bits.count(), words * 64 - removed.len());
            for index in 0..words * 64 {
                assert_eq!(bits.contains(index), !removed.contains(&index));
            }
        }
    }
}
