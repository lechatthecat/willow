use super::*;

pub(super) fn collection(name: &str, names: &CollectionNames) -> Option<B> {
    standard_collection(name).or_else(|| names.imports.get(name).copied())
}

pub(super) fn standard_collection(name: &str) -> Option<B> {
    match name {
        "std::collections::Array" => Some(B::Array),
        "std::collections::Map" => Some(B::Map),
        "std::collections::FrozenArray" => Some(B::FrozenArray),
        "std::collections::FrozenMap" => Some(B::FrozenMap),
        _ => None,
    }
}

pub(super) fn collection_names(program: &Program) -> CollectionNames {
    let mut names: HashMap<_, _> = crate::prelude::COLLECTION_TYPES
        .iter()
        .filter_map(|name| B::from_name(name).map(|id| ((*name).to_owned(), id)))
        .collect();
    for import in &program.imports {
        // An explicit local binding takes precedence over the implicit prelude.
        if let Some(local) = import
            .alias
            .as_deref()
            .or_else(|| import.path.rsplit("::").next())
        {
            names.remove(local);
        }
        if import.path == "std::collections" {
            if import.alias.is_none() {
                for id in [B::Array, B::Map] {
                    names.insert(id.source_name().into(), id);
                }
            }
            let module = import.alias.as_deref().unwrap_or("collections");
            for id in [B::Array, B::Map, B::FrozenMap, B::FrozenArray] {
                names.insert(format!("{module}::{}", id.source_name()), id);
            }
        } else if let Some(id) = standard_collection(&import.path) {
            names.insert(
                import
                    .alias
                    .as_deref()
                    .unwrap_or(id.source_name())
                    .to_owned(),
                id,
            );
        }
    }
    let mut index = CollectionNames {
        imports: names,
        ..Default::default()
    };
    for class in super::super::field_writes::classes(program) {
        if class.abi_storage.is_none() {
            index.imports.remove(&class.name);
        }
    }
    for item in &program.items {
        match item {
            Item::Enum(decl) => {
                index.imports.remove(&decl.name);
            }
            Item::Interface(decl) => {
                index.imports.remove(&decl.name);
            }
            _ => {}
        }
    }
    // Materializing an intermediate Map or frozen element also needs a
    // visible Array head. Resolve it once, with deterministic alias choice.
    if index.imports.get("Array") != Some(&B::Array) {
        index.array_name = index
            .imports
            .iter()
            .filter(|(_, id)| **id == B::Array)
            .map(|(name, _)| name)
            .min()
            .cloned()
            .or_else(|| Some("std::collections::Array".into()));
    }
    index
}

pub(super) fn element<'a>(ty: &'a Type, names: &CollectionNames) -> Option<&'a Type> {
    match ty {
        Type::Array(t) => Some(t),
        Type::Generic(name, args) if collection(name, names) == Some(B::Array) => args.first(),
        _ => None,
    }
}

pub(super) fn constrain(slots: &mut [Slot], id: usize, value: Option<Value>) {
    // A diverging expression contributes effects, but supplies no value.
    if matches!(&value, Some(Value::Known(s)) if s.base.ty == Type::Never) {
        return;
    }
    if let Some(v) = &value {
        slots[id].incoming.push(v.clone());
    }
    if let Some(Value::Slot(other, delta)) = value {
        slots[id].links.push((other, -delta));
        slots[other].links.push((id, delta));
    }
}

pub(super) fn link_value(slots: &mut [Slot], value: Option<&Value>, target: &Value) {
    if let Some(Value::Slot(id, delta)) = value {
        constrain(slots, *id, target.clone().shifted(-delta));
    }
}

pub(super) fn transforms(
    owner: &Value,
    op: AdtMethod,
) -> impl Iterator<Item = super::super::intrinsics::AdtTransform> {
    let known = match owner {
        Value::Known(s) => super::super::builtin_types::resolve(&s.base.ty).map(|r| r.id),
        Value::Slot(..) => None,
    };
    [B::Option, B::Result]
        .into_iter()
        .filter(move |b| known.is_none_or(|id| id == *b))
        .filter_map(move |b| op.transform(b))
}

pub(super) fn composite(head: &str, parts: Vec<Option<Value>>, slots: &mut Vec<Slot>) -> Value {
    compose(head, None, parts, slots)
}

pub(super) fn compose(
    head: &str,
    collection: Option<B>,
    parts: Vec<Option<Value>>,
    slots: &mut Vec<Slot>,
) -> Value {
    let parts: Vec<_> = parts
        .into_iter()
        .map(|part| {
            part.unwrap_or_else(|| {
                let child = slots.len();
                slots.push(Slot::default());
                Value::Slot(child, -1)
            })
        })
        .collect();
    let id = slots.len();
    let mut missing = 0;
    for v in &parts {
        if let Value::Slot(src, _) = v {
            slots[*src].dependents.push(id);
            missing += 1;
        }
    }
    // Keep unresolved components addressable in both directions. The
    // expected type of a tuple, frozen collection or other constructor
    // may be the only source of evidence for one of its children.
    let symbolic = head != "$fn"
        && (missing != 0
            || parts.iter().any(|v| match v {
                Value::Known(t) => matches!(t.base.ty, Type::Closure(..) | Type::Fn(..)),
                Value::Slot(..) => false,
            }));
    let grounded = parts.iter().all(|v| v.grounded(slots));
    slots.push(Slot {
        grounded,
        aggregate: symbolic.then_some(Value::Slot(id, 1)),
        composite: Some(Composite {
            transform: None,
            head: head.to_owned(),
            collection,
            parts,
        }),
        missing,
        ..Slot::default()
    });
    Value::Slot(id, -1)
}

pub(super) fn composite_shape(slots: &[Slot], id: usize, names: &CollectionNames) -> Option<Shape> {
    let form = slots[id].composite.as_ref()?;
    let parts = form
        .parts
        .iter()
        .map(|v| {
            let s = match v {
                Value::Known(t) => t.clone(),
                Value::Slot(src, d) => slots[*src].shape.as_ref()?.shifted(*d)?,
            };
            Some(s)
        })
        .collect::<Option<Vec<_>>>()?;
    if let Some(direction) = &form.transform {
        let (Transform::Result(method, _) | Transform::Context(method)) = direction;
        let [receiver, output] = parts.as_slice() else {
            return None;
        };
        if receiver.depth != 0 {
            return None;
        }
        let Some(contract) = super::super::builtin_types::resolve(&receiver.base.ty)
            .and_then(|r| method.transform(r.id))
        else {
            // A deferred receiver can turn out to own a user method.
            if matches!(direction, Transform::Context(_)) {
                return None;
            }
            let Value::Known(result) =
                resolved_method(Value::Known(receiver.clone()), &form.head, 1, names)?
            else {
                return None;
            };
            return result.shifted(1);
        };
        if matches!(direction, Transform::Context(_)) {
            return output.shifted(1);
        }
        let Some(wrap) = contract.wrap else {
            return output.shifted(1);
        };
        let result = match wrap {
            "Some" => resolved_method(Value::Known(output.clone()), "$Some", 1, names)?,
            _ => {
                let other = resolved_method(
                    Value::Known(receiver.clone()),
                    if wrap == "Ok" { "unwrap_err" } else { "unwrap" },
                    0,
                    names,
                )?;
                let Value::Known(other) = other else {
                    return None;
                };
                let mut fields = vec![output.clone(), other];
                if wrap == "Err" {
                    fields.reverse();
                }
                return Some(Shape {
                    depth: 1,
                    literal: false,
                    base: Rc::new(Base {
                        ty: Type::Generic("Result".into(), vec![]),
                        parts: fields,
                        payload: None,
                        spelling: None,
                    }),
                });
            }
        };
        let Value::Known(result) = result else {
            return None;
        };
        return result.shifted(1);
    }
    // A chain of inferred constructors retains one child handle per
    // edge. Materialize only the type that reaches a declaration.
    let Value::Known(mut shape) =
        Value::known(Type::Generic(form.head.clone(), Vec::new()), 1, names)
    else {
        unreachable!()
    };
    #[cfg(test)]
    SHARED_PARTS.set(SHARED_PARTS.get() + parts.len());
    shape.literal =
        matches!(form.head.as_str(), "Option" | "Result") && parts.iter().any(|t| t.literal);
    Rc::get_mut(&mut shape.base).expect("new shape").parts = parts;
    Some(shape)
}

pub(super) fn seed(slots: &mut [Slot], names: &CollectionNames) {
    let mut seen = vec![false; slots.len()];
    for start in 0..slots.len() {
        if seen[start] {
            continue;
        }
        let mut stack = vec![(start, false)];
        while let Some((id, exit)) = stack.pop() {
            if exit {
                // Untyped integer literals default only after looking for a
                // concrete integer context. Preserve the first unrelated
                // witness so the normal checker diagnoses conflicts in order.
                let mut candidates = slots[id].incoming.iter().filter_map(|v| {
                    match v {
                        Value::Known(s) => Some(s.clone()),
                        Value::Slot(other, d) => slots[*other].shape.as_ref()?.shifted(*d),
                    }
                    .filter(|s| s.depth > 0)
                });
                let mut first = candidates.next();
                if let Some(t) = &mut first {
                    for context in candidates {
                        if !t.literal {
                            break;
                        }
                        t.contextualize(&context, names);
                    }
                }
                slots[id].shape = first.or_else(|| composite_shape(slots, id, names));
                if let Some((from, i)) = slots[id].derived {
                    let edge = &slots[from].methods[i];
                    if let Some(v) = slots[from]
                        .shape
                        .as_ref()
                        .and_then(|s| s.shifted(edge.delta))
                        && let Some(Value::Known(out)) =
                            resolved_method(Value::Known(v), &edge.method, edge.arity, names)
                                .and_then(|v| v.shifted(1))
                    {
                        slots[id].shape = Some(out);
                    }
                }
                if slots[id].bound
                    && let Some(shape) = &mut slots[id].shape
                {
                    shape.literal = false;
                }
            } else if !std::mem::replace(&mut seen[id], true) {
                stack.push((id, true));
                if let Some(form) = &slots[id].composite {
                    for part in &form.parts {
                        if let Value::Slot(src, _) = part {
                            stack.push((*src, false));
                        }
                    }
                }
                if let Some((from, _)) = slots[id].derived {
                    stack.push((from, false));
                }
                for v in slots[id].incoming.iter().rev() {
                    if let Value::Slot(other, _) = v {
                        stack.push((*other, false));
                    }
                }
            }
        }
    }
}

