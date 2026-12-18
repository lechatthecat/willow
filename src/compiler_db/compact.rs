//! Persistent indexes with compact tree slots. Compiler identities and memo
//! values are larger than pointers; storing them inline multiplies every HAMT
//! node's fixed branching capacity. Shared handles also make candidate copying
//! independent of payload size.
use std::{hash::Hash, sync::Arc};

pub(crate) struct Map<K, V>(im::HashMap<Arc<K>, Arc<V>>);
impl<K: Clone + Eq + Hash, V: Clone> Default for Map<K, V> {
    fn default() -> Self {
        Self(im::HashMap::new())
    }
}
impl<K: Clone + Eq + Hash, V: Clone> Clone for Map<K, V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<K: Clone + Eq + Hash, V: Clone> Map<K, V> {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        self.0.get(key).map(Arc::as_ref)
    }
    pub(crate) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.0.get_mut(key).map(Arc::make_mut)
    }
    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.0.contains_key(key)
    }
    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.0
            .insert(Arc::new(key), Arc::new(value))
            .map(Arc::unwrap_or_clone)
    }
    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        self.0.remove(key).map(Arc::unwrap_or_clone)
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.0.iter().map(|(k, v)| (k.as_ref(), v.as_ref()))
    }
    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> {
        self.0.keys().map(Arc::as_ref)
    }
    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.0.values().map(Arc::as_ref)
    }
    pub(crate) fn entry(&mut self, key: K) -> Entry<'_, K, V> {
        Entry(self, key)
    }
}
impl<K: Clone + Eq + Hash, V: Clone> std::ops::Index<&K> for Map<K, V> {
    type Output = V;
    fn index(&self, key: &K) -> &V {
        self.get(key).expect("persistent index key")
    }
}
pub(crate) struct Entry<'a, K, V>(&'a mut Map<K, V>, K);
impl<'a, K: Clone + Eq + Hash, V: Clone> Entry<'a, K, V> {
    pub(crate) fn or_insert_with(self, value: impl FnOnce() -> V) -> &'a mut V {
        Arc::make_mut(
            self.0
                .0
                .entry(Arc::new(self.1))
                .or_insert_with(|| Arc::new(value())),
        )
    }
    pub(crate) fn or_default(self) -> &'a mut V
    where
        V: Default,
    {
        self.or_insert_with(V::default)
    }
}
impl<K: Clone + Eq + Hash, V: Clone> FromIterator<(K, V)> for Map<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        Self(
            iter.into_iter()
                .map(|(k, v)| (Arc::new(k), Arc::new(v)))
                .collect(),
        )
    }
}

#[derive(Clone)]
pub(crate) struct Set<K>(im::HashSet<Arc<K>>);
impl<K: Clone + Eq + Hash> Default for Set<K> {
    fn default() -> Self {
        Self(im::HashSet::new())
    }
}
impl<K: Clone + Eq + Hash> Set<K> {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(crate) fn insert(&mut self, key: K) -> Option<K> {
        self.0.insert(Arc::new(key)).map(Arc::unwrap_or_clone)
    }
    pub(crate) fn remove(&mut self, key: &K) -> Option<K> {
        self.0.remove(key).map(Arc::unwrap_or_clone)
    }
}
impl<K: Clone + Eq + Hash> FromIterator<K> for Set<K> {
    fn from_iter<T: IntoIterator<Item = K>>(iter: T) -> Self {
        Self(iter.into_iter().map(Arc::new).collect())
    }
}
impl<K: Clone + Eq + Hash> IntoIterator for Set<K> {
    type Item = K;
    type IntoIter = std::iter::Map<im::hashset::ConsumingIter<Arc<K>>, fn(Arc<K>) -> K>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter().map(Arc::unwrap_or_clone)
    }
}
