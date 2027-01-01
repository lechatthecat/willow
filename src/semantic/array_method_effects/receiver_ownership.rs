//! Release shared receiver paths without recursing through their depth.
use super::Receiver;
use std::sync::{Arc, OnceLock};

fn detach(child: &mut Arc<Receiver>, pending: &mut Vec<Arc<Receiver>>) {
    // Leaves, including detached placeholders, can drop normally. Shared
    // non-leaves are detached too: their final owner may be another edge.
    if matches!(
        child.as_ref(),
        Receiver::Unknown | Receiver::Parameter(_) | Receiver::Declared(_)
    ) {
        return;
    }
    static EMPTY: OnceLock<Arc<Receiver>> = OnceLock::new();
    let empty = EMPTY.get_or_init(|| Arc::new(Receiver::Unknown));
    pending.push(std::mem::replace(child, Arc::clone(empty)));
}

impl Receiver {
    fn detach_children(&mut self, pending: &mut Vec<Arc<Self>>) {
        match self {
            Self::Unknown | Self::Parameter(_) | Self::Declared(_) => {}
            Self::Callable(child)
            | Self::Invoke(child)
            | Self::Spawn(child)
            | Self::Local(_, _, child)
            | Self::Literal(child)
            | Self::SomeValue(child)
            | Self::Protected(_, child)
            | Self::Field(child, _)
            | Self::Element(child)
            | Self::CallbackInput(child, _)
            | Self::Payload(child, _, _) => detach(child, pending),
            Self::Deferred(cell) => {
                if let Some(child) = cell.get_mut() {
                    detach(child, pending);
                }
            }
            Self::Function(_, children) | Self::Choice(children) => {
                for child in children {
                    detach(child, pending);
                }
            }
            Self::Variant(_, _, receiver, children) => {
                if let Some(child) = receiver {
                    detach(child, pending);
                }
                for child in children {
                    detach(child, pending);
                }
            }
            Self::MethodResult(receiver, _, children) => {
                detach(receiver, pending);
                for child in children {
                    detach(child, pending);
                }
            }
            Self::Transform(receiver, _, result) => {
                detach(receiver, pending);
                if let Some(child) = result.get_mut() {
                    detach(child, pending);
                }
            }
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        self.detach_children(&mut pending);
        while let Some(child) = pending.pop() {
            if let Ok(mut owned) = Arc::try_unwrap(child) {
                owned.detach_children(&mut pending);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::Span;
    use crate::parser::ast::{LockMode, Type};

    #[test]
    fn receiver_paths_release_deep_shared_shapes_on_a_small_stack() {
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(|| {
                for shape in 0..16 {
                    for depth in [64, 4096] {
                        let leaf = Arc::new(Receiver::Parameter("input".into()));
                        let weak = Arc::downgrade(&leaf);
                        let mut path = Arc::clone(&leaf);
                        for _ in 0..depth {
                            path = Arc::new(match shape {
                                0 => Receiver::Callable(path),
                                1 => Receiver::Invoke(path),
                                2 => Receiver::Spawn(path),
                                3 => Receiver::Local(Span::dummy(), None, path),
                                4 => Receiver::Literal(path),
                                5 => Receiver::SomeValue(path),
                                6 => Receiver::Variant(
                                    Type::Named("Mutex".into()),
                                    "new".into(),
                                    None,
                                    vec![path],
                                ),
                                7 => Receiver::Protected(LockMode::Read, path),
                                8 => Receiver::Field(path, "value".into()),
                                9 => Receiver::Element(path),
                                10 => Receiver::CallbackInput(path, "map".into()),
                                11 => Receiver::Payload(path, "Some".into(), 0),
                                12 => Receiver::Deferred(OnceLock::from(path)),
                                13 => Receiver::Function(
                                    "apply".into(),
                                    vec![Arc::clone(&path), path],
                                ),
                                14 => Receiver::Variant(
                                    Type::I64,
                                    "Some".into(),
                                    Some(Arc::clone(&path)),
                                    vec![path],
                                ),
                                _ => Receiver::Transform(
                                    Arc::clone(&path),
                                    "map".into(),
                                    OnceLock::from(path),
                                ),
                            });
                        }
                        let retained = Arc::clone(&path);
                        let fanout = Receiver::Choice(vec![
                            Arc::new(Receiver::MethodResult(
                                Arc::clone(&path),
                                "call".into(),
                                vec![path],
                            )),
                            Arc::clone(&retained),
                        ]);
                        drop(leaf);
                        drop(fanout);
                        assert!(weak.upgrade().is_some(), "shared path must remain alive");
                        drop(retained);
                        assert!(weak.upgrade().is_none(), "shape={shape} depth={depth}");
                    }
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