pub(super) fn index_members(program: &Program, names: &mut CollectionNames) {
    for method in [
        "push",
        "fill",
        "concat",
        "content_equals",
        "contains",
        "index_of",
        "unwrap_or",
        "remove",
        "get",
        "join",
        "expect",
        "send",
    ] {
        names
            .parameters
            .insert(method.into(), vec![format!("@0:{method}")]);
    }
    for method in ["insert", "slice", "swap"] {
        names.parameters.insert(
            method.into(),
            vec![format!("@0:{method}"), format!("@1:{method}")],
        );
    }
    for class in super::super::field_writes::classes(program) {
        let params = class
            .type_params
            .iter()
            .enumerate()
            .map(|(i, p)| (p.clone(), i))
            .collect();
        let mut types = HashMap::new();
        for field in &class.fields {
            types.insert(format!(".{}", field.name), (0, field.ty.clone()));
        }
        if let [ctor] = class.constructors.as_slice() {
            let n = ctor.params.len();
            for (key, p) in names.parameter_keys("$new", n).iter().zip(&ctor.params) {
                types.insert(key.clone(), (n, p.ty.clone()));
            }
        } else if class.constructors.is_empty() && class.base_class.is_none() {
            let fields: Vec<_> = class.fields.iter().filter(|f| !f.is_static()).collect();
            let n = fields.len();
            for (key, field) in names.parameter_keys("$new", n).iter().zip(fields) {
                types.insert(key.clone(), (n, field.ty.clone()));
            }
        }
        for m in &class.methods {
            let key = if m.is_static() {
                format!("::{}", m.name)
            } else {
                m.name.clone()
            };
            for (key, p) in names
                .parameter_keys(&key, m.params.len())
                .iter()
                .zip(&m.params)
            {
                types.insert(key.clone(), (m.params.len(), p.ty.clone()));
            }
            types.insert(key, (m.params.len(), m.return_type.clone()));
        }
        names.members.insert(
            class.name.clone(),
            Members {
                params,
                types,
                bases: class
                    .base_class
                    .iter()
                    .map(|b| b.name().to_owned())
                    .collect(),
            },
        );
    }

    for item in &program.items {
        if let Item::Interface(iface) = item {
            let mut types = HashMap::new();
            for method in &iface.methods {
                let n = method.params.len();
                for (key, p) in names
                    .parameter_keys(&method.name, n)
                    .iter()
                    .zip(&method.params)
                {
                    types.insert(key.clone(), (n, p.ty.clone()));
                }
                types.insert(method.name.clone(), (n, method.return_type.clone()));
            }
            names.members.insert(
                iface.name.clone(),
                Members {
                    params: iface
                        .type_params
                        .iter()
                        .enumerate()
                        .map(|(i, n)| (n.clone(), i))
                        .collect(),
                    types,
                    bases: iface.extends.clone(),
                },
            );
        }
        let Item::Enum(e) = item else { continue };
        let params = e
            .type_params
            .iter()
            .enumerate()
            .map(|(i, p)| (p.clone(), i))
            .collect();
        let result = if e.type_params.is_empty() {
            Type::Named(e.name.clone())
        } else {
            Type::Generic(
                e.name.clone(),
                e.type_params.iter().cloned().map(Type::Named).collect(),
            )
        };
        let mut types = HashMap::new();
        for variant in &e.variants {
            types.insert(
                format!("::{}", variant.name),
                (variant.payload.len(), result.clone()),
            );
            let keys = names.parameter_keys(&format!("::{}", variant.name), variant.payload.len());
            for (i, t) in variant.payload.iter().enumerate() {
                types.insert(format!("?{i}:{}", variant.name), (0, t.clone()));
                types.insert(keys[i].clone(), (variant.payload.len(), t.clone()));
            }
        }
        names.members.insert(
            e.name.clone(),
            Members {
                bases: Vec::new(),
                params,
                types,
            },
        );
    }
}

pub(super) fn variant_input(slots: &[Slot], origin: usize) -> (usize, usize, usize) {
    let (parent, edge) = slots[origin].derived.expect("constructor input");
    let role = match slots[parent].methods[edge].method.as_str() {
        "$Some" | "$Ok" | "$task" => 0,
        "$Err" => 1,
        _ => unreachable!("constructor"),
    };
    (role, parent, edge)
}

pub(super) fn contextualize_components(
    slots: &mut [Slot],
    groups: &mut Components,
    contexts: &HashMap<usize, (Shape, isize)>,
    names: &CollectionNames,
) {
    // Concrete reverse evidence reaches every signed projection before
    // provisional literal shapes are selected by the seed traversal.
    for (i, slot) in slots.iter_mut().enumerate() {
        let (root, d) = groups.find(i);
        if !slot.bound
            && let Some((shape, offset)) = contexts.get(&root)
            && let Some(context) = shape.shifted(d - offset)
        {
            for value in &mut slot.incoming {
                if let Value::Known(candidate) = value {
                    candidate.contextualize(&context, names);
                }
            }
        }
    }
}

pub(super) fn connect_components(slots: &mut Vec<Slot>, names: &CollectionNames) {
    fn constructor(slot: &Slot, names: &CollectionNames) -> Option<B> {
        let form = slot.composite.as_ref()?;
        if form.transform.is_some() || names.members.contains_key(&form.head) {
            return None;
        }
        B::from_name(&form.head).filter(|b| matches!(b, B::Option | B::Result))
    }
    // Unary constructors can be deferred method edges. Their synthetic
    // projection is a port just like a composite child. A forwarded head
    // carries its signed array depth, even across a partial Result.
    let head = |s: &Slot| {
        constructor(s, names).map(|b| (b, 1)).or_else(|| {
            let (_, depth, owner) = s.variant?;
            matches!(owner, B::Option | B::Result).then_some((owner, depth))
        })
    };
    let n = slots.len();
    let mut groups = Components {
        parent: (0..n).map(|i| (i, 0)).collect(),
        size: vec![1; n],
        depth: slots.iter().map(|s| 1 + s.nested as isize).collect(),
        head: slots.iter().map(head).collect(),
        pending: (0..n).map(|i| Some((i, i))).collect(),
        next: vec![None; n],
        ports: vec![[None; 2]; n],
    };
    for (id, slot) in slots.iter().enumerate() {
        for &(other, d) in &slot.links {
            groups.join(id, other, d);
        }
        for m in &slot.methods {
            if matches!(m.method.as_str(), "$element" | "$iteration" | "$comparator") {
                groups.join(id, m.output, m.delta);
            }
        }
    }
    // A projection is evidence only once the owner has been identified
    // by a constructor or qualified pattern. Consume it exactly once.
    let mut queue: Vec<_> = (0..n)
        .filter(|&i| groups.parent[i].0 == i && groups.head[i].is_some())
        .collect();
    let mut inputs = vec![Vec::new(); n];
    let mut methods = 0;
    let mut snapshots = Vec::new();
    let mut linked_snapshots = false;
    loop {
        // Process collection contracts in dependency order once the
        // receiver ports have been connected. New equalities can in turn
        // reveal a nested wrapper before the next projection.
        let Some(id) = queue.pop() else {
            if methods == n {
                if linked_snapshots {
                    break;
                }
                groups.connect_snapshots(slots, &snapshots, &mut queue);
                linked_snapshots = true;
                if queue.is_empty() {
                    break;
                }
                continue;
            }
            let i = methods;
            methods += 1;
            groups.connect_collection(i, slots, &mut queue, &mut snapshots, names);
            continue;
        };
        let root = groups.find(id).0;
        let Some((owner, _)) = groups.head[root] else {
            continue;
        };
        let mut cursor = groups.pending[root].take().map(|(first, _)| first);
        while let Some(i) = cursor {
            cursor = groups.next[i];
            #[cfg(test)]
            STRUCTURAL_VISITS.set(STRUCTURAL_VISITS.get() + 1);
            let edges = &mut inputs[i];
            let (parent, offset) = groups.find(i);
            let d = groups.head[parent].expect("known wrapper").1 + offset;
            if d == 1 && constructor(&slots[i], names) == Some(owner) {
                let form = slots[i].composite.as_ref().expect("constructor");
                for (role, v) in form.parts.iter().enumerate() {
                    edges.push((role, v.clone()));
                }
            }
            // A callback depends on the wrapper *head*, not on a
            // materialized receiver. Equate its input, returned component
            // and bypassed component before choosing literal defaults.
            for k in 0..slots[i].dependents.len() {
                let next = slots[i].dependents[k];
                let Some(form) = &slots[next].composite else {
                    continue;
                };
                let Some(Transform::Context(op) | Transform::Result(op, _)) = form.transform else {
                    continue;
                };
                let [Value::Slot(src, shift), value] = form.parts.as_slice() else {
                    continue;
                };
                if *src != i || d + shift != 0 || op.transform(owner).is_none() {
                    continue;
                }
                if matches!(form.transform, Some(Transform::Context(_))) {
                    let equality = value.clone().shifted(1);
                    if let Some(Value::Slot(other, delta)) = equality {
                        groups.unify((other, delta), (next, 0), &mut queue);
                    }
                    constrain(slots, next, equality);
                } else {
                    let (group, offset) = groups.find(next);
                    if groups.head[group].is_none() {
                        groups.head[group] = Some((owner, 1 - offset));
                        queue.push(group);
                    }
                }
            }
            for m in &slots[i].methods {
                if d + m.delta == 0
                    && let Some(role) = payload_index(Some(owner), &m.method, m.arity)
                {
                    edges.push((role, Value::Slot(m.output, -1)));
                }
            }
            for &(role, ref value) in edges.iter() {
                if let Value::Slot(child, shift) = *value {
                    groups.link(i, role, (child, shift), &mut queue);
                }
            }
        }
    }
    // Preserve source order when concrete witnesses disagree.
    let mut witnesses = vec![None::<[Vec<Value>; 2]>; n];
    for (id, edges) in inputs.into_iter().enumerate() {
        for (role, value) in edges {
            witnesses[groups.find(id).0].get_or_insert_default()[role].push(value);
        }
    }
    // A typed use may constrain an entire match or array containing
    // the projection. Route its witness to the shared component before
    // any derived receiver can supply an integer default.
    let mut contexts = HashMap::new();
    for (i, slot) in slots.iter().enumerate() {
        for v in &slot.incoming {
            if let Value::Known(t) = v
                && !t.literal
            {
                let (root, offset) = groups.find(i);
                contexts.entry(root).or_insert_with(|| (t.clone(), offset));
            }
        }
    }
    // A typed snapshot can provide the sole evidence for an empty
    // input. Project the annotation once through the cached contract.
    for (i, delta, output) in snapshots {
        let (root, d) = groups.find(output);
        if let Some((shape, offset)) = contexts.get(&root)
            && let Some(snapshot) = shape.shifted(d - offset - 1)
            && snapshot.depth == 0
            && super::super::builtin_types::is(&snapshot.base.ty, B::FrozenArray)
            && let Some(item) = resolved_method(Value::Known(snapshot), "$element", 0, names)
            && let Some(Value::Known(input)) = item.shifted(1 - delta)
        {
            let (parent, offset) = groups.find(i);
            contexts
                .entry(parent)
                .or_insert_with(|| (input.clone(), offset));
            constrain(slots, i, Some(Value::Known(input)));
        }
    }
    contextualize_components(&mut slots[..n], &mut groups, &contexts, names);
    let mut wrappers = HashMap::new();
    for (root, entry) in witnesses.into_iter().enumerate() {
        let Some(parts) = entry else { continue };
        let (owner, _) = groups.head[root].expect("wrapper");
        let count = if owner == B::Result { 2 } else { 1 };
        if parts.iter().take(count).all(|p| p.len() <= 1) {
            continue;
        }
        let fields = parts
            .into_iter()
            .take(count)
            .enumerate()
            .map(|(role, values)| {
                let port = slots.len();
                slots.push(Slot::default());
                for v in values {
                    constrain(slots, port, v.shifted(1));
                }
                if let Some((child, shift)) = groups.ports[root][role] {
                    let (group, d) = groups.find(child);
                    if let Some((t, offset)) = contexts.get(&group) {
                        constrain(
                            slots,
                            port,
                            Value::Known(t.clone()).shifted(1 + shift + d - offset),
                        );
                    }
                }
                Some(Value::Slot(port, -1))
            })
            .collect();
        wrappers.insert(root, composite(owner.source_name(), fields, slots));
    }
    for i in 0..n {
        let (root, d) = groups.find(i);
        if let Some(joined) = wrappers.get(&root) {
            let depth = d + groups.head[root].expect("wrapper").1;
            if depth > 0 {
                constrain(slots, i, joined.clone().shifted(depth));
            }
        }
    }
}

