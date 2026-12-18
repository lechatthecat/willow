//! A reverse lookup is derived from the producer's forward contribution.
//! The stamp is updated from the delta, independently of materializing the
//! bucket. A missing entry and an issued empty set are different observations.
use std::hash::Hash;

#[derive(Clone)]
pub(crate) struct Readers<K: Clone + Eq + Hash, R: Clone + Eq + Hash> {
    buckets: im::HashMap<K, im::HashSet<R>>,
    // Sealed membership roots are advanced from the forward delta. The
    // materialized reverse index shares the immutable HAMT root. Any detached
    // mutation, including an equal-cardinality swap, loses that identity.
    issued: im::HashMap<K, im::HashSet<R>>,
    domain: im::HashMap<K, im::HashSet<R>>,
    invalid: bool,
}

impl<K: Clone + Eq + Hash, R: Clone + Eq + Hash> Default for Readers<K, R> {
    fn default() -> Self {
        Self {
            buckets: Default::default(),
            issued: Default::default(),
            domain: Default::default(),
            invalid: false,
        }
    }
}

impl<K: Clone + Eq + Hash, R: Clone + Eq + Hash> Readers<K, R> {
    pub(crate) fn add(&mut self, key: K, reader: R) {
        if !self.current(&key) {
            self.invalid = true;
            return;
        }
        let expected = self.issued.entry(key.clone()).or_default();
        if !expected.contains(&reader) {
            expected.insert(reader);
            self.buckets.insert(key, expected.clone());
        }
        self.domain = self.issued.clone();
    }

    pub(crate) fn remove(&mut self, key: &K, reader: &R) {
        if !self.current(key) {
            self.invalid = true;
            return;
        }
        let Some(expected) = self.issued.get_mut(key) else {
            self.invalid = true;
            return;
        };
        if expected.remove(reader).is_none() {
            self.invalid = true;
            return;
        }
        if expected.is_empty() {
            self.buckets.remove(key);
            self.issued.remove(key);
        } else {
            self.buckets.insert(key.clone(), expected.clone());
        }
        self.domain = self.issued.clone();
    }
    fn current(&self, key: &K) -> bool {
        !self.invalid
            && (self.domain.ptr_eq(&self.issued)
                || (self.issued.is_empty() && self.domain.is_empty()))
            && match (self.issued.get(key), self.buckets.get(key)) {
                (None, None) => true,
                (Some(left), Some(right)) => left.ptr_eq(right),
                _ => false,
            }
    }
    pub(crate) fn get(&self, key: &K) -> anyhow::Result<impl Iterator<Item = &R>> {
        anyhow::ensure!(self.current(key), "incomplete semantic reader contribution");
        Ok(self.buckets.get(key).into_iter().flatten())
    }

    #[cfg(test)]
    pub(crate) fn lose_reader(&mut self, key: &K, reader: &R) {
        self.buckets.get_mut(key).unwrap().remove(reader);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn semantic_reader_membership_rejects_missing_and_swapped_indices() {
        let mut graph = Readers::default();
        graph.add(1, 5);
        graph.add(1, 6);
        graph.add(1, 6);
        graph.add(2, 6);
        graph.add(2, 7);
        assert_eq!(graph.get(&1).unwrap().count(), 2);
        let mut broken = graph.clone();
        broken.buckets.insert(1, graph.buckets[&2].clone());
        assert!(broken.get(&1).is_err());
        broken.buckets.remove(&2);
        assert!(broken.get(&2).is_err());
        let mut dropped = graph.clone();
        dropped.buckets.remove(&1);
        dropped.issued.remove(&1);
        assert!(dropped.get(&1).is_err());
        graph.remove(&1, &5);
        graph.remove(&1, &6);
        assert_eq!(graph.get(&1).unwrap().count(), 0);
    }
}
