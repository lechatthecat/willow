use super::*;

impl<'a> ReceiverResolver<'a, '_> {
    fn captured_write(
        &mut self,
        receiver: &'a Arc<Receiver>,
        invocation: &Invocation,
        span: Span,
        effect: &mut Effect,
        written: &mut Option<Witnesses>,
    ) {
        // Lambda bodies have separate storage equations. A captured
        // write still requires a capability on the enclosing call.
        if !self.payloads.writes.contains_key(&span) {
            let name = if let Invocation::Write(name, _) = invocation {
                name.as_str()
            } else {
                "[]"
            };
            effect.write.get_or_insert_with(|| (name.into(), span));
            record_write(written, self.formal(receiver), name, span);
        }
    }
}

impl Effect {
    fn finish_writes(&mut self, written: Option<Witnesses>) {
        if self.write.is_some() {
            if written.as_ref().is_some_and(|w| w.is_empty()) {
                self.write = None;
            }
            self.written_inputs = written;
        }
    }
}

impl PartialEq for Raw {
    fn eq(&self, other: &Self) -> bool {
        if self.effect != other.effect
            || self.payloads != other.payloads
            || self.calls != other.calls
            || self.receivers.len() != other.receivers.len()
        {
            return false;
        }
        let mut pending = Vec::new();
        for ((a, am), (b, bm)) in self.receivers.iter().zip(&other.receivers) {
            if am != bm {
                return false;
            }
            pending.push((a, b));
        }
        let mut seen = std::collections::HashSet::new();
        while let Some((a, b)) = pending.pop() {
            if !seen.insert((Arc::as_ptr(a), Arc::as_ptr(b))) {
                continue;
            }
            match (a.as_ref(), b.as_ref()) {
                (Receiver::Unknown, Receiver::Unknown) => {}
                (Receiver::Local(a, ta, pa), Receiver::Local(b, tb, pb)) if a == b && ta == tb => {
                    pending.push((pa, pb))
                }
                (Receiver::Choice(a), Receiver::Choice(b)) if a.len() == b.len() => {
                    pending.extend(a.iter().zip(b))
                }
                (Receiver::Variant(a, x, p, l), Receiver::Variant(b, y, q, r))
                    if a == b && x == y && l.len() == r.len() =>
                {
                    match (p, q) {
                        (Some(p), Some(q)) => pending.push((p, q)),
                        (None, None) => {}
                        _ => return false,
                    }
                    pending.extend(l.iter().zip(r));
                }
                (Receiver::Function(a, x), Receiver::Function(b, y))
                    if a == b && x.len() == y.len() =>
                {
                    pending.extend(x.iter().zip(y))
                }
                (Receiver::Parameter(a), Receiver::Parameter(b)) if a == b => {}
                (Receiver::Declared(a), Receiver::Declared(b)) if a == b => {}
                (Receiver::Spawn(a), Receiver::Spawn(b))
                | (Receiver::Literal(a), Receiver::Literal(b))
                | (Receiver::SomeValue(a), Receiver::SomeValue(b))
                | (Receiver::Element(a), Receiver::Element(b)) => pending.push((a, b)),
                (Receiver::Protected(m, a), Receiver::Protected(n, b)) if m == n => {
                    pending.push((a, b))
                }
                (Receiver::Transform(a, af, x), Receiver::Transform(b, bf, y)) if af == bf => {
                    pending.push((a, b));
                    match (x.get(), y.get()) {
                        (Some(x), Some(y)) => pending.push((x, y)),
                        (None, None) => {}
                        _ => return false,
                    }
                }
                (Receiver::MethodResult(a, af, x), Receiver::MethodResult(b, bf, y))
                    if af == bf && x.len() == y.len() =>
                {
                    pending.push((a, b));
                    pending.extend(x.iter().zip(y));
                }
                (Receiver::CallbackInput(a, af), Receiver::CallbackInput(b, bf))
                | (Receiver::Field(a, af), Receiver::Field(b, bf))
                    if af == bf =>
                {
                    pending.push((a, b))
                }
                (Receiver::Payload(a, av, ai), Receiver::Payload(b, bv, bi))
                    if av == bv && ai == bi =>
                {
                    pending.push((a, b))
                }
                _ => return false,
            }
        }
        true
    }
}

impl Eq for Raw {}

// Call discovery and payload flow share only these results, not traversal
// temporaries. Keep their native frames and scratch allocations disjoint.
struct CollectedCalls {
    targets: HashMap<ExprId, String>,
    static_stores: Vec<Span>,
}

impl Raw {
    pub(super) fn direct_call(
        &mut self,
        span: Span,
        name: String,
        args: &[CallArg],
        paths: &HashMap<ExprId, Arc<Receiver>>,
    ) {
        let id = self.calls.len();
        self.calls.push((None, name, span));
        // The same symbolic path describes a direct argument, local alias,
        // or projected value. Only resolved output calls consume this edge.
        for arg in args {
            let path = paths
                .get(&arg.expr.id())
                .cloned()
                .unwrap_or_else(|| Arc::new(Receiver::Unknown));
            self.receivers.push((path, Invocation::Display(id)));
        }
    }

    pub(super) fn constructor(
        &mut self,
        id: ExprId,
        name: String,
        args: &[CallArg],
        paths: &HashMap<ExprId, Arc<Receiver>>,
    ) {
        for arg in args {
            let actual = paths
                .get(&arg.expr.id())
                .cloned()
                .unwrap_or_else(|| Arc::new(Receiver::Unknown));
            self.receivers.push((actual, Invocation::MethodArgument));
        }
        self.receivers
            .push((paths[&id].clone(), Invocation::Construct(name)));
    }

    pub(crate) fn collect(body: &Block) -> Self {
        let mut raw = Self::default();
        raw.collect_body(body);
        raw
    }

    // Fill a fresh slot directly so collection need not return another large
    // Raw value through every caller's native frame.
    pub(super) fn collect_body(&mut self, body: &Block) {
        let (assigned, indexed) = reassigned_bindings(body);
        let receivers = receiver_paths(body, &assigned, self);
        let calls = self.collect_calls(body, &assigned, &receivers);
        returns::collect(body, &assigned, indexed, &receivers, calls.targets, self);
        self.effect.unknown |= calls
            .static_stores
            .iter()
            .any(|span| !self.payloads.writes.contains_key(span));
    }

