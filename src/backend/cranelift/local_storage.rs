//! Persistent, ID-indexed machine storage for one callable/cleanup arena.
use super::VarStorage;
use crate::ir::lowered::LirLocalId;

#[derive(Clone, Default)]
pub(super) struct LocalStorage(im::Vector<Option<VarStorage>>);

impl LocalStorage {
    pub(super) fn get(&self, id: &LirLocalId) -> Option<&VarStorage> {
        self.0.get(id.0 as usize).and_then(Option::as_ref)
    }
    pub(super) fn contains_key(&self, id: &LirLocalId) -> bool {
        self.get(id).is_some()
    }
    pub(super) fn insert(&mut self, id: LirLocalId, storage: VarStorage) {
        let index = id.0 as usize;
        while self.0.len() <= index {
            self.0.push_back(None);
        }
        self.0.set(index, Some(storage));
    }
    pub(super) fn iter(&self) -> impl Iterator<Item = (LirLocalId, &VarStorage)> {
        self.0.iter().enumerate().filter_map(|(index, value)| {
            value
                .as_ref()
                .map(|value| (LirLocalId(index as u32), value))
        })
    }
}
impl std::ops::Index<&LirLocalId> for LocalStorage {
    type Output = VarStorage;
    fn index(&self, id: &LirLocalId) -> &VarStorage {
        self.get(id).expect("bound LIR storage")
    }
}

impl FromIterator<(LirLocalId, VarStorage)> for LocalStorage {
    fn from_iter<I: IntoIterator<Item = (LirLocalId, VarStorage)>>(items: I) -> Self {
        let mut result = Self::default();
        for (id, storage) in items {
            result.insert(id, storage);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_identity_snapshots_preserve_slots_and_release_handles() {
        use cranelift_frontend::Variable;
        use std::rc::Rc;
        for bindings in [8, 128, 4096] {
            for snapshots in [1, 8, 32] {
                let mut slots = LocalStorage::default();
                for index in 0..bindings {
                    slots.insert(
                        LirLocalId(index),
                        VarStorage::Value {
                            var: Variable::from_u32(index),
                        },
                    );
                }
                let original = Rc::new(slots.clone());
                let handles = vec![Rc::clone(&original); snapshots];
                for index in 0..bindings {
                    slots.insert(
                        LirLocalId(index),
                        VarStorage::Value {
                            var: Variable::from_u32(index + bindings),
                        },
                    );
                }
                for index in 0..bindings {
                    assert!(
                        matches!(original.get(&LirLocalId(index)), Some(VarStorage::Value { var }) if *var == Variable::from_u32(index))
                    );
                    assert!(
                        matches!(slots.get(&LirLocalId(index)), Some(VarStorage::Value { var }) if *var == Variable::from_u32(index + bindings))
                    );
                }
                assert_eq!(Rc::strong_count(&original), snapshots + 1);
                assert_eq!(slots.0.len(), bindings as usize);
                drop(handles);
                assert_eq!(Rc::strong_count(&original), 1);
                eprintln!(
                    "snapshot slots={bindings} handles={snapshots} updates={bindings} retained_handles=1"
                );
            }
        }
    }
}
