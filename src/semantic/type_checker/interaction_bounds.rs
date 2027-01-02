//! Resolution and the common structural rules for interaction contracts.
use super::*;
mod storage;
use crate::compiler_db::effects::EffectWitness;
use crate::semantic::call_graph::CallGraph;
use crate::semantic::effects::RuntimeEffects as E;
use crate::semantic::effects::{EffectFacts, EffectSummary, InteractionAtom};
use crate::semantic::symbols::EffectInfo;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum PathKey {
    Runtime(u16),
    Interaction(InteractionAtom),
}
pub(super) type InteractionPaths = HashMap<PathKey, super::effect_contracts::WitnessPaths>;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct BoundTransfer {
    pub reader: FunctionId,
    pub owner: FunctionId,
    pub expected: Arc<EffectClause>,
    pub domain: Arc<[Type]>,
    pub span: Span,
}

pub(super) fn declarations(program: &Program) -> Vec<(FunctionId, &[EffectContract], &[Param])> {
    let mut out = Vec::new();
    for item in &program.items {
        match item {
            Item::Function(f) => out.push((
                FunctionId::free_from_source_name(&f.name),
                f.effect_contracts.as_slice(),
                f.params.as_slice(),
            )),
            Item::Class(c) => {
                for m in &c.methods {
                    out.push((
                        FunctionId::method(TypeId::local(&c.name), &m.name),
                        m.effect_contracts.as_slice(),
                        m.params.as_slice(),
                    ));
                }
            }
            Item::Interface(i) => {
                for m in &i.methods {
                    out.push((
                        FunctionId::method(TypeId::local(&i.name), &m.name),
                        m.effect_contracts.as_slice(),
                        m.params.as_slice(),
                    ));
                }
            }
            Item::Enum(_) | Item::Effect(_) => {}
        }
    }
    out
}

pub(super) fn builtin(name: &str) -> Option<E> {
    Some(match name {
        "console" => E::IO_CONSOLE,
        "fs_read" => E::IO_FS_READ,
        "fs_write" => E::IO_FS_WRITE,
        "net" => E::IO_NET,
        "process" => E::IO_PROCESS,
        "other_io" => E::IO_OTHER,
        "io" => E::IO_CATEGORIES,
        _ => return None,
    })
}

pub(super) fn clause(contracts: &[EffectContract]) -> Option<Arc<EffectClause>> {
    contracts
        .iter()
        .find(|c| c.kind == EffectContractKind::Uses)
        .and_then(|c| c.interaction.clone())
}

pub(crate) fn qualify_clause(
    clause: &Arc<EffectClause>,
    params: &[Param],
    qualify: &impl Fn(&str) -> Option<String>,
) -> Arc<EffectClause> {
    if clause.resolved.is_some() || clause.inferred.is_some() {
        return clause.clone();
    }
    let mut row = InteractionRow::default();
    for name in &clause.names {
        if let Some(bit) = builtin(&name.name) {
            row.builtins |= bit.bits();
        } else if let Some(canonical) = qualify(&name.name) {
            row.markers.insert(canonical);
        } else {
            row.unknown_custom = true;
        }
    }
    for name in &clause.callbacks {
        if let Some(index) = params.iter().position(|p| p.name == name.name) {
            row.parameters.insert(index as u32);
        } else {
            row.unknown_custom = true;
        }
    }
    let mut result = (**clause).clone();
    result.resolved = Some(row);
    Arc::new(result)
}

impl TypeChecker {
    pub(super) fn record_interaction_transfer(
        &mut self,
        actual: &Type,
        expected: &Type,
        span: Span,
    ) {
        if !self.symbols.interactions_enabled || !self.flow_reachable() {
            return;
        }
        let mut work = vec![(actual, expected)];
        while let Some((actual, expected)) = work.pop() {
            match (actual, expected) {
                (
                    Type::Fn(ap, ar, ab) | Type::Closure(ap, ar, ab),
                    Type::Fn(ep, er, eb) | Type::Closure(ep, er, eb),
                ) => {
                    if let (Some(owners), Some(expected)) = (
                        ab.as_ref().and_then(|a| a.inferred.as_ref()),
                        eb.as_ref().filter(|e| e.inferred.is_none()),
                    ) {
                        let domain: Arc<[Type]> = ep.clone().into();
                        for &owner in owners {
                            self.interaction_transfers.push(BoundTransfer {
                                reader: self.local.current_effect_callable.unwrap_or(owner),
                                owner,
                                expected: expected.clone(),
                                domain: domain.clone(),
                                span,
                            });
                        }
                    }
                    work.push((ar, er));
                    work.extend(ep.iter().zip(ap));
                }
                (Type::Array(a), Type::Array(e))
                | (Type::FixedArray(a, _), Type::FixedArray(e, _))
                | (Type::Reference(a, _), Type::Reference(e, _)) => work.push((a, e)),
                (Type::Generic(an, a), Type::Generic(en, e)) if an == en => {
                    work.extend(a.iter().zip(e))
                }
                _ => {}
            }
        }
    }