    fn collect_calls(
        &mut self,
        body: &Block,
        assigned: &std::collections::HashSet<Span>,
        receiver_types: &HashMap<ExprId, Arc<Receiver>>,
    ) -> CollectedCalls {
        let raw = self;
        // Reassigned bindings cannot prove a stable receiver across branches or loops.
        let mut aliases = super::super::scopes::Scopes::with_frame([
            ("self".to_owned(), Some(Alias::Receiver("self"))),
            ("super".to_owned(), Some(Alias::Receiver("super"))),
        ]);
        let mut initializers = Vec::new();
        let mut static_stores = Vec::new();
        let mut targets = HashMap::new();
        for event in AstWalk::new(AstEvent::Block(body)) {
            match event {
                AstEvent::EnterScope => aliases.push(),
                AstEvent::ExitScope => aliases.pop(),
                AstEvent::Bind(name) => aliases.insert(name.to_owned(), None),
                AstEvent::Stmt(Stmt::Let(binding)) => {
                    let receiver = match &binding.init.kind {
                        ExprKind::Var { name } => {
                            let prior = aliases
                                .get(name)
                                .copied()
                                .unwrap_or(Some(Alias::Named(name.as_str())));
                            // Dispatch through an unstable alias of self or super
                            // cannot assume the original implementation family.
                            if assigned.contains(&binding.span) {
                                prior
                                    .filter(|r| matches!(*r, Alias::Receiver(_) | Alias::Rebound))
                                    .map(|_| Alias::Rebound)
                            } else {
                                prior
                            }
                        }
                        ExprKind::Lambda { .. } if !assigned.contains(&binding.span) => {
                            Some(Alias::Closure)
                        }
                        _ => None,
                    };
                    initializers.push(receiver);
                }
                AstEvent::ExitStmt(Stmt::Let(binding)) => aliases.insert(
                    binding.name.clone(),
                    initializers.pop().expect("entered initializer"),
                ),
                AstEvent::Stmt(Stmt::FieldAssign(s)) => {
                    raw.receivers.push((
                        receiver_types
                            .get(&s.object.id())
                            .cloned()
                            .unwrap_or_else(|| Arc::new(Receiver::Unknown)),
                        Invocation::Write(s.field.clone(), s.span),
                    ));
                }
                AstEvent::Stmt(Stmt::IndexAssign(s)) => {
                    raw.receivers.push((
                        receiver_types
                            .get(&s.array.id())
                            .cloned()
                            .unwrap_or_else(|| Arc::new(Receiver::Unknown)),
                        Invocation::IndexWrite(s.span),
                    ));
                }

                AstEvent::Stmt(Stmt::StaticFieldAssign(a)) => static_stores.push(a.span),
                AstEvent::Stmt(Stmt::SuperInit(init)) => {
                    raw.direct_call(init.span, "init".to_owned(), &init.args, receiver_types);
                    raw.calls.last_mut().expect("recorded super constructor").0 =
                        Some(SUPER_CONSTRUCTOR.to_owned());
                }
                AstEvent::Expr(expr) => match &expr.kind {
                    ExprKind::MethodCall { data } => {
                        // Resolved calls propagate their actual write/store
                        // effects below. A mutable argument alone does not make
                        // unrelated inputs opaque. Spawning transfers ownership but
                        // does not make a resolved callee's writes unknown.
                        raw.effect.payload_transfers |= data.spawn.is_some();
                        let alias = if let ExprKind::Var { name } = &data.object.kind {
                            aliases.get(name).copied().flatten()
                        } else {
                            None
                        };
                        if alias == Some(Alias::Rebound) {
                            raw.effect.unknown = true;
                        } else if let Some(Alias::Receiver(receiver)) = alias {
                            raw.direct_call(
                                expr.span(),
                                data.method.as_str().to_owned(),
                                &data.args,
                                receiver_types,
                            );
                            raw.calls.last_mut().expect("recorded method call").0 =
                                Some(receiver.to_owned());
                        } else if let Some(path) = receiver_types.get(&data.object.id()) {
                            for arg in &data.args {
                                let actual = if data.method.as_str() == "sort_by"
                                    && let ExprKind::Var { name } = &arg.expr.kind
                                    && let Some(Some(Alias::Named(n))) = aliases.get(name)
                                {
                                    Arc::new(Receiver::Parameter((*n).to_owned()))
                                } else {
                                    receiver_types
                                        .get(&arg.expr.id())
                                        .cloned()
                                        .unwrap_or_else(|| Arc::new(Receiver::Unknown))
                                };
                                raw.receivers.push((actual, Invocation::MethodArgument));
                            }
                            raw.receivers.push((
                                path.clone(),
                                Invocation::Method(data.method.clone(), expr.span()),
                            ));
                        } else {
                            raw.effect.unknown = true;
                        }
                    }
                    ExprKind::Call { data } => {
                        raw.effect.payload_transfers |= data.spawn.is_some();
                        if aliases.get(&data.callee).copied().flatten() == Some(Alias::Closure)
                            && data.args.iter().any(|a| {
                                matches!(
                                    a.mode,
                                    CallArgMode::Reference {
                                        mut_span: Some(_),
                                        ..
                                    }
                                )
                            })
                        {
                            raw.effect.unknown = true;
                        }
                        match aliases.get(&data.callee) {
                            Some(Some(Alias::Closure)) => {}
                            Some(Some(Alias::Named(target))) => {
                                targets.insert(expr.id(), (*target).to_owned());
                                raw.direct_call(
                                    expr.span(),
                                    (*target).to_owned(),
                                    &data.args,
                                    receiver_types,
                                );
                            }
                            Some(_) => {
                                raw.effect.invokes = true;
                                raw.effect.may_external = true;
                            }
                            None => raw.direct_call(
                                expr.span(),
                                data.callee.clone(),
                                &data.args,
                                receiver_types,
                            ),
                        }
                    }
                    ExprKind::StaticCall { data } => {
                        raw.effect.unknown |= data.spawn.is_some();
                        raw.direct_call(
                            expr.span(),
                            format!("{}::{}", data.class, data.method),
                            &data.args,
                            receiver_types,
                        );
                    }
                    ExprKind::New { data } => {
                        raw.constructor(
                            expr.id(),
                            data.class_name.clone(),
                            &data.args,
                            receiver_types,
                        );
                    }
                    ExprKind::StaticField { .. } => raw.effect.may_external = true,
                    _ => {}
                },
                _ => {}
            }
        }
        CollectedCalls {
            targets,
            static_stores,
        }
    }
}

