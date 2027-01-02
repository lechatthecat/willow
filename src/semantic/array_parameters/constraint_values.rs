use super::*;

impl Shape {
    // Only provisional integer leaves adapt. Keep the first witness
    // for every other component, including a concrete Result sibling.
    // Declared types are borrowed, and symbolic children remain shared
    // until a leaf actually changes.
    pub(super) fn contextualize(&mut self, target: &Shape, names: &CollectionNames) {
        if self.depth == target.depth && !(target.literal && Rc::ptr_eq(&self.base, &target.base)) {
            self.refine_integer(&target.base.ty, Some(target), !target.literal, names);
        }
    }

    pub(super) fn refine_integer(
        &mut self,
        ty: &Type,
        target: Option<&Shape>,
        fixed: bool,
        names: &CollectionNames,
    ) -> bool {
        if !self.literal {
            return false;
        }
        let children = self
            .base
            .payload
            .as_ref()
            .map(std::slice::from_ref)
            .unwrap_or(&self.base.parts);
        if children.is_empty() {
            if !fixed
                || !matches!(
                    ty,
                    Type::I8
                        | Type::I16
                        | Type::I32
                        | Type::I64
                        | Type::U8
                        | Type::U16
                        | Type::U32
                        | Type::U64
                )
            {
                return false;
            }
            let Value::Known(t) = Value::known(ty.clone(), self.depth, names) else {
                unreachable!()
            };
            *self = t;
            return true;
        }
        let head = match &self.base.ty {
            Type::Named(n) | Type::Generic(n, _) => n,
            _ => return false,
        };
        let declared = match ty {
            Type::Generic(n, parts) if n == head => parts.as_slice(),
            Type::Named(n) if n == head => &[],
            _ => return false,
        };
        let mut changed = None;
        for (i, child) in children.iter().enumerate().filter(|(_, c)| c.literal) {
            let mut next = child.clone();
            let updated = if let Some(other) =
                target.and_then(|s| s.base.payload.as_ref().or_else(|| s.base.parts.get(i)))
            {
                child.depth == other.depth
                    && next.refine_integer(
                        &other.base.ty,
                        Some(other),
                        fixed || !other.literal,
                        names,
                    )
            } else if let Some(t) = declared.get(i) {
                let (leaf, depth) = names.component_type(t);
                child.depth == depth && next.refine_integer(leaf, None, true, names)
            } else {
                false
            };
            if updated {
                changed.get_or_insert_with(|| children.to_vec())[i] = next;
            }
        }
        let Some(mut parts) = changed else {
            return false;
        };
        self.literal = parts.iter().any(|t| t.literal);
        let payload = self.base.payload.is_some().then(|| parts.remove(0));
        self.base = Rc::new(Base {
            ty: self.base.ty.clone(),
            spelling: self.base.spelling.clone(),
            payload,
            parts,
        });
        true
    }

    pub(super) fn shifted(&self, delta: isize) -> Option<Self> {
        Some(Self {
            literal: self.literal,
            base: self.base.clone(),
            depth: self.depth.checked_add_signed(delta)?,
        })
    }

    pub(super) fn leaf(&self, name: &str) -> Type {
        if let Type::Generic(head, _) = &self.base.ty
            && !self.base.parts.is_empty()
        {
            #[cfg(test)]
            EMITTED_PARTS.set(EMITTED_PARTS.get() + self.base.parts.len());
            if head == "$fn" {
                let (result, inputs) = self.base.parts.split_last().expect("callable result");
                // Match the source-level fn signature. No shareability
                // proof is implied by a callable's parameter or result types.
                return Type::Closure(
                    inputs.iter().map(|s| s.signature(name)).collect(),
                    Box::new(result.signature(name)),
                    None,
                );
            }
            return Type::Generic(
                head.clone(),
                self.base.parts.iter().map(|s| s.signature(name)).collect(),
            );
        }
        let Some(payload) = &self.base.payload else {
            return self.base.ty.clone();
        };
        #[cfg(test)]
        WRAPPER_MATERIALIZATIONS.set(WRAPPER_MATERIALIZATIONS.get() + 1);
        B::Option.apply(vec![payload.signature(name)])
    }

    pub(super) fn materialize(&self, names: &CollectionNames) -> Type {
        self.signature(names.array_name.as_deref().unwrap_or("Array"))
    }

    pub(super) fn signature(&self, name: &str) -> Type {
        let mut ty = self.leaf(name);
        if let Type::Generic(base, _) = &mut ty
            && let Some(name) = &self.base.spelling
        {
            base.clone_from(name);
        }
        if self.depth == 0 {
            return ty;
        }
        for _ in 1..self.depth {
            ty = Type::Array(Box::new(ty));
        }
        Type::Generic(name.to_owned(), vec![ty])
    }
}

impl Value {
    // Context can type a literal expression but cannot retype a value
    // already evaluated without that context, including an indexed row.
    pub(super) fn bound(mut self, slots: &mut [Slot]) -> Self {
        match &mut self {
            Self::Known(t) => t.literal = false,
            Self::Slot(id, _) => {
                let mut pending = vec![*id];
                while let Some(id) = pending.pop() {
                    if std::mem::replace(&mut slots[id].bound, true) || !slots[id].grounded {
                        continue;
                    }
                    // Freeze only values already present at this binding.
                    // Later call-site evidence may still constrain an
                    // unresolved formal, but cannot retype these literals.
                    let slot = &mut slots[id];
                    for value in slot
                        .incoming
                        .iter_mut()
                        .chain(slot.composite.iter_mut().flat_map(|form| &mut form.parts))
                    {
                        match value {
                            Self::Known(shape) => shape.literal = false,
                            Self::Slot(child, _) => pending.push(*child),
                        }
                    }
                }
            }
        }
        self
    }

