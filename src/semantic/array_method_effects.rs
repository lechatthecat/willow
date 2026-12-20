//! Declaration-scoped read/write evidence for calls on borrowed array elements.
use super::field_writes::DeclNames;
use crate::diagnostics::Span;
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Effect {
    pub unknown: bool,
    pub implementation: Option<String>,
    pub write: Option<(String, Span)>,
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Raw {
    effect: Effect,
    calls: Vec<(Option<String>, String)>,
    assignments: std::collections::HashSet<String>,
    receivers: Vec<(Arc<Receiver>, String)>,
}
impl PartialEq for Raw {
    fn eq(&self, other: &Self) -> bool {
        if self.effect != other.effect
            || self.calls != other.calls
            || self.assignments != other.assignments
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
                (Receiver::Parameter(a), Receiver::Parameter(b)) if a == b => {}
                (Receiver::Declared(a), Receiver::Declared(b)) if a == b => {}
                (Receiver::Element(a), Receiver::Element(b)) => pending.push((a, b)),
                (Receiver::Field(a, af), Receiver::Field(b, bf)) if af == bf => {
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

impl Raw {
    pub(crate) fn collect(body: &Block) -> Self {
        let mut raw = Self::default();
        // Reassigned bindings cannot prove a stable receiver across branches or loops.
        let assigned = reassigned_bindings(body);
        let mut aliases = super::scopes::Scopes::with_frame([
            ("self".to_owned(), Some("self")),
            ("super".to_owned(), Some("super")),
        ]);
        let mut initializers = Vec::new();
        let receiver_types = receiver_paths(body);
        for event in AstWalk::new(AstEvent::Block(body)) {
            match event {
                AstEvent::EnterScope => aliases.push(),
                AstEvent::ExitScope => aliases.pop(),
                AstEvent::Bind(name) => aliases.insert(name.to_owned(), None),
                AstEvent::Stmt(Stmt::Let(binding)) => {
                    let receiver = match &binding.init.kind {
                        ExprKind::Var { name } if !assigned.contains(&binding.span) => {
                            aliases.get(name).copied().flatten()
                        }
                        ExprKind::Lambda { .. } if !assigned.contains(&binding.span) => {
                            Some("closure")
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
                    raw.effect
                        .write
                        .get_or_insert_with(|| (s.field.clone(), s.span));
                }
                AstEvent::Stmt(Stmt::Assign(s)) => {
                    raw.assignments.insert(s.name.clone());
                }
                AstEvent::Stmt(
                    Stmt::IndexAssign(_) | Stmt::StaticFieldAssign(_) | Stmt::SuperInit(_),
                ) => raw.effect.unknown = true,
                AstEvent::Expr(expr) => match &expr.kind {
                    ExprKind::MethodCall { data } => {
                        if data.spawn.is_some()
                            || data.args.iter().any(|a| {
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
                        if let ExprKind::Var { name } = &data.object.kind {
                            if let Some(receiver @ ("self" | "super")) =
                                aliases.get(name).copied().flatten()
                            {
                                raw.calls.push((
                                    Some(receiver.to_owned()),
                                    data.method.as_str().to_owned(),
                                ));
                            } else if let Some(path) = receiver_types.get(&data.object.id()) {
                                raw.receivers
                                    .push((path.clone(), data.method.as_str().to_owned()));
                            } else {
                                raw.effect.unknown = true;
                            }
                        } else if let Some(path) = receiver_types.get(&data.object.id()) {
                            raw.receivers
                                .push((path.clone(), data.method.as_str().to_owned()));
                        } else {
                            raw.effect.unknown = true;
                        }
                    }
                    ExprKind::Call { data } => {
                        if data.spawn.is_some()
                            || data.args.iter().any(|a| {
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
                        if aliases.get(&data.callee).copied().flatten() != Some("closure") {
                            raw.calls.push((None, data.callee.clone()));
                        }
                    }
                    ExprKind::StaticCall { data } => {
                        raw.effect.unknown |= data.spawn.is_some()
                            || data.args.iter().any(|a| {
                                matches!(
                                    a.mode,
                                    CallArgMode::Reference {
                                        mut_span: Some(_),
                                        ..
                                    }
                                )
                            });
                        raw.calls
                            .push((None, format!("{}::{}", data.class, data.method)));
                    }
                    ExprKind::New { .. }
                    | ExprKind::Select { .. }
                    | ExprKind::TryPropagate { .. } => raw.effect.unknown = true,
                    _ => {}
                },
                _ => {}
            }
        }
        let bindings: std::collections::HashSet<_> = AstWalk::new(AstEvent::Block(body))
            .filter_map(|event| {
                if let AstEvent::Bind(name) = event {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        raw.effect.unknown |= raw
            .calls
            .iter()
            .any(|(receiver, name)| receiver.is_none() && bindings.contains(name.as_str()));
        raw
    }
}

// Symbolic receiver paths survive body offloading; declaration lookup happens
// in the shared workspace summary, never by guessing from a method spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Receiver {
    Parameter(String),
    Declared(Type),
    Field(Arc<Receiver>, String),
    Element(Arc<Receiver>),
    Payload(Arc<Receiver>, String, usize),
}
fn receiver_paths(body: &Block) -> HashMap<ExprId, Arc<Receiver>> {
    let mut scopes = super::scopes::Scopes::with_frame([]);
    let mut values = HashMap::new();
    let mut patterns = HashMap::new();
    let mut bindings = HashMap::new();
    let assigned = reassigned_bindings(body);
    fn path(
        expr: &Expr,
        scopes: &super::scopes::Scopes<Option<Arc<Receiver>>>,
        values: &mut HashMap<ExprId, Option<Arc<Receiver>>>,
    ) -> Option<Arc<Receiver>> {
        if let Some(p) = values.get(&expr.id()) {
            return p.clone();
        }
        let result = (|| match &expr.kind {
            ExprKind::Var { name } => scopes
                .get(name)
                .cloned()
                .unwrap_or_else(|| Some(Arc::new(Receiver::Parameter(name.clone())))),
            ExprKind::FieldAccess { object, field, .. } => Some(Arc::new(Receiver::Field(
                path(object, scopes, values)?,
                field.clone(),
            ))),
            ExprKind::Index { array, .. } => {
                Some(Arc::new(Receiver::Element(path(array, scopes, values)?)))
            }
            ExprKind::MethodCall { data }
                if matches!(data.method.as_str(), "unwrap" | "expect") =>
            {
                Some(Arc::new(Receiver::Element(path(
                    &data.object,
                    scopes,
                    values,
                )?)))
            }
            _ => None,
        })();
        values.insert(expr.id(), result.clone());
        result
    }
    for event in AstWalk::new(AstEvent::Block(body)) {
        match event {
            AstEvent::EnterScope => scopes.push(),
            AstEvent::ExitScope => scopes.pop(),
            AstEvent::Bind(name) => scopes.insert(name.to_owned(), bindings.remove(name)),
            AstEvent::Stmt(Stmt::For(s)) => {
                if let Some(p) = path(&s.iterable, &scopes, &mut values) {
                    bindings.insert(s.name.clone(), Arc::new(Receiver::Element(p)));
                }
            }
            AstEvent::ExitStmt(Stmt::Let(s)) => {
                let p = if assigned.contains(&s.span) {
                    None
                } else {
                    values.get(&s.init.id()).cloned().flatten()
                };
                scopes.insert(s.name.clone(), p);
            }
            AstEvent::Expr(e) => {
                path(e, &scopes, &mut values);
                if let ExprKind::Match { data } = &e.kind
                    && let Some(p) = path(&data.scrutinee, &scopes, &mut values)
                {
                    for arm in &data.arms {
                        patterns.insert(arm.pattern.id(), p.clone());
                    }
                }
            }
            AstEvent::Pattern(p) => {
                let parent = patterns.remove(&p.id());
                match p {
                    Pattern::Binding { name, .. } => {
                        if let Some(p) = parent {
                            bindings.insert(name.clone(), p);
                        }
                    }
                    Pattern::EnumVariantTuple {
                        enum_name,
                        variant,
                        fields,
                        ..
                    } => {
                        let parent = parent.or_else(|| {
                            (!enum_name.is_empty()).then(|| {
                                Arc::new(Receiver::Declared(Type::Named(enum_name.clone())))
                            })
                        });
                        if let Some(p) = parent {
                            for (index, child) in fields.iter().enumerate() {
                                patterns.insert(
                                    child.id(),
                                    Arc::new(Receiver::Payload(p.clone(), variant.clone(), index)),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    values
        .into_iter()
        .filter_map(|(id, p)| p.map(|p| (id, p)))
        .collect()
}
fn builtin_reader(ty: &Type, method: &str) -> bool {
    use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
    builtin_types::resolve(ty).is_some_and(|r| match r.id {
        B::Array | B::FrozenArray => matches!(
            method,
            "len" | "is_empty" | "index_of" | "contains" | "content_equals"
        ),
        B::Option => matches!(method, "is_some" | "is_none" | "unwrap" | "expect"),
        B::Result => matches!(
            method,
            "is_ok" | "is_err" | "unwrap" | "unwrap_err" | "expect"
        ),
        _ => false,
    })
}
struct ReceiverResolver<'a> {
    params: HashMap<&'a str, &'a Type>,
    cache: HashMap<usize, Option<Type>>,
    file: crate::diagnostics::FileId,
    classes: &'a [&'a ClassDecl],
    class_names: &'a DeclNames<'a>,
    enums: &'a [&'a EnumDecl],
    enum_names: &'a DeclNames<'a>,
    fields: &'a HashMap<(usize, &'a str), &'a FieldDecl>,
    variants: &'a HashMap<(usize, &'a str), &'a Vec<Type>>,
}
impl ReceiverResolver<'_> {
    fn builtin_reader(&self, ty: &Type, method: &str) -> bool {
        let declared = match ty {
            Type::Named(n) | Type::Generic(n, _) => {
                self.class_names
                    .lookup(self.file, n)
                    .is_some_and(|id| self.classes[id].abi_storage.is_none())
                    || self.enum_names.lookup(self.file, n).is_some()
            }
            _ => false,
        };
        !declared && builtin_reader(ty, method)
    }

    fn resolve(&mut self, receiver: &Arc<Receiver>) -> Option<Type> {
        let key = Arc::as_ptr(receiver) as usize;
        if let Some(ty) = self.cache.get(&key) {
            return ty.clone();
        }
        #[cfg(test)]
        RECEIVER_RESOLUTIONS.with(|count| count.set(count.get() + 1));
        let result = (|| match receiver.as_ref() {
            Receiver::Parameter(n) => self.params.get(n.as_str()).map(|ty| (*ty).clone()),
            Receiver::Declared(ty) => Some(ty.clone()),
            Receiver::Element(p) => {
                let ty = self.resolve(p)?;
                match &ty {
                    Type::Generic(_, args) => {
                        use super::builtin_types::{self, BuiltinTypeId as B};
                        match builtin_types::resolve(&ty).map(|r| r.id) {
                            Some(B::Array | B::FrozenArray | B::Option | B::Result) => {
                                args.first().cloned()
                            }
                            Some(B::Map | B::FrozenMap) => args.get(1).cloned(),
                            _ => None,
                        }
                    }
                    Type::Array(t) | Type::FixedArray(t, _) => Some((**t).clone()),
                    _ => None,
                }
            }
            Receiver::Field(p, field) => {
                let ty = self.resolve(p)?;
                let (name, args) = match &ty {
                    Type::Named(n) => (n, &[][..]),
                    Type::Generic(n, a) => (n, a.as_slice()),
                    _ => return None,
                };
                let class_id = self.class_names.lookup(self.file, name)?;
                let class = self.classes[class_id];
                let field = self.fields.get(&(class_id, field.as_str()))?;
                let substitutions = class
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect();
                Some(super::symbols::substitute_type(&field.ty, &substitutions))
            }
            Receiver::Payload(p, variant, index) => {
                let ty = self.resolve(p)?;
                let (name, args) = match &ty {
                    Type::Named(n) => (n, &[][..]),
                    Type::Generic(n, a) => (n, a.as_slice()),
                    _ => return None,
                };
                if self.enum_names.lookup(self.file, name).is_none()
                    && matches!(name.as_str(), "Option" | "Result")
                {
                    return args.get(if variant == "Err" { 1 } else { 0 }).cloned();
                }
                let enum_id = self.enum_names.lookup(self.file, name)?;
                let en = self.enums[enum_id];
                let payload = self
                    .variants
                    .get(&(enum_id, variant.as_str()))?
                    .get(*index)?;
                let substitutions = en
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect();
                Some(super::symbols::substitute_type(payload, &substitutions))
            }
        })();
        self.cache.insert(key, result.clone());
        result
    }
}

/// Identify unstable lexical slots before resolving receiver aliases. This
/// prevents loop order from turning a possibly reassigned receiver into proof,
/// without letting an assignment to a shadowing binding invalidate its parent.
fn reassigned_bindings(body: &Block) -> std::collections::HashSet<Span> {
    let mut bindings = super::scopes::Scopes::with_frame([]);
    let mut assigned = std::collections::HashSet::new();
    for event in AstWalk::new(AstEvent::Block(body)) {
        match event {
            AstEvent::EnterScope => bindings.push(),
            AstEvent::ExitScope => bindings.pop(),
            AstEvent::Bind(name) => bindings.insert(name.to_owned(), None),
            AstEvent::ExitStmt(Stmt::Let(binding)) => {
                bindings.insert(binding.name.clone(), Some(binding.span))
            }
            AstEvent::Stmt(Stmt::Assign(s)) => {
                if let Some(Some(span)) = bindings.get(&s.name) {
                    assigned.insert(*span);
                }
            }
            _ => {}
        }
    }
    assigned
}

/// Solve one monotone union per declaration. Each newly discovered effect
/// visits a reverse call edge at most once; recursion needs no body rewalk.
pub(crate) fn solve<'a>(
    programs: &[(&'a str, &'a Program)],
    stored: &HashMap<BodyId, Raw>,
) -> HashMap<Span, Effect> {
    solve_with_dependencies(programs, stored, None)
}
pub(crate) fn solve_with_dependencies<'a>(
    programs: &[(&'a str, &'a Program)],
    stored: &HashMap<BodyId, Raw>,
    dependencies: Option<&'a crate::compiler_db::dependencies::ModuleDependencies>,
) -> HashMap<Span, Effect> {
    {
        let (facts, measured) = solve_counted(programs, stored, dependencies);
        let _ = measured.total();
        facts
    }
}
struct Declarations<'a> {
    classes: Vec<&'a ClassDecl>,
    interfaces: Vec<&'a InterfaceDecl>,
    functions: Vec<&'a FunctionDecl>,
    enums: Vec<&'a EnumDecl>,
    enum_names: DeclNames<'a>,
    fields: HashMap<(usize, &'a str), &'a FieldDecl>,
    variants: HashMap<(usize, &'a str), &'a Vec<Type>>,
    class_names: DeclNames<'a>,
    interface_names: DeclNames<'a>,
    function_names: DeclNames<'a>,
}
fn declarations<'a>(
    programs: &[(&'a str, &'a Program)],
    dependencies: Option<&'a crate::compiler_db::dependencies::ModuleDependencies>,
) -> Declarations<'a> {
    let classes: Vec<_> = programs
        .iter()
        .flat_map(|(_, p)| super::field_writes::classes(p))
        .collect();
    let interfaces: Vec<_> = programs
        .iter()
        .flat_map(|(_, p)| {
            p.items.iter().filter_map(|i| match i {
                Item::Interface(i) => Some(i),
                _ => None,
            })
        })
        .collect();
    let functions: Vec<_> = programs
        .iter()
        .flat_map(|(_, p)| {
            p.items.iter().filter_map(|i| {
                if let Item::Function(f) = i {
                    Some(f)
                } else {
                    None
                }
            })
        })
        .collect();
    let mut class_names = DeclNames::new(classes.iter().map(|c| (c.span.file_id, c.name.as_str())));
    let mut interface_names =
        DeclNames::new(interfaces.iter().map(|i| (i.span.file_id, i.name.as_str())));
    interface_names.dependencies = dependencies;
    let mut function_names =
        DeclNames::new(functions.iter().map(|f| (f.span.file_id, f.name.as_str())));
    class_names.dependencies = dependencies;
    function_names.dependencies = dependencies;
    for (namespace, program) in programs {
        interface_names.add_imports(program);
        for item in &program.items {
            if let Item::Interface(i) = item {
                let id = interface_names
                    .local(i.span.file_id, &i.name)
                    .expect("interface");
                interface_names.qualify(namespace, &i.name, id);
            }
        }
        class_names.add_imports(program);
        function_names.add_imports(program);
        for class in super::field_writes::classes(program) {
            let id = class_names
                .local(class.span.file_id, &class.name)
                .expect("indexed declaration");
            class_names.qualify(namespace, &class.name, id);
        }
        for item in &program.items {
            if let Item::Function(f) = item {
                let id = function_names
                    .local(f.span.file_id, &f.name)
                    .expect("indexed declaration");
                function_names.qualify(namespace, &f.name, id);
            }
        }
    }
    let enums: Vec<_> = programs
        .iter()
        .flat_map(|(_, p)| {
            p.items
                .iter()
                .filter_map(|i| if let Item::Enum(e) = i { Some(e) } else { None })
        })
        .collect();
    let mut enum_names = DeclNames::new(enums.iter().map(|e| (e.span.file_id, e.name.as_str())));
    enum_names.dependencies = dependencies;
    for (namespace, p) in programs {
        enum_names.add_imports(p);
        for item in &p.items {
            if let Item::Enum(e) = item {
                let id = enum_names.local(e.span.file_id, &e.name).expect("enum");
                enum_names.qualify(namespace, &e.name, id);
            }
        }
    }
    let fields = classes
        .iter()
        .enumerate()
        .flat_map(|(id, c)| c.fields.iter().map(move |f| ((id, f.name.as_str()), f)))
        .collect();
    let variants = enums
        .iter()
        .enumerate()
        .flat_map(|(id, e)| {
            e.variants
                .iter()
                .map(move |v| ((id, v.name.as_str()), &v.payload))
        })
        .collect();
    Declarations {
        classes,
        interfaces,
        functions,
        enums,
        enum_names,
        fields,
        variants,
        class_names,
        interface_names,
        function_names,
    }
}
fn solve_counted<'a>(
    programs: &[(&'a str, &'a Program)],
    stored: &HashMap<BodyId, Raw>,
    dependencies: Option<&'a crate::compiler_db::dependencies::ModuleDependencies>,
) -> (HashMap<Span, Effect>, Measurements) {
    let Declarations {
        classes,
        interfaces,
        functions,
        enums,
        enum_names,
        fields,
        variants,
        class_names,
        interface_names,
        function_names,
    } = declarations(programs, dependencies);
    let mut hierarchy = Dispatch::default();
    let mut methods = HashMap::new();
    let mut entries = Vec::new();
    for f in &functions {
        entries.push((f.span, None, &f.body, &f.params, &f.return_type));
    }
    for (id, class) in classes.iter().enumerate() {
        let base = class
            .base_class
            .as_ref()
            .and_then(|b| class_names.lookup(class.span.file_id, b.name()))
            .map(|id| id.to_string());
        hierarchy.add_class(&id.to_string(), base.as_deref());
        for m in &class.methods {
            methods.insert((id.to_string(), m.name.clone()), entries.len());
            entries.push((m.span, Some(id), &m.body, &m.params, &m.return_type));
        }
    }
    let interface_outputs = add_interfaces(
        &interfaces,
        &classes,
        &interface_names,
        &mut hierarchy,
        &mut methods,
        &mut entries,
    );
    let mut facts = vec![Effect::default(); entries.len()];
    let mut families = HashMap::new();
    let mut reverse = vec![Vec::new(); entries.len()];
    for (caller, (span, class, body, params, result_type)) in entries.iter().enumerate() {
        let raw = stored
            .get(&body.id)
            .cloned()
            .unwrap_or_else(|| Raw::collect(body));
        let mut effect = raw.effect;
        let mut resolver = ReceiverResolver {
            params: params.iter().map(|p| (p.name.as_str(), &p.ty)).collect(),
            cache: HashMap::new(),
            file: span.file_id,
            classes: &classes,
            class_names: &class_names,
            enums: &enums,
            enum_names: &enum_names,
            fields: &fields,
            variants: &variants,
        };
        for (receiver, method) in &raw.receivers {
            let ty = resolver.resolve(receiver);
            let owner = ty.as_ref().and_then(|ty| match ty {
                Type::Named(n) | Type::Generic(n, _) => class_names
                    .lookup(span.file_id, n)
                    .map(|id| id.to_string())
                    .or_else(|| {
                        interface_names
                            .lookup(span.file_id, n)
                            .map(|id| (classes.len() + id).to_string())
                    }),
                _ => None,
            });
            let builtin_read = ty
                .as_ref()
                .is_some_and(|ty| resolver.builtin_reader(ty, method));
            if builtin_read {
                // A user declaration with the same spelling is not a builtin.
            } else if let Some(owner) = owner {
                let family = family_node(
                    (&owner, method, false),
                    &mut hierarchy,
                    &methods,
                    &mut families,
                    &mut facts,
                    &mut reverse,
                );
                reverse[family].push(caller);
            } else {
                effect.unknown = true;
            }
        }
        effect.unknown |=
            exposes_storage(result_type, span.file_id, &class_names, &interface_names);
        effect.unknown |= functions
            .get(caller)
            .is_some_and(|f| f.rust_bridge.is_some());
        effect.unknown |= params.iter().any(|p| {
            p.sending
                || matches!(p.mode, ParamMode::Reference { mutable: true, .. })
                    && raw.assignments.contains(&p.name)
        });
        let parameter_names: std::collections::HashSet<_> =
            params.iter().map(|p| p.name.as_str()).collect();
        for (receiver, name) in raw.calls {
            if let Some(receiver) = receiver {
                let owner = class.map(|id| id.to_string());
                let owner = owner.as_deref().and_then(|owner| {
                    if receiver == "super" {
                        hierarchy.base_of(owner)
                    } else {
                        Some(owner)
                    }
                });
                let owner = owner.map(str::to_owned);
                if let Some(owner) = owner {
                    let family = family_node(
                        (&owner, &name, receiver == "super"),
                        &mut hierarchy,
                        &methods,
                        &mut families,
                        &mut facts,
                        &mut reverse,
                    );
                    reverse[family].push(caller);
                } else {
                    effect.unknown = true;
                }
            } else if parameter_names.contains(name.as_str()) {
                effect.unknown = true;
            } else if let Some(callee) = function_names.lookup(span.file_id, &name) {
                reverse[callee].push(caller);
            } else if matches!(name.as_str(), "print" | "println" | "eprintln") {
                // Intrinsic formatting reads its arguments. A user declaration
                // or shadowing callable was resolved above.
            } else if let Some((owner, method)) = name.rsplit_once("::") {
                if let Some(class) = class_names.lookup(span.file_id, owner) {
                    let family = family_node(
                        (&class.to_string(), method, true),
                        &mut hierarchy,
                        &methods,
                        &mut families,
                        &mut facts,
                        &mut reverse,
                    );
                    reverse[family].push(caller);
                } else {
                    effect.unknown = true;
                }
            } else {
                effect.unknown = true;
            }
        }
        facts[caller] = effect;
    }
    let mut open = Vec::new();
    for (id, class) in classes.iter().enumerate() {
        for method in &class.methods {
            if method.is_open() {
                let family = family_node(
                    (&id.to_string(), &method.name, false),
                    &mut hierarchy,
                    &methods,
                    &mut families,
                    &mut facts,
                    &mut reverse,
                );
                open.push((method.span, family));
            }
        }
    }
    for (span, owner, name) in interface_outputs {
        let family = family_node(
            (&owner, &name, false),
            &mut hierarchy,
            &methods,
            &mut families,
            &mut facts,
            &mut reverse,
        );
        open.push((span, family));
    }
    for (index, (_, owner, _, _, _)) in entries.iter().enumerate() {
        facts[index].implementation = owner.map(|id| {
            if id < classes.len() {
                classes[id].name.clone()
            } else {
                interfaces[id - classes.len()].name.clone()
            }
        });
    }
    solve_graph(
        entries.iter().map(|e| e.0),
        facts,
        &reverse,
        open,
        hierarchy.discovery,
    )
}

type Entry<'a> = (Span, Option<usize>, &'a Block, &'a Vec<Param>, &'a Type);

fn add_interfaces<'a>(
    interfaces: &[&'a InterfaceDecl],
    classes: &[&'a ClassDecl],
    names: &DeclNames<'_>,
    hierarchy: &mut Dispatch,
    methods: &mut HashMap<(String, String), usize>,
    entries: &mut Vec<Entry<'a>>,
) -> Vec<(Span, String, String)> {
    // Interface families join conformance edges in the same graph as class
    // dispatch. Generic templates conservatively join all instantiations.
    let interface_owner = |id: usize| (classes.len() + id).to_string();
    let mut interface_outputs = Vec::new();
    for (id, interface) in interfaces.iter().enumerate() {
        let owner = interface_owner(id);
        hierarchy.abstract_owners.insert(owner.clone());
        for base in &interface.extends {
            if let Some(base) = names.lookup(interface.span.file_id, base) {
                hierarchy
                    .children
                    .entry(interface_owner(base))
                    .or_default()
                    .push(owner.clone());
            }
        }
        for method in &interface.methods {
            interface_outputs.push((method.span, owner.clone(), method.name.clone()));
            if let Some(body) = &method.default_body {
                methods.insert((owner.clone(), method.name.clone()), entries.len());
                entries.push((
                    method.span,
                    Some(classes.len() + id),
                    body,
                    &method.params,
                    &method.return_type,
                ));
            }
        }
    }
    for (id, class) in classes.iter().enumerate() {
        for implemented in &class.implements {
            let name = match implemented {
                Type::Named(n) | Type::Generic(n, _) => n,
                _ => continue,
            };
            if let Some(interface) = names.lookup(class.span.file_id, name) {
                let owner = interface_owner(interface);
                hierarchy
                    .children
                    .entry(owner.clone())
                    .or_default()
                    .push(id.to_string());
                hierarchy
                    .defaults
                    .entry(id.to_string())
                    .or_default()
                    .push(owner);
            }
        }
    }
    interface_outputs
}

fn exposes_storage(
    result_type: &Type,
    file: crate::diagnostics::FileId,
    class_names: &DeclNames<'_>,
    interface_names: &DeclNames<'_>,
) -> bool {
    let mut unknown = false;
    let mut result_types = vec![result_type];
    while let Some(ty) = result_types.pop() {
        match ty {
            Type::Generic(name, args) => {
                unknown |= matches!(name.rsplit("::").next(), Some("Array" | "Map"));
                result_types.extend(args);
            }
            Type::Named(name) => {
                unknown |= class_names.lookup(file, name).is_some()
                    || interface_names.lookup(file, name).is_some()
            }
            Type::Array(_) | Type::FixedArray(_, _) | Type::Fn(_, _) | Type::Closure(_, _) => {
                unknown = true
            }
            _ => {}
        }
    }
    unknown
}

fn solve_graph(
    spans: impl Iterator<Item = Span>,
    mut facts: Vec<Effect>,
    reverse: &[Vec<usize>],
    open: Vec<(Span, usize)>,
    discovery: usize,
) -> (HashMap<Span, Effect>, Measurements) {
    let mut queue: VecDeque<_> = facts
        .iter()
        .enumerate()
        .filter_map(|(id, e)| (e.unknown || e.write.is_some()).then_some(id))
        .collect();
    let mut measurements = Measurements {
        discovery,
        nodes: facts.len(),
        edges: reverse.iter().map(Vec::len).sum(),
        propagation: 0,
    };
    while let Some(callee) = queue.pop_front() {
        for &caller in &reverse[callee] {
            measurements.propagation += 1;
            let unknown = facts[callee].unknown && !facts[caller].unknown;
            let write = facts[caller].write.is_none() && facts[callee].write.is_some();
            if unknown || write {
                if facts[caller].implementation.is_none() {
                    facts[caller].implementation = facts[callee].implementation.clone();
                }
                facts[caller].unknown |= unknown;
                if write {
                    facts[caller].write = facts[callee].write.clone();
                }
                queue.push_back(caller);
            }
        }
    }
    // Inherited declarations and injected defaults can share a source span.
    // Their dispatch contexts must be joined, never overwritten by a later one.
    let mut result: HashMap<Span, Effect> = HashMap::new();
    for (span, effect) in spans
        .zip(facts.iter())
        .chain(open.iter().map(|(span, family)| (*span, &facts[*family])))
    {
        let joined = result.entry(span).or_default();
        if !joined.unknown && joined.write.is_none() && (effect.unknown || effect.write.is_some()) {
            joined.implementation = effect.implementation.clone();
        }
        joined.unknown |= effect.unknown;
        if joined.write.is_none() {
            joined.write = effect.write.clone();
        }
    }
    (result, measurements)
}

#[derive(Debug)]
struct Measurements {
    discovery: usize,
    nodes: usize,
    edges: usize,
    propagation: usize,
}
impl Measurements {
    fn total(&self) -> usize {
        self.discovery + self.nodes + self.edges + self.propagation
    }
}

/// Families form a graph over immediate inheritance edges. A direct node
/// inherits its parent's implementation only when this class has no declaration;
/// a virtual node joins its direct node and immediate child families. Overlapping
/// descendant sets therefore share nodes instead of expanding target lists.
#[derive(Default)]
struct Dispatch {
    abstract_owners: std::collections::HashSet<String>,
    defaults: HashMap<String, Vec<String>>,
    bases: HashMap<String, Option<String>>,
    children: HashMap<String, Vec<String>>,
    discovery: usize,
}
impl Dispatch {
    fn add_class(&mut self, owner: &str, base: Option<&str>) {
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
    fn base_of(&self, owner: &str) -> Option<&str> {
        self.bases.get(owner).and_then(|v| v.as_deref())
    }
}
fn family_node(
    method: (&str, &str, bool),
    hierarchy: &mut Dispatch,
    methods: &HashMap<(String, String), usize>,
    families: &mut HashMap<(String, String, bool), usize>,
    facts: &mut Vec<Effect>,
    reverse: &mut Vec<Vec<usize>>,
) -> usize {
    hierarchy.discovery += 1;
    let root = (method.0.to_owned(), method.1.to_owned(), method.2);
    if let Some(&id) = families.get(&root) {
        return id;
    }
    let id = facts.len();
    families.insert(root.clone(), id);
    facts.push(Effect::default());
    reverse.push(Vec::new());
    let mut pending = vec![root];
    while let Some(key) = pending.pop() {
        hierarchy.discovery += 1;
        let node = families[&key];
        let (owner, name, direct) = &key;
        let mut dependencies = Vec::new();
        if *direct {
            if let Some(&callee) = methods.get(&(owner.clone(), name.clone())) {
                reverse[callee].push(node);
            } else if let Some(base) = hierarchy.base_of(owner) {
                dependencies.push((base.to_owned(), name.clone(), true));
            } else if let Some(defaults) = hierarchy.defaults.get(owner) {
                for interface in defaults {
                    dependencies.push((interface.clone(), name.clone(), true));
                }
            } else {
                facts[node].unknown = true;
            }
        } else {
            if !hierarchy.abstract_owners.contains(owner) {
                dependencies.push((owner.clone(), name.clone(), true));
            }
            for child in hierarchy.children.get(owner).into_iter().flatten() {
                dependencies.push((child.clone(), name.clone(), false));
            }
        }
        for dependency in dependencies {
            hierarchy.discovery += 1;
            let callee = *families.entry(dependency.clone()).or_insert_with(|| {
                let next = facts.len();
                facts.push(Effect::default());
                reverse.push(Vec::new());
                pending.push(dependency);
                next
            });
            reverse[callee].push(node);
        }
    }
    id
}

#[cfg(test)]
thread_local! { static RECEIVER_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(test)]
mod tests {
    #[test]
    fn array_aggregate_receiver_resolution_scales() {
        for n in [16, 64, 256] {
            let mut source = String::from(
                "import std::collections::Array; enum P { Blob(Array<i64>) } fn read(p:P)->i64 {match p {P::Blob(xs)=>{",
            );
            source.push_str("let a0=xs;");
            for i in 1..n {
                source.push_str(&format!("let a{i}=a{};", i - 1));
            }
            for i in 0..n {
                source.push_str(&format!("a{i}.len();"));
            }
            source.push_str("}};0}");
            let (program, errors) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(errors.is_empty(), "{errors:?}");
            RECEIVER_RESOLUTIONS.with(|c| c.set(0));
            let effects = solve(&[("", &program)], &HashMap::new());
            let Item::Function(f) = program.items.last().unwrap() else {
                panic!("function")
            };
            assert!(!effects[&f.span].unknown);
            let count = RECEIVER_RESOLUTIONS.with(|c| c.get());
            assert!(count <= n + 3, "{n}: {count}");
            assert_eq!(Raw::collect(&f.body), Raw::collect(&f.body));
            eprintln!("aggregate_aliases={n} receiver_resolutions={count}");
            let mut source = String::from("import std::collections::Array;");
            for i in 0..n {
                source.push_str(&format!("class C{i}{{pub next:C{};}}", i + 1));
            }
            source.push_str(&format!(
                "class C{n}{{pub xs:Array<i64>;}}fn read(p:C0)->i64{{let leaf=p{};",
                ".next".repeat(n)
            ));
            for _ in 0..n {
                source.push_str("leaf.xs.len();");
            }
            source.push_str("0}");
            let (program, errors) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(errors.is_empty(), "{errors:?}");
            RECEIVER_RESOLUTIONS.with(|c| c.set(0));
            let effects = solve(&[("", &program)], &HashMap::new());
            let Item::Function(f) = program.items.last().unwrap() else {
                panic!("function")
            };
            assert!(!effects[&f.span].unknown);
            let count = RECEIVER_RESOLUTIONS.with(|c| c.get());
            assert!(count <= 2 * n + 2, "{n}: {count}");
            assert_eq!(Raw::collect(&f.body), Raw::collect(&f.body));
            eprintln!("aggregate_depth_and_fanout={n} receiver_resolutions={count}");
        }
    }
    use super::*;
    #[test]
    fn array_aggregate_shared_source_spans_keep_field_types_separate() {
        let source = "class A{pub value:Array<i64>;}class B{pub value:Writer;}class Writer{pub n:i64;pub fn len(self)->i64{self.n=1;self.n}}fn read_a(p:A)->i64{p.value.len()}fn read_b(p:B)->i64{p.value.len()}";
        let (mut program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Class(a) = &program.items[0] else {
            panic!("class")
        };
        let shared = a.span;
        let Item::Class(b) = &mut program.items[1] else {
            panic!("class")
        };
        b.span = shared;
        let facts = solve(&[("", &program)], &HashMap::new());
        for (index, safe) in [(3, true), (4, false)] {
            let Item::Function(f) = &program.items[index] else {
                panic!("function")
            };
            let effect = &facts[&f.span];
            assert_eq!(
                !effect.unknown && effect.write.is_none(),
                safe,
                "{effect:?}"
            );
        }
    }

    #[test]
    fn array_interface_dispatch_summary_work_is_linear() {
        for n in [16, 64, 256] {
            let mut source = String::from("interface R {fn read(self)->i64;}");
            for i in 0..n {
                source.push_str(&format!(
                    "class C{i} implements R {{pub n:i64;pub fn read(self)->i64 {{self.n=1;1}}}}"
                ));
            }
            let (program, errors) = crate::parser::Parser::new(
                crate::lexer::Lexer::new(&source)
                    .tokenize()
                    .expect("tokens"),
            )
            .parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (facts, work) = solve_counted(&[("", &program)], &HashMap::new(), None);
            let Item::Interface(interface) = &program.items[0] else {
                panic!("interface")
            };
            assert!(facts[&interface.methods[0].span].write.is_some());
            assert!(work.total() <= 24 * n + 24, "{work:?}");
            println!("conformances={n}: {work:?}");
        }
    }
    #[test]
    fn array_method_summary_chain_work_is_linear() {
        for n in [16, 64, 256] {
            let mut source = String::from("class G {pub c:i64;");
            for i in 0..n {
                let body = if i + 1 == n {
                    "self.c=2;".to_owned()
                } else {
                    format!("self.m{}();self.m{}();", i + 1, i + 1)
                };
                source.push_str(&format!("pub fn m{i}(self){{{body}}}"));
            }
            source.push('}');
            let (program, errors) = crate::parser::Parser::new(
                crate::lexer::Lexer::new(&source)
                    .tokenize()
                    .expect("tokens"),
            )
            .parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (facts, work) = solve_counted(&[("", &program)], &HashMap::new(), None);
            assert_eq!(facts.len(), n);
            assert!(
                facts
                    .values()
                    .all(|effect| effect.write.as_ref().is_some_and(|(field, _)| field == "c"))
            );
            assert!(work.total() <= 24 * n, "{n}: {work:?}");
            println!("method_chain={n} measurements={work:?}");
        }
    }
    #[test]
    fn array_method_summary_override_fanout_shares_edges() {
        for n in [16, 64, 256] {
            let mut source = String::from(
                "open class G{pub c:i64;pub open fn cost(self)->i64{return self.c;}pub fn repeat(self){",
            );
            for _ in 0..n {
                source.push_str("self.cost();");
            }
            source.push_str("}}");
            for i in 0..n {
                let write = if i == 0 { "self.c=2;" } else { "" };
                source.push_str(&format!("class H{i} extends G{{pub override fn cost(self)->i64{{{write}return self.c;}}}}"));
            }
            let (program, errors) = crate::parser::Parser::new(
                crate::lexer::Lexer::new(&source)
                    .tokenize()
                    .expect("tokens"),
            )
            .parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (facts, work) = solve_counted(&[("", &program)], &HashMap::new(), None);
            assert_eq!(facts.len(), n + 2);
            assert!(work.total() <= 24 * n + 24, "{n}: {work:?}");
            let Item::Class(base) = &program.items[0] else {
                panic!("class");
            };
            assert!(facts[&base.methods[1].span].write.is_some());
            println!("override_family={n} repeated_calls={n} measurements={work:?}");
        }
    }
    #[test]
    fn array_method_summary_deep_families_have_linear_discovery_and_storage() {
        for overrides in [false, true] {
            for n in [16, 64, 256] {
                let mut source = String::new();
                for i in 0..n {
                    let base = if i == 0 {
                        String::new()
                    } else {
                        format!("extends G{}", i - 1)
                    };
                    let field = if i == 0 { "pub c:i64;" } else { "" };
                    let cost = if i == 0 {
                        "pub open fn cost(self)->i64{self.c=2;return self.c;}"
                    } else if overrides {
                        "pub open override fn cost(self)->i64{return self.c;}"
                    } else {
                        ""
                    };
                    source.push_str(&format!("open class G{i} {base}{{{field}{cost}pub fn call{i}(self)->i64{{return self.cost();}}}}"));
                }
                let (program, errors) = crate::parser::Parser::new(
                    crate::lexer::Lexer::new(&source)
                        .tokenize()
                        .expect("tokens"),
                )
                .parse();
                assert!(errors.is_empty(), "{errors:?}");
                let (facts, measured) = solve_counted(&[("", &program)], &HashMap::new(), None);
                assert!(measured.discovery <= 10 * n, "{n}: {measured:?}");
                assert!(measured.nodes <= 4 * n + 2, "{n}: {measured:?}");
                assert!(measured.edges <= 5 * n, "{n}: {measured:?}");
                assert!(measured.propagation <= 10 * n, "{n}: {measured:?}");
                let Item::Class(last) = &program.items[n - 1] else {
                    panic!("class");
                };
                assert_eq!(
                    facts[&last.methods.last().expect("method").span]
                        .write
                        .is_some(),
                    !overrides
                );
                println!("deep_classes={n} overrides={overrides} {measured:?}");
            }
        }
    }
}