impl std::ops::Deref for View<'_> {
    type Target = Type;
    fn deref(&self) -> &Type {
        match self {
            Self::Source(ty, _) => ty,
            Self::Built(node) => &node.0,
        }
    }
}

impl<'a> View<'a> {
    pub(super) fn intrinsic_identity(
        &self,
        method: super::super::intrinsics::MethodName,
    ) -> Option<super::super::intrinsics::Intrinsic> {
        // Built views keep children separately to share nested types. The
        // operation catalog needs the shallow arity, not cloned payload types.
        if let Self::Built(node) = self
            && let Type::Generic(name, args) = &node.0
            && args.len() != node.1.len()
        {
            return method
                .intrinsic_identity(&Type::Generic(name.clone(), vec![Type::Void; node.1.len()]));
        }
        method.intrinsic_identity(self)
    }

    pub(super) fn file(&self) -> FileId {
        match self {
            Self::Source(_, file) => *file,
            Self::Built(node) => node.2,
        }
    }
    pub(super) fn built(head: Type, args: Vec<Self>, file: FileId) -> Self {
        #[cfg(test)]
        {
            TYPE_NODES.set(TYPE_NODES.get() + 1);
            CHILD_SLOTS.set(CHILD_SLOTS.get() + args.len());
        }
        Self::Built(std::rc::Rc::new((head, args, file)))
    }

    // Catalog results have a fixed, bounded shape. Keep their nominal children
    // in the same shared representation used for source-backed types.
    pub(super) fn catalog(mut ty: Type, file: FileId) -> Self {
        let children = match &mut ty {
            Type::Generic(_, args) => std::mem::take(args),
            Type::Array(child) | Type::FixedArray(child, _) => {
                vec![std::mem::replace(child.as_mut(), Type::Void)]
            }
            _ => Vec::new(),
        };
        let children = children
            .into_iter()
            .map(|ty| Self::catalog(ty, file))
            .collect();
        Self::built(ty, children, file)
    }

    pub(super) fn generic(name: &str, args: Vec<Self>, file: FileId) -> Self {
        Self::built(Type::Generic(name.into(), Vec::new()), args, file)
    }

    pub(super) fn child(&self, index: usize) -> Option<Self> {
        match self {
            Self::Built(node) => node.1.get(index).cloned(),
            Self::Source(Type::Generic(_, args), file) => {
                args.get(index).map(|t| Self::Source(t, *file))
            }
            Self::Source(Type::Fn(_, result, _) | Type::Closure(_, result, _), file)
                if index == 0 =>
            {
                Some(Self::Source(result, *file))
            }
            Self::Source(Type::Array(t) | Type::FixedArray(t, _), file) if index == 0 => {
                Some(Self::Source(t, *file))
            }
            _ => None,
        }
    }

    pub(super) fn substitute(
        &self,
        ty: &'a Type,
        bindings: &HashMap<&str, usize>,
        file: FileId,
    ) -> Option<Self> {
        #[cfg(test)]
        SUBSTITUTIONS.set(SUBSTITUTIONS.get() + 1);
        match ty {
            Type::Named(n) if let Some(i) = bindings.get(n.as_str()) => self.child(*i),
            Type::Generic(n, args) => Some(Self::generic(
                n,
                args.iter()
                    .map(|t| self.substitute(t, bindings, file))
                    .collect::<Option<_>>()?,
                file,
            )),
            Type::Array(t) => Some(Self::generic(
                "Array",
                vec![self.substitute(t, bindings, file)?],
                file,
            )),
            Type::FixedArray(t, len) => Some(Self::built(
                Type::FixedArray(Box::new(Type::Void), *len),
                vec![self.substitute(t, bindings, file)?],
                file,
            )),
            _ => Some(Self::Source(ty, file)),
        }
    }
}

impl Declarations<'_> {
    pub(super) fn builtin_constructor(
        &self,
        file: FileId,
        owner: &str,
        method: &str,
    ) -> Option<super::super::builtin_constructors::BuiltinConstructor> {
        use super::super::builtin_constructors::BuiltinConstructor;
        if self.class_names.lookup(file, owner).is_some()
            || self.enum_names.lookup(file, owner).is_some()
        {
            return None;
        }
        BuiltinConstructor::lookup(
            super::super::builtin_types::BuiltinTypeId::from_name(owner),
            method,
        )
    }
    pub(super) fn builtin_variant(&self, file: FileId, owner: &str, variant: &str) -> bool {
        matches!(
            (owner, variant),
            ("Option", "Some") | ("Result", "Ok" | "Err")
        ) && self.enum_names.lookup(file, owner).is_none()
            && self.class_names.lookup(file, owner).is_none()
    }
    pub(super) fn collection(&self, file: FileId, owner: &str) -> Option<&'static str> {
        if let Some(id) = self.class_names.lookup(file, owner) {
            return matches!(self.classes[id].abi_storage, Some(Type::Array(_))).then_some("Array");
        }
        let name = if let Some((module, item)) = owner.rsplit_once("::") {
            if module != "std::collections"
                && self.class_names.import_path(file, module) != Some("std::collections")
            {
                return None;
            }
            item
        } else if matches!(owner, "Array" | "Map")
            && self.class_names.import_path(file, owner).is_none()
            && self.class_names.import_path(file, "collections") == Some("std::collections")
        {
            owner
        } else {
            self.class_names
                .import_path(file, owner)?
                .strip_prefix("std::collections::")?
        };
        match name {
            "Array" => Some("Array"),
            "Map" => Some("Map"),
            "FrozenArray" => Some("FrozenArray"),
            "FrozenMap" => Some("FrozenMap"),
            _ => None,
        }
    }
}