    pub(super) fn grounded(&self, slots: &[Slot]) -> bool {
        match self {
            Self::Known(_) => true,
            Self::Slot(id, _) => slots[*id].grounded,
        }
    }

    pub(super) fn integer_literal(names: &CollectionNames) -> Self {
        let Self::Known(mut shape) = Self::known(Type::I64, 0, names) else {
            unreachable!()
        };
        shape.literal = true;
        Self::Known(shape)
    }

    pub(super) fn declared(mut ty: &Type, names: &CollectionNames) -> Self {
        let mut depth = 0;
        while let Some(t) = element(ty, names) {
            ty = t;
            depth += 1;
        }
        Self::known(ty.clone(), depth, names)
    }

    pub(super) fn known(mut ty: Type, depth: usize, names: &CollectionNames) -> Self {
        let mut spelling = None;
        if let Type::Generic(n, _) = &mut ty
            && let Some(id @ (B::Map | B::FrozenMap | B::FrozenArray)) = collection(n, names)
            && n != id.source_name()
        {
            spelling = Some(std::mem::replace(n, id.source_name().into()));
        }
        Self::Known(Shape {
            literal: false,
            base: Rc::new(Base {
                ty,
                spelling,
                payload: None,
                parts: Vec::new(),
            }),
            depth,
        })
    }

    pub(super) fn shifted(self, delta: isize) -> Option<Self> {
        match self {
            Self::Slot(id, d) => Some(Self::Slot(id, d + delta)),
            Self::Known(t) => t.shifted(delta).map(Self::Known),
        }
    }
}

impl CollectionNames {
    pub(super) fn parameter_keys(&mut self, key: &str, n: usize) -> &[String] {
        // A declared method can share a spelling with an intrinsic in
        // another class. Preserve the spelling until receiver resolution.
        let fixed = super::super::intrinsics::MethodName::classify(key).fixed_spelling();
        let base = self.next_parameter;
        let keys = self.parameters.entry(key.to_owned()).or_default();
        self.next_parameter += n.saturating_sub(keys.len());
        keys.extend((keys.len()..n).enumerate().map(|(i, pos)| match fixed {
            Some(method) => format!("@{pos}:{method}"),
            None => format!("@{}", base + i),
        }));
        keys
    }
    // Cache the declaring owner independently of instantiated arguments.
    pub(super) fn owner(&self, name: &str, key: &str) -> Option<&Members> {
        // Match IfaceComposition::merge. Own declarations override all
        // parents, otherwise the last parent providing the member wins.
        // Desugaring diagnoses unrelated default implementations.
        let mut cache = self.inherited.borrow_mut();
        let lookup = |n: &str| (n.to_owned(), key.to_owned());
        let mut work = vec![(name, false)];
        while let Some((current, done)) = work.pop() {
            let k = lookup(current);
            if !done && cache.contains_key(&k) {
                continue;
            }
            let Some(m) = self.members.get(current) else {
                continue;
            };
            if done {
                let owner = m
                    .bases
                    .iter()
                    .rev()
                    .find_map(|b| cache.get(&lookup(b)).cloned().flatten());
                cache.insert(k, owner);
            } else if m.types.contains_key(key) {
                cache.insert(k, Some(current.to_owned()));
            } else {
                // A pending declaration breaks cycles until the ordinary
                // inheritance check can report the invalid graph.
                cache.insert(k, None);
                work.push((current, true));
                work.extend(m.bases.iter().map(|b| (b.as_str(), false)));
            }
        }
        let owner = cache.get(&lookup(name))?.as_ref()?;
        let members = self.members.get(owner)?;
        // `Members::bases` records each base by name only, without the type
        // arguments a base clause may write. The receiver's arguments are
        // positions of the derived declaration, so an inherited member of a
        // generic owner has no known substitution and gives no inference.
        (owner == name || members.params.is_empty()).then_some(members)
    }
}

impl Members {
    pub(super) fn result(
        &self,
        key: &str,
        args: &[Type],
        arity: usize,
        names: &CollectionNames,
    ) -> Option<Value> {
        let (n, ty) = self.types.get(key)?;
        if *n != arity || (!self.params.is_empty() && args.len() != self.params.len()) {
            return None;
        }
        let ty = ty.substitute_names(|name| self.params.get(name).map(|&i| args[i].clone()));
        Some(Value::declared(&ty, names))
    }
}

impl Components {
    pub(super) fn connect_collection(
        &mut self,
        i: usize,
        slots: &mut [Slot],
        queue: &mut Vec<usize>,
        snapshots: &mut Vec<(usize, isize, usize)>,
        names: &CollectionNames,
    ) {
        for j in 0..slots[i].methods.len() {
            let m = &slots[i].methods[j];
            let (root, offset) = self.find(i);
            if self.depth[root] + offset + m.delta <= 0 {
                continue;
            }
            let (output, delta) = (m.output, m.delta);
            let mut link = |slots: &mut [Slot], out, shift: isize| {
                self.unify((i, shift), (out, 0), queue);
                constrain(slots, i, Some(Value::Slot(out, -shift)));
            };
            if let Some(shift) = array_relation(&m.method, m.arity) {
                link(slots, output, delta + shift);
            } else if m.method == "freeze" && m.arity == 0 {
                // A frozen snapshot shares its element type, while
                // retaining a distinct outer collection identity.
                snapshots.push((i, delta, output));
            } else if m.method == "join" && m.arity == 1 {
                constrain(
                    slots,
                    i,
                    Value::declared(&Type::String, names).shifted(1 - delta),
                );
            }
        }
    }