pub(super) fn connect_payloads(slots: &mut [Slot], names: &CollectionNames) {
    fn forward(
        queue: &mut VecDeque<usize>,
        slots: &mut [Slot],
        from: usize,
        next: usize,
        delta: isize,
    ) {
        if slots[next].variant.is_none()
            && let Some((src, d, head)) = slots[from].variant
            && d + delta > 0
        {
            slots[next].variant = Some((src, d + delta, head));
            queue.push_back(next);
        }
    }
    let projections = names.transform_payloads.borrow();
    let mut queue: VecDeque<_> = slots
        .iter()
        .enumerate()
        .filter_map(|(i, slot)| slot.variant.map(|_| i))
        .collect();
    while let Some(id) = queue.pop_front() {
        let (origin, depth, owner) = slots[id].variant.expect("constructor");

        for i in 0..slots[id].links.len() {
            let (next, delta) = slots[id].links[i];
            forward(&mut queue, slots, id, next, delta);
        }
        // A proven constructor head satisfies the callback contract
        // before either payload is concrete. Expose the context equality
        // now, since its result can be the input that grounds the owner.
        for i in 0..slots[id].dependents.len() {
            let next = slots[id].dependents[i];
            let Some(form) = &slots[next].composite else {
                continue;
            };
            let Some(Transform::Context(op) | Transform::Result(op, _)) = form.transform else {
                continue;
            };
            if let [Value::Slot(src, delta), expected] = form.parts.as_slice()
                && *src == id
                && depth + delta == 0
                && op.transform(owner).is_some()
            {
                // The result retains the head, but has its own payloads.
                // Forward its cached projections across later equalities.
                if matches!(form.transform, Some(Transform::Result(..))) {
                    if slots[next].variant.is_none() {
                        slots[next].variant = Some((next, 1, owner));
                        queue.push_back(next);
                    }
                    continue;
                }
                let value = expected.clone().shifted(1);
                if let Some(Value::Slot(other, shift)) = value {
                    forward(&mut queue, slots, other, next, shift);
                    forward(&mut queue, slots, next, other, -shift);
                }
                constrain(slots, next, value);
            }
        }
        for i in 0..slots[id].methods.len() {
            let m = &slots[id].methods[i];
            let remaining = depth + m.delta;
            let next = m.output;
            if remaining > 0
                && matches!(m.method.as_str(), "$element" | "$iteration" | "$comparator")
            {
                forward(&mut queue, slots, id, next, m.delta);
            } else if remaining == 0
                && origin != id
                && let Some(role) = payload_index(Some(owner), &m.method, m.arity)
            {
                let (parent, offset) = if slots[origin].derived.is_some() {
                    let (index, parent, edge) = variant_input(slots, origin);
                    if index != role {
                        continue;
                    }
                    (parent, slots[parent].methods[edge].delta)
                } else {
                    let Some(&projection) = projections.get(&(origin, role == 1)) else {
                        continue;
                    };
                    (projection, -1)
                };
                // A new equality may connect already visited endpoints.
                // Transfer their constructors immediately for nested ADTs.
                constrain(slots, parent, Some(Value::Slot(next, -1 - offset)));
                forward(&mut queue, slots, parent, next, 1 + offset);
                forward(&mut queue, slots, next, parent, -1 - offset);
            }
        }
    }
}

pub(super) fn payload_index(owner: Option<B>, method: &str, arity: usize) -> Option<usize> {
    match (owner, method, arity) {
        (Some(B::Task), "join", 0)
        | (Some(B::Option) | None, "?0:Some", 0)
        | (Some(B::Result) | None, "?0:Ok", 0)
        | (Some(B::Option | B::Result) | None, "unwrap", 0)
        | (Some(B::Option | B::Result) | None, "unwrap_or" | "expect" | "@0:unwrap_or", 1) => {
            Some(0)
        }
        (Some(B::Result) | None, "unwrap_err" | "?0:Err", 0) => Some(1),
        _ => None,
    }
}

pub(super) fn message_input(
    owner: B,
    key: &str,
    arity: usize,
    names: &CollectionNames,
) -> Option<Value> {
    let op = AdtMethod::from_graph_name(key.strip_prefix("@0:")?)?;
    (op.arity() == arity && op.message(owner)).then(|| Value::declared(&Type::String, names))
}

