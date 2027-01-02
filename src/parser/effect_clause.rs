//! Source clauses and canonical, compile-time interaction bounds.
use crate::diagnostics::Span;
use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EffectName {
    pub name: String,
    pub span: Span,
}

/// Only interactions belong here. Panic, allocation and waiting keep their
/// independent runtime-effect analysis and never become positive guarantees.
#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct InteractionRow {
    pub builtins: u16,
    pub markers: BTreeSet<String>,
    pub parameters: BTreeSet<u32>,
    pub unknown_builtin: bool,
    pub unknown_custom: bool,
}

impl InteractionRow {
    pub(crate) fn is_subset(&self, other: &Self) -> bool {
        (other.unknown_builtin || self.builtins & !other.builtins == 0)
            && (other.unknown_custom || self.markers.is_subset(&other.markers))
            && self.parameters.is_subset(&other.parameters)
            && (!self.unknown_builtin || other.unknown_builtin)
            && (!self.unknown_custom || other.unknown_custom)
    }

    /// Discharge positional dependencies against the callback domain admitted
    /// by a target callable. Matching dependencies remain symbolic.
    pub(crate) fn instantiated_for(
        &self,
        params: &[crate::parser::ast::Type],
        symbolic: &BTreeSet<u32>,
    ) -> Self {
        let mut result = self.clone();
        let pending: Vec<_> = result.parameters.difference(symbolic).copied().collect();
        for index in pending {
            result.parameters.remove(&index);
            let Some(ty) = params.get(index as usize) else {
                result.unknown_builtin = true;
                result.unknown_custom = true;
                continue;
            };
            let mut work = vec![ty];
            while let Some(ty) = work.pop() {
                let Some(row) = ty.effect_bound().and_then(|bound| bound.resolved.as_ref()) else {
                    result.unknown_builtin = true;
                    result.unknown_custom = true;
                    continue;
                };
                result.builtins |= row.builtins;
                result.markers.extend(row.markers.iter().cloned());
                result.unknown_builtin |= row.unknown_builtin;
                result.unknown_custom |= row.unknown_custom;
                let (crate::parser::ast::Type::Fn(args, _, _)
                | crate::parser::ast::Type::Closure(args, _, _)) = ty
                else {
                    continue;
                };
                for index in &row.parameters {
                    if let Some(arg) = args.get(*index as usize) {
                        work.push(arg);
                    } else {
                        result.unknown_builtin = true;
                        result.unknown_custom = true;
                    }
                }
            }
        }
        result
    }

    pub(crate) fn intersection(&self, other: &Self) -> Self {
        Self {
            builtins: if self.unknown_builtin {
                other.builtins
            } else if other.unknown_builtin {
                self.builtins
            } else {
                self.builtins & other.builtins
            },
            markers: if self.unknown_custom {
                other.markers.clone()
            } else if other.unknown_custom {
                self.markers.clone()
            } else {
                self.markers.intersection(&other.markers).cloned().collect()
            },
            parameters: self
                .parameters
                .intersection(&other.parameters)
                .copied()
                .collect(),
            unknown_builtin: self.unknown_builtin && other.unknown_builtin,
            unknown_custom: self.unknown_custom && other.unknown_custom,
        }
    }

    pub(crate) fn union(&self, other: &Self) -> Self {
        Self {
            builtins: self.builtins | other.builtins,
            markers: self.markers.union(&other.markers).cloned().collect(),
            parameters: self.parameters.union(&other.parameters).copied().collect(),
            unknown_builtin: self.unknown_builtin || other.unknown_builtin,
            unknown_custom: self.unknown_custom || other.unknown_custom,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EffectClause {
    /// Possible origins of an inferred value, not a declared ceiling. Joins
    /// retain every origin for deferred checks against an explicit destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred: Option<BTreeSet<crate::semantic::ids::FunctionId>>,
    pub names: Vec<EffectName>,
    pub callbacks: Vec<EffectName>,
    pub span: Span,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<InteractionRow>,
}

impl EffectClause {
    pub(crate) fn source_text(&self) -> String {
        let mut text = String::from("uses {");
        if !self.names.is_empty() {
            text.push(' ');
            text.push_str(
                &self
                    .names
                    .iter()
                    .map(|n| n.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        if !self.callbacks.is_empty() {
            text.push_str(" | ");
            text.push_str(
                &self
                    .callbacks
                    .iter()
                    .map(|n| n.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        if !self.names.is_empty() || !self.callbacks.is_empty() {
            text.push(' ');
        }
        text.push('}');
        text
    }
}

impl EffectClause {
    /// Reconcile value evidence without changing independently declared rows.
    /// An unrestricted value makes a union of possible origins unknown.
    pub(crate) fn reconcile_value_bounds(
        left: &Option<std::sync::Arc<Self>>,
        right: &Option<std::sync::Arc<Self>>,
    ) -> Option<Option<std::sync::Arc<Self>>> {
        match (left, right) {
            (Some(a), Some(b)) => a
                .reconcile_inferred(b)
                .map(|row| Some(std::sync::Arc::new(row))),
            (None, Some(row)) | (Some(row), None) if row.inferred.is_some() => Some(None),
            (None, None) => Some(None),
            _ => None,
        }
    }

    /// Inferred origins describe possible values, not declared type identity.
    /// Reconcile them only when the independently declared row is unchanged.
    pub(crate) fn reconcile_inferred(&self, other: &Self) -> Option<Self> {
        let (Some(left), Some(right)) = (&self.inferred, &other.inferred) else {
            return None;
        };
        if self.resolved != other.resolved || self.callbacks != other.callbacks {
            return None;
        }
        let mut result = self.clone();
        result.inferred = Some(left.union(right).copied().collect());
        Some(result)
    }
}

impl PartialEq for EffectClause {
    fn eq(&self, other: &Self) -> bool {
        if self.inferred != other.inferred {
            return false;
        }
        match (&self.resolved, &other.resolved) {
            (Some(a), Some(b)) => a == b,
            (None, None) => {
                self.names
                    .iter()
                    .map(|n| &n.name)
                    .eq(other.names.iter().map(|n| &n.name))
                    && self
                        .callbacks
                        .iter()
                        .map(|n| &n.name)
                        .eq(other.callbacks.iter().map(|n| &n.name))
            }
            _ => false,
        }
    }
}
impl Eq for EffectClause {}
impl Hash for EffectClause {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.inferred.hash(state);
        self.resolved.is_some().hash(state);
        if let Some(row) = &self.resolved {
            row.hash(state);
        } else {
            self.names.len().hash(state);
            for name in &self.names {
                name.name.hash(state);
            }
            self.callbacks.len().hash(state);
            for name in &self.callbacks {
                name.name.hash(state);
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EffectDecl {
    pub name: String,
    pub public: bool,
    pub span: Span,
}