    pub(super) fn connect_snapshots(
        &mut self,
        slots: &mut [Slot],
        snapshots: &[(usize, isize, usize)],
        queue: &mut Vec<usize>,
    ) {
        // Index selections by the receiver component and its signed depth.
        // An alias or a containing literal can move the selection arbitrarily
        // far from freeze. Equate only elements, never the two containers.
        if !snapshots.is_empty() {
            let mut selections = HashMap::new();
            for (id, slot) in slots.iter().enumerate() {
                for edge in &slot.methods {
                    if matches!(edge.method.as_str(), "$element" | "$iteration") {
                        let (root, d) = self.find(id);
                        selections
                            .entry((root, d + edge.delta))
                            .or_insert(edge.output);
                    }
                }
            }
            let mut pairs = Vec::new();
            for &(i, delta, output) in snapshots {
                let (root, d) = self.find(output);
                if let Some(&out) = selections.get(&(root, d - 1)) {
                    constrain(slots, i, Some(Value::Slot(out, -delta)));
                    pairs.push(((i, delta), (out, 0)));
                }
            }
            for (input, out) in pairs {
                self.unify(input, out, queue);
            }
        }
    }

    pub(super) fn find(&mut self, id: usize) -> (usize, isize) {
        let (p, d) = self.parent[id];
        if p == id {
            return (p, d);
        }
        let (root, offset) = self.find(p);
        self.parent[id] = (root, d + offset);
        self.parent[id]
    }

    // depth(b) = depth(a) + delta
    pub(super) fn join(&mut self, a: usize, b: usize, delta: isize) -> Option<(usize, usize)> {
        let (mut x, l) = self.find(a);
        let (mut y, r) = self.find(b);
        if x == y {
            return None;
        }
        let mut d = l + delta - r;
        if self.size[x] < self.size[y] {
            std::mem::swap(&mut x, &mut y);
            d = -d;
        }
        self.parent[y] = (x, d);
        self.size[x] += self.size[y];
        self.depth[x] = self.depth[x].max(self.depth[y] - d);
        if self.head[x].is_none() {
            self.head[x] = self.head[y].map(|(owner, depth)| (owner, depth - d));
        }
        if let Some((first, last)) = self.pending[y].take() {
            if let Some((_, tail)) = &mut self.pending[x] {
                self.next[*tail] = Some(first);
                *tail = last;
            } else {
                self.pending[x] = Some((first, last));
            }
        }
        Some((x, y))
    }

    // Merging two established groups also equates the corresponding
    // children. Each successful union retires exactly one set of ports.
    pub(super) fn link(
        &mut self,
        group: usize,
        role: usize,
        child: (usize, isize),
        queue: &mut Vec<usize>,
    ) {
        let root = self.find(group).0;
        let Some(other) = self.ports[root][role].replace(child) else {
            return;
        };
        self.unify(child, other, queue);
    }

    pub(super) fn unify(
        &mut self,
        child: (usize, isize),
        other: (usize, isize),
        queue: &mut Vec<usize>,
    ) {
        let mut pairs = vec![(child, other)];
        while let Some(((a, l), (b, r))) = pairs.pop() {
            let Some((parent, old)) = self.join(a, b, l - r) else {
                continue;
            };
            for k in 0..2 {
                if let Some(v) = self.ports[old][k].take()
                    && let Some(u) = self.ports[parent][k].replace(v)
                {
                    pairs.push((v, u));
                }
            }
            if self.head[parent].is_some() && self.pending[parent].is_some() {
                queue.push(parent);
            }
        }
    }
}

impl CollectionNames {
    pub(super) fn link_signatures(
        &self,
        slots: &mut [Slot],
        left: &Rc<ClosureSignature>,
        right: &Rc<ClosureSignature>,
    ) {
        if Rc::ptr_eq(left, right) || left.parameters.len() != right.parameters.len() {
            return;
        }
        let l = Rc::as_ptr(left);
        let r = Rc::as_ptr(right);
        if self
            .signature_pairs
            .borrow_mut()
            .insert((l.min(r), l.max(r)), (left.clone(), right.clone()))
            .is_some()
        {
            return;
        }
        #[cfg(test)]
        COMPONENT_VISITS.set(COMPONENT_VISITS.get() + left.parameters.len() + 1);
        let mut link = |a: &Value, b: &Value| {
            if matches!(a, Value::Slot(..)) {
                link_value(slots, Some(a), b);
            } else {
                link_value(slots, Some(b), a);
            }
        };
        for ((i, a), (j, b)) in left.parameters.iter().zip(&right.parameters) {
            if i == j {
                link(a, b);
            }
        }
        if let (Some(a), Some(b)) = (&left.result, &right.result) {
            link(a, b);
        }
    }
}

