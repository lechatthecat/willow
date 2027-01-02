use super::*;

impl<'a> TypeIndex<'a> {
    pub(super) fn declaring_member(
        &mut self,
        decls: &Declarations<'_>,
        mut id: usize,
        field: &str,
        method: bool,
    ) -> Option<usize> {
        let mut visited = Vec::new();
        let result = loop {
            if let Some(v) = self
                .member_owners
                .get(&(id, method))
                .and_then(|m| m.get(field))
            {
                break *v;
            }
            // A provisional negative entry also terminates cycles. Both
            // successful and unresolved paths remain local to this snapshot.
            self.member_owners
                .entry((id, method))
                .or_default()
                .insert(field.to_owned(), None);
            visited.push(id);
            #[cfg(test)]
            FIELD_LOOKUPS.set(FIELD_LOOKUPS.get() + 1);
            if (method && decls.method_results.contains_key(&(id, field)))
                || (!method && decls.fields.contains_key(&(id, field)))
            {
                break Some(id);
            }
            let base = if let Some(class) = decls.classes.get(id) {
                let Some(base) = class.base_class.as_ref() else {
                    break None;
                };
                #[cfg(test)]
                MEMBER_PARENT_EDGES.set(MEMBER_PARENT_EDGES.get() + 1);
                let Some(base) = decls
                    .class_names
                    .lookup(class.span.file_id, &base.spelling())
                else {
                    break None;
                };
                if !decls.class_parameters[base].is_empty() {
                    break None;
                }
                base
            } else {
                if !method {
                    break None;
                }
                let interface = decls.interfaces[id - decls.classes.len()];
                // Desugaring composes inherited methods into the child. For
                // raw declarations, resolve only one fully known parent;
                // never pick an arbitrary unresolved diamond branch.
                let [base] = interface.extends.as_slice() else {
                    break None;
                };
                #[cfg(test)]
                MEMBER_PARENT_EDGES.set(MEMBER_PARENT_EDGES.get() + 1);
                let Some(base) = decls.interface_names.lookup(interface.span.file_id, base) else {
                    break None;
                };
                if !decls.interface_parameters[base].is_empty() {
                    break None;
                }
                decls.classes.len() + base
            };
            id = base;
        };
        for owner in visited {
            self.member_owners
                .entry((owner, method))
                .or_default()
                .insert(field.to_owned(), result);
        }
        result
    }

    pub(super) fn head(&self, ty: &View<'a>, decls: &Declarations<'_>) -> Head {
        use super::super::builtin_types::BuiltinTypeId as B;
        let file = ty.file();
        match &**ty {
            Type::Array(_) => Head::Builtin(B::Array),
            Type::FixedArray(_, n) => Head::Fixed(*n),
            Type::Generic(n, _) if n == "$Callable" => Head::Callable,
            Type::Named(n) | Type::Generic(n, _) => {
                if let Some(kind) = decls.collection(file, n).and_then(B::from_name) {
                    Head::Builtin(kind)
                } else if let Some(i) = decls.class_names.lookup(file, n) {
                    Head::Class(i)
                } else if let Some(i) = decls.enum_names.lookup(file, n) {
                    Head::Enum(i)
                } else if let Some(i) = decls.interface_names.lookup(file, n) {
                    Head::Interface(i)
                } else if let Some(kind) = B::from_name(n) {
                    Head::Builtin(kind)
                } else {
                    Head::Scoped(file, self.scope, Type::Named(n.clone()))
                }
            }
            Type::Fn(..) | Type::Closure(..) => Head::Callable,
            Type::Reference(..) => Head::Scoped(file, self.scope, (**ty).clone()),
            other => Head::Leaf(other.clone()),
        }
    }

    pub(super) fn id(&mut self, ty: &View<'a>, decls: &Declarations<'_>) -> usize {
        let key = (std::ptr::from_ref(&**ty), ty.file());
        if let Some(&(id, _)) = self.ids.get(&key) {
            return id;
        }
        #[cfg(test)]
        CANONICAL_VISITS.set(CANONICAL_VISITS.get() + 1);
        let head = self.head(ty, decls);
        let mut children = Vec::new();
        while let Some(child) = ty.child(children.len()) {
            children.push(self.id(&child, decls));
        }
        // Freezing is shallow. A collection can discharge a mutable
        // origin only when every argument has the same structural proof.
        let id = *self
            .shapes
            .entry((head, children))
            .or_insert_with_key(|(head, args)| {
                use super::super::builtin_types::BuiltinTypeId as B;
                let immutable = match head {
                    Head::Leaf(t) => scalar(t),
                    Head::Builtin(B::FrozenArray | B::Option) => {
                        args.len() == 1 && self.immutable[args[0]]
                    }
                    Head::Builtin(B::FrozenMap | B::Result) => {
                        args.len() == 2 && args.iter().all(|&id| self.immutable[id])
                    }
                    _ => false,
                };
                let id = self.immutable.len();
                self.immutable.push(immutable);
                id
            });
        self.ids.insert(key, (id, ty.clone()));
        id
    }