    pub(super) fn report_interaction_transfers(
        &mut self,
        graph: &CallGraph,
        facts: &EffectFacts<EffectWitness>,
    ) {
        let transfers = std::mem::take(&mut self.interaction_transfers);
        let mut paths = InteractionPaths::new();
        for transfer in &transfers {
            let contract = EffectContract {
                kind: EffectContractKind::Uses,
                span: transfer.span,
                interaction: Some(transfer.expected.clone()),
            };
            let start = self.errors.len();
            self.report_interaction_obligation(
                transfer.owner,
                &contract,
                graph,
                facts,
                None,
                Some(&transfer.domain),
                &mut paths,
            );
            // The transfer belongs to the receiving body. The value's origin
            // supplies the witness, but cannot own this body's obligation:
            // retained rechecking replaces diagnostics by producer identity.
            let reader = self.interaction_source_owner(transfer.reader);
            for diagnostic in &mut self.errors[start..] {
                diagnostic.production.callable = Some(reader);
            }
        }
        self.interaction_transfers = transfers;
    }

    pub(super) fn publish_interaction_dependencies(&self) {
        let Some((queries, unit)) = &self.effect_queries else {
            return;
        };
        if !self.symbols.interactions_enabled {
            return;
        }
        let mut reads = queries.interaction_reads.borrow_mut();
        for &reader in self
            .effect_index
            .callables
            .iter()
            .chain(self.resolved_calls.keys())
        {
            reads.remove(&(*unit, reader));
        }
        let mut grouped: HashMap<FunctionId, Vec<(crate::module::UnitId, FunctionId)>> =
            HashMap::new();
        let terminals = self.flow_terminal_reads();
        for transfer in &self.interaction_transfers {
            let owners = terminals.get(&transfer.owner);
            let direct = std::collections::BTreeSet::from([transfer.owner]);
            for owner in owners.map_or(&direct, |set| set.as_ref()) {
                let target = queries
                    .external_target(*unit, owner, &self.effect_index.imports)
                    .unwrap_or((*unit, *owner));
                grouped.entry(transfer.reader).or_default().push(target);
            }
        }
        for (reader, mut targets) in grouped {
            targets.sort_unstable();
            targets.dedup();
            reads.insert((*unit, reader), Arc::new(targets));
        }
    }
    pub(super) fn register_local_effects(&mut self, program: &Program) {
        if !program.interaction_syntax {
            return;
        }
        for item in &program.items {
            let Item::Effect(effect) = item else {
                continue;
            };
            if builtin(&effect.name).is_some()
                || matches!(
                    effect.name.as_str(),
                    "panic" | "alloc" | "block" | "suspend" | "wait"
                )
            {
                self.push_error(
                    ErrorCode::E0351,
                    format!("effect `{}` is a built-in name", effect.name),
                    effect.span,
                    "choose a distinct application effect name",
                );
                continue;
            }
            if let Some(previous) = self.symbols.lookup_effect(&effect.name)
                && previous.declaration_span != effect.span
            {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0351,
                        format!(
                            "effect `{}` is declared or imported more than once",
                            effect.name
                        ),
                    )
                    .with_label(Label::primary(effect.span, "duplicate effect name"))
                    .with_label(Label::secondary(
                        previous.declaration_span,
                        "previous declaration",
                    )),
                );
                continue;
            }
            let canonical = self.module_path.as_ref().map_or_else(
                || effect.name.clone(),
                |module| QualifiedName::join(module, &effect.name),
            );
            self.symbols.define_effect(
                effect.name.clone(),
                EffectInfo {
                    canonical,
                    public: effect.public,
                    declaration_span: effect.span,
                },
            );
        }
        for (_, contracts, params) in declarations(program) {
            for contract in contracts {
                if let Some(clause) = &contract.interaction {
                    self.resolve_interaction_clause_kind(
                        clause,
                        params,
                        contract.kind == EffectContractKind::NoNamed,
                    );
                }
            }
        }
    }

    pub(super) fn interaction_row(&self, clause: &EffectClause) -> InteractionRow {
        if let Some(row) = &clause.resolved {
            return row.clone();
        }
        let mut row = InteractionRow::default();
        for name in &clause.names {
            if let Some(bit) = builtin(&name.name) {
                row.builtins |= bit.bits();
            } else if let Some(info) = self.symbols.lookup_effect(&name.name) {
                row.markers.insert(info.canonical.clone());
            } else {
                row.unknown_custom = true;
            }
        }
        row
    }

    pub(super) fn public_interactions(
        &self,
        program: &Program,
        obligations: &[(FunctionId, EffectContract)],
    ) -> HashMap<FunctionId, EffectSummary<EffectWitness>> {
        if !self.symbols.interactions_enabled {
            return HashMap::new();
        }
        // An implementation satisfies every inherited bound. Their intersection
        // is its public upper bound, including when it has no written clause.
        let mut bounds: HashMap<FunctionId, EffectClause> = HashMap::new();
        let written = declarations(program)
            .into_iter()
            .flat_map(|(id, contracts, _)| contracts.iter().map(move |contract| (id, contract)));
        for (id, contract) in
            written.chain(obligations.iter().map(|(id, contract)| (*id, contract)))
        {
            if contract.kind != EffectContractKind::Uses {
                continue;
            }
            let Some(clause) = &contract.interaction else {
                continue;
            };
            let row = self.interaction_row(clause);
            bounds
                .entry(id)
                .and_modify(|bound| {
                    bound.resolved = Some(
                        bound
                            .resolved
                            .as_ref()
                            .expect("canonical public bound")
                            .intersection(&row),
                    );
                })
                .or_insert_with(|| {
                    let mut bound = (**clause).clone();
                    bound.resolved = Some(row);
                    bound
                });
        }
        bounds
            .into_iter()
            .map(|(id, clause)| (id, self.interaction_summary(id, &clause)))
            .collect()
    }

    pub(super) fn interaction_summary(
        &self,
        id: FunctionId,
        clause: &EffectClause,
    ) -> EffectSummary<EffectWitness> {
        let row = self.interaction_row(clause);
        let witness = EffectWitness::Declaration {
            owner: id,
            source: (clause.span.file_id.0, clause.span.start, clause.span.end),
        };
        let mut bits = E::IO_CATEGORIES.intersection(
            crate::semantic::effects::stored_effect_bits(row.builtins).expect("interaction bits"),
        );
        if row.unknown_builtin {
            bits = bits.union(E::IO_CATEGORIES).union(E::MAY_IO);
        }
        let mut summary = EffectSummary::new(
            if bits.is_empty() {
                bits
            } else {
                bits.union(E::MAY_IO)
            },
            Some(witness.clone()),
        );
        for name in row.markers {
            summary.add_interaction(
                InteractionAtom::Marker(TypeId::from_source_name(&name)),
                Some(&witness),
            );
        }
        if row.unknown_custom {
            summary.add_interaction(InteractionAtom::Unknown, None);
        }
        summary
    }

    fn interaction_source_owner(&self, mut id: FunctionId) -> FunctionId {
        let mut seen = HashSet::new();
        while let Some(node) = self.interaction_flow_nodes.get(&id) {
            if !seen.insert(id) {
                break;
            }
            id = node.owner;
        }
        id
    }
    fn interaction_display_name(&self, id: FunctionId) -> String {
        let id = self.interaction_source_owner(id);
        if id.is_lambda() {
            "closure".to_owned()
        } else if id.synthetic_kind() == crate::qualified_name::SyntheticKind::InteractionFlow {
            "callback".to_owned()
        } else {
            id.to_string()
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "One obligation combines identity, own/public facts, expected callback domain and shared witness paths"
    )]
    pub(super) fn report_interaction_obligation(
        &mut self,
        id: FunctionId,
        contract: &EffectContract,
        graph: &CallGraph,
        facts: &EffectFacts<EffectWitness>,
        public: Option<&EffectSummary<EffectWitness>>,
        domain: Option<&[Type]>,
        paths: &mut InteractionPaths,
    ) -> bool {
        let display_id = self.interaction_display_name(id);
        let positive = contract.kind == EffectContractKind::Uses;
        if !positive
            && contract.kind != EffectContractKind::NoNamed
            && contract.kind != EffectContractKind::Pure
        {
            return false;
        }
        if !self.symbols.interactions_enabled {
            return contract.kind == EffectContractKind::Pure;
        }
        let row = contract
            .interaction
            .as_ref()
            .map(|c| self.interaction_row(c))
            .unwrap_or_default();
        let Some(body) = facts.get(&id) else {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E2610,
                    format!(
                        "cannot prove interaction bound for `{display_id}`: callable summary is unavailable"
                    ),
                )
                .with_label(Label::primary(
                    contract.span,
                    "bounded callable required here",
                ))
                .with_contract_owner(self.interaction_source_owner(id))
                .with_undetermined(true),
            );
            return true;
        };
        let summary = if positive {
            body.clone()
        } else {
            let mut summary = body.clone();
            if let Some(public) = public {
                summary.join(public, E::MAY_IO.union(E::IO_CATEGORIES));
            }
            summary
        };
        let mut violation: Option<(String, Option<&EffectWitness>)> = None;
        let mut path_key = None;
        if let Some(holes) = self
            .param_judgment
            .as_ref()
            .and_then(|j| j.parameter_interactions.get(&id))
        {
            for &(owner, index) in holes {
                let covered = positive
                    && owner == id
                    && (row.parameters.contains(&index)
                        || domain.is_some_and(|domain| {
                            let dependency = InteractionRow {
                                parameters: std::collections::BTreeSet::from([index]),
                                ..Default::default()
                            };
                            dependency
                                .instantiated_for(domain, &row.parameters)
                                .is_subset(&row)
                        }));
                if !covered {
                    violation = Some((
                        format!("unbounded callable parameter {} of `{owner}`", index + 1),
                        None,
                    ));
                    break;
                }
            }
        }
        if positive || contract.kind == EffectContractKind::Pure {
            let bits = summary.effects().intersection(E::IO_CATEGORIES);
            for bit in 0..E::BIT_COUNT {
                let effect = E::from_bit(bit);
                if bits.intersects(effect) && effect.bits() & !row.builtins != 0 {
                    let name = [
                        "console", "fs_read", "fs_write", "net", "process", "other_io",
                    ]
                    .into_iter()
                    .find(|name| builtin(name) == Some(effect))
                    .unwrap_or("I/O");
                    path_key = Some(PathKey::Runtime(effect.bits()));
                    violation = Some((name.into(), summary.witness(effect)));
                    break;
                }
            }
            if bits.is_empty()
                && summary.effects().intersects(E::MAY_IO)
                && row.builtins & E::IO_OTHER.bits() == 0
            {
                path_key = Some(PathKey::Runtime(E::MAY_IO.bits()));
                violation = Some(("unknown I/O".into(), summary.witness(E::MAY_IO)));
            }
        }
        for (atom, witness) in summary.interaction_atoms() {
            let forbidden = match atom {
                InteractionAtom::Unknown => true,
                InteractionAtom::Marker(name) if positive => {
                    !row.markers.contains(&name.to_string())
                }
                InteractionAtom::Marker(name) => {
                    contract.kind == EffectContractKind::Pure
                        || row.markers.contains(&name.to_string())
                }
                InteractionAtom::Parameter(_, index) => !row.parameters.contains(index),
            };
            if forbidden {
                path_key = Some(PathKey::Interaction(atom.clone()));
                violation = Some((
                    match atom {
                        InteractionAtom::Marker(name) => name.to_string(),
                        _ => "unknown interaction".into(),
                    },
                    witness.as_ref(),
                ));
                break;
            }
        }
        if let Some((effect, witness)) = violation {
            let owner = witness.and_then(EffectWitness::contract_owner);
            let mut diagnostic = Diagnostic::new(Severity::Error, ErrorCode::E2610,
                format!("effect contract `{}` is violated by `{effect}` in `{display_id}`", contract.display_name()))
                .with_label(Label::primary(contract.span, "interaction contract declared here"))
                .with_contract_owner(self.interaction_source_owner(id))
                .with_help("`uses` bounds external interactions and named effects; it does not promise no panic, allocation or waiting");
            if let Some(target) = owner {
                let next = path_key.map(|key| {
                    paths.entry(key.clone()).or_insert_with(|| {
                        super::effect_contracts::witness_paths_by(
                            graph,
                            facts,
                            |summary| match &key {
                                PathKey::Runtime(bits) => summary.witness(
                                    crate::semantic::effects::stored_effect_bits(*bits)
                                        .expect("effect bit"),
                                ),
                                PathKey::Interaction(atom) => summary.interaction_witness(atom),
                            },
                            |mask| match &key {
                                PathKey::Runtime(bits) => mask.bits() & bits != 0,
                                PathKey::Interaction(_) => {
                                    mask.intersects(E::MAY_IO.union(E::IO_CATEGORIES))
                                }
                            },
                        )
                    })
                });
                let mut path = vec![id];
                let mut current = id;
                while current != target {
                    let Some(&(hop, _)) = next.as_ref().and_then(|next| next.get(&current)) else {
                        break;
                    };
                    path.push(hop);
                    current = hop;
                }
                if current != target {
                    path.push(target);
                }
                for node in path
                    .iter()
                    .filter_map(|id| self.interaction_flow_nodes.get(id))
                {
                    diagnostic = diagnostic.with_label(Label::secondary(
                        node.span,
                        format!("possible value of `{}` flows here", node.binding),
                    ));
                }
                diagnostic = diagnostic.with_help(format!(
                    "effect path: {}",
                    path.iter()
                        .map(|id| self.interaction_flow_nodes.get(id).map_or_else(
                            || self.interaction_display_name(*id),
                            |node| format!(
                                "{} (value `{}`)",
                                self.interaction_display_name(node.owner),
                                node.binding
                            )
                        ))
                        .collect::<Vec<_>>()
                        .join(" -> ")
                ));
            } else {
                diagnostic = diagnostic.with_undetermined(true);
            }
            self.push(diagnostic);
        }
        true
    }

    pub(super) fn resolve_interaction_clause(
        &mut self,
        clause: &Arc<EffectClause>,
        params: &[Param],
    ) -> Arc<EffectClause> {
        self.resolve_interaction_clause_kind(clause, params, false)
    }
    pub(super) fn resolve_interaction_clause_kind(
        &mut self,
        clause: &Arc<EffectClause>,
        params: &[Param],
        negative: bool,
    ) -> Arc<EffectClause> {
        if clause.resolved.is_some() || clause.inferred.is_some() {
            return clause.clone();
        }
        self.symbols.interactions_enabled = true;
        let mut row = InteractionRow::default();
        for name in &clause.names {
            if let Some(bit) = builtin(&name.name) {
                row.builtins |= bit.bits();
            } else if let Some(info) = self.symbols.lookup_effect(&name.name) {
                if info.public || info.declaration_span.file_id == name.span.file_id {
                    row.markers.insert(info.canonical.clone());
                } else {
                    self.push_error(
                        ErrorCode::E0402,
                        format!("effect `{}` is private", name.name),
                        name.span,
                        "export the marker with `pub effect name;`",
                    );
                }
            } else {
                let help = if negative {
                    let mut visible: Vec<_> = self.symbols.effects.keys().cloned().collect();
                    visible.sort();
                    visible.dedup();
                    let correction =
                        super::diagnostics::suggest_similar_name(&name.name, visible.iter())
                            .map(|candidate| format!("no_{candidate}"))
                            .unwrap_or_else(|| {
                                crate::parser::decl::closest_effect_contract(&format!(
                                    "no_{}",
                                    name.name
                                ))
                                .to_owned()
                            });
                    format!(
                        "declare or import the marker with `effect name;`; valid built-in effect contracts: {}; did you mean `{correction}`?",
                        crate::parser::decl::EFFECT_CONTRACT_NAMES.join(", ")
                    )
                } else if matches!(
                    name.name.as_str(),
                    "panic" | "alloc" | "block" | "suspend" | "wait"
                ) {
                    "`uses` does not constrain panic, allocation or waiting; use no_panic, no_alloc, no_block, no_suspend or no_wait".to_string()
                } else {
                    let mut visible: Vec<_> = self.symbols.effects.keys().cloned().collect();
                    visible.extend(
                        [
                            "console", "fs_read", "fs_write", "net", "process", "other_io", "io",
                        ]
                        .into_iter()
                        .map(str::to_owned),
                    );
                    visible.sort();
                    visible.dedup();
                    let nearest =
                        super::diagnostics::suggest_similar_name(&name.name, visible.iter());
                    let suggestion = nearest
                        .map(|candidate| format!("; did you mean `{candidate}`?"))
                        .unwrap_or_default();
                    format!(
                        "declare or import the marker with `effect name;`; built-ins: console, fs_read, fs_write, net, process, other_io, io; visible names: {}{suggestion}",
                        visible.join(", ")
                    )
                };
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0102,
                        format!("unknown effect name `{}`", name.name),
                    )
                    .with_label(Label::primary(name.span, "unknown effect"))
                    .with_help(help),
                );
            }
        }
        for name in &clause.callbacks {
            if let Some(index) = params.iter().position(|p| {
                p.name == name.name && matches!(p.ty, Type::Fn(..) | Type::Closure(..))
            }) {
                row.parameters.insert(index as u32);
            } else {
                self.push_error(
                    ErrorCode::E0102,
                    format!(
                        "`{}` is not a callable parameter of this declaration",
                        name.name
                    ),
                    name.span,
                    "write the name of a function-valued parameter after `|`",
                );
            }
        }
        let mut resolved = (**clause).clone();
        resolved.resolved = Some(row);
        Arc::new(resolved)
    }

    pub(super) fn canonical_interaction_contracts(
        &self,
        contracts: &[EffectContract],
        params: &[Param],
    ) -> Vec<EffectContract> {
        contracts
            .iter()
            .map(|contract| {
                let mut contract = contract.clone();
                contract.interaction = contract.interaction.as_ref().map(|clause| {
                    qualify_clause(clause, params, &|name| {
                        self.symbols
                            .lookup_effect(name)
                            .map(|info| info.canonical.clone())
                    })
                });
                contract
            })
            .collect()
    }

    pub(super) fn resolve_interaction_contracts(
        &mut self,
        contracts: &[EffectContract],
        params: &[Param],
    ) -> Vec<EffectContract> {
        contracts
            .iter()
            .map(|contract| {
                let mut contract = contract.clone();
                contract.interaction = contract.interaction.as_ref().map(|clause| {
                    self.resolve_interaction_clause_kind(
                        clause,
                        params,
                        contract.kind == EffectContractKind::NoNamed,
                    )
                });
                contract
            })
            .collect()
    }

    pub(super) fn interaction_subtype(&self, actual: &Type, expected: &Type) -> bool {
        let expected_type = expected;
        let Some(expected) = expected.effect_bound() else {
            return true;
        };
        if expected.inferred.is_some() {
            return true;
        }
        let Some(actual) = actual.effect_bound() else {
            return false;
        };
        if actual.inferred.is_some() {
            return actual.resolved.as_ref().is_none_or(|row| {
                expected
                    .resolved
                    .as_ref()
                    .is_some_and(|expected| row.is_subset(expected))
            });
        } // Checked at the value-transfer obligation.
        if actual == expected {
            return true;
        }
        match (&actual.resolved, &expected.resolved) {
            (Some(a), Some(e)) => {
                let (Type::Fn(params, _, _) | Type::Closure(params, _, _)) = expected_type else {
                    return false;
                };
                a.instantiated_for(params, &e.parameters).is_subset(e)
            }
            _ => false,
        }
    }

    pub(super) fn has_inferred_interactions(ty: &Type) -> bool {
        let mut pending = vec![ty];
        while let Some(ty) = pending.pop() {
            match ty {
                Type::Fn(params, result, bound) | Type::Closure(params, result, bound) => {
                    if bound.as_ref().is_some_and(|b| b.inferred.is_some()) {
                        return true;
                    }
                    pending.push(result);
                    pending.extend(params);
                }
                Type::Generic(_, args) => pending.extend(args),
                Type::Array(element)
                | Type::FixedArray(element, _)
                | Type::Reference(element, _) => pending.push(element),
                _ => {}
            }
        }
        false
    }

    /// Preserve provenance while choosing the existing representation-preserving
    /// supertype. Origins are facts about possible values, not contravariant
    /// contracts, so they accumulate at every corresponding nested position.
    pub(super) fn join_interaction_types(&self, a: &Type, b: &Type) -> Option<Type> {
        if !self.symbols.interactions_enabled {
            return None;
        }
        let choice = if self.callable_kinds_widen(a, b) {
            Some((b, a))
        } else if self.callable_kinds_widen(b, a) {
            Some((a, b))
        } else {
            None
        };
        if let Some((chosen, other)) = choice {
            let mut joined = chosen.clone();
            let mut pending = vec![(&mut joined, other)];
            while let Some((target, source)) = pending.pop() {
                match (target, source) {
                    (
                        Type::Fn(ap, ar, ab) | Type::Closure(ap, ar, ab),
                        Type::Fn(bp, br, bb) | Type::Closure(bp, br, bb),
                    ) => {
                        if ab.as_ref().is_some_and(|b| b.inferred.is_some())
                            || bb.as_ref().is_some_and(|b| b.inferred.is_some())
                        {
                            *ab = Self::join_interaction_bounds(ab, bb)?;
                        }
                        pending.push((ar, br));
                        pending.extend(ap.iter_mut().zip(bp));
                    }
                    (Type::Generic(_, a), Type::Generic(_, b)) => {
                        pending.extend(a.iter_mut().zip(b));
                    }
                    (Type::Array(a), Type::Array(b))
                    | (Type::FixedArray(a, _), Type::FixedArray(b, _))
                    | (Type::Reference(a, _), Type::Reference(b, _)) => pending.push((a, b)),
                    _ => {}
                }
            }
            return Some(joined);
        }
        // Incomparable declared bounds may join only at the outer callable:
        // never invent a meet for differing higher-order parameter contracts.
        let (
            Type::Fn(ap, ar, ab) | Type::Closure(ap, ar, ab),
            Type::Fn(bp, br, bb) | Type::Closure(bp, br, bb),
        ) = (a, b)
        else {
            return None;
        };
        if ap != bp || ar != br {
            return None;
        }
        let bound = Self::join_interaction_bounds(ab, bb)?;
        Some(if matches!(a, Type::Fn(..)) && matches!(b, Type::Fn(..)) {
            Type::Fn(ap.clone(), ar.clone(), bound)
        } else {
            Type::Closure(ap.clone(), ar.clone(), bound)
        })
    }

    fn join_interaction_bounds(
        a: &Option<Arc<EffectClause>>,
        b: &Option<Arc<EffectClause>>,
    ) -> Option<Option<Arc<EffectClause>>> {
        if let Some(merged) = EffectClause::reconcile_value_bounds(a, b) {
            return Some(merged);
        }
        let (Some(a), Some(b)) = (a, b) else {
            return Some(None);
        };
        let mut clause = (**a).clone();
        if let Some(incoming) = &b.inferred {
            clause
                .inferred
                .get_or_insert_with(Default::default)
                .extend(incoming.iter().copied());
        }
        clause.resolved = match (&a.resolved, &b.resolved) {
            (Some(ar), Some(br))
                if (ar.parameters.is_empty() && br.parameters.is_empty())
                    || clause.inferred.is_some() =>
            {
                Some(ar.union(br))
            }
            (None, row) if a.inferred.is_some() => row.clone(),
            (row, None) if b.inferred.is_some() => row.clone(),
            _ if a == b => a.resolved.clone(),
            _ => return None,
        };
        clause.names.extend(b.names.iter().cloned());
        clause.names.sort_by(|a, b| a.name.cmp(&b.name));
        clause.names.dedup_by(|a, b| a.name == b.name);
        Some(Some(Arc::new(clause)))
    }

    pub(super) fn inferred_interaction(
        &self,
        owner: FunctionId,
        span: Span,
    ) -> Option<Arc<EffectClause>> {
        self.symbols.interactions_enabled.then(|| {
            Arc::new(EffectClause {
                names: Vec::new(),
                callbacks: Vec::new(),
                span,
                resolved: None,
                inferred: Some([owner].into()),
            })
        })
    }
}