impl CallGraph<'_> {
    pub(super) fn family(&mut self, owner: &str, method: &str, direct: bool) -> usize {
        family_node(
            (owner, method, direct),
            self.hierarchy,
            self.methods,
            self.families,
            self.facts,
            self.reverse,
        )
    }

    pub(super) fn link(
        &mut self,
        callee: usize,
        caller: usize,
        span: Option<Span>,
        inputs: Actuals,
    ) {
        self.bindings
            .insert((callee, self.reverse[callee].len()), (inputs, span));
        self.reverse[callee].push(caller);
    }

    pub(super) fn link_comparator<'a>(
        &mut self,
        caller: usize,
        resolver: &mut ReceiverResolver<'a, '_>,
        receiver: &'a Arc<Receiver>,
        callback: Option<&Arc<Receiver>>,
        (pos, span): (usize, Span),
        effect: &mut Effect,
    ) {
        // A comparator can observe both elements, but never the
        // array itself. Bind its two formals to possible elements.
        let cmp = callback.and_then(|v| match v.as_ref() {
            Receiver::Parameter(n) if !resolver.params.contains_key(n.as_str()) => {
                resolver.decls.function_names.lookup(resolver.file, n)
            }
            _ => None,
        });
        let node = resolver.payloads.comparator_element(pos, span);
        if let Some(c) = cmp {
            let origin = resolver.formal(receiver);
            self.link(
                c,
                caller,
                None,
                vec![(origin.clone(), None, node), (origin, None, node)],
            );
        } else if node.is_none() {
            effect.unknown = true;
        }
    }

    pub(super) fn direct_calls<'a>(
        &mut self,
        caller: usize,
        class: Option<usize>,
        raw: &'a Raw,
        resolver: &mut ReceiverResolver<'a, '_>,
        effect: &mut Effect,
    ) -> Vec<bool> {
        let decls = resolver.decls;
        // The same symbolic actuals used for display also bind formal
        // write effects. Dispatch-only edges keep the identity mapping.
        let mut actuals = vec![Vec::new(); raw.calls.len()];
        for (pos, (path, inv)) in raw.receivers.iter().enumerate() {
            if let Invocation::Display(id) = inv {
                actuals[*id].push((
                    resolver.formal(path),
                    matches!(path.as_ref(), Receiver::Parameter(_)).then(Vec::new),
                    resolver.payloads.actuals.get(&pos).copied(),
                ));
            }
        }
        let mut output_calls = vec![false; raw.calls.len()];
        for (id, (receiver, name, span)) in raw.calls.iter().enumerate() {
            if let Some(receiver) = receiver {
                actuals[id].push((
                    resolver.params.get("self").map(|p| vec![p.0]),
                    Some(Vec::new()),
                    None,
                ));
                if receiver == SUPER_CONSTRUCTOR {
                    let base = class.and_then(|id| decls.classes[id].base_class.as_ref());
                    let inputs = std::mem::take(&mut actuals[id]);
                    if let Some(base) = base {
                        let base = base.spelling();
                        self.link_constructor(caller, resolver, &base, Some(*span), inputs, effect);
                    } else {
                        effect.unknown = true;
                    }
                    continue;
                }
                let owner = class.map(|id| id.to_string());
                let owner = owner.as_deref().and_then(|owner| {
                    if receiver == "super" {
                        self.hierarchy.base_of(owner)
                    } else {
                        Some(owner)
                    }
                });
                let owner = owner.map(str::to_owned);
                if let Some(owner) = owner {
                    let family = self.family(&owner, name, receiver == "super");
                    resolver.payloads.observers.push(family);
                    self.link(
                        family,
                        caller,
                        Some(*span),
                        std::mem::take(&mut actuals[id]),
                    );
                } else {
                    effect.unknown = true;
                }
            } else if resolver.params.contains_key(name.as_str()) {
                effect.invokes = true;
                effect.may_external = true;
            } else if let Some(callee) = decls.function_names.lookup(resolver.file, name) {
                self.link(
                    callee,
                    caller,
                    Some(*span),
                    std::mem::take(&mut actuals[id]),
                );
            } else if output_call(&decls.function_names, resolver.file, name) {
                output_calls[id] = true;
            } else if FreeBuiltin::from_name(name).is_some_and(FreeBuiltin::storage_independent)
                || matches!(
                    name.as_str(),
                    "format" | "Some" | "Ok" | "Err" | "panic" | "recover" | "join"
                )
            {
                // Formatting and wrapping an Option do not mutate arguments.
            } else if let Some((owner, method)) = name.rsplit_once("::") {
                if decls
                    .builtin_constructor(resolver.file, owner, method)
                    .is_some()
                    || decls.collection(resolver.file, owner).is_some_and(|owner| {
                        crate::stdlib_schema::collection_allocation(owner, method).is_some()
                    })
                    || decls.enum_names.lookup(resolver.file, owner).is_some()
                    || matches!(
                        (owner, method),
                        ("Option", "Some") | ("Result", "Ok" | "Err")
                    )
                {
                    continue;
                }
                if let Some(class) = decls.class_names.lookup(resolver.file, owner) {
                    let family = self.family(&class.to_string(), method, true);
                    self.link(
                        family,
                        caller,
                        Some(*span),
                        std::mem::take(&mut actuals[id]),
                    );
                } else {
                    effect.unknown = true;
                }
            } else {
                effect.unknown = true;
            }
        }

        output_calls
    }

    pub(super) fn link_constructor(
        &mut self,
        caller: usize,
        resolver: &ReceiverResolver<'_, '_>,
        name: &str,
        span: Option<Span>,
        inputs: Actuals,
        effect: &mut Effect,
    ) {
        let decls = resolver.decls;
        if let Some(c) = decls.class_names.lookup(resolver.file, name) {
            if let Some(&callee) = self.constructors.get(&c) {
                self.link(callee, caller, span, inputs);
            } else {
                // Memberwise construction only installs the supplied fields,
                // including inherited fields. It executes no inherited body:
                // constructors are not inherited, and declaration checking
                // rejects a missing initializer when the base declares one.
                effect.unknown |= !decls.classes[c].constructors.is_empty();
            }
        } else {
            effect.unknown = true;
        }
    }

    pub(super) fn propagate_error<'a>(
        &mut self,
        caller: usize,
        resolver: &mut ReceiverResolver<'a, '_>,
        receiver: &'a Arc<Receiver>,
        ty: &View<'_>,
        (node, base): (usize, usize),
        storage_result: Option<&Type>,
    ) {
        use super::super::builtin_types::{self, BuiltinTypeId as B};
        // A checked change of named error declaration dispatches Into.
        // Aliases of the same declaration propagate the original payload.
        let names = &resolver.decls.class_names;
        let conversion = ty.child(1).and_then(|source| {
            let Type::Named(name) = &*source else {
                return None;
            };
            let class = names.lookup(source.file(), name)?;
            let result = resolver
                .payloads
                .propagation_return(node, storage_result?)?;
            let (_, target) = builtin_types::binary_args(result, B::Result)?;
            if *target == Type::Void
                || matches!(target,Type::Named(n) if names.lookup(resolver.file,n)==Some(class))
            {
                return None;
            }
            Some(self.family(&class.to_string(), "into", false))
        });
        let input = resolver.payloads.error_exit(node, base, conversion);
        if let Some(callee) = conversion {
            self.link(
                callee,
                caller,
                None,
                vec![(resolver.formal(receiver), None, Some(input))],
            );
        }
    }

    pub(super) fn resolve<'a>(
        &mut self,
        caller: usize,
        class: Option<usize>,
        raw: &'a mut Raw,
        resolver: &mut ReceiverResolver<'a, '_>,
        effect: &mut Effect,
        storage_result: Option<&Type>,
    ) {
        let carries_storage = storage_result.is_some();
        let decls = resolver.decls;
        let mut written = Some(Witnesses::new());
        for (p, inv) in &raw.receivers {
            if let Invocation::Update(span) = inv {
                resolver.updates.entry(*span).or_default().push(p);
            }
        }
        let output_calls = self.direct_calls(caller, class, raw, resolver, effect);
        let mut display_indices = vec![0usize; output_calls.len()];
        let mut callback = None;
        let mut arguments = Vec::new();
        for (pos, (receiver, invocation)) in raw.receivers.iter().enumerate() {
            let method = match invocation {
                Invocation::MethodArgument => {
                    callback = Some(receiver);
                    arguments.push((
                        resolver.formal(receiver),
                        matches!(receiver.as_ref(), Receiver::Parameter(_)).then(Vec::new),
                        resolver.payloads.actuals.get(&pos).copied(),
                    ));
                    continue;
                }
                Invocation::Construct(name) => {
                    self.link_constructor(
                        caller,
                        resolver,
                        name,
                        None,
                        std::mem::take(&mut arguments),
                        effect,
                    );
                    continue;
                }
                Invocation::IndexWrite(span) | Invocation::Write(_, span) => {
                    resolver.captured_write(receiver, invocation, *span, effect, &mut written);
                    continue;
                }
                Invocation::Update(_) => continue,
                Invocation::Producer {
                    method,
                    kind,
                    node,
                    args,
                    direct,
                } => {
                    let ty = resolver.resolve(receiver);
                    if *direct
                        && let Some(ty) = &ty
                        && let Type::Named(n) = &**ty
                        && decls.collection(ty.file(), n).is_some()
                    {
                        continue;
                    }
                    if ty.as_ref().is_some_and(|ty| {
                        resolver.record_storage_intrinsic(ty, method, *kind, *node, args)
                    }) {
                        continue;
                    }
                    if !carries_storage {
                        continue;
                    }
                    let reader = ty
                        .as_ref()
                        .is_some_and(|t| resolver.builtin_reader(t, method));
                    if let Some(ref ty) = ty
                        && (reader || resolver.builtin_mutator(ty, method))
                    {
                        use super::super::builtin_types::{self, BuiltinTypeId as B};
                        if method == "?"
                            && builtin_types::is(ty, B::Result)
                            && let Some(&base) = args.last()
                        {
                            self.propagate_error(
                                caller,
                                resolver,
                                receiver,
                                ty,
                                (*node, base),
                                storage_result,
                            );
                        }
                        returns::builtin_result(
                            &mut resolver.payloads,
                            *node,
                            method,
                            args,
                            ty,
                            reader,
                        );
                    } else if let Some(owner) = ty
                        .as_ref()
                        .and_then(|ty| resolver.owner(ty, &decls.interface_names))
                    {
                        let family = self.family(&owner, method, *direct);
                        returns::producer(&mut resolver.payloads, *node, args.clone(), family);
                    } else if !*direct {
                        resolver.payloads.opaque = true;
                    }
                    continue;
                }
                Invocation::Method(name, _) => name.as_str(),
                Invocation::Callable(call) => {
                    if let Some(ty) = resolver.resolve(receiver) {
                        resolver.payloads.erase_scalar_arguments(*call, &ty);
                    }
                    continue;
                }
                Invocation::ScalarResult(_)
                | Invocation::Projection { .. }
                | Invocation::PayloadLeaf(_) => {
                    if carries_storage || resolver.payloads.returned_leaf(invocation) {
                        returns::check_path(resolver, receiver, invocation);
                    }
                    continue;
                }
                Invocation::Display(id) if output_calls[*id] => {
                    display_indices[*id] += 1;
                    "to_string"
                }
                Invocation::Display(_) => continue,
            };
            let mut inputs = std::mem::take(&mut arguments);
            let ty = resolver.resolve(receiver);
            if let Invocation::Method(name, span) = invocation
                && let Some(t) = &ty
                && resolver.builtin_mutator(t, method)
            {
                // A local literal owns only its outer storage. Its elements
                // remain possible aliases for projected writes and display.
                if method == "sort_by" {
                    self.link_comparator(
                        caller,
                        resolver,
                        receiver,
                        callback,
                        (pos, *span),
                        effect,
                    );
                }
                let local = resolver.local_collection(receiver);
                if resolver.payloads.collection_write(
                    *span,
                    name,
                    super::super::builtin_types::is(
                        t,
                        super::super::builtin_types::BuiltinTypeId::Map,
                    ),
                    local,
                ) || local
                {
                    continue;
                }
                // A mutation through an unmodelled receiver still requires
                // a deep capability, including a projected Array field.
                if !resolver
                    .formal(receiver)
                    .as_ref()
                    .is_some_and(Vec::is_empty)
                {
                    effect.unknown = true;
                }
                continue;
            }
            let kind = match invocation {
                Invocation::Method(name, _) => Some(name.kind()),
                _ => None,
            };
            if resolver.shared_operation(ty.as_ref(), method, kind) {
                continue;
            }
            if let Some(owner) = ty
                .as_ref()
                .and_then(|ty| resolver.owner(ty, &decls.interface_names))
            {
                let family = self.family(&owner, method, false);
                if let Invocation::Display(id) = invocation {
                    resolver
                        .payloads
                        .display(raw.calls[*id].2, display_indices[*id] - 1, family);
                }
                inputs.push((
                    resolver.formal(receiver),
                    matches!(receiver.as_ref(), Receiver::Parameter(_)).then(Vec::new),
                    resolver.payloads.actuals.get(&pos).copied(),
                ));
                let span = if let Invocation::Method(_, span) = invocation {
                    Some(*span)
                } else {
                    None
                };
                self.link(family, caller, span, inputs);
            } else {
                effect.unknown = true;
                // Unresolved operations cannot be omitted by a complete
                // ordered proof requested by an unrelated operation.
                resolver.payloads.opaque = true;
            }
        }
        effect.finish_writes(written);
    }
}

