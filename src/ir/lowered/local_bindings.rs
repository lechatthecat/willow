//! One dense binding workspace shared by nested cleanup builders.
//! A region sees only entries stamped with its scope; dropping it restores
//! the parent's entries without copying the callable-wide table.
use super::{LirLocalId, LocalId};
use std::{cell::Cell, rc::Rc};
type Slot = (u64, Option<LirLocalId>);
struct Workspace {
    slots: Vec<Cell<Slot>>,
    next: Cell<u64>,
}
pub(super) struct LocalBindings {
    workspace: Rc<Workspace>,
    scope: u64,
    undo: Vec<(usize, Slot)>,
}
impl LocalBindings {
    pub(super) fn new(bindings: usize) -> Self {
        Self {
            workspace: Rc::new(Workspace {
                slots: (0..bindings).map(|_| Cell::new((0, None))).collect(),
                next: Cell::new(2),
            }),
            scope: 1,
            undo: Vec::new(),
        }
    }
    pub(super) fn child(&self) -> Self {
        let scope = self.workspace.next.get();
        self.workspace
            .next
            .set(scope.checked_add(1).expect("binding scope overflow"));
        Self {
            workspace: Rc::clone(&self.workspace),
            scope,
            undo: Vec::new(),
        }
    }
    pub(super) fn get(&self, id: &LocalId) -> Option<LirLocalId> {
        let (scope, value) = self.workspace.slots[id.0 as usize].get();
        (scope == self.scope).then_some(value).flatten()
    }
    pub(super) fn resolve(&self, id: &LocalId) -> LirLocalId {
        self.get(id).expect("materialized local binding")
    }
    pub(super) fn insert(&mut self, id: LocalId, value: LirLocalId) -> Option<LirLocalId> {
        let index = id.0 as usize;
        let slot = &self.workspace.slots[index];
        let previous = slot.get();
        if previous.0 != self.scope {
            self.undo.push((index, previous));
        }
        slot.set((self.scope, Some(value)));
        (previous.0 == self.scope).then_some(previous.1).flatten()
    }
}
impl Drop for LocalBindings {
    fn drop(&mut self) {
        for &(index, value) in self.undo.iter().rev() {
            self.workspace.slots[index].set(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_regions_restore_parent_bindings_without_exposing_unmapped_slots() {
        let mut parent = LocalBindings::new(1024);
        parent.insert(LocalId(1000), LirLocalId(20));
        parent.insert(LocalId(3), LirLocalId(21));
        {
            let mut child = parent.child();
            assert_eq!(child.get(&LocalId(1000)), None);
            child.insert(LocalId(1000), LirLocalId(0));
            assert_eq!(child.get(&LocalId(3)), None);
            {
                let mut nested = child.child();
                nested.insert(LocalId(1000), LirLocalId(7));
                assert_eq!(nested.resolve(&LocalId(1000)), LirLocalId(7));
            }
            assert_eq!(child.resolve(&LocalId(1000)), LirLocalId(0));
            assert_eq!(child.undo.len(), 1);
        }
        assert_eq!(parent.resolve(&LocalId(1000)), LirLocalId(20));
        assert_eq!(parent.resolve(&LocalId(3)), LirLocalId(21));
    }
    #[test]
    fn local_identity_workspace_depth_and_fanout_share_capacity() {
        for bindings in [8, 128, 4096] {
            for depth in [1, 8, 64] {
                let mut root = LocalBindings::new(bindings);
                let binding = LocalId((bindings - 1) as u32);
                root.insert(binding, LirLocalId(0));
                let mut nested = Vec::new();
                for level in 0..depth {
                    let parent = nested.last().unwrap_or(&root);
                    let mut child = parent.child();
                    child.insert(binding, LirLocalId(level as u32 + 1));
                    nested.push(child);
                }
                assert_eq!(root.workspace.slots.len(), bindings);
                assert_eq!(nested.iter().map(|n| n.undo.len()).sum::<usize>(), depth);
                while let Some(child) = nested.pop() {
                    drop(child);
                }
                assert_eq!(root.resolve(&binding), LirLocalId(0));
                assert_eq!(Rc::strong_count(&root.workspace), 1);
                eprintln!(
                    "workspace bindings={bindings} depth={depth} slots={bindings} peak_undo={depth} final_undo=1 owners=1"
                );
            }
            let root = LocalBindings::new(bindings);
            for siblings in [1, 8, 64] {
                for _ in 0..siblings {
                    let mut child = root.child();
                    child.insert(LocalId((bindings - 1) as u32), LirLocalId(0));
                    assert_eq!(child.undo.len(), 1);
                }
                assert_eq!(Rc::strong_count(&root.workspace), 1);
                assert_eq!(root.workspace.slots.len(), bindings);
                eprintln!(
                    "workspace bindings={bindings} fanout={siblings} slots={bindings} peak_undo=1 final_undo=0 owners=1"
                );
            }
        }
    }
}
