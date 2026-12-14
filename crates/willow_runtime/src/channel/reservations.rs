//! Availability reservations, with no hash table on a single-owner channel.
//! The inline entry never occurs in the overflow map. Removing it does not
//! scan or promote overflow entries; the next distinct insertion reuses it.
use crate::id_hash::IdMap;

#[derive(Default)]
pub(super) struct Reservations {
    single: Option<(u64, u64)>,
    rest: IdMap<u64, u64>,
}

impl Reservations {
    #[inline]
    pub(super) fn get(&self, task: &u64) -> Option<&u64> {
        if let Some((id, generation)) = &self.single
            && id == task
        {
            return Some(generation);
        }
        if self.rest.is_empty() {
            None
        } else {
            self.rest.get(task)
        }
    }

    #[inline]
    pub(super) fn contains_key(&self, task: &u64) -> bool {
        self.get(task).is_some()
    }

    #[inline]
    pub(super) fn insert(&mut self, task: u64, generation: u64) -> Option<u64> {
        match &mut self.single {
            Some((id, old)) if *id == task => Some(std::mem::replace(old, generation)),
            None => {
                let previous = if self.rest.is_empty() {
                    None
                } else {
                    self.rest.remove(&task)
                };
                self.single = Some((task, generation));
                previous
            }
            Some(_) => self.rest.insert(task, generation),
        }
    }

    #[inline]
    pub(super) fn remove(&mut self, task: &u64) -> Option<u64> {
        if self.single.is_some_and(|(id, _)| id == *task) {
            return self.single.take().map(|(_, generation)| generation);
        }
        if self.rest.is_empty() {
            None
        } else {
            self.rest.remove(task)
        }
    }

    pub(super) fn len(&self) -> usize {
        usize::from(self.single.is_some()) + self.rest.len()
    }

    pub(super) fn capacity(&self) -> usize {
        self.rest.capacity()
    }

    pub(super) fn drain(&mut self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.single.take().into_iter().chain(self.rest.drain())
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.single = None;
        self.rest.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_reservation_churn_never_allocates_a_table() {
        for count in [1, 32, 1024, 32768] {
            let mut owners = Reservations::default();
            for task in 0..count {
                assert_eq!(owners.insert(task, task + 1), None);
                assert_eq!(owners.get(&task), Some(&(task + 1)));
                assert_eq!(owners.insert(task, task + 2), Some(task + 1));
                assert!(!owners.contains_key(&(task + 1)));
                assert_eq!(owners.remove(&task), Some(task + 2));
                assert!(owners.is_empty());
            }
            assert_eq!(owners.capacity(), 0);
            println!("reservations={count} table_capacity=0");
        }
    }

    #[test]
    fn vacant_inline_slot_replaces_overflow_without_duplicate_owners() {
        let mut owners = Reservations::default();
        for task in 0..64 {
            assert_eq!(owners.insert(task, task + 1), None);
        }
        assert_eq!(owners.remove(&0), Some(1));
        assert_eq!(owners.insert(32, 1000), Some(33));
        assert_eq!(owners.len(), 63);
        assert_eq!(owners.remove(&32), Some(1000));
        assert_eq!(owners.remove(&32), None);
        assert_eq!(owners.insert(64, 65), None);
        for task in 1..65 {
            if task != 32 {
                assert_eq!(owners.get(&task), Some(&(task + 1)));
            }
        }
        let capacity = owners.capacity();
        // Dropping a partially consumed drain must still clear both tiers.
        assert!(owners.drain().next().is_some());
        assert!(owners.is_empty());
        assert_eq!(owners.capacity(), capacity);
    }

    #[test]
    fn reservation_operations_match_a_map_across_fragmented_storage() {
        for count in [8, 64, 1024, 8192] {
            let mut owners = Reservations::default();
            let mut reference = IdMap::default();
            for turn in 0..count * 4 {
                let task = (turn * 17) % count;
                assert_eq!(owners.insert(task, turn), reference.insert(task, turn));
                let removed = (task + 3) % count;
                assert_eq!(owners.remove(&removed), reference.remove(&removed));
                assert_eq!(owners.get(&task), reference.get(&task));
                assert_eq!(owners.len(), reference.len());
            }
            let mut actual: Vec<_> = owners.drain().collect();
            let mut expected: Vec<_> = reference.drain().collect();
            actual.sort_unstable();
            expected.sort_unstable();
            assert_eq!(actual, expected);
            assert!(owners.is_empty());
        }
    }
}