impl Ord for Path {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let (mut a, mut b) = (self, other);
        while let (Some(x), Some(y)) = (&a.0, &b.0) {
            if Arc::ptr_eq(x, y) {
                return Ordering::Equal;
            }
            match x.0.cmp(&y.0) {
                Ordering::Equal => (a, b) = (&x.1, &y.1),
                order => return order,
            }
        }
        a.0.is_some().cmp(&b.0.is_some())
    }
}

impl PartialOrd for Path {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Path {
    pub fn iter(&self) -> impl Iterator<Item = &returns::Role> {
        std::iter::successors(self.0.as_deref(), |node| node.1.0.as_deref()).map(|node| &node.0)
    }
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.iter().count()
    }
    pub(super) fn prepend(&self, prefix: &[returns::Role]) -> Self {
        prefix.iter().rev().fold(self.clone(), |tail, role| {
            #[cfg(test)]
            SELECTOR_NODES.set(SELECTOR_NODES.get() + 1);
            Self(Some(Arc::new((role.clone(), tail))))
        })
    }
    pub(super) fn bind(&self, args: Option<&Actuals>, i: usize) -> Option<Self> {
        match args {
            None => Some(self.clone()),
            Some(args) => Some(self.prepend(args.get(i)?.1.as_ref()?)),
        }
    }
}

