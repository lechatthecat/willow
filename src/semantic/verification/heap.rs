//! Owned frames reuse checked transfer contracts. Object identities are lexical
//! allocation/parameter identities, never ownership graph alias components.
use super::*;
use crate::parser::ast::ExprKind;

pub(super) struct HeapObject {
    pub display_name: String,
    pub lock_kind: Option<String>,
    pub invariant: Option<(serde_json::Value, String)>,
}

#[derive(Clone)]
pub(super) struct HeldLock {
    root: String,
    pub binding: String,
    pub predicate: String,
    span: Span,
}

impl Encoder<'_> {
    pub(super) fn loop_lock_invariant(
        &mut self,
        name: &str,
        old: &Value,
        fresh: &Value,
        gate: &Value,
        span: Span,
    ) -> VerificationResult<Option<Value>> {
        let predicate = self
            .objects
            .get(name)
            .and_then(|o| o.invariant.as_ref())
            .map(|(_, p)| p)
            .or_else(|| {
                self.held_bindings
                    .get(name)
                    .map(|i| &self.held[*i].predicate)
            })
            .cloned();
        let Some(predicate) = predicate else {
            return Ok(None);
        };
        self.guard_at(
            gate,
            format!("({predicate} {})", old.text),
            "lock invariant at loop entry",
            span,
        )?;
        self.node(format!("({predicate} {})", fresh.text), true)
            .map(Some)
    }

    pub(super) fn frame_parameter(
        &mut self,
        p: &Param,
        state: &mut State,
    ) -> VerificationResult<()> {
        if !self.data.mutable_records.contains(&p.ty) {
            return Ok(());
        }
        if !self.heap_mode || !p.sending {
            return Err(Unsupported
                .error("mutable input requires @verified(heap) and checked @sending ownership"));
        }
        let root = format!("$parameter_{}", p.name);
        let value = state
            .env
            .remove(&p.name)
            .expect("parameter has been encoded");
        state.env.insert(root.clone(), value);
        state.refs.insert(p.name.clone(), root.clone());
        self.objects.insert(
            root,
            HeapObject {
                display_name: p.name.clone(),
                lock_kind: None,
                invariant: None,
            },
        );
        self.inferred_frames.insert(format!("sending {}", p.name));
        Ok(())
    }

    pub(super) fn record_new(
        &mut self,
        _c_span: crate::diagnostics::Span,
        _c_id: crate::parser::ast::ExprId,
        c: &NewExpr,
        state: &State,
        gate: &Value,
    ) -> VerificationResult<Value> {
        if !c.type_args.is_empty() {
            return Err(Unsupported.error("generic heap allocation is unsupported"));
        }
        let ty = self.data.bindings.named(_c_span, &c.class_name);
        self.data.check(&ty)?;
        let ctor = self
            .data
            .constructors
            .get(&ty)
            .and_then(|v| v.first())
            .filter(|c| c.memberwise)
            .ok_or_else(|| {
                Unsupported.error("heap proof requires an implicit memberwise constructor")
            })?;
        if c.args.len() != ctor.fields.len() {
            return Err(Unsupported.error("constructor arity mismatch"));
        }
        let fields = ctor.fields.clone();
        let mut values = Vec::with_capacity(fields.len());
        for (arg, (_, ty)) in c.args.iter().zip(fields) {
            if arg.mode != CallArgMode::Value || self.data.mutable_records.contains(&ty) {
                return Err(
                    Unsupported.error("nested or borrowed mutable allocation is unsupported")
                );
            }
            let value = self.expr_expecting(arg, state, gate, Some(&ty))?;
            if value.ty != ty {
                return Err(Unsupported.error("constructor field type mismatch"));
            }
            values.push(value.text);
        }
        self.typed_node(application(&constructor(&ty, 0), &values), &ty)
    }

    pub(super) fn heap_let(&mut self, s: &LetStmt, state: &mut State) -> VerificationResult<bool> {
        if self.held_bindings.contains_key(&s.name) {
            return Err(Unsupported.error("shadowing an active lock binding is unsupported"));
        }
        if !self.heap_mode {
            return Ok(false);
        }
        if let Expr {
            kind: ExprKind::Var { name },
            ..
        } = &s.init
            && let Some(root) = state.refs.get(name).cloned()
        {
            if !self.jumps.is_empty() {
                return Err(Unsupported.error(
                    "heap alias declarations inside loops require an unavailable frame join",
                ));
            }
            if self.objects[&root].lock_kind.is_some() {
                return Err(Unsupported.error("lock handle aliases are unsupported"));
            }
            state.refs.insert(s.name.clone(), root);
            return Ok(true);
        }
        let lock = match &s.init {
            Expr {
                kind: ExprKind::StaticCall { data: c },
                ..
            } if matches!(c.class.as_str(), "Mutex" | "RwLock") && c.method == "new" => Some(c),
            _ => None,
        };
        if let Some(c) = lock {
            if c.spawn.is_some() {
                return Err(Unsupported.error("spawned lock construction is unsupported"));
            }
            if c.args.len() != 1 || c.args[0].mode != CallArgMode::Value || !c.type_args.is_empty()
            {
                return Err(Unsupported.error("lock proof requires a scalar new(value)"));
            }
            let expected = match &s.ty {
                Some(Type::Generic(name, arguments))
                    if name == &c.class && arguments.len() == 1 =>
                {
                    Some(&arguments[0])
                }
                Some(_) => {
                    return Err(Unsupported
                        .error("lock annotation must identify its protected scalar type"));
                }
                None => None,
            };
            let value = self.expr_expecting(&c.args[0], state, &state.alive.clone(), expected)?;
            if expected.is_some_and(|expected| *expected != value.ty) {
                return Err(Unsupported.error("lock payload type mismatch"));
            }
            if value.ty.integer_layout().is_none() && !matches!(value.ty, Type::Bool | Type::Char) {
                return Err(
                    Unsupported.error("lock invariant proof requires a scalar protected value")
                );
            }
            let root = format!("$allocation_{}", s.init.id());
            state.env.insert(root.clone(), value);
            state.refs.insert(s.name.clone(), root.clone());
            self.objects.insert(
                root,
                HeapObject {
                    display_name: s.name.clone(),
                    lock_kind: Some(c.class.clone()),
                    invariant: None,
                },
            );
            self.inferred_frames
                .insert(format!("local {} {}", c.class, s.name));
            return Ok(true);
        }
        if let Expr {
            kind: ExprKind::New { data: c },
            span: _c_span,
            id: _c_id,
            ..
        } = &s.init
            && self
                .data
                .mutable_records
                .contains(&self.data.bindings.named(*_c_span, &c.class_name))
        {
            let value = self.record_new(
                _c_span.to_owned(),
                _c_id.to_owned(),
                c,
                state,
                &state.alive.clone(),
            )?;
            let root = format!("$allocation_{}", s.init.id());
            state.env.insert(root.clone(), value);
            state.refs.insert(s.name.clone(), root.clone());
            self.objects.insert(
                root,
                HeapObject {
                    display_name: s.name.clone(),
                    lock_kind: None,
                    invariant: None,
                },
            );
            self.inferred_frames
                .insert(format!("local object {}", s.name));
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn field_write(
        &mut self,
        s: &FieldAssignStmt,
        state: &mut State,
    ) -> VerificationResult<()> {
        let Expr {
            kind: ExprKind::Var { name },
            ..
        } = &s.object
        else {
            return Err(Unsupported.error("field write requires a known owned frame root"));
        };
        let root = state
            .refs
            .get(name)
            .cloned()
            .ok_or_else(|| Unsupported.error("write outside inferred ownership frame"))?;
        let old = state.env[&root].clone();
        let (index, ty) = self
            .data
            .fields
            .get(&old.ty)
            .and_then(|fields| fields.get(&s.field))
            .cloned()
            .ok_or_else(|| Unsupported.error("unknown frame field"))?;
        let value = self.expr_expecting(&s.value, state, &state.alive.clone(), Some(&ty))?;
        if value.ty != ty {
            return Err(Unsupported.error("field assignment type mismatch"));
        }
        // Pinned Z3's datatype update preserves every other selector without
        // copying all F fields into every one of W writes (O(F + W), not F*W).
        let updated = self.typed_node(
            format!(
                "((_ update-field {}) {} {})",
                selector(&old.ty, 0, index),
                old.text,
                value.text
            ),
            &old.ty,
        )?;
        let merged = self.typed_node(
            format!("(ite {} {} {})", state.alive.text, updated.text, old.text),
            &old.ty,
        )?;
        state.env.insert(root, merged);
        Ok(())
    }

    fn invariant_predicate(
        &mut self,
        root: &str,
        binding: &str,
        clauses: &[Expr],
        ty: &Type,
    ) -> VerificationResult<String> {
        if clauses.is_empty() {
            return self.objects[root]
                .invariant
                .as_ref()
                .map(|(_, f)| f.clone())
                .ok_or_else(|| {
                    Unsupported
                        .error("first acquisition must attach an invariant to the lock value")
                });
        }
        // Invariants are closed over one protected scalar. This excludes
        // mutable captures and relations between independently released locks.
        for clause in clauses {
            for event in AstWalk::new(AstEvent::Expr(clause)) {
                if let AstEvent::Expr(Expr {
                    kind: ExprKind::Var { name },
                    ..
                }) = event
                    && name != binding
                {
                    return Err(Unsupported
                        .error("lock invariant may reference only its protected binding"));
                }
            }
        }
        let canonical = comparison::canonical((binding, clauses));
        if let Some((old, predicate)) = &self.objects[root].invariant {
            if *old != canonical {
                return Err(
                    Unsupported.error("lock invariant or its binder changed between acquisitions")
                );
            }
            return Ok(predicate.clone());
        }
        let predicate = format!(
            "lock_inv_{}_{}",
            self.function_id,
            self.objects.len() + self.heap_definitions.len()
        );
        let mut child =
            Encoder::without_locations(self.function_index, self.functions, self.names, self.data);
        let state = State {
            env: im::HashMap::unit(
                binding.to_owned(),
                Value {
                    text: "locked".into(),
                    boolean: *ty == Type::Bool,
                    ty: ty.clone(),
                },
            ),
            refs: im::HashMap::new(),
            alive: Value::literal("true", true),
            result: Value::literal("0", false),
            returned: Value::literal("false", true),
        };
        let truth = child.clauses(clauses, &state)?;
        let safety = child.safety();
        self.heap_definitions += &child.definition(
            &predicate,
            &format!("(locked {})", sort(ty)?),
            "Bool",
            &format!(
                "(and {safety} {} {})",
                truth.text,
                child.assumptions.join(" ")
            ),
        );
        self.dependencies.extend(child.dependencies);
        self.scoped_nodes += child.nodes.len() + child.scoped_nodes;
        self.objects
            .get_mut(root)
            .expect("known lock object")
            .invariant = Some((canonical, predicate.clone()));
        Ok(predicate)
    }

    pub(super) fn lock_block(
        &mut self,
        s: &LockStmt,
        state: &mut State,
        depth: usize,
    ) -> VerificationResult<()> {
        if s.walk {
            return Err(Unsupported.error("lock walk requires an unsupported shared heap frame"));
        }
        let targets: Vec<_> = std::iter::once((&s.target, &s.binding, s.mode, s.binding_span))
            .chain(
                s.additional
                    .iter()
                    .map(|t| (&t.target, &t.binding, t.mode, t.binding_span)),
            )
            .collect();
        let mut assigned: Vec<Vec<Expr>> = vec![Vec::new(); targets.len()];
        let target_indices: HashMap<_, _> = targets
            .iter()
            .enumerate()
            .map(|(i, (_, name, _, _))| (name.as_str(), i))
            .collect();
        for clause in &s.invariants {
            let names: BTreeSet<_> = AstWalk::new(AstEvent::Expr(clause))
                .filter_map(|e| match e {
                    AstEvent::Expr(Expr {
                        kind: ExprKind::Var { name: n },
                        ..
                    }) => Some(n.as_str()),
                    _ => None,
                })
                .collect();
            let matches: Vec<_> = names
                .iter()
                .filter_map(|name| target_indices.get(name).copied())
                .collect();
            let index = match matches.as_slice() {
                [] if names.is_empty() => 0,
                [i] => *i,
                _ => {
                    return Err(
                        Unsupported.error("group invariants must belong to individual lock values")
                    );
                }
            };
            assigned[index].push(clause.clone());
        }
        let start = self.held.len();
        let mut saved = Vec::new();
        let incoming = state.alive.clone();
        for ((target, binding, mode, span), clauses) in targets.into_iter().zip(assigned) {
            let Expr {
                kind: ExprKind::Var { name },
                ..
            } = target
            else {
                return Err(Unsupported.error("lock target requires a fresh local handle"));
            };
            let root =
                state.refs.get(name).cloned().ok_or_else(|| {
                    Unsupported.error("lock target is outside the inferred frame")
                })?;
            let object = &self.objects[&root];
            if object.lock_kind.as_deref() != Some(mode.lock_type_name())
                || self.held_roots.contains(&root)
                || self.held_bindings.contains_key(binding)
            {
                return Err(
                    Unsupported.error("aliased, nested-identical or incompatible lock target")
                );
            }
            if state.refs.contains_key(binding) {
                return Err(Unsupported.error("lock binder shadows a heap handle"));
            }
            let old = state.env[&root].clone();
            let predicate = self.invariant_predicate(&root, binding, &clauses, &old.ty)?;
            self.guard_at(
                &incoming,
                format!("({predicate} {})", old.text),
                "lock invariant initialization",
                span,
            )?;
            // Forget the contents across acquire; retain only the invariant.
            let fresh = Value {
                text: format!("h{}_{}", self.function_id, self.havoc.len()),
                boolean: old.boolean,
                ty: old.ty.clone(),
            };
            self.havoc.push(fresh.clone());
            self.loop_symbols.insert(
                fresh.text.clone(),
                format!("lock@{}:{}::{binding}", span.line, span.col),
            );
            // Restrict only the continuation, never the initialization VC:
            // globally assuming an impossible invariant would hide its failure.
            let admitted = self.node(
                format!(
                    "(and {} ({predicate} {}))",
                    domain(&fresh.ty, &fresh.text),
                    fresh.text
                ),
                true,
            )?;
            state.alive = self.and(&state.alive.clone(), &admitted)?;
            saved.push((binding.clone(), state.env.insert(binding.clone(), fresh)));
            self.held_roots.insert(root.clone());
            self.held_bindings.insert(binding.clone(), self.held.len());
            self.held.push(HeldLock {
                root,
                binding: binding.clone(),
                predicate,
                span,
            });
        }
        self.block(&s.body, state, depth)?;
        self.check_releases_from(state, "lock invariant on release", start)?;
        let released = self.held.split_off(start);
        for lock in released {
            self.held_roots.remove(&lock.root);
            self.held_bindings.remove(&lock.binding);
            let old = state.env[&lock.root].clone();
            let current = state.env[&lock.binding].clone();
            // Include early-return branches, whose assignments are already gated.
            let value = self.typed_node(
                format!("(ite {} {} {})", incoming.text, current.text, old.text),
                &old.ty,
            )?;
            state.env.insert(lock.root, value);
        }
        for (name, old) in saved {
            if let Some(value) = old {
                state.env.insert(name, value);
            } else {
                state.env.remove(&name);
            }
        }
        Ok(())
    }

    pub(super) fn check_lock_write(
        &mut self,
        name: &str,
        state: &State,
        span: Span,
    ) -> VerificationResult<()> {
        if let Some(lock) = self.held_bindings.get(name).map(|i| &self.held[*i]) {
            self.guard_at(
                &state.alive,
                format!("({} {})", lock.predicate, state.env[name].text),
                "lock invariant before panic/cancellation release",
                span,
            )?;
        }
        Ok(())
    }

    pub(super) fn check_releases(
        &mut self,
        state: &State,
        kind: &'static str,
    ) -> VerificationResult<()> {
        self.check_releases_from(state, kind, 0)
    }

    pub(super) fn check_releases_from(
        &mut self,
        state: &State,
        kind: &'static str,
        start: usize,
    ) -> VerificationResult<()> {
        for index in start..self.held.len() {
            let lock = self.held[index].clone();
            self.guard_at(
                &state.alive,
                format!("({} {})", lock.predicate, state.env[&lock.binding].text),
                kind,
                lock.span,
            )?;
        }
        Ok(())
    }
}
