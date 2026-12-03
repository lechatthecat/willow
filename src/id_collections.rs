//! Fast tables for compiler-allocated identities only.
//!
//! Syntax and interned symbol IDs are allocated by the compiler, not chosen by
//! source text. Use these tables for those keys; keep `RandomState` for names,
//! paths, source strings and compound keys containing them. FxHash is not a
//! denial-of-service-resistant hash for untrusted keys.
//!
//! Iteration order is not an output contract (even with a fixed hasher). Emit
//! in source order or explicitly sort at observable boundaries. The aliases
//! retain the standard collection API, allocation and equality semantics.

pub type IdMap<K, V> = rustc_hash::FxHashMap<K, V>;
pub type IdSet<K> = rustc_hash::FxHashSet<K>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ast::{ExprId, PatternId};
    use std::cell::Cell;
    use std::hash::{Hash, Hasher};

    thread_local! {
        static HASHES: Cell<usize> = const { Cell::new(0) };
        static COMPARISONS: Cell<usize> = const { Cell::new(0) };
    }

    #[derive(Clone, Copy, Eq)]
    struct Counted(ExprId);

    impl PartialEq for Counted {
        fn eq(&self, other: &Self) -> bool {
            COMPARISONS.with(|count| count.set(count.get() + 1));
            self.0 == other.0
        }
    }

    impl Hash for Counted {
        fn hash<H: Hasher>(&self, state: &mut H) {
            HASHES.with(|count| count.set(count.get() + 1));
            self.0.hash(state);
        }
    }

    #[test]
    fn syntax_id_tables_match_standard_maps_through_growth_and_removal() {
        for count in [64, 256, 1024, 4096] {
            let ids: Vec<_> = (0..count).map(|_| ExprId::fresh()).collect();
            let mut fast = IdMap::default();
            let mut standard = std::collections::HashMap::new();
            for (i, &id) in ids.iter().enumerate().rev() {
                assert_eq!(fast.insert(id, i), standard.insert(id, i));
            }
            for (i, &id) in ids.iter().enumerate() {
                assert_eq!(fast.get(&id), standard.get(&id));
                if i % 3 == 0 {
                    assert_eq!(fast.remove(&id), standard.remove(&id));
                } else {
                    *fast.entry(id).or_default() += 7;
                    *standard.entry(id).or_default() += 7;
                }
            }
            fast.retain(|_, value| *value % 2 == 0);
            standard.retain(|_, value| *value % 2 == 0);
            let cloned = fast.clone();
            assert_eq!(cloned.len(), standard.len());
            for (id, value) in standard {
                assert_eq!(cloned.get(&id), Some(&value));
            }
            let encoded = serde_json::to_value(&fast).unwrap();
            let decoded: IdMap<ExprId, usize> = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, fast);
        }
    }

    #[test]
    fn syntax_id_hash_and_probe_work_stays_linear() {
        // Real allocator IDs include a high session-range component. Exercise
        // growing tables, reverse traversal, holes and repeated equal lookups.
        for count in [64, 256, 1024, 4096] {
            let _session = crate::parser::ast::NodeIdSession::enter();
            let ids: Vec<_> = (0..count).map(|_| Counted(ExprId::fresh())).collect();
            HASHES.with(|value| value.set(0));
            COMPARISONS.with(|value| value.set(0));
            let mut map = IdMap::default();
            for (i, &id) in ids.iter().enumerate() {
                map.insert(id, i);
            }
            for (i, id) in ids.iter().enumerate().rev() {
                for _ in 0..4 {
                    assert_eq!(map.get(id), Some(&i));
                }
                if i % 2 == 0 {
                    assert_eq!(map.remove(id), Some(i));
                }
            }
            let hashes = HASHES.with(Cell::get);
            let comparisons = COMPARISONS.with(Cell::get);
            assert!(hashes <= 10 * count, "{count}: {hashes} hashes");
            assert!(
                comparisons <= 12 * count,
                "{count}: {comparisons} comparisons"
            );
            println!("ids={count} hashes={hashes} comparisons={comparisons}");
        }
    }

    #[test]
    fn pattern_membership_preserves_identity_and_serialization() {
        let first = PatternId::fresh();
        let second = PatternId::fresh();
        let mut set = IdSet::from_iter([first, second, first]);
        assert_eq!(set.len(), 2);
        assert!(set.remove(&first));
        assert!(!set.contains(&first));
        assert!(set.contains(&second));
        let decoded: IdSet<PatternId> =
            serde_json::from_value(serde_json::to_value(&set).unwrap()).unwrap();
        assert_eq!(decoded, set);
    }
}
