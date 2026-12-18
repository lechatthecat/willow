//! Persistent declaration maps with shared payloads. Large declaration values
//! never multiply the fixed slot capacity of a persistent tree node.
use std::{borrow::Borrow, hash::Hash, sync::Arc};
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct SharedMap<K: Clone + Eq + Hash, V: Clone>(im::HashMap<K, Arc<V>>);
pub type Iter<'a, K, V> =
    std::iter::Map<im::hashmap::Iter<'a, K, Arc<V>>, fn((&'a K, &'a Arc<V>)) -> (&'a K, &'a V)>;
impl<K: Clone + Eq + Hash, V: Clone> Default for SharedMap<K, V> {
    fn default() -> Self {
        Self(im::HashMap::new())
    }
}
impl<K: Clone + Eq + Hash, V: Clone> SharedMap<K, V> {
    pub fn get<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        self.0.get(key).map(Arc::as_ref)
    }
    pub fn get_mut<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        self.0.get_mut(key).map(Arc::make_mut)
    }
    pub fn contains_key<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.0.contains_key(key)
    }
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.0
            .insert(key, Arc::new(value))
            .map(Arc::unwrap_or_clone)
    }
    pub fn remove<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.0.remove(key).map(Arc::unwrap_or_clone)
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn clear(&mut self) {
        self.0.clear();
    }
    pub fn iter(&self) -> Iter<'_, K, V> {
        self.0.iter().map(|(key, value)| (key, value.as_ref()))
    }
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.0
            .iter_mut()
            .map(|(key, value)| (key, Arc::make_mut(value)))
    }
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.0.keys()
    }
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.0.values().map(Arc::as_ref)
    }
    pub fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        self.0.retain(|key, value| keep(key, value.as_ref()));
    }
}
impl<K: Clone + Eq + Hash, V: Clone> std::ops::Index<&K> for SharedMap<K, V> {
    type Output = V;
    fn index(&self, key: &K) -> &V {
        self.get(key).expect("declaration map key")
    }
}
impl<K: Clone + Eq + Hash, V: Clone> FromIterator<(K, V)> for SharedMap<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(values: I) -> Self {
        Self(
            values
                .into_iter()
                .map(|(key, value)| (key, Arc::new(value)))
                .collect(),
        )
    }
}
impl<K: Clone + Eq + Hash, V: Clone> Extend<(K, V)> for SharedMap<K, V> {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, values: I) {
        self.0.extend(
            values
                .into_iter()
                .map(|(key, value)| (key, Arc::new(value))),
        );
    }
}
impl<'a, K: Clone + Eq + Hash, V: Clone> IntoIterator for &'a SharedMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Iter<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<K: Clone + Eq + Hash, V: Clone + PartialEq> SharedMap<K, V> {
    pub(super) fn share_visible(&mut self, common: &Self, previous: Option<&Self>) {
        if let Some(previous) = previous
            && self == previous
        {
            self.0 = previous.0.clone();
        } else {
            self.share_with(common);
        }
    }
    pub(super) fn share_with(&mut self, common: &Self) {
        let mut shared = common.0.clone();
        for key in common.keys() {
            if !self.contains_key(key) {
                shared.remove(key);
            }
        }
        for (key, value) in &self.0 {
            if common.get(key) != Some(value.as_ref()) {
                shared.insert(key.clone(), Arc::clone(value));
            }
        }
        self.0 = shared;
    }
}
pub(super) mod entries {
    use super::*;
    pub fn serialize<
        K: Clone + Eq + Hash + serde::Serialize,
        V: Clone + serde::Serialize,
        S: serde::Serializer,
    >(
        map: &SharedMap<K, V>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(map.iter())
    }
    pub fn deserialize<
        'de,
        K: Clone + Eq + Hash + serde::Deserialize<'de>,
        V: Clone + serde::Deserialize<'de>,
        D: serde::Deserializer<'de>,
    >(
        deserializer: D,
    ) -> Result<SharedMap<K, V>, D::Error> {
        use serde::Deserialize;
        Vec::<(K, V)>::deserialize(deserializer).map(|entries| entries.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn common_declaration_maps_preserve_import_overrides() {
        let common: SharedMap<_, _> = [(1, 1)].into_iter().collect();
        let mut first: SharedMap<_, _> = [(1, 2), (2, 3)].into_iter().collect();
        first.share_visible(&common, None);
        let mut second: SharedMap<_, _> = [(2, 3), (1, 2)].into_iter().collect();
        second.share_visible(&common, Some(&first));
        assert!(first.0.ptr_eq(&second.0));
        *second.get_mut(&1).unwrap() = 5;
        second.share_visible(&common, Some(&first));
        assert_eq!(second[&1], 5);
        assert_eq!(first[&1], 2);
        assert_eq!(common[&1], 1);
    }

    #[test]
    fn common_declaration_maps_share_ownership_without_sharing_mutation() {
        let common: SharedMap<_, _> = [(1u32, "a".to_owned()), (2, "b".to_owned())]
            .into_iter()
            .collect();
        let mut owned: SharedMap<_, _> = [(1u32, "a".to_owned()), (2, "b".to_owned())]
            .into_iter()
            .collect();
        assert!(!common.0.ptr_eq(&owned.0));
        owned.share_with(&common);
        assert!(common.0.ptr_eq(&owned.0));
        let bytes = serde_json::to_vec(&owned).unwrap();
        let mut restored: SharedMap<u32, String> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(restored, common);
        restored.share_with(&common);
        assert!(common.0.ptr_eq(&restored.0));
        owned.insert(1, "changed".into());
        assert_eq!(common[&1], "a");
        assert_eq!(restored[&1], "a");
        assert_eq!(owned[&1], "changed");
    }
}