impl From<Vec<returns::Role>> for Path {
    fn from(v: Vec<returns::Role>) -> Self {
        Self::default().prepend(&v)
    }
}

impl From<Path> for Vec<returns::Role> {
    fn from(v: Path) -> Self {
        v.iter().cloned().collect()
    }
}

impl Installation {
    pub(super) fn key(&self) -> InstallationKey {
        InstallationKey(
            self.target,
            self.role.clone(),
            self.value.root,
            self.group,
            self.path.clone(),
            self.inputs.clone(),
        )
    }
}

impl Delta {
    pub(super) fn seed(f: &Effect) -> Self {
        Self {
            // The caller must conservatively model an indirect replacement.
            // Merely passing a mutable reference to a reader is not one.
            external_write: f.external_write,
            unknown: f.unknown || !f.replacements.is_empty(),
            invokes: f.invokes,
            payload_transfers: f.payload_transfers,
            unbounded_store: f.unbounded_store,
            unlocalized: if f.written_inputs.is_none() {
                f.write.clone()
            } else {
                None
            },
            writes: f
                .written_inputs
                .iter()
                .flatten()
                .map(|(&i, w)| (i, w.clone(), f.write_paths.get(&i).cloned()))
                .collect(),
            stores: f
                .stored_inputs
                .iter()
                .map(|&i| {
                    (
                        i,
                        f.stored_paths.get(&i).cloned(),
                        f.stored_witnesses.get(&i).copied(),
                    )
                })
                .collect(),
            installations: f.installations.clone(),
        }
    }
    pub(super) fn empty(&self) -> bool {
        !self.external_write
            && !self.unknown
            && !self.payload_transfers
            && !self.invokes
            && !self.unbounded_store
            && self.unlocalized.is_none()
            && self.writes.is_empty()
            && self.stores.is_empty()
            && self.installations.is_empty()
    }
    pub(super) fn unlocalized(&mut self, e: &mut Effect, w: &(String, Span)) {
        if e.write.is_none() || e.written_inputs.is_some() {
            e.write.get_or_insert_with(|| w.clone());
            e.written_inputs = None;
            self.unlocalized = Some(w.clone());
        }
    }
    // Each new formal witness crosses an edge once. Family edges have
    // identity bindings. An opaque actual cannot prove independence.
    pub(super) fn receive(
        &mut self,
        e: &mut Effect,
        from: &Delta,
        args: Option<&Actuals>,
        seen: &mut Installations,
        mut rebase: impl FnMut(&mut Installation) -> bool,
    ) {
        let mut unknown = from.unknown;
        if from.external_write && !e.external_write {
            e.external_write = true;
            e.write = from.unlocalized.clone().or_else(|| e.write.clone());
            e.written_inputs = None;
            self.unlocalized = e.write.clone();
            self.external_write = true;
        }
        if from.payload_transfers && !e.payload_transfers {
            self.payload_transfers = true;
            e.payload_transfers = true;
        }
        if from.invokes && !e.invokes {
            self.invokes = true;
            e.invokes = true;
        }
        let mut unbounded = from.unbounded_store;
        if let Some(w) = &from.unlocalized {
            self.unlocalized(e, w);
        }
        for &(index, ref witness, ref paths) in &from.writes {
            #[cfg(test)]
            WITNESS_EDGES.set(WITNESS_EDGES.get() + 1);
            let Some(targets) = actuals(args, &index) else {
                self.unlocalized(e, witness);
                continue;
            };
            for &target in targets {
                // Dispatch and direct formal forwarding retain the same
                // selector. Widen to deep access once for an uncertain route.
                let composed = bind_paths(args, index, paths);
                let selected = composed.as_ref();
                if e.write.is_none() {
                    e.write = Some(witness.clone());
                    e.written_inputs = Some(Witnesses::new());
                }
                let Some(writes) = &mut e.written_inputs else {
                    continue;
                };
                if let std::collections::btree_map::Entry::Vacant(slot) = writes.entry(target) {
                    slot.insert(witness.clone());
                    if let Some(paths) = selected {
                        e.write_paths.insert(target, paths.clone());
                    }
                    self.writes
                        .push((target, witness.clone(), selected.cloned()));
                } else if e.write_paths.get(&target) != selected
                    && e.write_paths.remove(&target).is_some()
                {
                    self.writes.push((target, witness.clone(), None));
                }
            }
        }
        for (index, paths, witness) in &from.stores {
            if let Some(targets) = actuals(args, index) {
                let selected = bind_paths(args, *index, paths);
                for &target in targets {
                    if e.stored_inputs.insert(target) {
                        if let Some(paths) = &selected {
                            e.stored_paths.insert(target, paths.clone());
                        }
                        if let Some(witness) = witness {
                            e.stored_witnesses.insert(target, *witness);
                        }
                        self.stores.push((target, selected.clone(), *witness));
                    } else if e.stored_paths.get(&target) != selected.as_ref()
                        && e.stored_paths.remove(&target).is_some()
                    {
                        self.stores
                            .push((target, None, e.stored_witnesses.get(&target).copied()));
                    }
                }
            } else {
                unknown = true;
            }
        }
        for store in &from.installations {
            #[cfg(test)]
            INSTALLATION_VISITS.set(INSTALLATION_VISITS.get() + 1);
            let Some(targets) = actuals(args, &store.target) else {
                unknown = true;
                continue;
            };
            unbounded |= targets.is_empty();
            for &target in targets {
                // A cycle adding selectors widens the corresponding formal
                // access above. Never enumerate its unbounded routes.
                let Some(path) = store.path.bind(args, store.target) else {
                    unknown = true;
                    continue;
                };
                let inputs = store
                    .inputs
                    .iter()
                    .map(|(slot, i, p)| {
                        let &[actual] = actuals(args, i)? else {
                            return None;
                        };
                        Some((*slot, actual, p.bind(args, *i)?))
                    })
                    .collect::<Option<Vec<_>>>();
                let Some(inputs) = inputs else {
                    // A local source has no caller formal. The ordered body
                    // supplies the exact site at the call instead.
                    if e.order.is_some() && matches!(store.role, returns::Role::Field(_)) {
                        continue;
                    }
                    unknown = true;
                    continue;
                };
                let mut next = Installation {
                    target,
                    path,
                    inputs,
                    ..store.clone()
                };
                // Bind returned sites before deduplication. Keep a local
                // output distinct from a nested occurrence of its producer.
                // The relation key omits recursive call history.
                if !rebase(&mut next) || !seen.insert(next.key()) {
                    continue;
                }
                if !e.write_paths.contains_key(&target)
                    || next
                        .inputs
                        .iter()
                        .any(|(_, i, p)| !e.stored_paths.contains_key(i) && p.0.is_some())
                {
                    // A single static path can widen when the same argument
                    // is written at multiple depths. A complete ordered plan
                    // still binds each field store at its own program point.
                    unknown |= e.order.is_none() || !matches!(store.role, returns::Role::Field(_));
                    continue;
                }
                e.installations.push(next.clone());
                self.installations.push(next);
            }
        }
        if unbounded && !e.unbounded_store {
            self.unbounded_store = true;
            e.unbounded_store = true;
        }
        if unknown && !e.unknown {
            e.unknown = true;
            self.unknown = true;
        }
    }
}