impl CollectionNames {
    // Fixed lengths are validated by ordinary checking. Only the component
    // relation counts fixed and dynamic dimensions alike, so an array
    // literal can supply evidence without changing its declared target.
    pub(super) fn component_type<'a>(&self, mut ty: &'a Type) -> (&'a Type, usize) {
        let mut depth = 0;
        loop {
            ty = match ty {
                Type::FixedArray(item, _) => item,
                _ if let Some(item) = element(ty, self) => item,
                _ => return (ty, depth),
            };
            depth += 1;
        }
    }

    pub(super) fn fixed_view(&self, value: &Value) -> Option<Value> {
        let Value::Known(t) = value else { return None };
        if !matches!(t.base.ty, Type::FixedArray(..)) {
            return None;
        }
        let mut cache = self.fixed_components.borrow_mut();
        let (_, view) = cache.entry(Rc::as_ptr(&t.base)).or_insert_with(|| {
            let (leaf, depth) = self.component_type(&t.base.ty);
            (t.base.clone(), Value::known(leaf.clone(), depth, self))
        });
        view.clone().shifted(t.depth as isize)
    }

    pub(super) fn callable_at(
        &self,
        slots: &[Slot],
        value: &Value,
    ) -> Option<(isize, Rc<ClosureSignature>)> {
        match value {
            Value::Slot(id, delta) => {
                let (at, sig) = slots[*id].callable.as_ref()?;
                Some((at - delta, sig.clone()))
            }
            Value::Known(t) if matches!(t.base.ty, Type::Fn(..) | Type::Closure(..)) => {
                let mut cache = self.callables.borrow_mut();
                let sig = cache
                    .entry(Rc::as_ptr(&t.base))
                    .or_insert_with(|| DeclaredSignature {
                        _owner: t.base.clone(),
                        signature: declared_callable(&t.base.ty, &HashSet::new(), self)
                            .expect("function type"),
                        linked: HashSet::new(),
                    });
                Some((-(t.depth as isize), sig.signature.clone()))
            }
            _ => None,
        }
    }

    // The original component and its array depth travel together. In
    // particular, a typed element can precede or follow an inferred one.
    pub(super) fn aggregate(slots: &[Slot], v: &Value) -> Option<Value> {
        match v {
            Value::Slot(id, d) => slots[*id].aggregate.clone()?.shifted(*d),
            Value::Known(t) if matches!(t.base.ty, Type::Generic(..)) => Some(v.clone()),
            _ => None,
        }
    }

    pub(super) fn install(&self, slots: &mut [Slot], id: usize, delta: isize, value: &Value) {
        // A collection slot can be populated by a store as well as by
        // a literal. Preserve its proven index depth through either route.
        let dimensions = match value {
            Value::Known(s) => s.depth,
            Value::Slot(other, d) => (1 + slots[*other].nested).saturating_add_signed(*d),
        };
        slots[id].nested = slots[id]
            .nested
            .max(dimensions.saturating_add_signed(-delta - 1));
        // The ordinary equality edges still connect every alternative,
        // including its reverse wrapper projection. One representative
        // suffices to seed that graph from an extracted payload.
        if slots[id].variant.is_none()
            && let Value::Slot(other, d) = value
            && let Some((origin, depth, owner)) = slots[*other].variant
        {
            slots[id].variant = Some((origin, depth + d - delta, owner));
        }
        if slots[id].callable.is_none() && slots[id].aggregate.is_none() {
            let view = self.fixed_view(value);
            let component = view.as_ref().unwrap_or(value);
            if let Some((offset, sig)) = self.callable_at(slots, component) {
                slots[id].callable = Some((offset + delta, sig));
            } else {
                slots[id].aggregate =
                    Self::aggregate(slots, component).and_then(|v| v.shifted(-delta));
            }
            link_value(slots, Some(&Value::Slot(id, delta)), value);
        } else {
            self.expected(slots, Some(&Value::Slot(id, delta)), value);
        }
    }

    // Borrow the annotation down to its unresolved leaves. A deep Option or
    // tuple chain must not materialize each intermediate type on the way.
    pub(super) fn typed_components(&self, slots: &mut [Slot], source: usize, ty: &Rc<Base>) {
        if self
            .component_types
            .borrow_mut()
            .insert((source, Rc::as_ptr(ty)), ty.clone())
            .is_some()
        {
            return;
        }
        let mut pending = vec![(source, &ty.ty)];
        let mut evidence = Vec::new();
        let mut links = Vec::new();
        while let Some((id, t)) = pending.pop() {
            let Type::Generic(head, params) = t else {
                continue;
            };
            let form = slots[id].composite.as_ref().expect("aggregate");
            // A declared root uses the canonical collection name while
            // nested annotations can still carry the imported spelling.
            let name = if std::ptr::eq(t, &ty.ty) {
                ty.spelling.as_ref().unwrap_or(head)
            } else {
                head
            };
            if name != &form.head
                && form
                    .collection
                    .is_none_or(|kind| collection(name, self) != Some(kind))
            {
                continue;
            }
            #[cfg(test)]
            COMPONENT_VISITS.set(COMPONENT_VISITS.get() + form.parts.len());
            for (part, ty) in form.parts.iter().zip(params) {
                let Value::Slot(child, depth) = part else {
                    continue;
                };
                let (ty, dimensions) = self.component_type(ty);
                let level = *depth - dimensions as isize;
                if let Some(Value::Slot(next, pos)) = slots[*child].aggregate
                    && pos + level == 0
                {
                    pending.push((next, ty));
                } else if let Some((pos, sig)) = &slots[*child].callable
                    && *pos == level
                    && let Some(context) = declared_callable(ty, &HashSet::new(), self)
                {
                    links.push((sig.clone(), context));
                } else {
                    // Remove the synthetic component depth and restore
                    // the declared dimensions at the original slot.
                    evidence.push((*child, Value::declared(ty, self).shifted(-level)));
                }
            }
        }
        for (child, value) in evidence {
            constrain(slots, child, value);
        }
        for (l, r) in links {
            self.link_signatures(slots, &l, &r);
        }
    }

    // Pair only matching constructors at the same element depth. Each
    // constructor pair is expanded once, even when many aliases meet.
    pub(super) fn aggregate_links(&self, slots: &mut [Slot], left: &Value, right: &Value) {
        let mut pending = vec![(left.clone(), right.clone())];
        while let Some((a, b)) = pending.pop() {
            if let Some((x, l)) = self.callable_at(slots, &a)
                && let Some((y, r)) = self.callable_at(slots, &b)
                && x == y
            {
                self.link_signatures(slots, &l, &r);
                continue;
            }
            match (Self::aggregate(slots, &a), Self::aggregate(slots, &b)) {
                (Some(Value::Slot(i, d)), Some(Value::Slot(j, e))) if d == e && i != j => {
                    if !self
                        .component_pairs
                        .borrow_mut()
                        .insert((i.min(j), i.max(j)))
                    {
                        continue;
                    }
                    let form = slots[i].composite.as_ref().expect("aggregate");
                    let target = slots[j].composite.as_ref().expect("aggregate");
                    if form.transform.is_none()
                        && target.transform.is_none()
                        && (form.head == target.head
                            || (form.collection.is_some() && form.collection == target.collection))
                    {
                        #[cfg(test)]
                        COMPONENT_VISITS.set(COMPONENT_VISITS.get() + form.parts.len());
                        let start = pending.len();
                        pending
                            .extend(form.parts.iter().cloned().zip(target.parts.iter().cloned()));
                        for (left, right) in &pending[start..] {
                            if matches!(left, Value::Slot(..)) {
                                link_value(slots, Some(left), right);
                            } else {
                                link_value(slots, Some(right), left);
                            }
                        }
                    }
                }
                (Some(Value::Slot(i, d)), Some(Value::Known(t)))
                | (Some(Value::Known(t)), Some(Value::Slot(i, d)))
                    if d == t.depth as isize =>
                {
                    self.typed_components(slots, i, &t.base);
                }
                _ => {}
            }
        }
    }

    pub(super) fn condition(&self, slots: &mut [Slot], value: Option<&Value>) {
        if let Some(Value::Slot(..)) = value {
            self.expected(slots, value, &Value::declared(&Type::Bool, self));
        }
    }

    // A function type constrains its components in the same way at
    // arguments, returns, initializers and stores. The relative offset
    // includes surrounding arrays and the synthetic dimension of a join.
    pub(super) fn expected(&self, slots: &mut [Slot], actual: Option<&Value>, target: &Value) {
        let Some(v @ Value::Slot(id, _)) = actual else {
            return;
        };
        let view = self.fixed_view(target);
        let component = view.as_ref().unwrap_or(target);
        if slots[*id].aggregate.is_some() {
            self.aggregate_links(slots, v, component);
        } else if let Some((at, sig)) = self.callable_at(slots, v)
            && let Some((other, context)) = self.callable_at(slots, component)
            && at == other
        {
            if let Value::Known(t) = component
                && !self
                    .callables
                    .borrow_mut()
                    .get_mut(&Rc::as_ptr(&t.base))
                    .expect("indexed signature")
                    .linked
                    .insert(*id)
            {
                return;
            }
            self.link_signatures(slots, &context, &sig);
        }
        link_value(slots, actual, target);
    }
}

