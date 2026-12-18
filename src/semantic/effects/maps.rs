//! Small effect units avoid a full persistent-tree node per index. Above the
//! fixed small bound, updates retain the persistent tree's logarithmic cost.
use std::sync::Arc;
const SMALL: usize = 16;
#[derive(Clone, Debug, Default)]
pub(crate) enum Map<K: Clone + Ord, V: Clone> {
    #[default]
    Empty,
    // Most per-module tables are empty or hold a single summary. Keep
    // singleton entries in the same allocation as their shared owner.
    One(Arc<(K, V)>),
    Small(Arc<Vec<(K, V)>>),
    Large(im::OrdMap<K, V>),
}
impl<K: Clone + Ord, V: Clone> Map<K, V> {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Small(values) => values.len(),
            Self::Large(values) => values.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, key: &K) -> Option<&V> {
        match self {
            Self::Empty => None,
            Self::One(pair) => (pair.0 == *key).then_some(&pair.1),
            Self::Small(values) => values
                .binary_search_by(|(k, _)| k.cmp(key))
                .ok()
                .map(|index| &values[index].1),
            Self::Large(values) => values.get(key),
        }
    }
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        match self {
            Self::Empty => None,
            Self::One(pair) => (pair.0 == *key).then(|| &mut Arc::make_mut(pair).1),
            Self::Small(values) => {
                let index = values.binary_search_by(|(k, _)| k.cmp(key)).ok()?;
                Some(&mut Arc::make_mut(values)[index].1)
            }
            Self::Large(values) => values.get_mut(key),
        }
    }
    pub fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        match self {
            Self::Empty => {
                *self = Self::One(Arc::new((key, value)));
                None
            }
            Self::One(pair) => {
                if key == pair.0 {
                    return Some(std::mem::replace(&mut Arc::make_mut(pair).1, value));
                }
                let old = match std::mem::take(self) {
                    Self::One(pair) => Arc::unwrap_or_clone(pair),
                    _ => unreachable!(),
                };
                let entries = if key < old.0 {
                    vec![(key, value), old]
                } else {
                    vec![old, (key, value)]
                };
                *self = Self::Small(Arc::new(entries));
                None
            }
            Self::Small(values) => match values.binary_search_by(|(k, _)| k.cmp(&key)) {
                Ok(index) => Some(std::mem::replace(
                    &mut Arc::make_mut(values)[index].1,
                    value,
                )),
                Err(index) if values.len() < SMALL => {
                    Arc::make_mut(values).insert(index, (key, value));
                    None
                }
                Err(_) => {
                    let mut tree: im::OrdMap<_, _> = values.iter().cloned().collect();
                    let old = tree.insert(key, value);
                    *self = Self::Large(tree);
                    old
                }
            },
            Self::Large(values) => values.insert(key, value),
        }
    }
    pub fn remove(&mut self, key: &K) -> Option<V> {
        match self {
            Self::Empty => None,
            Self::One(pair) => {
                if pair.0 != *key {
                    return None;
                }
                match std::mem::take(self) {
                    Self::One(pair) => Some(Arc::unwrap_or_clone(pair).1),
                    _ => unreachable!(),
                }
            }
            Self::Small(values) => {
                let index = values.binary_search_by(|(k, _)| k.cmp(key)).ok()?;
                let entries = Arc::make_mut(values);
                let value = entries.remove(index).1;
                if entries.len() == 1 {
                    *self = Self::One(Arc::new(entries.pop().expect("one entry")));
                }
                Some(value)
            }
            Self::Large(values) => {
                let old = values.remove(key);
                if values.len() < SMALL / 2 {
                    *self = Self::Small(Arc::new(
                        values.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                    ));
                }
                old
            }
        }
    }
    pub fn iter(&self) -> Iter<'_, K, V> {
        match self {
            Self::Empty => Iter::Small([].iter()),
            Self::One(pair) => Iter::Small(std::slice::from_ref(pair.as_ref()).iter()),
            Self::Small(values) => Iter::Small(values.iter()),
            Self::Large(values) => Iter::Large(values.iter()),
        }
    }
    #[cfg(test)]
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(key, _)| key)
    }
    pub fn entry(&mut self, key: K) -> Entry<'_, K, V> {
        Entry(self, key)
    }
}
pub(crate) struct Entry<'a, K: Clone + Ord, V: Clone>(&'a mut Map<K, V>, K);
impl<'a, K: Clone + Ord, V: Clone + Default> Entry<'a, K, V> {
    pub fn or_default(self) -> &'a mut V {
        if !self.0.contains_key(&self.1) {
            self.0.insert(self.1.clone(), V::default());
        }
        self.0.get_mut(&self.1).expect("inserted effect entry")
    }
}
pub(crate) enum Iter<'a, K: Clone + Ord, V: Clone> {
    Small(std::slice::Iter<'a, (K, V)>),
    Large(im::ordmap::Iter<'a, K, V>),
}
impl<'a, K: Clone + Ord, V: Clone> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Small(values) => values.next().map(|(k, v)| (k, v)),
            Self::Large(values) => values.next(),
        }
    }
}
impl<'a, K: Clone + Ord, V: Clone> IntoIterator for &'a Map<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Iter<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<K: Clone + Ord, V: Clone> FromIterator<(K, V)> for Map<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(input: I) -> Self {
        let mut result = Self::new();
        for (key, value) in input {
            result.insert(key, value);
        }
        result
    }
}
#[derive(Clone, Debug)]
pub(crate) struct Set<K: Clone + Ord>(Map<K, ()>);
impl<K: Clone + Ord> Default for Set<K> {
    fn default() -> Self {
        Self(Map::new())
    }
}
impl<K: Clone + Ord> Set<K> {
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn new() -> Self {
        Self::default()
    }
    pub fn iter(&self) -> SetIter<'_, K> {
        self.into_iter()
    }
    pub fn contains(&self, key: &K) -> bool {
        self.0.contains_key(key)
    }
    pub fn insert(&mut self, key: K) -> Option<K> {
        self.0.insert(key.clone(), ()).map(|()| key)
    }
    pub fn remove(&mut self, key: &K) -> Option<K> {
        self.0.remove(key).map(|()| key.clone())
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl<K: Clone + Ord> FromIterator<K> for Set<K> {
    fn from_iter<I: IntoIterator<Item = K>>(input: I) -> Self {
        Self(input.into_iter().map(|key| (key, ())).collect())
    }
}

impl<K: Clone + Ord, V: Clone> std::ops::Index<&K> for Map<K, V> {
    type Output = V;
    fn index(&self, key: &K) -> &V {
        self.get(key).expect("effect map key")
    }
}
pub(crate) struct SetIter<'a, K: Clone + Ord>(Iter<'a, K, ()>);
impl<'a, K: Clone + Ord> Iterator for SetIter<'a, K> {
    type Item = &'a K;
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(key, ())| key)
    }
}
impl<'a, K: Clone + Ord> IntoIterator for &'a Set<K> {
    type Item = &'a K;
    type IntoIter = SetIter<'a, K>;
    fn into_iter(self) -> Self::IntoIter {
        SetIter(self.0.iter())
    }
}
impl<K: Clone + Ord, V: Clone + PartialEq> PartialEq for Map<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}
impl<K: Clone + Ord, V: Clone + Eq> Eq for Map<K, V> {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adaptive_effect_maps_preserve_order_and_snapshot_isolation() {
        let mut map: Map<_, _> = (0..SMALL).rev().map(|n| (n, n * 2)).collect();
        let small = map.clone();
        assert!(matches!(map, Map::Small(_)));
        map.insert(SMALL, 99);
        assert!(matches!(map, Map::Large(_)));
        let large = map.clone();
        *map.get_mut(&0).unwrap() = 123;
        for n in 1..=SMALL {
            map.remove(&n);
        }
        assert!(matches!(map, Map::One(_)));
        assert_eq!(map[&0], 123);
        let mut isolated = map.clone();
        assert_eq!(isolated.insert(0, 321), Some(123));
        assert_eq!(isolated.remove(&1), None);
        assert_eq!(isolated.remove(&0), Some(321));
        assert!(matches!(isolated, Map::Empty));
        assert_eq!(map[&0], 123);
        assert_eq!(small[&0], 0);
        assert_eq!(large[&0], 0);
        assert_eq!(
            large.keys().copied().collect::<Vec<_>>(),
            (0..=SMALL).collect::<Vec<_>>()
        );
        assert_eq!(map.entry(3).or_default(), &0);
        let mut set: Set<_> = (0..=SMALL).collect();
        let original = set.clone();
        for n in 0..SMALL {
            set.remove(&n);
        }
        assert_eq!((&set).into_iter().copied().collect::<Vec<_>>(), vec![SMALL]);
        assert_eq!((&original).into_iter().count(), SMALL + 1);
    }
}
