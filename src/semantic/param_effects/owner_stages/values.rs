//! Constant-size references to shared stages. Frames contain closed effect
//! expressions, never instantiated trees of returned closures.
use super::{Certainty, Expr, FrameBinding, FunctionId, Hole, Key, Read, Renaming};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(in crate::semantic::param_effects) type Frame = im::Vector<Arc<[Expr]>>;
pub(in crate::semantic::param_effects) type Assignment = im::OrdMap<Hole, Expr>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::semantic::param_effects) enum Root {
    Head(FunctionId),
    View(FunctionId, usize),
    Sub(FunctionId, usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::semantic::param_effects) enum Value {
    Head {
        owner: FunctionId,
        captures: Assignment,
        bound: bool,
    },
    /// Owner identifies the shared lexical stage sequence. Full stages are
    /// read here; only Sub excludes pass-through contributions.
    View {
        owner: FunctionId,
        offset: usize,
        frame: Frame,
        captures: Assignment,
        bound: bool,
    },
    Sub {
        owner: FunctionId,
        sigma: Assignment,
        offset: usize,
        extension: Frame,
        bound: bool,
    },
}

fn join_assignment(left: &mut Assignment, right: &Assignment) -> bool {
    let mut changed = false;
    for (&hole, expr) in right {
        changed |= left.entry(hole).or_default().join(expr);
    }
    changed
}

fn join_frame(left: &mut Frame, right: &Frame) -> bool {
    let mut changed = false;
    for (level, incoming) in right.iter().enumerate() {
        if level == left.len() {
            left.push_back(incoming.clone());
            changed = true;
            continue;
        }
        if Arc::ptr_eq(&left[level], incoming) {
            continue;
        }
        let mut entry_changed = false;
        let mut joined = left[level].to_vec();
        if joined.len() < incoming.len() {
            joined.resize_with(incoming.len(), Expr::default);
            entry_changed = true;
        }
        for (value, expr) in joined.iter_mut().zip(incoming.iter()) {
            entry_changed |= value.join(expr);
        }
        if entry_changed {
            left.set(level, joined.into());
            changed = true;
        }
    }
    changed
}

impl Value {
    pub fn visit_expressions(&self, mut visit: impl FnMut(&Expr)) {
        let (assignment, frame) = match self {
            Self::Head { captures, .. } => (captures, None),
            Self::View {
                captures, frame, ..
            } => (captures, Some(frame)),
            Self::Sub {
                sigma, extension, ..
            } => (sigma, Some(extension)),
        };
        for expression in assignment.values() {
            visit(expression);
        }
        if let Some(frame) = frame {
            for row in frame {
                for expression in row.iter() {
                    visit(expression);
                }
            }
        }
    }

    /// Transform closed expressions without evaluating any future stage.
    pub fn map_expressions(&self, mut map: impl FnMut(&Expr) -> Expr) -> Self {
        let mut value = self.clone();
        let (assignment, frame) = match &mut value {
            Self::Head { captures, .. } => (captures, None),
            Self::View {
                captures, frame, ..
            } => (captures, Some(frame)),
            Self::Sub {
                sigma, extension, ..
            } => (sigma, Some(extension)),
        };
        *assignment = assignment
            .iter()
            .map(|(&hole, expression)| (hole, map(expression)))
            .collect();
        if let Some(frame) = frame {
            for row in frame.iter_mut() {
                *row = row.iter().map(&mut map).collect::<Vec<_>>().into();
            }
        }
        value
    }

    /// Owners referenced by this value and its closed frame expressions.
    /// Frame expressions are flat, so this never walks future return stages.
    pub fn dependencies(&self, out: &mut std::collections::BTreeSet<FunctionId>) {
        let (owner, assignment, frame) = match self {
            Self::Head {
                owner, captures, ..
            } => (owner, captures, None),
            Self::View {
                owner,
                captures,
                frame,
                ..
            } => (owner, captures, Some(frame)),
            Self::Sub {
                owner,
                sigma,
                extension,
                ..
            } => (owner, sigma, Some(extension)),
        };
        out.insert(*owner);
        for expr in assignment.values() {
            out.extend(expr.calls.keys().copied());
        }
        if let Some(frame) = frame {
            for arguments in frame {
                for expr in arguments.iter() {
                    out.extend(expr.calls.keys().copied());
                }
            }
        }
    }

    pub fn root(&self) -> Root {
        match self {
            Self::Head { owner, .. } => Root::Head(*owner),
            Self::View { owner, offset, .. } => Root::View(*owner, *offset),
            Self::Sub { owner, offset, .. } => Root::Sub(*owner, *offset),
        }
    }

    /// Normalize equal roots by joining their flat frame entries. Different
    /// roots are retained by the caller's root-keyed union.
    pub fn join(&mut self, incoming: &Self) -> bool {
        assert_eq!(self.root(), incoming.root());
        let (changed, bound, incoming_bound) = match (self, incoming) {
            (
                Self::Head {
                    captures, bound, ..
                },
                Self::Head {
                    captures: other,
                    bound: b,
                    ..
                },
            ) => (join_assignment(captures, other), bound, *b),
            (
                Self::View {
                    frame,
                    captures,
                    bound,
                    ..
                },
                Self::View {
                    frame: other,
                    captures: incoming_captures,
                    bound: b,
                    ..
                },
            ) => (
                join_frame(frame, other) | join_assignment(captures, incoming_captures),
                bound,
                *b,
            ),
            (
                Self::Sub {
                    sigma,
                    extension,
                    bound,
                    ..
                },
                Self::Sub {
                    sigma: other,
                    extension: ext,
                    bound: b,
                    ..
                },
            ) => (
                join_assignment(sigma, other) | join_frame(extension, ext),
                bound,
                *b,
            ),
            _ => unreachable!("equal roots have equal variants"),
        };
        let changed = changed || (incoming_bound && !*bound);
        *bound |= incoming_bound;
        changed
    }

    /// Construct the residual component of a Head result. The caller emits
    /// top-level pass-through holes/buckets/unknown values independently.
    pub fn residual_result(&self, arguments: &[Expr], return_bound: bool) -> Self {
        let Self::Head {
            owner,
            captures,
            bound,
        } = self
        else {
            let mut value = self.advance(arguments);
            match &mut value {
                Self::Head { bound, .. } | Self::View { bound, .. } | Self::Sub { bound, .. } => {
                    *bound |= return_bound;
                }
            }
            return value;
        };
        let mut sigma = captures.clone();
        for (i, expr) in arguments.iter().enumerate() {
            sigma.insert(Hole::Param(i as u32), expr.clone());
        }
        Self::Sub {
            owner: *owner,
            sigma,
            offset: 0,
            extension: Frame::new(),
            bound: *bound || return_bound,
        }
    }

    /// Advancing a returned function shares its owner/assignment and appends
    /// this invocation's closed arguments. No remaining stage is traversed.
    pub fn advance(&self, arguments: &[Expr]) -> Self {
        match self {
            Self::Head { .. } => self.residual_result(arguments, false),
            Self::View {
                owner,
                offset,
                frame,
                captures,
                bound,
            } => {
                let mut frame = frame.clone();
                frame.push_back(arguments.into());
                Self::View {
                    owner: *owner,
                    offset: offset + 1,
                    frame,
                    captures: captures.clone(),
                    bound: *bound,
                }
            }
            Self::Sub {
                owner,
                sigma,
                offset,
                extension,
                bound,
            } => {
                let mut extension = extension.clone();
                extension.push_back(arguments.into());
                Self::Sub {
                    owner: *owner,
                    sigma: sigma.clone(),
                    offset: offset + 1,
                    extension,
                    bound: *bound,
                }
            }
        }
    }

    /// A symbolic read is also the dependency recorded by the equation
    /// solver. Sub always reads the residual table, never the full table.
    pub fn read(&self, arguments: &[Expr]) -> Read {
        let mut assignment = BTreeMap::new();
        let mut slots = None;
        let (table, bound) = match self {
            Self::Head {
                owner,
                captures,
                bound,
            } => {
                assignment.extend(captures.iter().map(|(&h, e)| (h, e.clone())));
                for (i, expr) in arguments.iter().enumerate() {
                    assignment.insert(Hole::Param(i as u32), expr.clone());
                }
                (
                    Key {
                        owner: *owner,
                        level: 0,
                        residual: false,
                    },
                    *bound,
                )
            }
            Self::View {
                owner,
                offset,
                frame,
                captures,
                bound,
            } => {
                assignment.extend(captures.iter().map(|(&h, e)| (h, e.clone())));
                slots = Some(FrameBinding {
                    previous: frame.clone(),
                    first: 0,
                    current_level: *offset,
                    current: arguments.into(),
                });
                (
                    Key {
                        owner: *owner,
                        level: *offset,
                        residual: false,
                    },
                    *bound,
                )
            }
            Self::Sub {
                owner,
                sigma,
                offset,
                extension,
                bound,
            } => {
                assignment.extend(sigma.iter().map(|(&h, e)| (h, e.clone())));
                slots = Some(FrameBinding {
                    previous: extension.clone(),
                    first: 1,
                    current_level: offset + 1,
                    current: arguments.into(),
                });
                (
                    Key {
                        owner: *owner,
                        level: offset + 1,
                        residual: true,
                    },
                    *bound,
                )
            }
        };
        Read {
            table,
            assignment,
            frame: slots,
            rename: Renaming::default(),
            cap: if bound {
                Certainty::Bound
            } else {
                Certainty::Proven
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::param_effects::Judged;
    use crate::semantic::param_effects::owner_stages::{Equation, Tables};

    #[test]
    fn residual_stages_share_assignments_and_preserve_bound_and_slots() {
        let owner = FunctionId::free("factory");
        let head = Value::Head {
            owner,
            captures: Assignment::new(),
            bound: false,
        };
        let io = Expr {
            bits: Judged {
                proven: 64,
                ..Judged::default()
            },
            ..Expr::default()
        };
        let mut value = head.residual_result(&[io], true);
        for level in 1..=512 {
            let read = value.read(&[Expr::default()]);
            assert!(read.table.residual);
            assert_eq!(read.table.level, level);
            assert_eq!(read.cap, Certainty::Bound);
            assert!(read.lookup(Hole::Slot { level, argument: 0 }).is_some());
            let mut tables = Tables::default();
            tables.define(
                read.table,
                Equation {
                    own: Expr::parameter(Hole::Param(0)),
                    reads: vec![],
                },
            );
            tables.solve();
            let answer = read.apply(tables.get(read.table).expect("stage"));
            assert_eq!(answer.bits.bound, 64);
            value = value.advance(&[Expr::default()]);
        }
    }

    #[test]
    fn equal_residual_roots_join_caller_assignments_without_new_contexts() {
        let owner = FunctionId::free("factory");
        let head = Value::Head {
            owner,
            captures: Assignment::new(),
            bound: false,
        };
        let mut left = head.residual_result(&[Expr::parameter(Hole::Param(0))], false);
        let right = head.residual_result(&[Expr::parameter(Hole::Param(1))], true);
        assert!(left.join(&right));
        assert!(!left.join(&right));
        let read = left.read(&[]);
        assert_eq!(read.assignment[&Hole::Param(0)].holes.len(), 2);
        assert_eq!(read.cap, Certainty::Bound);
    }
}