impl Binding {
    pub(super) fn value(value: Option<Value>) -> Self {
        Self {
            value,
            target: None,
            closure: None,
        }
    }
}

impl Calls<'_> {
    pub(super) fn bind(
        &self,
        binding: &LetStmt,
        values: &mut HashMap<ExprId, Value>,
        slots: &mut [Slot],
        generics: &HashSet<&str>,
        declared: Option<Rc<ClosureSignature>>,
        callable: (Option<Rc<str>>, Option<Rc<ClosureSignature>>),
    ) -> Binding {
        let (target, closure) = callable;
        let closure = closure.or_else(|| signature_of(slots, values.get(&binding.init.id())));
        if let (Some(sig), Some(actual)) = (&declared, &closure)
            && signature_of(slots, values.get(&binding.init.id())).is_none()
        {
            self.names.link_signatures(slots, sig, actual);
        }
        let target = target.filter(|_| !binding.mutable);
        let closure = declared.or(closure);
        let value = binding
            .ty
            .as_ref()
            .filter(|t| concrete(t, generics))
            .map(|t| {
                let declared = Value::declared(t, self.names);
                self.names
                    .expected(slots, values.get(&binding.init.id()), &declared);
                declared
            })
            .or_else(|| values.remove(&binding.init.id()).map(|v| v.bound(slots)));
        Binding {
            value,
            target,
            closure,
        }
    }
    pub(super) fn callable(
        &self,
        init: &Expr,
        scopes: &Scopes<Binding>,
        results: &mut HashMap<ExprId, Rc<ClosureSignature>>,
    ) -> (Option<Rc<str>>, Option<Rc<ClosureSignature>>) {
        match &init.kind {
            ExprKind::Lambda { .. } => (None, results.remove(&init.id())),
            ExprKind::Var { name } => match scopes.get(name) {
                Some(local) => (local.target.clone(), local.closure.clone()),
                None => (
                    Some(Rc::from(name.as_str())),
                    self.signatures.inputs.get(name.as_str()).cloned(),
                ),
            },
            _ => (None, None),
        }
    }

    // The enclosing callable supplies the wrapper head. Its error is
    // only a default: explicit source evidence may require an Into call.
    pub(super) fn propagation_source(
        &self,
        mut source: Value,
        enclosing: Option<&Value>,
        slots: &mut Vec<Slot>,
    ) -> Value {
        let names = self.names;
        if let Some(Value::Known(ret)) = enclosing
            && ret.depth == 0
            && let Some(owner @ (B::Option | B::Result)) =
                super::super::builtin_types::resolve(&ret.base.ty).map(|r| r.id)
            && !names.members.contains_key(owner.source_name())
        {
            source = pattern_source(&source, owner, &mut PatternSources::new(), names, slots);
            if owner == B::Result
                && let Some(Value::Slot(id, d)) =
                    projected(source.clone(), "unwrap_err", 0, names, slots)
                && let Some(Value::Known(error)) =
                    resolved_method(Value::Known(ret.clone()), "unwrap_err", 0, names)
            {
                slots[id].error_default = error.shifted(-d);
            }
        }
        source
    }

    pub(super) fn expression(
        &self,
        expr: &Expr,
        scopes: &Scopes<Binding>,
        values: &mut HashMap<ExprId, Value>,
        enclosing: Option<&Value>,
        slots: &mut Vec<Slot>,
    ) {
        let names = self.names;
        let ty = match &expr.kind {
            ExprKind::Unary { data } => {
                if let Some(v) = values.remove(&data.expr.id()) {
                    // Unary operators preserve the operand type. In particular
                    // ! admits both integers and bool, so only a concrete
                    // operand or result context can ground the shared slot.
                    values.insert(expr.id(), v);
                }
                return;
            }
            ExprKind::Range { data } => {
                for bound in [&data.start, &data.end] {
                    names.expected(
                        slots,
                        values.get(&bound.id()),
                        &Value::declared(&Type::I64, names),
                    );
                }
                super::super::type_checker::types::range_type()
            }
            ExprKind::Index { array, index } => {
                names.expected(
                    slots,
                    values.get(&index.id()),
                    &Value::declared(&Type::I64, names),
                );
                if let Some(v) = values
                    .remove(&array.id())
                    .and_then(|v| indexed(v, names, slots))
                {
                    values.insert(expr.id(), v.bound(slots));
                }
                return;
            }
            ExprKind::Integer { .. } => {
                values.insert(expr.id(), Value::integer_literal(names));
                return;
            }
            ExprKind::Bool { .. } => Type::Bool,
            ExprKind::Char { .. } => Type::Char,
            ExprKind::Float { .. } => Type::F64,
            ExprKind::String { .. } => Type::String,
            ExprKind::Var { name } => {
                if let Some(v) = match scopes.get(name) {
                    Some(b) => b.value.as_ref(),
                    None if name == "None"
                        && !self.signatures.returns.contains_key(name.as_str())
                        && !names.members.contains_key(name) =>
                    {
                        if let Some(v) = empty_option(names, slots) {
                            values.insert(expr.id(), v);
                        }
                        return;
                    }
                    None if let Some(f) = FreeBuiltin::from_name(name)
                        && f.addressable()
                        && !self.signatures.returns.contains_key(name.as_str()) =>
                    {
                        let mut cache = self.signatures.builtin_values.borrow_mut();
                        let value = cache.entry(f).or_insert_with(|| {
                            let params = f.fixed_parameters().expect("addressable builtin");
                            Value::known(
                                Type::Fn(params.to_vec(), Box::new(f.result()), None),
                                0,
                                names,
                            )
                        });
                        values.insert(expr.id(), value.clone());
                        return;
                    }
                    None => self.signatures.functions.get(name.as_str()).map(|cell| {
                        cell.get_or_init(|| {
                            function_value(self.signatures.inputs[name.as_str()].clone(), slots)
                        })
                    }),
                } {
                    values.insert(expr.id(), v.clone());
                }
                return;
            }
            ExprKind::TryPropagate { expr: inner } => {
                let Some(source) = values.remove(&inner.id()) else {
                    return;
                };
                let source = self.propagation_source(source, enclosing, slots);
                if let Some(v) = projected(source, "unwrap", 0, names, slots) {
                    values.insert(expr.id(), v);
                }
                return;
            }
            ExprKind::New { data } => {
                if let Some(owner) = names.members.get(&data.class_name) {
                    if data.type_args.is_empty()
                        && !owner.params.is_empty()
                        && let Some(v) = infer_constructor(
                            &data.class_name,
                            "$new",
                            &data.args,
                            owner,
                            values,
                            names,
                            slots,
                        )
                    {
                        values.insert(expr.id(), v);
                        return;
                    }
                    for (key, arg) in names
                        .parameters
                        .get("$new")
                        .into_iter()
                        .flatten()
                        .zip(&data.args)
                    {
                        if let Some(input @ Value::Slot(..)) = values.get(&arg.expr.id())
                            && let Some(t) =
                                owner.result(key, &data.type_args, data.args.len(), names)
                        {
                            names.expected(slots, Some(input), &t);
                        }
                    }
                }
                if data.type_args.is_empty() {
                    Type::Named(data.class_name.clone())
                } else {
                    Type::Generic(data.class_name.clone(), data.type_args.clone())
                }
            }
            ExprKind::StaticField { data } => {
                if data.class == "Option"
                    && data.field == "None"
                    && let Some(v) = empty_option(names, slots)
                {
                    values.insert(expr.id(), v);
                } else if let Some(t) = static_field(names, &data.class, &data.field) {
                    values.insert(expr.id(), t);
                }
                return;
            }
            ExprKind::FieldAccess { object, field, .. } => {
                if let Some(v) = values
                    .remove(&object.id())
                    .and_then(|v| projected(v, &format!(".{field}"), 0, names, slots))
                {
                    values.insert(expr.id(), v);
                }
                return;
            }
            ExprKind::Binary { data } => {
                if let Some(v) = binary_value(data, values, names, slots) {
                    values.insert(expr.id(), v);
                }
                return;
            }
            ExprKind::MethodCall { data } => {
                if let Some(result) = method_constraints(data, values, names, slots) {
                    values.insert(expr.id(), result.bound(slots));
                }
                return;
            }
            ExprKind::StaticCall { data } => {
                if let Some(v) = constructor_result(data, names, slots, values) {
                    values.insert(expr.id(), v);
                }
                return;
            }
            ExprKind::ArrayLiteral { .. } | ExprKind::Ternary { .. } | ExprKind::Match { .. } => {
                let v = join_children(names, expr, slots, values);
                values.insert(expr.id(), v);
                return;
            }
            ExprKind::Call { data } => {
                match scopes.get(&data.callee) {
                    Some(binding) if let Some(target) = &binding.target => {
                        self.collect(target, data, expr.id(), values, slots)
                    }
                    Some(binding) => {
                        let Some(signature) = binding.closure.clone().or_else(|| {
                            let (offset, sig) =
                                names.callable_at(slots, binding.value.as_ref()?)?;
                            (offset == 0).then_some(sig)
                        }) else {
                            return;
                        };
                        apply_parameters(&signature.parameters, data, values, slots, names);
                        if let Some(v) = &signature.result {
                            values.insert(expr.id(), v.clone());
                        }
                    }
                    None => self.collect(&data.callee, data, expr.id(), values, slots),
                }
                return;
            }
            _ => return,
        };
        values.insert(expr.id(), Value::known(ty, 0, names));
    }
    pub(super) fn collect(
        &self,
        callee: &str,
        data: &CallExpr,
        id: ExprId,
        values: &mut HashMap<ExprId, Value>,
        slots: &mut Vec<Slot>,
    ) {
        #[cfg(test)]
        NAME_BYTES.with(|c| c.set(c.get() + callee.len()));
        if let Some(params) = self.signatures.inputs.get(callee) {
            apply_parameters(&params.parameters, data, values, slots, self.names);
        }
        let inferred = self
            .signatures
            .generic
            .get(callee)
            .filter(|_| data.type_args.is_empty())
            .and_then(|f| inferred_result(f, data, values, self.names, slots));
        let generic = self
            .signatures
            .generic
            .get(callee)
            .filter(|f| f.type_params.len() == data.type_args.len());
        let instantiated = generic.and_then(|f| {
            let args: HashMap<_, _> = f.type_params.iter().zip(&data.type_args).collect();
            let instantiate = |ty: &Type| ty.substitute_names(|n| args.get(n).copied().cloned());
            for (p, a) in f.params.iter().zip(&data.args) {
                if let Some(input @ Value::Slot(..)) = values.get(&a.expr.id()) {
                    let ty = instantiate(&p.ty);
                    if ty != p.ty {
                        self.names
                            .expected(slots, Some(input), &Value::declared(&ty, self.names));
                    }
                }
            }
            self.signatures.returns[callee]
                .is_none()
                .then(|| Value::declared(&instantiate(&f.return_type), self.names))
        });
        let result = match self.signatures.returns.get(callee) {
            Some(None) => instantiated.or(inferred),
            Some(declared) => declared.clone(),
            None if matches!(callee, "Ok" | "Err" | "Some") && data.args.len() == 1 => values
                .remove(&data.args[0].expr.id())
                .and_then(|v| projected(v, &format!("${callee}"), 1, self.names, slots)),
            None => FreeBuiltin::from_name(callee).and_then(|f| {
                if f.interpolates(data.args.len()) {
                    let (spec, arguments) = data.args.split_first()?;
                    let ExprKind::String { value } = &spec.expr.kind else {
                        return None;
                    };
                    let formats = FreeBuiltin::interpolation_parameters(value).ok()?;
                    if formats.len() != arguments.len() || !data.type_args.is_empty() {
                        return None;
                    }
                    for (expected, arg) in formats.into_iter().zip(arguments) {
                        if let Some(ty) = expected
                            && let Some(v @ Value::Slot(..)) = values.get(&arg.expr.id())
                        {
                            self.names
                                .expected(slots, Some(v), &Value::declared(ty, self.names));
                        }
                    }
                } else if let Some(params) = f.fixed_parameters() {
                    if params.len() != data.args.len() || !data.type_args.is_empty() {
                        return None;
                    }
                    for (param, arg) in params.iter().zip(&data.args) {
                        if let Some(actual @ Value::Slot(..)) = values.get(&arg.expr.id()) {
                            self.names.expected(
                                slots,
                                Some(actual),
                                &Value::declared(param, self.names),
                            );
                        }
                    }
                }
                if f != FreeBuiltin::Join {
                    return Some(Value::declared(&f.result(), self.names));
                }
                let mut parts: Vec<_> = data
                    .args
                    .iter()
                    .map(|a| projected(values.remove(&a.expr.id())?, "join", 0, self.names, slots))
                    .collect();
                match parts.len() {
                    0 => None,
                    1 => parts.pop().flatten(),
                    n => Some(composite(&crate::parser::tuples::name(n), parts, slots)),
                }
            }),
        };
        if let Some(v) = result {
            values.insert(id, v);
        }
    }
}