impl<'a> InstallationGroups<'a> {
    pub(super) fn bind(
        &mut self,
        reverse: &[Vec<usize>],
        callee: usize,
        edge: usize,
        args: &'a Actuals,
        span: Option<Span>,
        group: usize,
    ) -> usize {
        let components = self
            .components
            .get_or_insert_with(|| super::super::effects::strongly_connected_components(reverse));
        let caller = reverse[callee][edge];
        if components[callee] == components[caller] {
            return group;
        }
        // A repeated effect with the same full substitution has the
        // same possible destinations. Intern that environment once per
        // edge so a diamond of identical forwarders stays compact.
        // A folded projection has two lexical node IDs in Actuals.
        // Reuse the proven invocation identity across both propagation
        // edges, including a forwarding wrapper on just one arm.
        let (callee, edge) = if let Some(&site) = span.and_then(|s| self.shared.get(&(caller, s))) {
            *self.sites.entry((caller, site)).or_insert((callee, edge))
        } else {
            (callee, edge)
        };
        let edge = *self.edges.entry((callee, edge)).or_insert_with(|| {
            *self
                .equivalent
                .entry((callee, caller, args))
                .or_insert(edge)
        });
        let producer = if group == 0 {
            (callee, edge)
        } else {
            self.origins[group - 1]
        };
        *self.ids.entry((callee, edge, producer)).or_insert_with(|| {
            self.origins.push(producer);
            self.origins.len()
        })
    }
}

impl Measurements {
    pub(super) fn total(&self) -> usize {
        self.discovery + self.nodes + self.edges + self.propagation
    }
}

impl Dispatch {
    pub(super) fn add_class(&mut self, owner: &str, base: Option<&str>) {
        self.discovery += 1;
        self.bases.insert(owner.to_owned(), base.map(str::to_owned));
        if let Some(base) = base {
            self.discovery += 1;
            self.children
                .entry(base.to_owned())
                .or_default()
                .push(owner.to_owned());
        }
    }
    pub(super) fn base_of(&self, owner: &str) -> Option<&str> {
        self.bases.get(owner).and_then(|v| v.as_deref())
    }
}

