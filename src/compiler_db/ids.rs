use crate::id_collections::IdMap;
use crate::parser::ast::ExprKind;
use std::collections::HashMap;

pub use crate::parser::ast::BodyId;
use crate::{
    module::UnitId,
    parser::{
        ast::*,
        iter::{AstEvent, AstWalk},
    },
    semantic::ids::{FunctionId, TypeId},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct StaticId {
    pub unit: UnitId,
    pub owner: TypeId,
    pub index: u32,
}

impl StaticId {
    pub(crate) fn executable(self) -> Self {
        Self {
            owner: self.owner.executable(),
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(source: &str) -> Program {
        let (program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        program
    }
    #[test]
    fn disk_body_index_roundtrip_preserves_owners_and_skips_previous() {
        let program = parse(
            "fn f() { let a = |x: i64| x; } class C { pub static n: i64 = 1; pub init(self) {} pub fn g(self) {} } interface I { fn g(self) {} }",
        );
        let mut index = BodyIndex::default();
        index.register_program(&program);
        index.begin_revision(std::rc::Rc::new(BodyIndex::default()));
        let bytes = serde_json::to_vec(&index).unwrap();
        let restored: BodyIndex = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(index.owners, restored.owners);
        assert_eq!(index.bodies, restored.bodies);
        assert_eq!(index.units, restored.units);
        assert_eq!(index.lambdas, restored.lambdas);
        assert_eq!(index.static_ids, restored.static_ids);
        assert_eq!(index.children, restored.children);
        assert!(restored.previous.is_none());
        assert_eq!(restored.visits, 0);
        assert_eq!(restored.origin_visits, 0);
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value.get("previous").is_none());
    }

    #[test]
    fn owners_lambdas_and_static_initializers_are_distinct_and_reused() {
        let program = parse(
            "fn f() { let a = |x: i64| { let b = |y: i64| y + x; return b(x); }; } class C { pub static n: i64 = 1; pub init(self) {} pub fn g(self) {} } interface I { fn g(self) {} }",
        );
        let mut index = BodyIndex::default();
        index.register_program(&program);
        assert_eq!(index.len(), 7);
        let calls = index.visits;
        for _ in 0..8 {
            index.register_program(&program);
        }
        assert_eq!(index.visits, calls);
        assert_eq!(index.lambdas.len(), 2);
        for (&expr, &id) in &index.lambdas {
            let (unit, owner) = index.owner(id).unwrap();
            assert_eq!(index.body(unit, owner), Some(id));
            assert_eq!(index.lambda(expr), Some(id));
            assert!(matches!(owner, BodyOwner::Lambda { .. }));
        }
        let (&expr, &static_id) = index.static_ids.iter().next().unwrap();
        assert_eq!(index.static_id(expr), Some(static_id));
        assert!(
            index
                .body(UnitId::ENTRY, BodyOwner::StaticInitializer(static_id))
                .is_some()
        );
    }

    #[test]
    fn shared_syntax_roots_index_each_nested_owner_once() {
        for count in [1, 4, 16] {
            for depth in [1, 4, 16] {
                let mut body = "println(1);".to_string();
                for n in 0..depth {
                    body = format!("let f{n}=|x:i64| {{ {body} }}; f{n}(1);");
                }
                let template = parse(&format!("fn source() {{ {body} }}"));
                let Item::Function(template) = &template.items[0] else {
                    panic!()
                };
                let mut program = parse("");
                for n in 0..count {
                    let mut f = template.clone();
                    f.name = format!("owner{n}");
                    f.body.id = BodyId::fresh();
                    program.items.push(Item::Function(f));
                }
                let mut index = BodyIndex::default();
                index.register_program(&program);
                let expected = count * (depth + 1);
                assert_eq!(index.len(), expected);
                assert_eq!(index.lambdas.len(), depth);
                let visits = index.visits;
                assert!(visits <= count * (40 * depth + 20), "{visits}");
                let mut nested = std::collections::HashSet::new();
                for item in &program.items {
                    let Item::Function(f) = item else { panic!() };
                    let mut parent = f.body.id;
                    for event in AstWalk::new(AstEvent::Block(&f.body)) {
                        if let AstEvent::Lambda(lambda) = event {
                            parent = index.lambda_in(parent, lambda.id).unwrap();
                            assert!(nested.insert(parent));
                        }
                    }
                }
                assert_eq!(nested.len(), count * depth);
                let previous = std::rc::Rc::new(index);
                let mut retained = BodyIndex::default();
                retained.begin_revision(previous.clone());
                program.items.reverse();
                retained.register_program(&program);
                for (&id, &(unit, owner)) in &previous.owners {
                    assert_eq!(retained.body(unit, owner), Some(id));
                }
                let retained_visits = retained.visits;
                retained.register_program(&program);
                assert_eq!(retained.visits, retained_visits);
                // Replacement syntax has fresh ExprIds shared by the copies.
                // Each parent's lexical slots must survive independently.
                let fresh = parse(&format!("fn source() {{ {body} }}"));
                let Item::Function(fresh) = &fresh.items[0] else {
                    panic!()
                };
                for item in &mut program.items {
                    let Item::Function(f) = item else { panic!() };
                    let root = f.body.id;
                    f.body = fresh.body.clone();
                    f.body.id = root;
                }
                let mut replacement = BodyIndex::default();
                replacement.replace_tree(previous.clone());
                replacement.register_program(&program);
                for (&parent, children) in &previous.children {
                    assert_eq!(replacement.children.get(&parent), Some(children));
                }
                assert_eq!(replacement.len(), expected);
                eprintln!(
                    "indexed-owners roots={count} depth={depth} visits={visits} retained={expected}"
                );
            }
        }
    }

    #[test]
    fn instantiated_defaults_and_nested_lambdas_keep_contextual_identity() {
        let mut program = parse(
            "interface I { fn get(self) -> i64 { let outer = |x: i64| { let inner = |y: i64| y + x; return inner(x); }; return outer(1); } } class A { pub fn get(self) -> i64 { return 0; } } class B { pub fn get(self) -> i64 { return 0; } }",
        );
        let mut index = BodyIndex::default();
        index.register_program(&program);
        let Item::Interface(interface) = &program.items[0] else {
            panic!()
        };
        let source = interface.methods[0].default_body.as_ref().unwrap().clone();
        let expressions: Vec<_> = AstWalk::new(AstEvent::Block(&source))
            .filter_map(|event| match event {
                AstEvent::Expr(Expr {
                    kind: ExprKind::Lambda { data: _lambda },

                    id: _lambda_id,
                    ..
                }) => Some(_lambda_id.to_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(expressions.len(), 2);
        let source_outer = index.lambda_in(source.id, expressions[0]).unwrap();
        let source_inner = index.lambda_in(source_outer, expressions[1]).unwrap();
        // Desugaring copies syntax and ExprIds, not semantic owner identity.
        for item in &mut program.items[1..] {
            let Item::Class(class) = item else { panic!() };
            class.methods[0].body = source.clone();
        }
        // Use a separate concrete unit, as for an imported default template.
        let unit = crate::module::ModuleId(7);
        let unbound = program.clone();
        index.register_unit(&mut program, unit);
        let ids: Vec<_> = program.items[1..]
            .iter()
            .map(|item| {
                let Item::Class(class) = item else { panic!() };
                let body = class.methods[0].body.id;
                let owner =
                    BodyOwner::Function(FunctionId::method(TypeId::local(&class.name), "get"));
                assert_eq!(index.owner(body), Some((unit, owner)));
                assert_eq!(index.body(unit, owner), Some(body));
                assert_eq!(index.source_body(body), source.id);
                let outer = index.lambda_in(body, expressions[0]).unwrap();
                let inner = index.lambda_in(outer, expressions[1]).unwrap();
                assert_eq!(index.source_body(outer), source_outer);
                assert_eq!(index.source_body(inner), source_inner);
                assert_eq!(
                    index.owner(outer),
                    Some((
                        unit,
                        BodyOwner::Lambda {
                            parent: body,
                            expr: expressions[0]
                        }
                    ))
                );
                assert_eq!(
                    index.owner(inner),
                    Some((
                        unit,
                        BodyOwner::Lambda {
                            parent: outer,
                            expr: expressions[1]
                        }
                    ))
                );
                [body, outer, inner]
            })
            .collect();
        for (left, right) in ids[0].iter().zip(&ids[1]) {
            assert_ne!(left, right);
        }
        assert_ne!(ids[0][0], source.id);
        assert_ne!(ids[0][1], source_outer);
        assert_ne!(ids[0][2], source_inner);
        let count = index.len();
        let visits = index.visits;
        let bound = serde_json::to_vec(&program).unwrap();
        for _ in 0..4 {
            index.register_unit(&mut program, unit);
            assert_eq!(serde_json::to_vec(&program).unwrap(), bound);
            let mut fresh_shell = unbound.clone();
            index.register_unit(&mut fresh_shell, unit);
            assert_eq!(serde_json::to_vec(&fresh_shell).unwrap(), bound);
        }
        assert_eq!(index.len(), count);
        assert_eq!(index.visits, visits);
    }

    #[test]
    fn indexing_work_is_linear_in_distinct_syntax_not_query_count() {
        let mut previous = None;
        for size in [16, 64, 256, 1024] {
            let source: String = (0..size)
                .map(|i| format!("fn body_{i}() {{ let f = |x: i64| x + 1; }}\n"))
                .collect();
            let program = parse(&source);
            let mut index = BodyIndex::default();
            index.register_program(&program);
            assert_eq!(index.len(), size * 2);
            assert_eq!(index.visits % size, 0);
            let per_body = index.visits / size;
            if let Some(previous) = previous {
                assert_eq!(per_body, previous);
            }
            previous = Some(per_body);
            let visits = index.visits;
            for _ in 0..4 {
                index.register_program(&program);
            }
            assert_eq!(index.visits, visits);
            eprintln!(
                "body-index size={size} identities={} visits={visits}",
                index.len()
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum BodyOwner {
    Function(FunctionId),
    Constructor { owner: TypeId, ordinal: u32 },
    InterfaceDefault(FunctionId),
    Lambda { parent: BodyId, expr: ExprId },
    StaticInitializer(StaticId),
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct BodyIndex {
    owners: HashMap<BodyId, (UnitId, BodyOwner)>,
    units: HashMap<UnitId, Vec<BodyId>>,
    symbol_modules: HashMap<UnitId, crate::semantic::ids::SymbolModule>,
    #[serde(with = "crate::compiler_db::map_entries")]
    bodies: HashMap<(UnitId, BodyOwner), BodyId>,
    lambdas: IdMap<ExprId, BodyId>,
    static_ids: IdMap<ExprId, StaticId>,
    origins: HashMap<BodyId, BodyId>,
    children: HashMap<BodyId, Vec<BodyId>>,
    #[serde(skip)]
    previous: Option<std::rc::Rc<BodyIndex>>,
    #[serde(skip)]
    lexical_slots: bool,
    #[serde(skip)]
    accepted: std::cell::RefCell<LexicalSlots>,
    #[serde(skip)]
    layout: HashMap<BodyId, LexicalLayout>,
    #[serde(skip)]
    slot_ends: std::collections::BTreeMap<(UnitId, u64), u64>,
    #[serde(skip)]
    labels: HashMap<FunctionId, u64>,
    #[cfg(test)]
    #[serde(skip)]
    visits: usize,
    #[cfg(test)]
    #[serde(skip)]
    origin_visits: usize,
}

// A cold contract witness prints the ordinal of the lambda in the
// expanded unit. Keep this presentation separate from its stable graph key.
// Count the contributing blocks in the existing ownership walk.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LexicalLayout {
    blocks: i64,
    lambdas: i64,
    expressions: i64,
}
impl LexicalLayout {
    fn width(self, expanded: bool) -> i64 {
        // Parsing allocates each block. Template checking registers the
        // lexical bodies, synthesizes a block for each expression lambda,
        // then gives the expanded blocks their own syntax identities.
        if expanded {
            self.blocks * 2 + self.lambdas + self.expressions
        } else {
            self.blocks
        }
    }
}

#[derive(Debug, Default)]
struct LexicalSlots {
    // Retired children are reusable only within this declaration. The
    // accepted graph and a speculative replacement never share a free list.
    vacant: HashMap<BodyId, Vec<BodyId>>,
    children: HashMap<BodyId, Vec<BodyId>>,
    roots: HashMap<BodyId, BodyId>,
    layouts: HashMap<BodyId, LexicalLayout>,
}
impl BodyIndex {
    pub(crate) fn publish_tree(&self, root: BodyId, current: &Self) {
        let mut slots = self.accepted.borrow_mut();
        let width = current.layout.get(&root).copied().unwrap_or_default();
        if width != self.layout.get(&root).copied().unwrap_or_default() {
            slots.layouts.insert(root, width);
        } else if !slots.layouts.is_empty() {
            slots.layouts.remove(&root);
        }
        if !current.children.contains_key(&root)
            && !slots.children.contains_key(&root)
            && !self.children.contains_key(&root)
        {
            return;
        }
        let mut vacant = slots.vacant.remove(&root).unwrap_or_default();
        vacant.retain(|id| !current.owners.contains_key(id));
        let cold = !slots.children.contains_key(&root);
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            slots.roots.remove(&id);
            if id != root && !current.owners.contains_key(&id) {
                vacant.push(id);
            }
            if cold {
                pending.extend(self.children.get(&id).into_iter().flatten().copied());
            } else if let Some(children) = slots.children.remove(&id) {
                pending.extend(children);
            }
        }
        if !vacant.is_empty() {
            slots.vacant.insert(root, vacant);
        }
        pending.push(root);
        while let Some(id) = pending.pop() {
            if root != id {
                slots.roots.insert(id, root);
            }
            let children = current.children.get(&id).cloned().unwrap_or_default();
            pending.extend(children.iter().copied());
            slots.children.insert(id, children);
        }
    }

    pub(crate) fn diagnostic_ordinal(&self, id: FunctionId) -> Option<u64> {
        self.labels.get(&id).copied()
    }

    /// Only the error-path witness pass needs to translate graph identities.
    /// Visit changed layouts once, independently of declaration count.
    pub(crate) fn witness_labels(&mut self, base: &Self, unit: UnitId, expanded: bool) {
        if self.lambdas.is_empty() {
            return;
        }
        let slots = base.accepted.borrow();
        let mut changes = slots.layouts.clone();
        let mut targets = Vec::new();
        for &root in self.units.get(&unit).into_iter().flatten() {
            if matches!(self.owner(root), Some((_, BodyOwner::Lambda { .. }))) {
                continue;
            }
            let layout = self.layout.get(&root).copied().unwrap_or_default();
            changes.insert(root, layout);
            if layout.lambdas != 0 {
                targets.push(root);
            }
        }
        let mut delta = 0;
        let mut offsets = Vec::new();
        for (root, layout) in changes {
            if !matches!(base.owner(root),Some((u,_)) if u==unit) {
                continue;
            }
            let cold = base.layout.get(&root).copied().unwrap_or_default();
            delta += layout.width(expanded) - cold.width(expanded);
            if layout.lambdas != cold.lambdas {
                offsets.push((root, layout.lambdas - cold.lambdas));
            }
        }
        offsets.sort_unstable();
        targets.sort_unstable();
        let mut offsets = offsets.into_iter().peekable();
        for root in targets {
            while offsets.peek().is_some_and(|&(prior, _)| prior < root) {
                delta += offsets.next().expect("preceding lexical offset").1;
            }
            let Some(first) = base
                .children
                .get(&root)
                .and_then(|ids| ids.first())
                .map(|id| id.raw() & u64::from(u32::MAX))
                .or_else(|| {
                    base.slot_ends
                        .range((unit, 0)..=(unit, root.raw()))
                        .next_back()
                        .map(|(_, end)| *end)
                })
            else {
                continue;
            };
            let Some(mut n) = first.checked_add_signed(delta) else {
                continue;
            };
            let mut stack = vec![root];
            while let Some(id) = stack.pop() {
                if id != root {
                    self.labels.insert(FunctionId::lambda(id), n);
                    n += 1;
                }
                if let Some(children) = self.children.get(&id) {
                    stack.extend(children.iter().rev().copied());
                }
            }
        }
    }

    pub(crate) fn begin_revision(&mut self, previous: std::rc::Rc<BodyIndex>) {
        self.previous = Some(previous);
    }
    // A replacement checks every child from scratch. Reuse only graph
    // slots, keyed by lexical parent and ordinal, never expression tables.
    pub(crate) fn replace_tree(&mut self, previous: std::rc::Rc<BodyIndex>) {
        self.begin_revision(previous);
        self.lexical_slots = true;
    }
    /// Replaying an already typed candidate must use its child identities,
    /// including slots that did not yet exist in the accepted revision.
    pub(crate) fn seed_children(&mut self, staged: &Self, parent: BodyId) {
        if !staged.children.contains_key(&parent) {
            return;
        }
        let mut pending = vec![parent];
        while let Some(id) = pending.pop() {
            for (expr, child) in staged.child_lambdas(id) {
                self.lambdas.insert(expr, child);
                pending.push(child);
            }
        }
    }

    pub(crate) fn finish_revision(&mut self) {
        self.lexical_slots = false;
        self.previous = None;
    }
    pub(crate) fn entries(&self) -> impl Iterator<Item = (BodyId, UnitId)> + '_ {
        self.owners.iter().map(|(&id, &(unit, _))| (id, unit))
    }
    fn previous_instance(&self, unit: UnitId, owner: BodyOwner, source: BodyId) -> Option<BodyId> {
        let previous = self.previous.as_ref()?;
        let id = previous.body(unit, owner)?;
        (previous.source_body(id) == source).then_some(id)
    }
    fn qualify_owner(&self, unit: UnitId, owner: BodyOwner) -> BodyOwner {
        let Some(&module) = self.symbol_modules.get(&unit) else {
            return owner;
        };
        match owner {
            BodyOwner::Function(id) => BodyOwner::Function(id.in_module(module)),
            BodyOwner::InterfaceDefault(id) => BodyOwner::InterfaceDefault(id.in_module(module)),
            BodyOwner::Constructor { owner, ordinal } => BodyOwner::Constructor {
                owner: owner.in_module(module),
                ordinal,
            },
            BodyOwner::StaticInitializer(id) => BodyOwner::StaticInitializer(StaticId {
                owner: id.owner.in_module(module),
                ..id
            }),
            other => other,
        }
    }

    /// Attach an origin once after loading. Only this unit's existing ownership
    /// skeleton is visited; executable bodies remain spooled.
    pub(crate) fn set_symbol_module(
        &mut self,
        unit: UnitId,
        module: crate::semantic::ids::SymbolModule,
    ) {
        if let Some(previous) = self.symbol_modules.insert(unit, module) {
            assert_eq!(previous, module);
            return;
        }
        if let Some(bodies) = self.units.get(&unit) {
            for &body in bodies {
                #[cfg(test)]
                {
                    self.origin_visits += 1;
                }
                let (_, old) = self.owners[&body];
                let owner = self.qualify_owner(unit, old);
                self.bodies.remove(&(unit, old));
                self.bodies.insert((unit, owner), body);
                self.owners.insert(body, (unit, owner));
            }
        }
    }

    pub fn owner(&self, body: BodyId) -> Option<(UnitId, BodyOwner)> {
        self.owners.get(&body).copied()
    }
    pub fn body(&self, unit: UnitId, owner: BodyOwner) -> Option<BodyId> {
        self.bodies
            .get(&(unit, self.qualify_owner(unit, owner)))
            .copied()
    }
    pub fn lambda(&self, expr: ExprId) -> Option<BodyId> {
        self.lambdas.get(&expr).copied()
    }
    pub fn lambda_in(&self, parent: BodyId, expr: ExprId) -> Option<BodyId> {
        let (unit, _) = self.owner(parent)?;
        self.body(unit, BodyOwner::Lambda { parent, expr })
    }
    /// Instantiated defaults have distinct semantic identities while sharing
    /// the immutable source payload, including source diagnostic coordinates.
    pub(crate) fn child_lambdas(
        &self,
        body: BodyId,
    ) -> impl Iterator<Item = (ExprId, BodyId)> + '_ {
        self.children
            .get(&body)
            .into_iter()
            .flatten()
            .filter_map(|&id| match self.owner(id) {
                Some((_, BodyOwner::Lambda { expr, .. })) => Some((expr, id)),
                _ => None,
            })
    }

    /// Postorder inventory matching source declaration traversal. Unlike an
    /// ExprId map, it distinguishes copies of an injected interface default.
    pub(crate) fn lambda_declarations(&self, program: &Program) -> anyhow::Result<Vec<BodyId>> {
        use anyhow::Context;
        let mut roots = Vec::new();
        for item in &program.items {
            match item {
                Item::Function(f) => roots.push((f.body.id, AstEvent::Block(&f.body))),
                Item::Class(c) => {
                    roots.extend(
                        c.methods
                            .iter()
                            .map(|m| (m.body.id, AstEvent::Block(&m.body))),
                    );
                    roots.extend(
                        c.constructors
                            .iter()
                            .map(|c| (c.body.id, AstEvent::Block(&c.body))),
                    );
                    for field in &c.fields {
                        if let Some(expr) = &field.initializer {
                            let id = self
                                .static_id(expr.id())
                                .context("missing initializer identity")?;
                            let body = self
                                .body(id.unit, BodyOwner::StaticInitializer(id))
                                .context("missing initializer body")?;
                            roots.push((body, AstEvent::Expr(expr)));
                        }
                    }
                }
                _ => {}
            }
        }
        let mut result = Vec::new();
        for (root, event) in roots {
            let mut parents = vec![root];
            for event in AstWalk::new(event) {
                match event {
                    AstEvent::Expr(Expr {
                        kind: ExprKind::Lambda { data: _lambda },

                        id: _lambda_id,
                        ..
                    }) => {
                        let id = self
                            .lambda_in(
                                *parents.last().expect(
                                    "AST traversal retains the enclosing callable identity",
                                ),
                                _lambda_id.to_owned(),
                            )
                            .context("missing contextual lambda identity")?;
                        parents.push(id);
                    }
                    AstEvent::ExitExpr(Expr {
                        kind: ExprKind::Lambda { .. },
                        ..
                    }) => result.push(
                        parents
                            .pop()
                            .expect("lambda exit matches a pushed callable identity"),
                    ),
                    _ => {}
                }
            }
        }
        Ok(result)
    }

    /// The declaration body a (possibly nested) lambda body belongs to.
    pub fn root_body(&self, mut body: BodyId) -> BodyId {
        if let Some(&root) = self.accepted.borrow().roots.get(&body) {
            return root;
        }
        while let Some((_, BodyOwner::Lambda { parent, .. })) = self.owner(body) {
            body = parent;
        }
        body
    }
    pub fn source_body(&self, body: BodyId) -> BodyId {
        self.origins.get(&body).copied().unwrap_or(body)
    }
    /// The unit that declared the interface default `method` was injected
    /// from, when that is not `unit` itself. Such a copy reuses
    /// the declaring unit's check and is lowered and emitted in its scope.
    pub fn foreign_default(
        &self,
        unit: UnitId,
        method: &crate::parser::ast::MethodDecl,
    ) -> Option<UnitId> {
        if !method.is_default_injected {
            return None;
        }
        let (source, _) = self.owner(self.source_body(method.body.id))?;
        (source != unit).then_some(source)
    }
    pub fn static_id(&self, expr: ExprId) -> Option<StaticId> {
        let id = *self.static_ids.get(&expr)?;
        let BodyOwner::StaticInitializer(id) =
            self.qualify_owner(id.unit, BodyOwner::StaticInitializer(id))
        else {
            unreachable!()
        };
        Some(id)
    }
    pub(crate) fn initializer_body(&self, expr: ExprId) -> Option<BodyId> {
        let id = self.static_id(expr)?;
        self.body(id.unit, BodyOwner::StaticInitializer(id))
    }

    pub fn len(&self) -> usize {
        self.owners.len()
    }
    #[cfg(test)]
    pub(crate) fn ids(&self) -> impl Iterator<Item = BodyId> + '_ {
        self.owners.keys().copied()
    }
    pub fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }

    fn register(&mut self, id: BodyId, unit: UnitId, owner: BodyOwner) -> bool {
        if self.owners.contains_key(&id) {
            return false;
        }
        let owner = self.qualify_owner(unit, owner);
        self.units.entry(unit).or_default().push(id);
        self.owners.insert(id, (unit, owner));
        self.bodies.insert((unit, owner), id);
        if let BodyOwner::Lambda { parent, .. } = owner {
            self.children.entry(parent).or_default().push(id);
        }
        true
    }

    fn nested(&mut self, unit: UnitId, parent: BodyId, root: AstEvent<'_>) {
        let mut layout = LexicalLayout::default();
        let mut spare = 0;
        let mut parents = vec![parent];
        for event in AstWalk::new(root) {
            #[cfg(test)]
            {
                self.visits += 1;
            }
            match event {
                AstEvent::Expr(Expr {
                    kind: ExprKind::Lambda { data: _lambda },

                    id: _lambda_id,
                    ..
                }) => {
                    layout.lambdas += 1;
                    layout.expressions += i64::from(matches!(_lambda.body, LambdaBody::Expr(_)));
                    let parent = *parents.last().expect("enclosing callable");
                    let previous = self.previous.as_ref().and_then(|p| {
                        if self.lexical_slots {
                            let ordinal = self.children.get(&parent).map_or(0, Vec::len);
                            let slots = p.accepted.borrow();
                            let root = parents[0];
                            if !slots.children.contains_key(&root) {
                                return p.children.get(&parent)?.get(ordinal).copied();
                            }
                            slots
                                .children
                                .get(&parent)
                                .and_then(|children| children.get(ordinal).copied())
                                .or_else(|| {
                                    let id = *slots.vacant.get(&root)?.get(spare)?;
                                    spare += 1;
                                    Some(id)
                                })
                        } else {
                            p.lambdas.get(_lambda_id).copied()
                        }
                    });
                    let id = *self
                        .lambdas
                        .entry(_lambda_id.to_owned())
                        .or_insert_with(|| previous.unwrap_or_else(BodyId::fresh));
                    // Reconciled copies may share ExprIds while their root
                    // BodyIds differ. Keep the source lookup, but register each
                    // enclosing callable's lambda instead of dropping its edge.
                    let source = id;
                    let owner = BodyOwner::Lambda {
                        parent,
                        expr: *_lambda_id,
                    };
                    let retained = if self.lexical_slots {
                        previous
                    } else {
                        self.previous
                            .as_ref()
                            .and_then(|p| p.lambda_in(parent, *_lambda_id))
                    };
                    let id = self.body(unit, owner).or(retained).unwrap_or_else(|| {
                        if self.owner(source).is_none() {
                            source
                        } else {
                            BodyId::fresh()
                        }
                    });
                    self.register(id, unit, owner);
                    if id != source {
                        self.origins.insert(id, self.source_body(source));
                    }
                    parents.push(id);
                }
                AstEvent::ExitExpr(Expr {
                    kind: ExprKind::Lambda { .. },
                    ..
                }) => {
                    parents.pop();
                }
                AstEvent::Block(b) if b.id != parent => layout.blocks += 1,
                _ => {}
            }
        }
        if !self.lexical_slots && layout.lambdas != 0 {
            self.slot_ends
                .insert((unit, parent.raw()), BodyId::next_ordinal());
        }
        if layout != LexicalLayout::default() {
            self.layout.insert(parent, layout);
        }
    }

    fn block(&mut self, first: &mut bool, block: &Block, owner: BodyOwner) {
        let unit = crate::module::ModuleId(block.span.file_id.0);
        if self.register(block.id, unit, owner) {
            // Expanded programs and later offloads can share a file ID. Keep
            // the start of each new batch, never the last offload of a file.
            if *first && !self.lexical_slots {
                self.slot_ends
                    .insert((unit, block.id.raw()), BodyId::next_ordinal());
                *first = false;
            }
            self.nested(unit, block.id, AstEvent::Block(block));
        }
    }

    fn instantiate_block(&mut self, block: &mut Block, unit: UnitId, owner: BodyOwner) {
        let owner = self.qualify_owner(unit, owner);
        if self.owner(block.id) == Some((unit, owner)) {
            return;
        }
        if let Some(id) = self.body(unit, owner) {
            block.id = id;
            return;
        }
        let source = self.source_body(block.id);
        let id = self
            .previous_instance(unit, owner, source)
            .unwrap_or_else(BodyId::fresh);
        self.register(id, unit, owner);
        self.origins.insert(id, source);
        block.id = id;
        // Copy only the ownership skeleton, not executable syntax. Each
        // nested lambda receives the concrete parent's semantic identity.
        let mut pending = vec![(source, id)];
        while let Some((source, instance)) = pending.pop() {
            let children = self.children.get(&source).cloned().unwrap_or_default();
            for child in children {
                let Some((_, BodyOwner::Lambda { expr, .. })) = self.owner(child) else {
                    continue;
                };
                let owner = BodyOwner::Lambda {
                    parent: instance,
                    expr,
                };
                let id = self
                    .previous_instance(unit, owner, self.source_body(child))
                    .unwrap_or_else(BodyId::fresh);
                self.register(id, unit, owner);
                self.origins.insert(id, self.source_body(child));
                pending.push((child, id));
            }
        }
    }

    /// Rebind desugared declaration shells to their concrete owner. A copied
    /// default's source BodyId alone cannot key type-dependent query results.
    pub(crate) fn register_unit(&mut self, program: &mut Program, unit: UnitId) {
        for item in &mut program.items {
            match item {
                Item::Effect(_) => {}
                Item::Function(f) => self.instantiate_block(
                    &mut f.body,
                    unit,
                    BodyOwner::Function(FunctionId::free(&f.name)),
                ),
                Item::Class(c) => {
                    let owner = TypeId::local(&c.name);
                    for m in &mut c.methods {
                        self.instantiate_block(
                            &mut m.body,
                            unit,
                            BodyOwner::Function(FunctionId::method(owner, &m.name)),
                        );
                    }
                    for (ordinal, constructor) in c.constructors.iter_mut().enumerate() {
                        self.instantiate_block(
                            &mut constructor.body,
                            unit,
                            BodyOwner::Constructor {
                                owner,
                                ordinal: u32::try_from(ordinal)
                                    .expect("constructor index overflow"),
                            },
                        );
                    }
                }
                Item::Interface(interface) => {
                    for method in &mut interface.methods {
                        if let Some(body) = &mut method.default_body {
                            self.instantiate_block(
                                body,
                                unit,
                                BodyOwner::InterfaceDefault(FunctionId::method(
                                    TypeId::local(&interface.name),
                                    &method.name,
                                )),
                            );
                        }
                    }
                }
                Item::Enum(_) => {}
            }
        }
    }

    // A retained injected default is already an instance. Registering its
    // shell as syntax would turn the copy into its own foreign source.
    pub(crate) fn inherit_default(
        &mut self,
        body: BodyId,
        unit: UnitId,
        id: FunctionId,
    ) -> Option<BodyId> {
        let base = self.previous.as_ref()?;
        let (consumer, owner) = base.owner(body)?;
        let source = base.source_body(body);
        let (provider, declaration @ BodyOwner::InterfaceDefault(_)) = base.owner(source)? else {
            return None;
        };
        if unit != consumer || owner != base.qualify_owner(unit, BodyOwner::Function(id)) {
            return None;
        }
        self.register(source, provider, declaration);
        self.register(body, consumer, BodyOwner::Function(id));
        self.origins.insert(body, source);
        Some(source)
    }

    /// Called while source bodies are resident, before they are stripped. Each
    /// immutable source body is indexed once, including shared interface defaults.
    pub(crate) fn register_program(&mut self, program: &Program) {
        let mut first = true;
        for item in &program.items {
            match item {
                Item::Effect(_) => {}
                Item::Function(f) => self.block(
                    &mut first,
                    &f.body,
                    BodyOwner::Function(FunctionId::free(&f.name)),
                ),
                Item::Class(c) => {
                    let owner = TypeId::local(&c.name);
                    for m in &c.methods {
                        self.block(
                            &mut first,
                            &m.body,
                            BodyOwner::Function(FunctionId::method(owner, &m.name)),
                        );
                    }
                    for (i, c) in c.constructors.iter().enumerate() {
                        self.block(
                            &mut first,
                            &c.body,
                            BodyOwner::Constructor {
                                owner,
                                ordinal: u32::try_from(i).expect("constructor index overflow"),
                            },
                        );
                    }
                    for (i, field) in c.fields.iter().enumerate() {
                        if let Some(expr) = &field.initializer {
                            let unit = crate::module::ModuleId(expr.span().file_id.0);
                            let id = StaticId {
                                unit,
                                owner,
                                index: u32::try_from(i).expect("field index overflow"),
                            };
                            if self.static_ids.insert(expr.id(), id).is_none() {
                                let body = self
                                    .previous
                                    .as_ref()
                                    .and_then(|p| p.initializer_body(expr.id()))
                                    .unwrap_or_else(BodyId::fresh);
                                self.register(body, unit, BodyOwner::StaticInitializer(id));
                                self.nested(unit, body, AstEvent::Expr(expr));
                            }
                        }
                    }
                }
                Item::Interface(i) => {
                    for m in &i.methods {
                        if let Some(body) = &m.default_body {
                            self.block(
                                &mut first,
                                body,
                                BodyOwner::InterfaceDefault(FunctionId::method(
                                    TypeId::local(&i.name),
                                    &m.name,
                                )),
                            );
                        }
                    }
                }
                Item::Enum(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod package_owner_tests {
    use super::*;
    #[test]
    fn package_owner_attachment_visits_each_body_once() {
        for modules in [16, 64, 256, 1024] {
            for bodies in [1, 8, 16] {
                let mut index = BodyIndex::default();
                for module in 0..modules {
                    let unit = crate::module::ModuleId(module + 1);
                    for body in 0..bodies {
                        index.register(
                            BodyId::fresh(),
                            unit,
                            BodyOwner::Function(FunctionId::free(format!("f{body}"))),
                        );
                    }
                    let origin = crate::semantic::ids::SymbolModule::new(
                        crate::package::PackageIdentity {
                            name: "scaling".into(),
                            version: "1.0.0".into(),
                            source: crate::package::PackageSourceIdentity::Path {
                                path: "package-owner-scaling".into(),
                            },
                            revision: None,
                        },
                        crate::module::ModulePath(format!("m{module}")),
                    );
                    for _ in 0..8 {
                        index.set_symbol_module(unit, origin);
                    }
                    for body in 0..bodies {
                        let owner = BodyOwner::Function(FunctionId::free(format!("f{body}")));
                        let id = index.body(unit, owner).unwrap();
                        let (_, BodyOwner::Function(id)) = index.owner(id).unwrap() else {
                            panic!()
                        };
                        assert_eq!(id.module(), Some(origin));
                    }
                }
                let expected = modules as usize * bodies;
                assert_eq!(index.origin_visits, expected);
                assert_eq!(index.len(), expected);
                assert_eq!(index.bodies.len(), expected);
                eprintln!(
                    "package owners modules={modules} bodies_per_module={bodies} visits={expected} stored={expected}"
                );
            }
        }
    }
}