impl Lexical {
    pub(super) fn collect(
        &mut self,
        event: AstEvent<'_>,
        scopes: &mut Scopes<Binding>,
        values: &mut HashMap<ExprId, Value>,
        names: &CollectionNames,
        slots: &mut Vec<Slot>,
    ) {
        let Self {
            projections,
            patterns,
            owners,
            scrutinees,
            bindings,
        } = self;
        match event {
            AstEvent::Stmt(Stmt::For(stmt)) => {
                if matches!(stmt.iterable.kind, ExprKind::Range { .. }) {
                    bindings.insert(stmt.name.clone(), Value::declared(&Type::I64, names));
                } else {
                    projections.insert(stmt.name.as_ptr(), (stmt.iterable.id(), "$iteration"));
                }
            }
            AstEvent::Bind(name) => {
                let bound = bindings.remove(name).or_else(|| {
                    let (id, method) = projections.remove(&name.as_ptr())?;
                    projected(values.remove(&id)?, method, 0, names, slots)
                });
                scopes.insert(
                    name.to_owned(),
                    Binding::value(bound.map(|v| v.bound(slots))),
                );
            }
            AstEvent::LockBinding(b) => {
                let inner = values.remove(&b.target.id()).and_then(|v| {
                    let head = super::super::builtin_types::lock_class(b.mode)?.source_name();
                    projected(v, &format!("$arg:{head}"), 0, names, slots)
                });
                scopes.insert(
                    b.name.to_owned(),
                    Binding::value(inner.map(|v| v.bound(slots))),
                );
            }
            AstEvent::ExitStmt(Stmt::IndexAssign(a)) => {
                names.expected(
                    slots,
                    values.get(&a.index.id()),
                    &Value::declared(&Type::I64, names),
                );
                if let Some(t) = values
                    .remove(&a.array.id())
                    .and_then(|v| indexed(v, names, slots))
                {
                    names.expected(slots, values.get(&a.value.id()), &t);
                    if let Some(v) = values.get(&a.value.id()) {
                        names.expected(slots, Some(&t), v);
                    }
                }
            }
            AstEvent::ExitStmt(Stmt::StaticFieldAssign(a)) => {
                if let Some(t) = static_field(names, &a.class, &a.field) {
                    names.expected(slots, values.get(&a.value.id()), &t);
                }
            }
            AstEvent::ExitStmt(Stmt::FieldAssign(a)) => {
                if let Some(t) = values
                    .remove(&a.object.id())
                    .and_then(|v| projected(v, &format!(".{}", a.field), 0, names, slots))
                {
                    names.expected(slots, values.get(&a.value.id()), &t);
                }
            }
            AstEvent::Expr(e) if let ExprKind::Select { data } = &e.kind => {
                for case in &data.cases {
                    match &case.kind {
                        SelectCaseKind::Join {
                            task,
                            binding,
                            cancel_aware,
                        } => {
                            projections.insert(
                                binding.as_ptr(),
                                (
                                    task.id(),
                                    if *cancel_aware { "join_result" } else { "join" },
                                ),
                            );
                        }
                        SelectCaseKind::Recv {
                            channel,
                            binding,
                            closed_aware,
                        } => {
                            projections.insert(
                                binding.as_ptr(),
                                (
                                    channel.id(),
                                    if *closed_aware { "recv_opt" } else { "recv" },
                                ),
                            );
                        }
                        _ => {}
                    }
                }
            }
            AstEvent::Expr(e) if let ExprKind::Match { data } = &e.kind => {
                for arm in &data.arms {
                    patterns.insert(arm.pattern.id(), data.scrutinee.id());
                    if let Pattern::EnumVariant { enum_name, .. }
                    | Pattern::EnumVariantTuple { enum_name, .. } = &arm.pattern
                        && let Some(owner @ (B::Option | B::Result)) = B::from_name(enum_name)
                        && !names.members.contains_key(enum_name)
                    {
                        owners.insert(data.scrutinee.id(), owner);
                    }
                    for guard in &arm.guard {
                        if let Guard::Let(g) = guard {
                            patterns.insert(g.pattern.id(), g.scrutinee.id());
                        }
                    }
                }
            }
            AstEvent::Pattern(p) => {
                if let Some(id) = patterns.remove(&p.id())
                    && let Some(v) = values.get(&id)
                {
                    // A qualified sibling identifies the owner for bare
                    // arms too. Share both Result slots across the match.
                    let source = if let Some(&owner) = owners.get(&id) {
                        pattern_source(v, owner, scrutinees, names, slots)
                    } else {
                        v.clone()
                    };
                    pattern_values(p, scrutinees, source, bindings, names, slots);
                }
            }

            _ => {}
        }
    }
}