// Return and call proofs are complete before effect propagation reserves
// its worklists and span-merge temporaries on the native stack.
pub(super) fn propagate_effects(
    spans: impl Iterator<Item = Span>,
    mut facts: Vec<Effect>,
    reverse: &[Vec<usize>],
    open: Vec<(Span, usize)>,
    discovery: usize,
    bindings: CallBindings,
    proofs: GraphProofs,
) -> (HashMap<Span, Effect>, Measurements) {
    let GraphProofs {
        returns,
        mut solved,
        shared,
    } = proofs;
    let mut groups = InstallationGroups {
        shared,
        ..Default::default()
    };
    let mut installed: Vec<Installations> = facts
        .iter()
        .map(|e| e.installations.iter().map(Installation::key).collect())
        .collect();
    let mut pending: Vec<_> = facts.iter().map(Delta::seed).collect();
    let mut queue: VecDeque<_> = pending
        .iter()
        .enumerate()
        .filter_map(|(i, d)| (!d.empty()).then_some(i))
        .collect();
    let mut measurements = Measurements {
        discovery,
        nodes: facts.len(),
        edges: reverse.iter().map(Vec::len).sum(),
        propagation: 0,
    };
    while let Some(callee) = queue.pop_front() {
        let delta = std::mem::take(&mut pending[callee]);
        let mut applied = HashMap::new();
        for (edge, &caller) in reverse[callee].iter().enumerate() {
            measurements.propagation += 1;
            let changes = &mut pending[caller];
            let idle = changes.empty();
            let binding = bindings.get(&(callee, edge));
            // When the installation set is wider than the argument
            // vector, comparing substitutions avoids binding every store
            // for every arm. A shared site proves allocation equivalence
            // only for this callee and delta. Result-producing sites can
            // have their own output environments and must bind separately.
            if let Some((args, Some(span))) = binding
                && delta.installations.len() > args.len()
                && let Some(&site) = groups.shared.get(&(caller, *span))
                && !solved.has_output(caller, *span)
            {
                let prior = *applied.entry((caller, site)).or_insert(args);
                if !std::ptr::eq(prior, args)
                    && prior.len() == args.len()
                    && prior
                        .iter()
                        .zip(args)
                        .all(|(x, y)| x.0 == y.0 && x.1 == y.1)
                {
                    continue;
                }
            }
            // An identity wrapper and its canonical target share the same
            // symbolic allocations. Rebasing these again here duplicates
            // the entire installation set at each forwarding diamond.
            let forwarded = facts[caller]
                .order
                .as_ref()
                .zip(facts[callee].order.as_ref())
                .is_some_and(|(a, b)| a.root == b.root);
            changes.receive(
                &mut facts[caller],
                &delta,
                binding.map(|(args, _)| args),
                &mut installed[caller],
                |store| {
                    // Family edges preserve the original environment. A
                    // returned setter result already has a caller-side site.
                    if forwarded {
                        return true;
                    }
                    let Some((args, span)) = binding else {
                        return true;
                    };
                    if store.group == 0
                        && let Some(span) = span
                        && solved.bind_output(caller, *span, store)
                    {
                        return true;
                    }
                    store.group = groups.bind(reverse, callee, edge, args, *span, store.group);
                    true
                },
            );
            if idle && !changes.empty() {
                if facts[caller].implementation.is_none() {
                    facts[caller].implementation = facts[callee].implementation.clone();
                }
                queue.push_back(caller);
            }
        }
    }
    // The declaration alone cannot prove a callback safe. Preserve the
    // distinction for callers that resolve all of the actual targets.
    for effect in &mut facts {
        if effect.invokes {
            effect.callback_only = !effect.unknown;
            effect.unknown = true;
        }
    }
    solved.finish(&mut facts);
    returns.invalidate_observers(&mut facts);
    returns.propagate_external(&mut facts, reverse);

    merge_effects(spans, facts, open, &returns, measurements)
}

fn merge_effects(
    spans: impl Iterator<Item = Span>,
    mut facts: Vec<Effect>,
    open: Vec<(Span, usize)>,
    returns: &returns::Proofs,
    measurements: Measurements,
) -> (HashMap<Span, Effect>, Measurements) {
    // Inherited declarations and injected defaults can share a source span.
    // Their dispatch contexts must be joined, never overwritten by a later one.
    let entries: Vec<_> = spans
        .enumerate()
        .map(|(i, span)| (span, i))
        .chain(open.iter().map(|&(span, family)| (span, family)))
        .collect();
    returns::join_orders(&mut facts, &entries);
    let mut result: HashMap<Span, Effect> = HashMap::new();
    let mut merged = HashMap::<Span, Installations>::new();
    for (span, index) in entries {
        let effect = &facts[index];
        let joined = match result.entry(span) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(effect.clone());
                continue;
            }
            std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
        };
        joined.callable_obligations =
            match (joined.callable_obligations, effect.callable_obligations) {
                (Some(a), Some(b)) => Some(a || b),
                _ => None,
            };
        joined.local_capability_demand = match (
            &joined.local_capability_demand,
            &effect.local_capability_demand,
        ) {
            (Some(a), Some(b)) => {
                let mut demand = a.clone();
                demand.extend(b);
                demand.sort_unstable();
                demand.dedup();
                Some(demand)
            }
            _ => None,
        };
        if joined.callbacks != effect.callbacks {
            joined.callbacks.clear();
        }
        joined.non_rebinding_closures = merge_closure_verdicts(
            &joined.non_rebinding_closures,
            &effect.non_rebinding_closures,
        );
        joined.obligation_free_closures = merge_closure_verdicts(
            &joined.obligation_free_closures,
            &effect.obligation_free_closures,
        );

        if joined.order != effect.order {
            joined.order = None;
        }
        joined.fresh_container &= effect.fresh_container;
        if joined.written_inputs != effect.written_inputs {
            joined.written_inputs = None;
        }
        if joined.write_paths != effect.write_paths {
            joined.write_paths.clear();
        }
        if joined.replacements != effect.replacements {
            joined.unknown = true;
        }
        if joined.summary != effect.summary {
            joined.summary = None;
        }
        if joined.payload_parameters != effect.payload_parameters {
            joined.payload_parameters = None;
        }
        if !joined.unknown && joined.write.is_none() && (effect.unknown || effect.write.is_some()) {
            joined.implementation = effect.implementation.clone();
        }
        if joined.path_witnesses != effect.path_witnesses {
            joined.path_witnesses.clear();
        }
        if joined.stored_paths != effect.stored_paths {
            joined.stored_paths.clear();
        }
        if !effect.installations.is_empty() {
            let seen = merged
                .entry(span)
                .or_insert_with(|| joined.installations.iter().map(Installation::key).collect());
            joined.installations.extend(
                effect
                    .installations
                    .iter()
                    .filter(|store| seen.insert(store.key()))
                    .cloned(),
            );
        }
        joined.stored_inputs.extend(&effect.stored_inputs);
        for (&input, &at) in &effect.stored_witnesses {
            joined.stored_witnesses.entry(input).or_insert(at);
        }
        joined.unbounded_store |= effect.unbounded_store;
        joined.callback_only &= effect.callback_only;
        joined.invokes |= effect.invokes;
        joined.payload_transfers |= effect.payload_transfers;
        joined.unknown |= effect.unknown;
        if effect.external_write && !joined.external_write {
            joined.write = effect.write.clone();
            joined.written_inputs = None;
        }
        joined.external_write |= effect.external_write;
        joined.may_external |= effect.may_external;
        if joined.write.is_none() {
            joined.write = effect.write.clone();
        }
    }
    // Field stores with fully resolved destinations are checked against
    // the actual receiver site. A local setter preserves identity, while a
    // setter called on an external object still requires escape permission.
    for effect in result.values_mut() {
        if !effect.unknown && !effect.unbounded_store {
            if effect.order.is_some() {
                // Replay checks the actual destination for every field installation,
                // including a source selected from more than one formal.
                effect.stored_inputs.clear();
                continue;
            }
            for store in &effect.installations {
                for (_, i, _) in &store.inputs {
                    effect.stored_inputs.remove(i);
                }
            }
        }
    }
    mark_synchronized_writes(&mut result, returns);
    (result, measurements)
}