pub(super) fn projected(
    receiver: Value,
    method: &str,
    arity: usize,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    // Keep component slots available before the outer value is grounded.
    // Result constructors can establish one side independently of the other.
    let components = matches!(receiver,Value::Slot(id,_) if slots[id].callable.is_some() || slots[id].aggregate.is_some());
    if method == "$Some" && (components || matches!(&receiver,Value::Known(t) if t.literal)) {
        return Some(composite("Option", vec![Some(receiver)], slots));
    }
    if matches!(method, "$Ok" | "$Err") {
        let mut parts = vec![None, None];
        parts[usize::from(method == "$Err")] = Some(receiver);
        return Some(composite("Result", parts, slots));
    }
    if let Value::Slot(id, delta) = receiver {
        // A known variant establishes its owner even when its payload
        // is waiting on the very input being constrained.
        if let Some((origin, depth, owner)) = slots[id].variant
            && delta + depth == 0
        {
            let (index, parent, edge) = variant_input(slots, origin);
            let payload = Value::Slot(parent, slots[parent].methods[edge].delta);
            if payload_index(Some(owner), method, arity) == Some(index) {
                return Some(payload);
            }
            if (owner, method, arity) == (B::Task, "join_result", 0) {
                let cancelled =
                    Value::declared(&Type::Named(B::Cancelled.source_name().into()), names);
                return Some(composite(
                    "Result",
                    vec![Some(payload), Some(cancelled)],
                    slots,
                ));
            }
            if let Some(input) = message_input(owner, method, arity, names) {
                return Some(input);
            }
        }
        if matches!(method, "$iteration" | "$comparator") && delta >= -(slots[id].nested as isize) {
            return receiver.shifted(-1);
        }
        let (origin, depth) = match slots[id].aggregate {
            Some(Value::Slot(src, depth)) => (src, depth),
            _ => (id, 1),
        };
        if delta + depth == 0
            && let Some(form) = &slots[origin].composite
        {
            match (form.collection, method, arity, form.parts.as_slice()) {
                (Some(B::FrozenArray), "$element" | "$iteration", 0, [element]) => {
                    return Some(element.clone());
                }
                (Some(B::Map | B::FrozenMap), "@0:get" | "@0:contains", 1, [key, _])
                | (Some(B::Map), "@0:remove", 1, [key, _]) => return Some(key.clone()),
                (Some(B::Map | B::FrozenMap), "get", 1, [_, value])
                | (Some(B::Map), "remove", 1, [_, value]) => {
                    return projected(value.clone(), "$Some", 1, names, slots);
                }
                (Some(B::Map), "keys", 0, [key, _]) => return key.clone().shifted(1),
                (Some(B::Map), "values", 0, [_, value]) => return value.clone().shifted(1),
                (Some(B::Map), "entries" | "$iteration", 0, [key, value]) => {
                    let pair = composite(
                        &crate::parser::tuples::name(2),
                        vec![Some(key.clone()), Some(value.clone())],
                        slots,
                    );
                    return pair.shifted(isize::from(method == "entries"));
                }
                (Some(B::Map), "freeze", 0, [key, value]) => {
                    return Some(compose(
                        B::FrozenMap.source_name(),
                        Some(B::FrozenMap),
                        vec![Some(key.clone()), Some(value.clone())],
                        slots,
                    ));
                }
                (Some(B::Map | B::FrozenMap), "len", 0, [_, _]) => {
                    return Some(Value::declared(&Type::I64, names));
                }
                _ => {}
            }
            if let Some(owner) = B::from_name(&form.head) {
                if let Some(input) = message_input(owner, method, arity, names) {
                    return Some(input);
                }
                if let Some(i) = payload_index(Some(owner), method, arity) {
                    return form.parts.get(i).cloned();
                }
            }
            if crate::parser::tuples::is_tuple(&form.head)
                && let Some(i) = method
                    .strip_prefix('?')
                    .and_then(|s| s.strip_suffix(":$tuple"))
                    .and_then(|s| s.parse::<usize>().ok())
            {
                return form.parts.get(i).cloned();
            }
            // A member referring to one parameter depends only on that
            // child. Resolve it before considering the full instantiated type.
            if let Some(m) = names.owner(&form.head, method)
                && let Some((n, ty)) = m.types.get(method)
                && *n == arity
            {
                let mut leaf = ty;
                let mut depth = 0;
                while let Some(item) = element(leaf, names) {
                    depth += 1;
                    leaf = item;
                }
                if let Type::Named(name) = leaf
                    && let Some(&i) = m.params.get(name)
                {
                    return form.parts.get(i)?.clone().shifted(depth);
                }
            }
            if method.strip_prefix("$arg:") == Some(&form.head) {
                return form.parts.get(arity).cloned();
            }
        }
        // The projected role can be constrained before the wrapper has
        // a concrete type. Share its forward and reverse dependency edges.
        let transform = if delta + depth == 0
            && let Some(form) = &slots[origin].composite
            && let Some(Transform::Result(op, owner)) = &form.transform
            && let [source, callback] = form.parts.as_slice()
            && let Some(index) = payload_index(None, method, arity)
        {
            let error = index == 1;
            if let Some(&output) = names.transform_payloads.borrow().get(&(origin, error)) {
                return Some(Value::Slot(output, -1));
            }
            Some((*op, owner.clone(), source.clone(), callback.clone(), error))
        } else {
            None
        };
        let output = defer_projection(slots, id, delta, method, arity);
        let result = Value::Slot(output, -1);
        if let Some((op, owner, source, callback, error)) = transform {
            names
                .transform_payloads
                .borrow_mut()
                .insert((origin, error), output);
            // A payload can arrive through either the callback or the
            // bypassed variant. Both constrain the same projection, even
            // when the callback has a fully declared return type.
            let role = if error { "unwrap_err" } else { "unwrap" };
            let selected = |variant: &str| (variant == "Err") == error;
            let mut retained = false;
            let mut wrapped = false;
            let mut direct = false;
            for contract in transforms(&owner, op) {
                retained |= contract.retained.is_some_and(selected);
                wrapped |= contract.wrap.is_some_and(selected);
                direct |= contract.wrap.is_none();
            }
            let mut payload = |v: Value| projected(v, role, 0, names, slots);
            let bypass = retained.then(|| payload(source)).flatten();
            let supplied = if wrapped {
                Some(callback)
            } else if direct {
                payload(callback)
            } else {
                None
            };
            for target in [bypass, supplied].into_iter().flatten() {
                callback_context(slots, owner.clone(), op, &target, result.clone());
            }
        }
        // Resolve concrete frozen receivers first. For an ungrounded
        // nested index a contextual element can also supply its array.
        if method == "$element" {
            slots[output].links.push((id, -delta));
        }
        // Project from the wrapper itself for evidence supplied by a
        // contextual annotation. Selecting the constructor input here
        // would just connect that input to itself.
        let wrapper = match method {
            "$Some" => Some((B::Option, "unwrap")),
            "$Ok" => Some((B::Result, "unwrap")),
            "$Err" => Some((B::Result, "unwrap_err")),
            "$task" => Some((B::Task, "join")),
            _ => None,
        };
        if let Some((owner, role)) = wrapper {
            slots[output].variant = Some((output, 1, owner));
            let payload = defer_projection(slots, output, -1, role, 0);
            names.expected(slots, Some(&receiver), &Value::Slot(payload, -1));
        }
        return Some(result);
    }
    resolved_method(receiver, method, arity, names)
}

pub(super) fn defer_projection(
    slots: &mut Vec<Slot>,
    id: usize,
    delta: isize,
    method: &str,
    arity: usize,
) -> usize {
    let output = slots.len();
    slots.push(Slot {
        derived: Some((id, slots[id].methods.len())),
        ..Slot::default()
    });
    slots[id].methods.push(PendingMethod {
        delta,
        method: method.to_owned(),
        arity,
        output,
    });
    output
}

pub(super) fn resolved_method(
    receiver: Value,
    method: &str,
    arity: usize,
    names: &CollectionNames,
) -> Option<Value> {
    let Value::Known(shape) = &receiver else {
        return None;
    };
    // Retain the receiver while its address is a key. All repeated lookup
    // results, including nested Map payloads, share their materialization.
    let key = (
        Rc::as_ptr(&shape.base),
        shape.depth,
        shape.literal,
        method.to_owned(),
        arity,
    );
    if let Some((_, v)) = names.projections.borrow().get(&key) {
        return v.clone();
    }
    #[cfg(test)]
    MATERIALIZATIONS.set(MATERIALIZATIONS.get() + 1);
    let result = if method == "$task" {
        Some(Value::Known(Shape {
            literal: false,
            base: Rc::new(Base {
                ty: Type::Generic(B::Task.source_name().into(), Vec::new()),
                spelling: None,
                payload: None,
                parts: vec![shape.clone()],
            }),
            depth: 0,
        }))
    } else if method == "$Some" && arity == 1 {
        #[cfg(test)]
        WRAPPER_NODES.set(WRAPPER_NODES.get() + 1);
        Some(Value::Known(Shape {
            literal: shape.literal,
            base: Rc::new(Base {
                ty: Type::Named("Option".into()),
                spelling: None,
                payload: Some(shape.clone()),
                parts: Vec::new(),
            }),
            depth: 0,
        }))
    } else {
        compute_method(receiver.clone(), method, arity, names)
    };
    names
        .projections
        .borrow_mut()
        .insert(key, (shape.base.clone(), result.clone()));
    result
}

pub(super) fn array_input(key: &str, arity: usize) -> Option<Type> {
    match (key, arity) {
        ("@0:insert" | "@0:slice" | "@1:slice" | "@0:swap" | "@1:swap", 2) | ("@0:remove", 1) => {
            Some(Type::I64)
        }
        ("@0:join", 1) => Some(Type::String),
        _ => None,
    }
}

pub(super) fn array_relation(method: &str, arity: usize) -> Option<isize> {
    match (method, arity) {
        ("@0:concat" | "@0:content_equals" | "concat", 1) | ("slice", 2) => Some(1),
        ("@0:push" | "@0:fill" | "@0:contains" | "@0:index_of" | "remove", 1)
        | ("@1:insert", 2)
        | ("pop", 0) => Some(0),
        _ => None,
    }
}

pub(super) fn compute_method(
    receiver: Value,
    method: &str,
    arity: usize,
    names: &CollectionNames,
) -> Option<Value> {
    match &receiver {
        Value::Known(shape) if shape.depth == 0 => {
            if let Some(head) = method.strip_prefix("$arg:") {
                if let Some(child) = &shape.base.payload
                    && head == "Option"
                    && arity == 0
                {
                    let mut result = child.clone();
                    result.literal &= shape.literal;
                    return Some(Value::Known(result));
                }
                if let Type::Generic(n, parts) = &shape.base.ty
                    && n == head
                {
                    if let Some(child) = shape.base.parts.get(arity) {
                        let mut result = child.clone();
                        result.literal &= shape.literal;
                        return Some(Value::Known(result));
                    }
                    return Some(Value::declared(parts.get(arity)?, names));
                }
                return None;
            }
            if method.starts_with('@') {
                let owner = if shape.base.payload.is_some() {
                    Some(B::Option)
                } else {
                    super::super::builtin_types::resolve(&shape.base.ty).map(|r| r.id)
                };
                if let Some(input) = owner.and_then(|id| message_input(id, method, arity, names)) {
                    return Some(input);
                }
            }
            if let Type::Generic(head, _) = &shape.base.ty
                && !shape.base.parts.is_empty()
                && let Some(owner @ (B::Result | B::Task)) = B::from_name(head)
                && let Some(i) = payload_index(Some(owner), method, arity)
            {
                return shape.base.parts.get(i).cloned().map(|mut child| {
                    child.literal &= shape.literal;
                    Value::Known(child)
                });
            }
            if let Some(child) = &shape.base.payload {
                return match (method, arity) {
                    _ if payload_index(Some(B::Option), method, arity).is_some() => {
                        let mut result = child.clone();
                        result.literal &= shape.literal;
                        Some(Value::Known(result))
                    }
                    ("is_some" | "is_none", 0) => Some(Value::declared(&Type::Bool, names)),
                    _ => None,
                };
            }
            let materialized;
            let ty = if shape.base.parts.is_empty() {
                &shape.base.ty
            } else {
                materialized = shape.leaf(names.array_name.as_deref().unwrap_or("Array"));
                &materialized
            };
            match ty {
                Type::Named(n) if let Some(m) = names.owner(n, method) => {
                    return m.result(method, &[], arity, names);
                }
                Type::Generic(n, args) if let Some(m) = names.owner(n, method) => {
                    return m.result(method, args, arity, names);
                }
                _ => {}
            }
            if let Type::FixedArray(element, _) = ty {
                // The checker dispatches non-resizing methods through Array.
                // Keep the original receiver for fixed-length validation.
                if matches!(method, "push" | "pop" | "insert" | "remove") {
                    return None;
                }
                return compute_method(
                    Value::declared(element, names).shifted(1)?,
                    method,
                    arity,
                    names,
                );
            }
            if let Type::Generic(n, args) = ty
                && crate::parser::tuples::is_tuple(n)
                && let Some(i) = method
                    .strip_prefix('?')
                    .and_then(|s| s.strip_suffix(":$tuple"))
                    .and_then(|s| s.parse::<usize>().ok())
            {
                return Some(Value::declared(args.get(i)?, names));
            }
            if let Some(resolved) = super::super::builtin_types::resolve(ty) {
                let index = match (resolved.id, method, arity) {
                    (B::Map, "$iteration", 0) => {
                        return Some(Value::known(
                            Type::Generic("$Tuple2".into(), resolved.args.to_vec()),
                            0,
                            names,
                        ));
                    }
                    (B::Channel, "recv", 0)
                    | (B::FrozenArray, "$iteration", 0)
                    | (B::FrozenArray, "$element", 0) => 0,
                    (owner, _, _) if let Some(i) = payload_index(Some(owner), method, arity) => i,
                    _ => return intrinsic_result(ty, method, arity, names),
                };
                return Some(Value::declared(resolved.args.get(index)?, names));
            }
            intrinsic_result(ty, method, arity, names)
        }
        _ => match (method, arity) {
            _ if let Some(input) = array_input(method, arity) => {
                Some(Value::declared(&input, names))
            }
            _ if let Some(shift) = array_relation(method, arity) => receiver.shifted(shift - 1),
            ("$iteration" | "$element" | "$comparator", 0) => receiver.shifted(-1),
            ("freeze", 0) => {
                let Value::Known(item) = receiver.shifted(-1)? else {
                    return None;
                };
                Some(Value::known(
                    B::FrozenArray.apply(vec![item.materialize(names)]),
                    0,
                    names,
                ))
            }
            ("index_of", 1) => Some(Value::declared(&B::Option.apply(vec![Type::I64]), names)),
            ("len", 0) => Some(Value::declared(&Type::I64, names)),
            ("to_string", 0) | ("join", 1) => Some(Value::declared(&Type::String, names)),
            ("contains" | "content_equals", 1) | ("is_empty", 0) => {
                Some(Value::declared(&Type::Bool, names))
            }
            _ => None,
        },
    }
}