    pub(super) fn project(
        &mut self,
        owner: &View<'a>,
        member: &'a Type,
        bindings: &HashMap<&str, usize>,
        file: FileId,
        decls: &Declarations<'_>,
    ) -> Option<View<'a>> {
        if bindings.is_empty() {
            return Some(View::Source(member, file));
        }
        if !matches!(
            member,
            Type::Generic(..) | Type::Array(_) | Type::FixedArray(..)
        ) {
            return owner.substitute(member, bindings, file);
        }
        #[cfg(test)]
        MEMBER_REQUESTS.set(MEMBER_REQUESTS.get() + 1);
        // Each field and variant position owns its type in the snapshot.
        let key = (self.id(owner, decls), std::ptr::from_ref(member));
        self.members
            .entry(key)
            .or_insert_with(|| {
                #[cfg(test)]
                MEMBER_MISSES.set(MEMBER_MISSES.get() + 1);
                owner.substitute(member, bindings, file)
            })
            .clone()
    }
}

impl<'a> ReceiverResolver<'a, '_> {
    pub(super) fn local_collection(&mut self, mut receiver: &'a Arc<Receiver>) -> bool {
        let mut path = Vec::new();
        let local = loop {
            let key = Arc::as_ptr(receiver) as usize;
            if let Some(&v) = self.locals.get(&key) {
                break v;
            }
            #[cfg(test)]
            LOCAL_VISITS.set(LOCAL_VISITS.get() + 1);
            path.push(key);
            match receiver.as_ref() {
                Receiver::Local(span, _, init) if !self.updates.contains_key(span) => {
                    receiver = init
                }
                Receiver::Literal(_) => break true,
                Receiver::Variant(Type::Named(owner) | Type::Generic(owner, _), method, ..) => {
                    break self
                        .decls
                        .collection(self.file, owner)
                        .is_some_and(|owner| {
                            crate::stdlib_schema::collection_allocation(owner, method).is_some()
                        });
                }
                _ => break false,
            }
        };
        for key in path {
            self.locals.insert(key, local);
        }
        local
    }

    pub(super) fn fallback_argument(&self, ty: &View<'_>, method: &str) -> Option<usize> {
        use super::super::builtin_types::{self, BuiltinTypeId as B};
        if self.user_declared(ty) {
            return None;
        }
        match (builtin_types::resolve(ty)?.id, method) {
            (B::Map | B::FrozenMap, "get_or") => Some(1),
            (B::Option | B::Result, "unwrap_or") => Some(0),
            _ => None,
        }
    }

    pub(super) fn builtin_mutator(&self, ty: &View<'_>, method: &str) -> bool {
        use super::super::builtin_types::{self, BuiltinTypeId as B};
        self.builtin_reader(ty, "len")
            && match builtin_types::resolve(ty).map(|r| r.id) {
                Some(B::Map) => matches!(method, "insert" | "remove" | "increment"),
                Some(B::Array) => builtin_array_mutator(ty, method).is_some(),
                _ => false,
            }
    }

    pub(super) fn transform(
        &self,
        ty: &View<'_>,
        method: &str,
    ) -> Option<super::super::intrinsics::AdtTransform> {
        let op = super::super::intrinsics::AdtMethod::from_graph_name(method)?;
        let owner = super::super::builtin_types::resolve(ty)?.id;
        let transform = op.transform(owner)?;
        (!self.user_declared(ty)).then_some(transform)
    }

    pub(super) fn shared_operation(
        &self,
        ty: Option<&View<'_>>,
        method: &str,
        kind: Option<super::super::intrinsics::MethodName>,
    ) -> bool {
        ty.is_some_and(|ty| {
            self.builtin_reader(ty, method)
                || kind.is_some_and(|kind| self.synchronized_access(ty, kind))
                || self.transform(ty, method).is_some()
        })
    }

    pub(super) fn synchronized_access(
        &self,
        ty: &View<'_>,
        method: super::super::intrinsics::MethodName,
    ) -> bool {
        !self.user_declared(ty)
            && ty
                .intrinsic_identity(method)
                .is_some_and(|id| id.synchronized_access())
    }

    pub(super) fn record_storage_intrinsic(
        &mut self,
        ty: &View<'a>,
        method: &str,
        kind: Option<super::super::intrinsics::MethodName>,
        node: usize,
        args: &[usize],
    ) -> bool {
        if let Some(transform) = self.transform(ty, method)
            && let [callback, base] = args
        {
            self.payloads.transform(node, *callback, *base, transform);
            return true;
        }
        if let Some((operand, role)) = self.synchronized_storage(ty, method) {
            self.payloads
                .synchronized_storage(node, args, operand, role);
            return true;
        }
        if let Some((result, intrinsic)) = kind.and_then(|kind| self.synchronized_result(ty, kind))
        {
            let plain = scalar(&result) || *result == Type::Void;
            let projection = intrinsic
                .synchronized_projection()
                .zip(args.last().copied());
            self.payloads.synchronized_result(node, plain, projection);
            return true;
        }
        false
    }

    fn synchronized_result(
        &self,
        ty: &View<'a>,
        kind: super::super::intrinsics::MethodName,
    ) -> Option<(View<'a>, super::super::intrinsics::Intrinsic)> {
        if self.user_declared(ty) {
            return None;
        }

        if !ty.intrinsic_identity(kind)?.synchronized_access() {
            return None;
        }
        // Instantiate the catalog with symbolic children, then substitute the
        // shared views. Only the bounded signature shape is materialized;
        // nested user payloads are never copied or traversed.
        let head = match &**ty {
            Type::Named(name) => Type::Named(name.clone()),
            Type::Generic(name, _) => Type::Generic(
                name.clone(),
                (0..)
                    .map_while(|i| ty.child(i).map(|_| Type::Named(format!("$receiver{i}"))))
                    .collect(),
            ),
            _ => return None,
        };
        let (result, intrinsic) = kind.synchronized_result(&head)?;
        fn substitute<'a>(mut result: Type, receiver: &View<'a>) -> Option<View<'a>> {
            match &mut result {
                Type::Named(name) if name.starts_with("$receiver") => {
                    receiver.child(name.strip_prefix("$receiver")?.parse::<usize>().ok()?)
                }
                Type::Generic(name, args) => Some(View::generic(
                    name,
                    std::mem::take(args)
                        .into_iter()
                        .map(|arg| substitute(arg, receiver))
                        .collect::<Option<_>>()?,
                    receiver.file(),
                )),
                _ => Some(View::built(result, Vec::new(), receiver.file())),
            }
        }
        Some((substitute(result, ty)?, intrinsic))
    }

    pub(super) fn synchronized_storage(
        &self,
        ty: &View<'_>,
        method: &str,
    ) -> Option<(usize, returns::Role)> {
        use super::super::intrinsics::MethodName;
        // Only these operations publish a payload through a synchronized handle.
        // Other producers need neither a signature nor a return-type allocation.
        let kind = match method {
            "send" => MethodName::Send,
            "set" => MethodName::Set,
            "write" => MethodName::Write,
            _ => return None,
        };
        if self.user_declared(ty) {
            return None;
        }
        ty.intrinsic_identity(kind)?.synchronized_storage()
    }

    pub(super) fn builtin_reader(&self, ty: &View<'_>, method: &str) -> bool {
        !self.user_declared(ty) && builtin_reader(ty, method)
    }

    pub(super) fn user_declared(&self, ty: &View<'_>) -> bool {
        match &**ty {
            Type::Named(n) | Type::Generic(n, _) => {
                self.decls
                    .class_names
                    .lookup(ty.file(), n)
                    .is_some_and(|id| self.decls.classes[id].abi_storage.is_none())
                    || self.decls.enum_names.lookup(ty.file(), n).is_some()
            }
            _ => false,
        }
    }

    pub(super) fn owner(&self, ty: &View<'a>, interfaces: &DeclNames<'_>) -> Option<String> {
        let (Type::Named(name) | Type::Generic(name, _)) = &**ty else {
            return None;
        };
        self.decls
            .class_names
            .lookup(ty.file(), name)
            .or_else(|| {
                interfaces
                    .lookup(ty.file(), name)
                    .map(|id| self.decls.classes.len() + id)
            })
            .map(|id| id.to_string())
    }

    pub(super) fn resolve(&mut self, receiver: &'a Arc<Receiver>) -> Option<View<'a>> {
        let key = Arc::as_ptr(receiver) as usize;
        if let Some((ty, _)) = self.cache.get(&key) {
            return ty.clone();
        }
        // A later argument can be the first use of a long chain of
        // projections. Resolve the shared DAG in postorder without relying
        // on an earlier use to have populated the cache.
        let mut pending = vec![(receiver, false)];
        while let Some((path, exit)) = pending.pop() {
            if self.cache.contains_key(&(Arc::as_ptr(path) as usize)) {
                continue;
            }
            if !exit {
                pending.push((path, true));
                match path.as_ref() {
                    Receiver::Local(_, _, p)
                    | Receiver::Callable(p)
                    | Receiver::Invoke(p)
                    | Receiver::Spawn(p)
                    | Receiver::Literal(p)
                    | Receiver::Protected(_, p)
                    | Receiver::SomeValue(p)
                    | Receiver::Element(p)
                    | Receiver::Field(p, _)
                    | Receiver::CallbackInput(p, _)
                    | Receiver::Payload(p, ..) => pending.push((p, false)),
                    Receiver::MethodResult(p, _, args) => {
                        pending.push((p, false));
                        pending.extend(args.iter().map(|arg| (arg, false)));
                    }
                    Receiver::Deferred(edge) => {
                        if let Some(v) = edge.get() {
                            pending.push((v, false));
                        }
                    }
                    Receiver::Transform(p, _, edge) => {
                        pending.push((p, false));
                        if let Some(v) = edge.get() {
                            pending.push((v, false));
                        }
                    }
                    Receiver::Choice(arms) | Receiver::Function(_, arms) => {
                        pending.extend(arms.iter().map(|p| (p, false)))
                    }
                    Receiver::Variant(_, _, seed, actuals) => {
                        pending.extend(seed.iter().chain(actuals).map(|p| (p, false)))
                    }
                    _ => {}
                }
            } else {
                self.resolve_node(path);
            }
        }
        self.cached(receiver)
    }

    pub(super) fn cached(&self, path: &Arc<Receiver>) -> Option<View<'a>> {
        self.cache[&(Arc::as_ptr(path) as usize)].0.clone()
    }

    pub(super) fn resolve_node(&mut self, receiver: &'a Arc<Receiver>) {
        let key = Arc::as_ptr(receiver) as usize;
        #[cfg(test)]
        RECEIVER_RESOLUTIONS.with(|count| count.set(count.get() + 1));
        let result = self.resolve_path(receiver).map(|ty| {
            if let Type::Generic(name, _) = &*ty
                && let Some(kind) = self.decls.collection(ty.file(), name)
                && name != kind
            {
                let children = match &ty {
                    View::Source(Type::Generic(_, a), file) => {
                        a.iter().map(|t| View::Source(t, *file)).collect()
                    }
                    View::Built(node) => node.1.clone(),
                    _ => unreachable!(),
                };
                return View::generic(kind, children, ty.file());
            }
            ty
        });
        let root = match receiver.as_ref() {
            Receiver::Parameter(n) => self.params.get(n.as_str()).map(|(i, _)| *i),
            Receiver::Protected(_, p)
            | Receiver::Element(p)
            | Receiver::Field(p, _)
            | Receiver::Payload(p, _, _) => self.root(p),
            Receiver::MethodResult(p, method, _)
                if matches!(method.as_str(), "get" | "unwrap" | "expect")
                    && self
                        .cache
                        .get(&(Arc::as_ptr(p) as usize))
                        .and_then(|v| v.0.as_ref())
                        .is_some_and(|ty| self.builtin_reader(ty, method)) =>
            {
                self.root(p)
            }
            _ => None,
        };
        self.cache.insert(key, (result, root));
    }

    // All writes to a lexical binding participate before resolving
    // uses. This includes a later assignment on a loop back-edge.
    pub(super) fn formal(&mut self, path: &'a Arc<Receiver>) -> Option<Vec<usize>> {
        if let Receiver::Parameter(n) = path.as_ref() {
            return self.params.get(n.as_str()).map(|p| vec![p.0]);
        }
        let key = |p: &Arc<Receiver>| Arc::as_ptr(p) as usize;
        let root = key(path);
        if let Some(result) = self.origins.get(&root) {
            return result.clone();
        }
        // Discover the as yet unresolved part of the dependency graph.
        // Previously solved nodes are closed under all assignment edges.
        // Propagate distinct witnesses back over new edges, including cycles,
        // before publishing any of the new results.
        let mut work = vec![path];
        let mut users = HashMap::<usize, Vec<usize>>::new();
        let mut facts = Vec::new();
        while let Some(p) = work.pop() {
            let id = key(p);
            if self.origins.contains_key(&id) {
                continue;
            }
            self.origins.insert(id, Some(Vec::new()));
            #[cfg(test)]
            ORIGIN_VISITS.set(ORIGIN_VISITS.get() + 1);
            let mut depend = |q: &'a Arc<Receiver>| {
                let source = key(q);
                users.entry(source).or_default().push(id);
                work.push(q);
            };
            match p.as_ref() {
                Receiver::Parameter(n) => {
                    facts.push((id, self.params.get(n.as_str()).map(|p| p.0)))
                }
                Receiver::Local(span, _, init) => {
                    depend(init);
                    if let Some(v) = self.updates.get(span) {
                        for q in v {
                            depend(q);
                        }
                    }
                }
                Receiver::Choice(v) => v.iter().for_each(depend),
                Receiver::Function(name, args)
                    if !self.params.contains_key(name.as_str())
                        && let Some(callee) = self.decls.function_names.lookup(self.file, name)
                        && let Some(indices) = &self.sources[callee] =>
                {
                    for &i in indices {
                        if let Some(actual) = args.get(i) {
                            depend(actual)
                        } else {
                            facts.push((id, None));
                        }
                    }
                }
                Receiver::Declared(t)
                    if scalar(t)
                        || matches!(t,Type::Named(n)|Type::Generic(n,_) if self.decls.class_names.lookup(self.file,n).is_some_and(|c|self.decls.classes[c].fields.iter().all(|f|scalar(&f.ty)))) =>
                    {}

                Receiver::Protected(_, b)
                | Receiver::Field(b, _)
                | Receiver::Payload(b, ..)
                | Receiver::Element(b) => depend(b),
                Receiver::MethodResult(b, m, args)
                    if self
                        .resolve(b)
                        .is_some_and(|ty| self.fallback_argument(&ty, m).is_some()) =>
                {
                    let ty = self.resolve(b).expect("resolved fallback receiver");
                    let index = self
                        .fallback_argument(&ty, m)
                        .expect("resolved fallback method");
                    depend(b);
                    if let Some(fallback) = args.get(index) {
                        depend(fallback);
                    } else {
                        facts.push((id, None));
                    }
                }
                Receiver::MethodResult(b, m, _)
                    if matches!(m.as_str(), "unwrap" | "expect" | "get")
                        && self.resolve(b).is_some_and(|t| self.builtin_reader(&t, m)) =>
                {
                    depend(b)
                }
                _ => facts.push((id, None)),
            }
        }
        for (&id, targets) in &users {
            match &self.origins[&id] {
                Some(slots) if slots.is_empty() => {}
                Some(slots) => {
                    for &target in targets {
                        facts.extend(slots.iter().map(|&slot| (target, Some(slot))));
                    }
                }
                None => facts.extend(targets.iter().map(|&target| (target, None))),
            }
        }
        let mut seen = std::collections::HashSet::new();
        while let Some((id, origin)) = facts.pop() {
            if !seen.insert((id, origin)) {
                continue;
            }
            if let Some(v) = self.origins.get_mut(&id) {
                if let Some(slot) = origin {
                    if let Some(slots) = v {
                        slots.push(slot);
                    }
                } else {
                    *v = None;
                }
            }
            if let Some(next) = users.get(&id) {
                facts.extend(next.iter().map(|&user| (user, origin)));
            }
        }
        self.origins[&root].clone()
    }

    pub(super) fn method_result(&mut self, ty: &View<'a>, method: &str) -> Option<View<'a>> {
        let (Type::Named(name) | Type::Generic(name, _)) = &**ty else {
            return None;
        };
        let owner = self.decls.class_names.lookup(ty.file(), name).or_else(|| {
            self.decls
                .interface_names
                .lookup(ty.file(), name)
                .map(|id| self.decls.classes.len() + id)
        })?;
        let id = self
            .types
            .declaring_member(self.decls, owner, method, true)?;
        let (parameters, file) = if let Some(class) = self.decls.classes.get(id) {
            (&self.decls.class_parameters[id], class.span.file_id)
        } else {
            let id = id - self.decls.classes.len();
            (
                &self.decls.interface_parameters[id],
                self.decls.interfaces[id].span.file_id,
            )
        };
        self.types.project(
            ty,
            self.decls.method_results[&(id, method)],
            parameters,
            file,
            self.decls,
        )
    }

    pub(super) fn root(&self, receiver: &Arc<Receiver>) -> Option<usize> {
        self.cache.get(&(Arc::as_ptr(receiver) as usize))?.1
    }

    pub(super) fn choice_type(&mut self, arms: &'a [Arc<Receiver>]) -> Option<View<'a>> {
        static NEVER: Type = Type::Never;
        // Only merge agreeing result types. A branch is never a
        // witness for which parameter owns the selected storage.
        let mut chosen: Option<View<'a>> = None;
        for arm in arms {
            let other = self.cached(arm)?;
            if *other == Type::Never {
                continue;
            }
            if let Some(ty) = &chosen {
                if !std::ptr::eq(&**ty, &*other)
                    && self.types.id(ty, self.decls) != self.types.id(&other, self.decls)
                {
                    return None;
                }
            } else {
                chosen = Some(other);
            }
        }
        chosen.or(Some(View::Source(&NEVER, self.file)))
    }

    pub(super) fn reader_result(&self, ty: View<'a>, method: &str) -> Option<View<'a>> {
        use super::super::builtin_types::{self, BuiltinTypeId as B};
        static INTEGER: Type = Type::I64;
        static FLOAT: Type = Type::F64;
        static STRING: Type = Type::String;
        static BOOL: Type = Type::Bool;
        match method {
            "slice" | "concat" => Some(ty),
            "join"
                if matches!(
                    builtin_types::resolve(&ty).map(|r| r.id),
                    Some(B::Task | B::LocalTask)
                ) =>
            {
                ty.child(0)
            }
            "join_result" => Some(View::generic(
                "Result",
                vec![ty.child(0)?, View::generic("Cancelled", vec![], self.file)],
                self.file,
            )),
            "join" => Some(View::Source(&STRING, self.file)),
            "entries" => Some(View::generic(
                "Array",
                vec![View::generic(
                    "$Tuple2",
                    vec![ty.child(0)?, ty.child(1)?],
                    self.file,
                )],
                self.file,
            )),
            "keys" | "values" => Some(View::generic(
                "Array",
                vec![ty.child(usize::from(method == "values"))?],
                self.file,
            )),
            "freeze" if builtin_types::is(&ty, B::Map) => Some(View::generic(
                "FrozenMap",
                vec![ty.child(0)?, ty.child(1)?],
                self.file,
            )),
            "freeze" => Some(View::generic("FrozenArray", vec![ty.child(0)?], self.file)),
            "get_or" => ty.child(1),
            "get" => Some(View::generic("Option", vec![ty.child(1)?], self.file)),
            "parse_int" | "parse_i64" | "index_of" => Some(View::generic(
                "Option",
                vec![View::Source(&INTEGER, self.file)],
                self.file,
            )),
            "parse_f64" => Some(View::generic(
                "Option",
                vec![View::Source(&FLOAT, self.file)],
                self.file,
            )),
            "split" => Some(View::generic(
                "Array",
                vec![View::Source(&STRING, self.file)],
                self.file,
            )),
            "unwrap" | "expect" | "unwrap_or" => ty.child(0),
            "unwrap_err" => ty.child(1),
            "len" => Some(View::Source(&INTEGER, self.file)),
            "to_string" => Some(View::Source(&STRING, self.file)),
            "is_some" | "is_none" | "is_ok" | "is_err" | "contains" | "content_equals"
            | "is_empty" => Some(View::Source(&BOOL, self.file)),
            _ => None,
        }
    }

    pub(super) fn variant_type(
        &mut self,
        ty: &'a Type,
        variant: &str,
        seed: Option<&Arc<Receiver>>,
        actuals: &'a [Arc<Receiver>],
    ) -> Option<View<'a>> {
        let (Type::Named(n) | Type::Generic(n, _)) = ty else {
            return None;
        };
        if self.decls.builtin_variant(self.file, n, variant) {
            return Some(View::Source(ty, self.file));
        }
        // Specialization replaces the generic owner with a named
        // class. Its substituted storage still carries the element.
        if matches!(ty, Type::Named(_))
            && let Some(id) = self.decls.class_names.lookup(self.file, n)
            && self.decls.classes[id].type_params.is_empty()
            && let Some(storage @ Type::Array(_)) = &self.decls.classes[id].abi_storage
        {
            return Some(View::Source(storage, self.file));
        }
        if let Some(kind) = self.decls.collection(self.file, n) {
            let args = if let Type::Generic(_, args) = ty {
                args.iter().map(|t| View::Source(t, self.file)).collect()
            } else if kind == "Array"
                && let Some(seed) = seed
            {
                self.cached(seed).into_iter().collect()
            } else {
                vec![]
            };
            return Some(View::generic(kind, args, self.file));
        }
        // Compiler-owned constructors have no source method declaration. Use
        // the same catalog as static-call checking, retaining argument views
        // rather than cloning nested payload types. This establishes only the
        // receiver type; storage provenance remains in the payload graph.
        if let Some(constructor) = self.decls.builtin_constructor(self.file, n, variant) {
            use super::super::builtin_constructors::ConstructorParam;
            if constructor.type_arity() == 0 || matches!(ty, Type::Generic(..)) {
                return Some(View::Source(ty, self.file));
            }
            let args = if constructor.param() == ConstructorParam::Element {
                vec![self.cached(actuals.first()?)?]
            } else {
                // Contextual element inference is owned by the checker. A
                // placeholder classifies the handle, never its payload aliases.
                static UNKNOWN_ELEMENT: Type = Type::Void;
                vec![View::Source(&UNKNOWN_ELEMENT, self.file); constructor.type_arity()]
            };
            return Some(View::built(
                constructor.placeholder_result(),
                args,
                self.file,
            ));
        }
        let Some(id) = self.decls.enum_names.lookup(self.file, n) else {
            // A path that names no type is a module: the call is the same
            // direct call the effect graph links by its qualified name.
            if matches!(ty, Type::Named(_))
                && self.decls.class_names.lookup(self.file, n).is_none()
                && self.decls.interface_names.lookup(self.file, n).is_none()
                && let Some(f) = self.decls.function_names.lookup(
                    self.file,
                    &crate::qualified_name::QualifiedName::join(n, variant),
                )
            {
                return self.function_result(self.decls.functions[f], actuals);
            }
            return self.method_result(&View::Source(ty, self.file), variant);
        };
        self.decls.variants.get(&(id, variant))?;
        Some(View::Source(ty, self.file))
    }

    pub(super) fn callable_output(&self, callable: &Arc<Receiver>) -> Option<View<'a>> {
        let ty = self.cached(callable)?;
        match &*ty {
            Type::Generic(name, _) if name == "$Callable" => ty.child(0),
            Type::Fn(..) | Type::Closure(..) => ty.child(0),
            _ => None,
        }
    }

    pub(super) fn function_result(
        &self,
        f: &'a FunctionDecl,
        actuals: &'a [Arc<Receiver>],
    ) -> Option<View<'a>> {
        if f.type_params.is_empty() {
            return Some(View::Source(&f.return_type, f.span.file_id));
        }
        self.instantiated_result(f, actuals)
    }

    pub(super) fn instantiated_result(
        &self,
        f: &'a FunctionDecl,
        actuals: &'a [Arc<Receiver>],
    ) -> Option<View<'a>> {
        let indices: HashMap<_, _> = f
            .type_params
            .iter()
            .enumerate()
            .map(|(i, n)| (n.as_str(), i))
            .collect();
        let mut bound = vec![None; indices.len()];
        let mut pending = Vec::new();
        for (param, actual) in f.params.iter().zip(actuals) {
            if let Some(view) = self.cached(actual) {
                pending.push((&param.ty, view));
            }
        }
        while let Some((ty, view)) = pending.pop() {
            match ty {
                Type::Named(n) if indices.contains_key(n.as_str()) => {
                    bound[indices[n.as_str()]].get_or_insert(view);
                }
                Type::Generic(_, parts) => {
                    for (i, part) in parts.iter().enumerate() {
                        if let Some(child) = view.child(i) {
                            pending.push((part, child));
                        }
                    }
                }
                // A callable formal binds the parameters its result
                // mentions, as `U` in `fn(T) -> U`. Child 0 of a callable
                // view is its result, for a declared or a lambda value.
                Type::Array(part)
                | Type::FixedArray(part, _)
                | Type::Fn(_, part, _)
                | Type::Closure(_, part, _) => {
                    if let Some(child) = view.child(0) {
                        pending.push((part, child));
                    }
                }
                _ => {}
            }
        }
        let bindings = View::generic(
            "$Bindings",
            bound.into_iter().collect::<Option<Vec<_>>>()?,
            f.span.file_id,
        );
        bindings.substitute(&f.return_type, &indices, f.span.file_id)
    }

    fn field_type(&mut self, receiver: &Arc<Receiver>, field: &str) -> Option<View<'a>> {
        use super::super::builtin_types;
        let ty = self.cached(receiver)?;
        let (Type::Named(name) | Type::Generic(name, _)) = &*ty else {
            return None;
        };
        let Some(owner) = self.decls.class_names.lookup(ty.file(), name) else {
            // PanicInfo is the runtime-only nominal surface registered
            // by the checker, not a source declaration. Reuse its
            // authoritative field catalog after declaration lookup.
            return (name == "PanicInfo" && !self.user_declared(&ty))
                .then(builtin_types::panic_info_fields)
                .into_iter()
                .flatten()
                .find(|(member, _)| *member == field)
                .map(|(_, ty)| View::catalog(ty, self.file));
        };
        let id = self
            .types
            .declaring_member(self.decls, owner, field, false)?;
        self.types.project(
            &ty,
            &self.decls.fields[&(id, field)].ty,
            &self.decls.class_parameters[id],
            self.decls.classes[id].span.file_id,
            self.decls,
        )
    }

    pub(super) fn resolve_path(&mut self, receiver: &'a Receiver) -> Option<View<'a>> {
        use super::super::builtin_types::{self, BuiltinTypeId as B};
        static NEVER: Type = Type::Never;
        static VOID: Type = Type::Void;
        match receiver {
            Receiver::Unknown => None,
            Receiver::Deferred(edge) => self.cached(edge.get()?),
            Receiver::Callable(result) => Some(View::generic(
                "$Callable",
                vec![self.cached(result)?],
                self.file,
            )),
            Receiver::Invoke(callable) => self.callable_output(callable),
            Receiver::Local(_, Some(ty), _) => Some(View::Source(ty, self.file)),
            Receiver::Local(_, None, path) => self.cached(path),
            Receiver::Spawn(inner) => {
                Some(View::generic("Task", vec![self.cached(inner)?], self.file))
            }
            Receiver::Protected(mode, target) => {
                let ty = self.cached(target)?;
                let class = builtin_types::lock_class(*mode)?;
                if !builtin_types::is(&ty, class) {
                    return None;
                }
                ty.child(0)
            }
            Receiver::SomeValue(inner) => {
                if self.params.contains_key("Some")
                    || self
                        .decls
                        .function_names
                        .lookup(self.file, "Some")
                        .is_some()
                {
                    return None;
                }
                Some(View::generic(
                    "Option",
                    vec![self.cached(inner)?],
                    self.file,
                ))
            }
            Receiver::Function(name, actuals) => {
                if self.params.contains_key(name.as_str()) {
                    return None;
                }
                if let Some(id) = self.decls.function_names.lookup(self.file, name) {
                    return self.function_result(self.decls.functions[id], actuals);
                }
                if name == "panic" {
                    return Some(View::Source(&NEVER, self.file));
                }
                let ty = FreeBuiltin::from_name(name)?.result();
                // Void also represents argument-dependent free builtins such
                // as join; only fixed, value-producing results ground a type.
                (!matches!(ty, Type::Void)).then(|| View::catalog(ty, self.file))
            }
            Receiver::Choice(arms) => self.choice_type(arms),
            Receiver::Literal(witness) => {
                let element = self
                    .cached(witness)
                    .unwrap_or(View::Source(&VOID, self.file));
                Some(View::generic("Array", vec![element], self.file))
            }
            Receiver::Variant(ty, variant, seed, actuals) => {
                self.variant_type(ty, variant, seed.as_ref(), actuals)
            }
            Receiver::Parameter(n) => {
                if let Some((_, ty)) = self.params.get(n.as_str()) {
                    Some(View::Source(ty, self.file))
                } else {
                    let id = self.decls.function_names.lookup(self.file, n)?;
                    let f = self.decls.functions[id];
                    Some(View::generic(
                        "$Callable",
                        vec![View::Source(&f.return_type, f.span.file_id)],
                        self.file,
                    ))
                }
            }
            Receiver::Declared(ty) => Some(View::Source(ty, self.file)),
            Receiver::CallbackInput(p, method) => {
                let ty = self.cached(p)?;
                let variant = self.transform(&ty, method)?.input?;
                ty.child(usize::from(variant == "Err"))
            }
            Receiver::MethodResult(p, method, _) | Receiver::Transform(p, method, _) => {
                let ty = self.cached(p)?;
                if let Some((result, _)) = self.synchronized_result(&ty, method.kind()) {
                    return Some(result);
                }
                if self.builtin_mutator(&ty, method) {
                    return match method.as_str() {
                        "increment" => {
                            static I64_TYPE: Type = Type::I64;
                            Some(View::Source(&I64_TYPE, self.file))
                        }
                        "remove" | "insert" if builtin_types::is(&ty, B::Map) => {
                            Some(View::generic("Option", vec![ty.child(1)?], self.file))
                        }
                        "remove" | "pop" => ty.child(0),
                        _ => Some(View::Source(&VOID, self.file)),
                    };
                }
                if let Some(contract) = self.transform(&ty, method) {
                    // Keep the ADT owner for chained projections. Never use
                    // the input's scalar type to erase a callback's result.
                    let owner = builtin_types::resolve(&ty)?.id;
                    let output = match receiver {
                        Receiver::Transform(_, _, edge) => edge.get().and_then(|v| self.cached(v)),
                        _ => None,
                    };
                    let args = (0..if owner == B::Result { 2 } else { 1 })
                        .map(|i| {
                            let role = if i == 1 {
                                "Err"
                            } else if owner == B::Option {
                                "Some"
                            } else {
                                "Ok"
                            };
                            if contract.retained == Some(role) {
                                ty.child(i)
                            } else if contract.wrap == Some(role) {
                                output.clone()
                            } else {
                                output
                                    .as_ref()
                                    .filter(|v| builtin_types::is(v, owner))
                                    .and_then(|v| v.child(i))
                            }
                            .unwrap_or(View::Source(&VOID, self.file))
                        })
                        .collect();
                    return Some(View::generic(owner.source_name(), args, self.file));
                }
                if !self.builtin_reader(&ty, method) {
                    return self.method_result(&ty, method);
                }
                self.reader_result(ty, method)
            }
            Receiver::Element(p) => {
                let ty = self.cached(p)?;
                match builtin_types::resolve(&ty).map(|r| r.id) {
                    Some(B::Array | B::FrozenArray | B::Option | B::Result | B::Range) => {
                        ty.child(0)
                    }
                    Some(B::Map) => Some(View::generic(
                        "$Tuple2",
                        vec![ty.child(0)?, ty.child(1)?],
                        self.file,
                    )),
                    Some(B::FrozenMap) => ty.child(1),
                    _ if matches!(*ty, Type::FixedArray(..)) => ty.child(0),
                    _ => None,
                }
            }
            Receiver::Field(p, field) => self.field_type(p, field),
            Receiver::Payload(p, variant, index) => {
                let ty = self.cached(p)?;
                let (Type::Named(name) | Type::Generic(name, _)) = &*ty else {
                    return None;
                };
                if self.decls.interface_names.lookup(ty.file(), name).is_some()
                    && self.decls.class_names.lookup(self.file, variant).is_some()
                {
                    return Some(View::built(Type::Named(variant.clone()), vec![], self.file));
                }
                if self.decls.enum_names.lookup(ty.file(), name).is_none()
                    && matches!(name.as_str(), "Option" | "Result")
                {
                    return ty.child(usize::from(variant == "Err"));
                }
                if name == "$Tuple2" && variant == "$tuple" {
                    return ty.child(*index);
                }
                let enum_id = self.decls.enum_names.lookup(ty.file(), name)?;
                let payload = self
                    .decls
                    .variants
                    .get(&(enum_id, variant.as_str()))?
                    .get(*index)?;
                self.types.project(
                    &ty,
                    payload,
                    &self.decls.enum_parameters[enum_id],
                    self.decls.enum_files[enum_id],
                    self.decls,
                )
            }
        }
    }
}