pub(super) fn intrinsic_result(
    ty: &Type,
    method: &str,
    arity: usize,
    names: &CollectionNames,
) -> Option<Value> {
    use super::super::intrinsics::{self, AdtMethod as A, IntrinsicReturn, Lookup};
    if let Some(key) = method.strip_prefix('@') {
        let (index, spelling) = key.split_once(':')?;
        let input =
            intrinsics::resolve_intrinsic(ty, spelling, arity)?.input(ty, index.parse().ok()?)?;
        return Some(Value::declared(input, names));
    }
    match intrinsics::lookup(ty, method) {
        Lookup::Intrinsic(signature) if signature.arity == arity => {
            let IntrinsicReturn::Fixed(result) = signature.ret else {
                return None;
            };
            if element(&result, names).is_some() {
                Some(Value::declared(&result, names))
            } else {
                Some(Value::known(result, 0, names))
            }
        }
        Lookup::Adt(op) if op.arity() == arity => {
            let args = super::super::builtin_types::resolve(ty)?.args;
            match op {
                A::Unwrap | A::Expect | A::UnwrapOr => Some(Value::declared(args.first()?, names)),
                A::UnwrapErr => Some(Value::declared(args.get(1)?, names)),
                A::IsSome | A::IsNone | A::IsOk | A::IsErr => {
                    Some(Value::declared(&Type::Bool, names))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

pub(super) fn joined_value(
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
    members: impl IntoIterator<Item = Option<Value>>,
    array: bool,
) -> Value {
    let members: Vec<_> = members.into_iter().flatten().collect();
    let grounded = !members.is_empty() && members.iter().all(|v| v.grounded(slots));
    let id = slots.len();
    slots.push(Slot {
        grounded,
        ..Slot::default()
    });
    for value in members {
        names.install(slots, id, -1, &value);
    }
    Value::Slot(id, if array { 0 } else { -1 })
}

pub(super) fn join_children(
    names: &CollectionNames,
    expr: &Expr,
    slots: &mut Vec<Slot>,
    values: &mut HashMap<ExprId, Value>,
) -> Value {
    match &expr.kind {
        ExprKind::ArrayLiteral { elements } => joined_value(
            names,
            slots,
            elements.iter().map(|e| values.remove(&e.id())),
            true,
        ),
        ExprKind::Ternary { data } => {
            names.condition(slots, values.get(&data.condition.id()));
            joined_value(
                names,
                slots,
                [
                    values.remove(&data.then_expr.id()),
                    values.remove(&data.else_expr.id()),
                ],
                false,
            )
        }
        ExprKind::Match { data } => {
            for guard in data.arms.iter().flat_map(|arm| &arm.guard) {
                if let Guard::If(condition) = guard {
                    names.condition(slots, values.get(&condition.id()));
                }
            }
            joined_value(
                names,
                slots,
                data.arms.iter().map(|arm| match &arm.body {
                    MatchBody::Expr(e) => values.remove(&e.id()),
                    MatchBody::Block(b) => match b.stmts.last() {
                        Some(Stmt::Expr(s)) => values.remove(&s.expr.id()),
                        _ => None,
                    },
                }),
                false,
            )
        }
        _ => unreachable!("joined expression"),
    }
}

pub(super) fn constructor_result(
    call: &StaticCallExpr,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
    values: &mut HashMap<ExprId, Value>,
) -> Option<Value> {
    use super::super::intrinsics::StorageFlow;

    if crate::parser::tuples::is_tuple(&call.class) {
        let parts = call
            .args
            .iter()
            .map(|a| values.get(&a.expr.id()).cloned())
            .collect();
        return Some(composite(&call.class, parts, slots));
    }
    if let Some(c) = BuiltinConstructor::resolve(&call.class, &call.method)
        && call.args.len() == c.arity()
    {
        use super::super::builtin_constructors::ConstructorParam;
        if let [arg] = call.args.as_slice() {
            let (int_ty, bool_ty) = (Type::I64, Type::Bool);
            let expected = match c.param() {
                ConstructorParam::I64 => Some(&int_ty),
                ConstructorParam::Bool => Some(&bool_ty),
                ConstructorParam::Element => call.type_args.first(),
                ConstructorParam::None => None,
            };
            let child = values.remove(&arg.expr.id());
            let part = if let Some(ty) = expected {
                let t = Value::declared(ty, names);
                names.expected(slots, child.as_ref(), &t);
                Some(t)
            } else {
                child
            };
            if c.transfers() {
                return Some(composite(c.class().source_name(), vec![part], slots));
            }
        }
        if c.class() != B::Map && c.type_arity() == call.type_args.len() {
            return Some(Value::known(
                c.result_type(call.type_args.clone()),
                0,
                names,
            ));
        }
    }
    let key = format!("::{}", call.method);
    if let Some(owner) = names.owner(&call.class, &key) {
        for (param, arg) in names
            .parameters
            .get(&key)
            .into_iter()
            .flatten()
            .zip(&call.args)
        {
            if let Some(input @ Value::Slot(..)) = values.get(&arg.expr.id())
                && let Some(t) = owner.result(param, &call.type_args, call.args.len(), names)
            {
                names.expected(slots, Some(input), &t);
            }
        }
        if call.type_args.is_empty() && !owner.params.is_empty() {
            return infer_constructor(&call.class, &key, &call.args, owner, values, names, slots);
        }
        return owner.result(&key, &call.type_args, call.args.len(), names);
    }
    if let Some(entry) = super::super::intrinsics::primitive_static(&call.class, &call.method) {
        if entry.params.len() != call.args.len() || !call.type_args.is_empty() {
            return None;
        }
        for (param, arg) in entry.params.iter().zip(&call.args) {
            if let Some(v @ Value::Slot(..)) = values.get(&arg.expr.id()) {
                names.expected(slots, Some(v), &Value::declared(&param.to_source(), names));
            }
        }
        return Some(Value::declared(&entry.ret.to_source(), names));
    }
    if call.class == "Option"
        && call.method == "None"
        && call.args.is_empty()
        && call.type_args.is_empty()
    {
        return empty_option(names, slots);
    }
    if call.class == "Option"
        && call.method == "None"
        && call.args.is_empty()
        && call.type_args.len() == 1
    {
        return Some(Value::known(
            B::Option.apply(call.type_args.clone()),
            0,
            names,
        ));
    }
    if call.class == "Option"
        && call.method == "Some"
        && let [arg] = call.args.as_slice()
    {
        if let [ty] = call.type_args.as_slice() {
            names.expected(
                slots,
                values.get(&arg.expr.id()),
                &Value::declared(ty, names),
            );
            return Some(Value::known(B::Option.apply(vec![ty.clone()]), 0, names));
        }
        return projected(values.remove(&arg.expr.id())?, "$Some", 1, names, slots);
    }
    if call.class == "Result"
        && matches!(call.method.as_str(), "Ok" | "Err")
        && let [arg] = call.args.as_slice()
    {
        if call.type_args.len() == 2 {
            let ty = &call.type_args[usize::from(call.method == "Err")];
            names.expected(
                slots,
                values.get(&arg.expr.id()),
                &Value::declared(ty, names),
            );
            return Some(Value::known(
                B::Result.apply(call.type_args.clone()),
                0,
                names,
            ));
        }
        return projected(
            values.remove(&arg.expr.id())?,
            &format!("${}", call.method),
            1,
            names,
            slots,
        );
    }
    let owner = collection(&call.class, names)?;
    if owner == B::Map && call.type_args.is_empty() && call.method == "new" {
        return Some(compose(&call.class, Some(owner), vec![None, None], slots));
    }
    if owner != B::Array {
        let constructor = BuiltinConstructor::lookup(Some(owner), &call.method)?;
        if call.args.len() != constructor.arity()
            || call.type_args.len() != constructor.type_arity()
        {
            return None;
        }
        return Some(Value::known(
            Type::Generic(call.class.clone(), call.type_args.clone()),
            0,
            names,
        ));
    }
    let flow = crate::stdlib_schema::array_storage_flow(&call.method, call.args.len(), true)?;
    if call.method == "with_len" {
        names.expected(
            slots,
            values.get(&call.args[0].expr.id()),
            &Value::declared(&Type::I64, names),
        );
    }
    if let [element] = call.type_args.as_slice() {
        let item = Value::declared(element, names);
        if let StorageFlow::ArgumentToResult(i) = flow {
            names.expected(slots, values.get(&call.args[i].expr.id()), &item);
        }
        return item.shifted(1);
    }
    let seed = match flow {
        StorageFlow::Empty => None,
        StorageFlow::ArgumentToResult(i) => values.remove(&call.args[i].expr.id()),
        _ => return None,
    };
    Some(joined_value(names, slots, [seed], true))
}

pub(super) fn concrete(ty: &Type, params: &HashSet<&str>) -> bool {
    params.is_empty() || !super::super::type_checker::generics::uses_parameters(ty, params)
}

pub(super) fn signatures<'a>(
    program: &'a Program,
    results: &HashMap<BodyId, usize>,
    by_param: &HashMap<crate::diagnostics::Span, usize>,
    names: &CollectionNames,
) -> Signatures<'a> {
    let mut generic = HashMap::new();
    let mut functions = HashMap::new();
    let mut returns = HashMap::new();
    let mut inputs = HashMap::new();
    let mut explicit_returns = HashMap::new();
    // Imported names are resolved later. Reserve their local spellings
    // so the builtin fallback cannot supply an unrelated signature.
    for import in &program.imports {
        if let Some(name) = import
            .alias
            .as_deref()
            .or_else(|| import.path.rsplit("::").next())
            && FreeBuiltin::from_name(name).is_some()
        {
            returns.insert(name, None);
        }
    }
    for item in &program.items {
        let Item::Function(f) = item else { continue };

        let variables = f.type_params.iter().map(String::as_str).collect();
        let result = results
            .get(&f.body.id)
            .map(|&id| Value::Slot(id, 0))
            .unwrap_or_else(|| Value::declared(&f.return_type, names));
        let parameters = f
            .params
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let value = by_param
                    .get(&p.span)
                    .map(|&id| Value::Slot(id, 0))
                    .or_else(|| {
                        concrete(&p.ty, &variables).then(|| Value::declared(&p.ty, names))
                    })?;
                Some((i, value))
            })
            .collect();
        inputs.insert(
            f.name.as_str(),
            Rc::new(ClosureSignature {
                parameters,
                result: concrete(&f.return_type, &variables).then(|| result.clone()),
            }),
        );
        if !variables.is_empty() {
            generic.insert(f.name.as_str(), f);
        } else {
            functions.insert(f.name.as_str(), std::cell::OnceCell::new());
        }
        if !concrete(&f.return_type, &variables) {
            returns.insert(f.name.as_str(), None);
            continue;
        }
        if !matches!(f.return_type, Type::Void | Type::Never) {
            explicit_returns.insert(f.body.id, result.clone());
        }
        returns.insert(f.name.as_str(), Some(result));
    }
    for class in super::super::field_writes::classes(program) {
        let variables = class.type_params.iter().map(String::as_str).collect();
        for m in &class.methods {
            if concrete(&m.return_type, &variables)
                && !matches!(m.return_type, Type::Void | Type::Never)
            {
                explicit_returns.insert(m.body.id, Value::declared(&m.return_type, names));
            }
        }
    }
    Signatures {
        builtin_values: Default::default(),
        functions,
        generic,
        inputs,
        explicit_returns,
        returns,
    }
}

pub(super) fn empty_option(names: &CollectionNames, slots: &mut Vec<Slot>) -> Option<Value> {
    if names.members.contains_key("Option") {
        return None;
    }
    let id = slots.len();
    slots.push(Slot::default());
    projected(Value::Slot(id, -1), "$Some", 1, names, slots)
}

pub(super) fn pattern_source(
    v: &Value,
    owner: B,
    sources: &mut PatternSources,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Value {
    let Value::Slot(id, delta) = *v else {
        return v.clone();
    };
    if slots[id].composite.is_some() {
        return v.clone();
    }
    sources
        .entry((id, delta, owner))
        .or_insert_with(|| {
            let variants: &[_] = if owner == B::Option {
                &["?0:Some"]
            } else {
                &["?0:Ok", "?0:Err"]
            };
            let parts = variants
                .iter()
                .map(|role| projected(v.clone(), role, 0, names, slots))
                .collect();
            let wrapper = composite(owner.source_name(), parts, slots);
            names.expected(slots, Some(v), &wrapper);
            wrapper
        })
        .clone()
}

pub(super) fn pattern_values(
    p: &Pattern,
    sources: &mut PatternSources,
    source: Value,
    bindings: &mut HashMap<String, Value>,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) {
    let mut pending = vec![(p, source)];
    while let Some((pattern, v)) = pending.pop() {
        match pattern {
            Pattern::LiteralInt(..) => {
                names.expected(slots, Some(&v), &Value::integer_literal(names))
            }
            Pattern::LiteralBool(..) | Pattern::LiteralChar(..) | Pattern::LiteralString(..) => {
                let ty = match pattern {
                    Pattern::LiteralBool(..) => Type::Bool,
                    Pattern::LiteralChar(..) => Type::Char,
                    _ => Type::String,
                };
                names.expected(slots, Some(&v), &Value::declared(&ty, names));
            }
            Pattern::Binding { name, .. } => {
                bindings.insert(name.clone(), v);
            }
            Pattern::ClassDowncast {
                class_name,
                binding,
                ..
            } => {
                if let Some(value) = projected(v, &format!("?0:{class_name}"), 0, names, slots) {
                    bindings.insert(binding.clone(), value);
                }
            }
            Pattern::EnumVariant { enum_name, .. } => {
                if let Some(owner @ (B::Option | B::Result)) = B::from_name(enum_name)
                    && !names.members.contains_key(enum_name)
                {
                    pattern_source(&v, owner, sources, names, slots);
                }
            }
            Pattern::EnumVariantTuple {
                enum_name,
                variant,
                fields,
                ..
            } => {
                // Nested arms share the same component ports. A pair
                // of Ok and Err patterns can jointly ground one Result.
                let source = if let Some(owner @ (B::Option | B::Result)) = B::from_name(enum_name)
                    && !names.members.contains_key(enum_name)
                {
                    pattern_source(&v, owner, sources, names, slots)
                } else {
                    v
                };
                for (i, child) in fields.iter().enumerate() {
                    if let Some(payload) =
                        projected(source.clone(), &format!("?{i}:{variant}"), 0, names, slots)
                    {
                        pending.push((child, payload));
                    }
                }
            }
            _ => {}
        }
    }
}

pub(super) fn apply_parameters(
    params: &[(usize, Value)],
    data: &CallExpr,
    values: &HashMap<ExprId, Value>,
    slots: &mut [Slot],
    names: &CollectionNames,
) {
    for (i, ty) in params {
        if let Some(arg) = data.args.get(*i) {
            let actual = values.get(&arg.expr.id());
            if let Value::Slot(id, 0) = ty {
                constrain(slots, *id, actual.cloned());
            } else {
                names.expected(slots, actual, ty);
            }
        }
    }
}

pub(super) fn function_value(sig: Rc<ClosureSignature>, slots: &mut Vec<Slot>) -> Value {
    #[cfg(test)]
    SIGNATURE_PARTS.set(SIGNATURE_PARTS.get() + sig.parameters.len() + 1);
    let parts = sig
        .parameters
        .iter()
        .map(|(_, p)| Some(p.clone()))
        .chain([sig.result.clone()])
        .collect();
    let id = slots.len();
    let v = composite("$fn", parts, slots);
    slots[id].callable = Some((-1, sig));
    v
}

pub(super) fn signature_of(slots: &[Slot], v: Option<&Value>) -> Option<Rc<ClosureSignature>> {
    let Value::Slot(id, d) = v? else { return None };
    let (at, sig) = slots[*id].callable.as_ref()?;
    (at == d).then(|| sig.clone())
}

pub(super) fn infer_constructor(
    head: &str,
    key: &str,
    actuals: &[CallArg],
    owner: &Members,
    values: &HashMap<ExprId, Value>,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    let keys = names.parameters.get(key)?;
    let pairs = keys
        .iter()
        .zip(actuals)
        .filter_map(|(k, a)| Some((&owner.types.get(k)?.1, values.get(&a.expr.id())?.clone())));
    let args = infer_arguments(pairs, |n| owner.params.contains_key(n), names, slots);
    let mut parts = vec![None; owner.params.len()];
    for (name, &pos) in &owner.params {
        parts[pos] = args.get(name.as_str()).cloned();
    }
    Some(composite(head, parts, slots))
}

pub(super) fn infer_arguments<'a>(
    pairs: impl Iterator<Item = (&'a Type, Value)>,
    is_param: impl Fn(&str) -> bool,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> HashMap<&'a str, Value> {
    let mut args: HashMap<_, Vec<Option<Value>>> = HashMap::new();
    let mut pending: Vec<_> = pairs.collect();
    pending.reverse();
    while let Some((ty, value)) = pending.pop() {
        if let Some(t) = element(ty, names) {
            if let Some(item) = value.shifted(-1) {
                pending.push((t, item));
            }
        } else if let Type::Named(n) = ty
            && is_param(n)
        {
            args.entry(n.as_str()).or_default().push(Some(value));
        } else if let Type::Generic(n, children) = ty {
            let op = format!("$arg:{n}");
            for (i, child) in children.iter().enumerate().rev() {
                if let Some(item) = projected(value.clone(), &op, i, names, slots) {
                    pending.push((child, item));
                }
            }
        }
    }
    // Each invocation owns its equality classes. Multiple occurrences
    // of T constrain one another even if the first is still ungrounded.
    args.into_iter()
        .filter_map(|(n, mut values)| {
            let v = if values.len() == 1 {
                values.pop()??
            } else {
                joined_value(names, slots, values, false)
            };
            Some((n, v))
        })
        .collect()
}

pub(super) fn inferred_result(
    f: &FunctionDecl,
    call: &CallExpr,
    values: &HashMap<ExprId, Value>,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    let params: HashSet<_> = f.type_params.iter().map(String::as_str).collect();
    let pairs = f
        .params
        .iter()
        .zip(&call.args)
        .filter_map(|(p, a)| Some((&p.ty, values.get(&a.expr.id())?.clone())));
    let args = infer_arguments(pairs, |n| params.contains(n), names, slots);
    let mut stack = vec![(&f.return_type, false)];
    let mut outputs = Vec::<Value>::new();
    while let Some((t, done)) = stack.pop() {
        if let Some(item) = element(t, names) {
            if !done {
                stack.push((t, true));
                stack.push((item, false));
                continue;
            }
            let v = outputs.pop()?.shifted(1)?;
            outputs.push(v);
        } else if let Type::Named(n) = t
            && params.contains(n.as_str())
        {
            outputs.push(args.get(n.as_str())?.clone());
        } else if let Type::Generic(n, parts) = t {
            if !done {
                stack.push((t, true));
                stack.extend(parts.iter().rev().map(|p| (p, false)));
                continue;
            }
            let items = outputs.split_off(outputs.len() - parts.len());
            let v = if n == "Option" && items.len() == 1 {
                projected(items.into_iter().next()?, "$Some", 1, names, slots)?
            } else {
                compose(
                    n,
                    collection(n, names),
                    items.into_iter().map(Some).collect(),
                    slots,
                )
            };
            outputs.push(v);
        } else {
            outputs.push(Value::declared(t, names));
        }
    }
    outputs.pop()
}

pub(super) fn indexed(v: Value, names: &CollectionNames, slots: &mut Vec<Slot>) -> Option<Value> {
    if matches!(&v,Value::Known(t) if t.depth==0)
        || matches!(&v,Value::Slot(id,d) if *d < -(slots[*id].nested as isize))
    {
        projected(v, "$element", 0, names, slots)
    } else {
        v.shifted(-1)
    }
}

pub(super) fn binary_value(
    data: &BinaryExpr,
    values: &mut HashMap<ExprId, Value>,
    names: &CollectionNames,
    slots: &mut [Slot],
) -> Option<Value> {
    let left = values.remove(&data.lhs.id());
    let right = values.remove(&data.rhs.id());
    if matches!(data.op, BinOp::And | BinOp::Or) {
        let boolean = Value::declared(&Type::Bool, names);
        names.expected(slots, left.as_ref(), &boolean);
        names.expected(slots, right.as_ref(), &boolean);
        return Some(boolean);
    }
    if let (Some(l), Some(r)) = (&left, &right) {
        names.expected(slots, Some(l), r);
        if matches!(l, Value::Known(_)) {
            names.expected(slots, Some(r), l);
        }
    }
    if matches!(
        data.op,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
    ) {
        Some(Value::declared(&Type::Bool, names))
    } else if matches!(&left,Some(Value::Known(s)) if s.literal) {
        right.or(left)
    } else {
        left.or(right)
    }
}

pub(super) fn callback_context(
    slots: &mut Vec<Slot>,
    receiver: Value,
    op: AdtMethod,
    output: &Value,
    mut context: Value,
) {
    if !matches!(output, Value::Slot(..)) {
        return;
    }
    if matches!(receiver, Value::Slot(..)) {
        let id = slots.len();
        context = composite("$context", vec![Some(receiver), Some(context)], slots);
        slots[id].composite.as_mut().expect("context").transform = Some(Transform::Context(op));
    }
    link_value(slots, Some(output), &context);
}

pub(super) fn select_operands(
    data: &SelectExpr,
    values: &HashMap<ExprId, Value>,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) {
    for case in &data.cases {
        match &case.kind {
            SelectCaseKind::Send { channel, value } => {
                if let Some(ch) = values.get(&channel.id())
                    && let Some(ty) = projected(ch.clone(), "$arg:Channel", 0, names, slots)
                {
                    names.expected(slots, values.get(&value.id()), &ty);
                }
            }
            SelectCaseKind::Timeout { millis } => names.expected(
                slots,
                values.get(&millis.id()),
                &Value::declared(&Type::I64, names),
            ),
            _ => {}
        }
    }
}

pub(super) fn method_constraints(
    data: &MethodCallExpr,
    values: &mut HashMap<ExprId, Value>,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    let receiver = values.remove(&data.object.id())?;
    let method = data.method.as_str();
    // Array sort_by consumes two elements of the same receiver. Keep
    // unresolved receiver projections in the ordinary constraint graph.
    if let ("sort_by", [arg]) = (method, data.args.as_slice())
        && let Some((0, sig)) = values
            .get(&arg.expr.id())
            .and_then(|v| names.callable_at(slots, v))
        && let Some(element) = projected(receiver.clone(), "$comparator", 0, names, slots)
    {
        for (i, parameter) in &sig.parameters {
            if *i < 2 {
                names.expected(slots, Some(parameter), &element);
                names.expected(slots, Some(&element), parameter);
            }
        }
    }
    if method == "insert"
        && let Some(Value::Slot(origin, 0)) = CollectionNames::aggregate(slots, &receiver)
        && let Some(form) = &slots[origin].composite
        && form.collection == Some(B::Map)
        && let [Value::Slot(key, -1), Value::Slot(value, -1)] = form.parts.as_slice()
    {
        for (id, arg) in [*key, *value].into_iter().zip(&data.args) {
            if let Some(v) = values.remove(&arg.expr.id()) {
                names.install(slots, id, -1, &v);
            }
        }
        return None;
    }
    if let Value::Slot(id, d) = receiver
        && d >= -(slots[id].nested as isize)
    {
        // Only apply reverse Array contracts to a proven Array receiver.
        // In particular a projected Map.remove has a different result.
        if let Some(keys) = names.parameters.get(method) {
            for (key, arg) in keys.iter().zip(&data.args) {
                if let Some(input @ Value::Slot(..)) = values.get(&arg.expr.id())
                    && let Some(ty) = array_input(key, data.args.len())
                {
                    names.expected(slots, Some(input), &Value::declared(&ty, names));
                }
            }
        }
        let parameter = match (method, data.args.as_slice()) {
            ("join", [_]) => {
                let s = Value::declared(&Type::String, names);
                constrain(slots, id, s.clone().shifted(1 - d));
                return Some(s);
            }
            ("freeze", []) => {
                return Some(compose(
                    B::FrozenArray.source_name(),
                    Some(B::FrozenArray),
                    vec![receiver.shifted(-1)],
                    slots,
                ));
            }
            ("pop", []) | ("remove", [_]) => return receiver.shifted(-1),
            ("slice", [_, _]) => return Some(receiver),
            ("concat" | "content_equals", [a]) => Some((a, 0)),
            ("push" | "contains" | "index_of" | "fill", [a]) | ("insert", [_, a]) => Some((a, 1)),
            _ => None,
        };
        if let Some((arg, depth)) = parameter {
            if let Some(v) = values.remove(&arg.expr.id()) {
                names.install(slots, id, d - depth, &v);
            }
            if method == "concat" {
                return Some(receiver);
            }
            return projected(receiver, method, data.args.len(), names, slots);
        }
    }
    if let [arg] = data.args.as_slice()
        && let Some(op) = AdtMethod::from_graph_name(method).filter(|m| m.callback())
        && let Some((0, sig)) = values
            .get(&arg.expr.id())
            .and_then(|v| names.callable_at(slots, v))
        && let Some(out) = &sig.result
        && !matches!(&receiver,Value::Known(s) if super::super::builtin_types::resolve(&s.base.ty).and_then(|r|op.transform(r.id)).is_none())
    {
        // Wait for both sides before choosing the receiver's ADT head.
        // The callback's parameter also constrains its selected payload.
        if let [(0, parameter)] = sig.parameters.as_slice() {
            let payload = if matches!(op, AdtMethod::MapErr | AdtMethod::OrElse) {
                "unwrap_err"
            } else {
                "unwrap"
            };
            if let Some(input) = projected(receiver.clone(), payload, 0, names, slots) {
                names.expected(slots, Some(&input), parameter);
                names.expected(slots, Some(parameter), &input);
            }
        }
        let owner = match &receiver {
            Value::Slot(i, -1)
                if let Some(Transform::Result(_, head)) = slots[*i]
                    .composite
                    .as_ref()
                    .and_then(|form| form.transform.as_ref()) =>
            {
                head.clone()
            }
            _ => receiver.clone(),
        };
        let id = slots.len();
        let result = composite(
            method,
            vec![Some(receiver.clone()), Some(out.clone())],
            slots,
        );
        slots[id].composite.as_mut().expect("transform").transform =
            Some(Transform::Result(op, owner.clone()));
        // Whole-wrapper contexts and extracted payloads use the same
        // cached projections. Build them in source order so long chains
        // need only a single predecessor lookup per role.
        if matches!(out, Value::Slot(..)) || matches!(receiver, Value::Slot(..)) {
            for role in ["unwrap", "unwrap_err"] {
                projected(result.clone(), role, 0, names, slots);
            }
            if transforms(&owner, op).any(|c| c.wrap.is_none()) {
                // A flat callback supplies the entire result type. Its
                // declaration can ground an earlier bypassed payload too.
                callback_context(slots, owner.clone(), op, &result, out.clone());
                callback_context(slots, owner, op, out, result.clone());
            }
        }
        return Some(result);
    }
    let indexed = names.parameters.get(method);
    // A concrete fallback can be the only evidence for a payload.
    let fallback =
        method == "unwrap_or" && data.args.len() == 1 && matches!(receiver, Value::Slot(..));
    for (i, arg) in data.args.iter().enumerate() {
        let Some(input) = values.get(&arg.expr.id()) else {
            continue;
        };
        let reverse = matches!(input, Value::Known(_));
        let key;
        let param = if let Some(param) = indexed.and_then(|keys| keys.get(i)) {
            param
        } else if let Some(spelling) = data.method.kind().fixed_spelling() {
            // Only unresolved arguments need a deferred formal projection.
            key = format!("@{i}:{spelling}");
            &key
        } else {
            continue;
        };
        if reverse && !fallback && array_relation(param, data.args.len()).is_none() {
            continue;
        }
        if let Some(target) = projected(receiver.clone(), param, data.args.len(), names, slots) {
            if reverse {
                names.expected(slots, Some(&target), input);
            } else {
                names.expected(slots, Some(input), &target);
            }
        }
    }
    projected(receiver, method, data.args.len(), names, slots)
}

pub(super) fn static_field(names: &CollectionNames, class: &str, field: &str) -> Option<Value> {
    let key = format!(".{field}");
    names.owner(class, &key)?.result(&key, &[], 0, names)
}

pub(super) fn declared_callable(
    ty: &Type,
    generics: &HashSet<&str>,
    names: &CollectionNames,
) -> Option<Rc<ClosureSignature>> {
    let (Type::Fn(params, result) | Type::Closure(params, result)) = ty else {
        return None;
    };
    Some(Rc::new(ClosureSignature {
        parameters: params
            .iter()
            .enumerate()
            .filter(|(_, p)| concrete(p, generics))
            .map(|(i, p)| (i, Value::declared(p, names)))
            .collect(),
        result: concrete(result, generics).then(|| Value::declared(result, names)),
    }))
}

pub(super) fn closure_parameters(
    lambda: &LambdaExpr,
    context: Option<&ClosureSignature>,
    generics: &HashSet<&str>,
    names: &CollectionNames,
    bindings: &mut HashMap<String, Value>,
) -> Vec<(usize, Value)> {
    let mut parameters = Vec::new();
    let mut declared = context.into_iter().flat_map(|s| &s.parameters).peekable();
    for (i, p) in lambda.params.iter().enumerate() {
        let hint = declared.next_if(|(j, _)| *j == i);
        let value = match &p.ty {
            Some(t) => concrete(t, generics).then(|| Value::declared(t, names)),
            None => hint.map(|(_, v)| v.clone()),
        };
        if let Some(value) = value {
            bindings.insert(p.name.clone(), value.clone());
            parameters.push((i, value));
        }
    }
    parameters
}

pub(super) fn closure_result(
    names: &CollectionNames,
    lambda: &LambdaExpr,
    (annotation, mut exits): (Option<Value>, Vec<Option<Value>>),
    values: &mut HashMap<ExprId, Value>,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    if let LambdaBody::Expr(tail) = &lambda.body {
        exits.push(values.remove(&tail.id()));
    }
    if let Some(t) = annotation {
        for value in exits {
            names.expected(slots, value.as_ref(), &t);
        }
        Some(t)
    } else if exits.len() > 1 {
        Some(joined_value(names, slots, exits, false))
    } else {
        exits.pop().flatten()
    }
}

pub(super) fn body_bindings(
    params: &[Param],
    context: super::super::field_writes::WriteContext<'_>,
    by_param: &HashMap<crate::diagnostics::Span, usize>,
    generics: &HashSet<&str>,
    names: &CollectionNames,
) -> Scopes<Binding> {
    let mut scopes = Scopes::with_frame(params.iter().map(|p| {
        let value = by_param
            .get(&p.span)
            .map(|&id| Value::Slot(id, 0))
            .or_else(|| concrete(&p.ty, generics).then(|| Value::declared(&p.ty, names)));
        (
            p.name.clone(),
            Binding {
                closure: declared_callable(&p.ty, generics, names),
                ..Binding::value(value)
            },
        )
    }));
    if let super::super::field_writes::WriteContext::Method(owner)
    | super::super::field_writes::WriteContext::Constructor(owner) = context
    {
        scopes.insert(
            "self".into(),
            Binding::value(Some(Value::declared(&Type::Named(owner.to_owned()), names))),
        );
    }
    scopes
}

pub(super) fn collect_constraints(
    program: &Program,
    slots: &mut Vec<Slot>,
    by_param: &HashMap<crate::diagnostics::Span, usize>,
    results: &HashMap<BodyId, usize>,
    names: &CollectionNames,
) {
    let calls = Calls {
        signatures: signatures(program, results, by_param, names),
        names,
    };
    // Methods, constructors and initializers are stored in separate lists.
    // Merge their lexical order before collecting direct call witnesses.
    let initializers: HashMap<_, _> = super::super::field_writes::classes(program)
        .flat_map(|c| &c.fields)
        .filter_map(|f| Some((f.initializer.as_ref()?.id(), &f.ty)))
        .collect();
    let mut bodies = Vec::new();
    for_each_body(program, |b, c, p, g| bodies.push((b, c, p, g)));
    bodies.sort_by_key(|(b, ..)| match b {
        BodyRef::Block(b) => b.span.start,
        BodyRef::Initializer(e) => e.span().start,
    });
    let mut variables = HashMap::new();
    for (body, context, params, generics) in bodies {
        let generics = variables
            .entry(generics.as_ptr())
            .or_insert_with(|| generics.iter().map(String::as_str).collect::<HashSet<_>>());
        let mut scopes = body_bindings(params, context, by_param, generics, names);
        let mut lexical = Lexical::default();
        let mut values: HashMap<ExprId, Value> = HashMap::new();

        let result = match body {
            BodyRef::Block(b) => results
                .get(&b.id)
                .map(|&id| Value::Slot(id, 0))
                .or_else(|| calls.signatures.explicit_returns.get(&b.id).cloned())
                .map(|v| (v, b.stmts.last())),
            _ => None,
        };
        let mut lambda_results = Vec::new();
        let mut callable_results = HashMap::new();
        let mut annotations = HashMap::new();
        let root = match body {
            BodyRef::Block(b) => AstEvent::Block(b),
            BodyRef::Initializer(e) => AstEvent::Expr(e),
        };
        for event in AstWalk::new(root) {
            #[cfg(test)]
            EVENTS.with(|c| c.set(c.get() + 1));
            match event {
                AstEvent::EnterScope => scopes.push(),
                AstEvent::ExitScope => scopes.pop(),
                AstEvent::ExitStmt(
                    Stmt::If(IfStmt { cond, .. }) | Stmt::While(WhileStmt { cond, .. }),
                ) => {
                    names.condition(slots, values.get(&cond.id()));
                }
                AstEvent::Stmt(Stmt::Assign(a)) => {
                    if let Some(sig) = scopes.get(&a.name).and_then(|b| b.closure.clone()) {
                        annotations.insert(a.value.id(), sig);
                    }
                }
                AstEvent::ExitStmt(Stmt::Assign(a)) => {
                    if let Some(sig) = annotations.remove(&a.value.id()) {
                        let (_, closure) = calls.callable(&a.value, &scopes, &mut callable_results);
                        if let Some(actual) =
                            closure.or_else(|| signature_of(slots, values.get(&a.value.id())))
                        {
                            names.link_signatures(slots, &sig, &actual);
                        }
                    }
                    if let Some(target) = scopes.get(&a.name).and_then(|b| b.value.as_ref()) {
                        names.expected(slots, values.get(&a.value.id()), target);
                        if let Some(v) = values.get(&a.value.id()) {
                            names.expected(slots, Some(target), v);
                        }
                    }
                }
                AstEvent::Stmt(Stmt::Let(b)) => {
                    if let Some(t @ (Type::Fn(params, _) | Type::Closure(params, _))) = &b.ty
                        && !matches!(&b.init.kind,ExprKind::Lambda{data} if data.params.len()!=params.len())
                        && let Some(sig) = declared_callable(t, generics, names)
                    {
                        annotations.insert(b.init.id(), sig);
                    }
                }
                AstEvent::Expr(e)
                    if let ExprKind::MethodCall { data } = &e.kind
                        && let [arg] = data.args.as_slice()
                        && let ExprKind::Lambda { data: lambda } = &arg.expr.kind
                        && lambda.params.iter().any(|p| p.ty.is_none())
                        && (matches!(data.method.kind(), super::super::intrinsics::MethodName::Adt(method) if method.callback())
                            && lambda.params.len() == 1
                            || data.method.as_str() == "sort_by" && lambda.params.len() == 2) =>
                {
                    // Enter the lambda with a slot for each unannotated
                    // operand. Receiver resolution supplies its type later.
                    let parameters = lambda
                        .params
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| p.ty.is_none())
                        .map(|(i, _)| {
                            let id = slots.len();
                            slots.push(Slot::default());
                            (i, Value::Slot(id, -1))
                        })
                        .collect();
                    annotations.insert(
                        arg.expr.id(),
                        Rc::new(ClosureSignature {
                            parameters,
                            result: None,
                        }),
                    );
                }
                AstEvent::Lambda(lambda) => {
                    let context = annotations.get(&lambda.id).map(Rc::as_ref);
                    let annotation = lambda
                        .kind
                        .return_type
                        .as_ref()
                        .map(|ty| Value::declared(ty, names))
                        .or_else(|| context?.result.clone());
                    let parameters = closure_parameters(
                        lambda.kind,
                        context,
                        generics,
                        names,
                        &mut lexical.bindings,
                    );
                    lambda_results.push((parameters, (annotation, Vec::new())));
                }
                AstEvent::ExitStmt(stmt)
                    if lambda_results.is_empty()
                        && result.is_some()
                        && matches!(stmt, Stmt::Return(_) | Stmt::Expr(_)) =>
                {
                    let (target, last) = result.as_ref().expect("inferred function result");
                    let value = match stmt {
                        Stmt::Return(ret) => ret.value.as_ref(),
                        Stmt::Expr(e) if last.is_some_and(|s| std::ptr::eq(s, stmt)) => {
                            Some(&e.expr)
                        }
                        _ => None,
                    };
                    if let Some(e) = value {
                        if let Value::Slot(id, _) = target {
                            constrain(slots, *id, values.remove(&e.id()));
                        } else {
                            names.expected(slots, values.get(&e.id()), target);
                        }
                    }
                }
                AstEvent::ExitStmt(Stmt::Return(ret))
                    if let Some((_, (_, exits))) = lambda_results.last_mut()
                        && let Some(e) = &ret.value =>
                {
                    exits.push(values.remove(&e.id()));
                }
                AstEvent::ExitExpr(e) if let ExprKind::Lambda { data } = &e.kind => {
                    let (parameters, exits) = lambda_results.pop().expect("lambda body");
                    let result = closure_result(names, data, exits, &mut values, slots);
                    let sig = Rc::new(ClosureSignature { parameters, result });
                    if sig.parameters.len() == data.params.len() && sig.result.is_some() {
                        values.insert(e.id(), function_value(sig.clone(), slots));
                    }
                    callable_results.insert(e.id(), sig);
                }
                AstEvent::ExitStmt(Stmt::Let(binding)) => {
                    let callable = calls.callable(&binding.init, &scopes, &mut callable_results);
                    let local = calls.bind(
                        binding,
                        &mut values,
                        slots,
                        generics,
                        annotations.remove(&binding.init.id()),
                        callable,
                    );
                    scopes.insert(binding.name.clone(), local);
                }
                AstEvent::ExitExpr(expr) => {
                    if let ExprKind::Select { data } = &expr.kind {
                        select_operands(data, &values, names, slots);
                    }
                    let enclosing = match lambda_results.last() {
                        Some((_, (annotation, _))) => annotation.as_ref(),
                        None => result.as_ref().map(|(v, _)| v),
                    };
                    calls.expression(expr, &scopes, &mut values, enclosing, slots);
                    if expr.spawn_keyword().is_some()
                        && let Some(value) = values.remove(&expr.id())
                        && let Some(task) = projected(value, "$task", 0, names, slots)
                    {
                        values.insert(expr.id(), task);
                    }
                    if let BodyRef::Initializer(init) = body
                        && init.id() == expr.id()
                        && let Some(ty) = initializers.get(&expr.id())
                    {
                        names.expected(slots, values.get(&expr.id()), &Value::declared(ty, names));
                    }
                }
                event => lexical.collect(event, &mut scopes, &mut values, names, slots),
            }
        }
    }
}
