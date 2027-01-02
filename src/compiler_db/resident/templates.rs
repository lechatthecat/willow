//! Source-level binders survive expansion. Resolve calls in the edited
//! syntax through ordinary inference and lowering. Concrete instances are
//! owned by live use edges and share a single source interval.
use super::*;
use crate::parser::ast::{ClassDecl, FunctionDecl, MethodDecl, Type};
use crate::semantic::ids::{TypeId, source_name};
use crate::semantic::type_checker::generics::StorageTemplate;
type Binding<T> = (Rc<T>, Option<String>);
pub(super) use crate::semantic::ids::source_callable as source_id;
pub(super) type Receiver = (Rc<crate::parser::ast::ClassDecl>, HashMap<String, Type>);
pub(super) struct Foreign {
    pub unit: UnitId,
    pub program: Program,
    pub names: Vec<String>,
    pub signature: Option<Rc<ClassDecl>>,
    pub added: HashMap<String, HashMap<String, Type>>,
    pub receivers: HashMap<String, Receiver>,
}

/// Tell the array evidence which declarations new bodies belong to.
fn anchor_bodies(
    checker: &TypeChecker,
    indexes: &HashMap<UnitId, source::SourceIndex>,
    items: &[Item],
) {
    if let Some(anchors) = checker.array_anchors() {
        array_evidence::anchor(&anchors, indexes, items);
    }
}

struct Expansion<'a> {
    program: &'a mut Program,
    shift: Option<source::Shift>,
    added: &'a mut HashMap<String, HashMap<String, Type>>,
    receivers: &'a mut HashMap<String, Receiver>,
    foreign: &'a mut Vec<Foreign>,
}

#[derive(Debug, Default)]
pub(crate) struct Templates {
    pub(super) evidence: Option<Box<super::abstract_contracts::Index>>,
    pub(super) contracts: HashMap<FunctionId, Vec<crate::parser::ast::EffectContract>>,
    pub(super) source_imports: Vec<crate::parser::ast::ImportDecl>,
    pub(super) source_uses: Option<Box<ImportUses>>,
    local: HashMap<String, Rc<FunctionDecl>>,
    pub(super) active: HashMap<String, std::collections::BTreeMap<String, FunctionDecl>>,
    pub(super) receivers: HashMap<String, Receiver>,
    uses: HashMap<String, usize>,
    pub(super) methods: HashMap<FunctionId, std::collections::BTreeMap<FunctionId, ClassDecl>>,
    pub(super) local_classes: HashMap<String, Rc<ClassDecl>>,
    classes: HashMap<String, Binding<ClassDecl>>,
    // Lowering removes generic declarations from the concrete environment.
    // Source rechecking still needs their qualified constructor/field types.
    class_infos: HashMap<String, Rc<crate::semantic::symbols::ClassInfo>>,
    pub(super) storage: Option<Rc<StorageTemplate>>,
    functions: HashMap<String, Binding<FunctionDecl>>,
    instances: HashMap<String, HashMap<String, Type>>,
    /// Names of the class and interface methods this unit declares with
    /// their own type parameters. Expansion strips those templates from the
    /// retained declarations, so a retained body that names one is recomputed
    /// by the authoritative frontend (see `SourceIndex::method_type_params`).
    pub(crate) generic_methods: Vec<String>,
}

fn template_with_body(signature: &ClassDecl, fragment: &ClassDecl) -> Result<ClassDecl> {
    let mut template = signature.clone();
    let (name, span, body) = fragment.member();
    template.span = fragment.span;
    if let Some(ctor) = fragment.constructors.first() {
        let m = template
            .constructors
            .first_mut()
            .context("missing constructor")?;
        m.span = span;
        m.body = ctor.body.clone();
    } else {
        let m = template
            .methods
            .iter_mut()
            .find(|m| m.name == name)
            .context("missing receiver member")?;
        m.span = span;
        m.body = body.clone();
        m.effect_contracts
            .clone_from(&fragment.methods[0].effect_contracts);
    }
    Ok(template)
}
impl Templates {
    pub(crate) fn capture(
        checker: &mut TypeChecker,
        file: crate::diagnostics::FileId,
        imports: &[crate::parser::ast::ImportDecl],
    ) -> Self {
        let mut scope = Self {
            evidence: checker
                .generics
                .template_facts
                .take()
                .filter(|facts| !facts.roots.is_empty())
                .map(|facts| {
                    super::abstract_contracts::Index::new(crate::module::ModuleId(file.0), *facts)
                }),
            contracts: std::mem::take(&mut checker.generics.template_contracts),
            source_imports: imports.to_vec(),
            source_uses: checker.generics.source_uses.take(),
            ..Self::default()
        };
        let mut registry = checker.generics.registry.borrow_mut();
        let mut class_infos = HashMap::new();
        for (name, template) in checker.generics.classes.raw() {
            if let Some(info) = checker.symbols.lookup_class(name) {
                let info = class_infos
                    .entry(info.name.clone())
                    .or_insert_with(|| Rc::new(info.clone()))
                    .clone();
                scope.class_infos.insert(name.clone(), info);
            }
            let key = (template.span.file_id, template.name.clone());
            let signature = registry
                .retained_classes
                .entry(key)
                .or_insert_with(|| {
                    Rc::new(crate::semantic::type_checker::generics::class_signature(
                        template,
                    ))
                })
                .clone();
            if template.span.file_id == file {
                scope
                    .local_classes
                    .insert(template.name.clone(), signature.clone());
            }
            if template.abi_storage.is_some()
                && (name == "$std::collections::Array"
                    || name == &template.name && scope.storage.is_none())
            {
                scope.storage = Some(Rc::new(StorageTemplate {
                    name: name.clone(),
                    class: signature.clone(),
                    path: checker.generics.class_paths.get(name).cloned(),
                }));
            }
            scope.classes.insert(
                name.clone(),
                (signature, checker.generics.class_paths.get(name).cloned()),
            );
        }
        drop(registry);
        for item in &checker.generics.emitted {
            if let Item::Class(c) = item
                && let Some((name, bindings)) = checker.receiver_template(c)
                && let Some(source) = checker.generics.classes.raw().get(&name)
            {
                let registry = checker.generics.registry.borrow();
                let signature =
                    &registry.retained_classes[&(source.span.file_id, source.name.clone())];
                scope
                    .receivers
                    .insert(c.name.clone(), (Rc::clone(signature), bindings));
            }
        }
        let mut registry = checker.generics.registry.borrow_mut();
        for (name, template) in checker.generics.functions.raw() {
            scope.functions.insert(
                name.clone(),
                (
                    Rc::clone(
                        registry
                            .retained_signatures
                            .entry(template.body.id)
                            .or_insert_with(|| {
                                let mut signature = template.as_ref().clone();
                                signature.body.stmts = Vec::new();
                                Rc::new(signature)
                            }),
                    ),
                    checker.generics.function_paths.get(name).cloned(),
                ),
            );
        }
        scope.local = scope
            .functions
            .iter()
            .filter(|(name, (f, _))| f.span.file_id == file && *name == &f.name)
            .map(|(_, (f, _))| (f.name.clone(), Rc::clone(f)))
            .collect();
        if let Some(bindings) = &mut registry.retained_bindings {
            for item in &checker.generics.emitted {
                if let Item::Function(f) = item
                    && let Some(args) = bindings.remove(&f.body.id)
                {
                    scope.insert(f, args);
                }
            }
        }
        scope
    }
    pub(super) fn concrete_method(&mut self, c: &ClassDecl, method: &MethodDecl) -> bool {
        if !self.receivers.contains_key(&c.name) {
            return false;
        }
        let mut shell = c.clone();
        shell.methods = vec![method.clone()];
        self.concrete_member(&shell)
    }
    pub(super) fn concrete_member(&mut self, c: &ClassDecl) -> bool {
        if !self.receivers.contains_key(&c.name) {
            return false;
        }
        let id = FunctionId::method(TypeId::local(&c.name), c.member().0);
        let mut shell = crate::semantic::type_checker::generics::class_signature(c);
        shell.member_mut().1.stmts.clear();
        if self
            .methods
            .entry(source_id(id))
            .or_default()
            .insert(id, shell)
            .is_none()
        {
            *self.uses.entry(c.name.clone()).or_default() += 1;
        }
        true
    }
    pub(super) fn method(&self, id: FunctionId) -> Option<&ClassDecl> {
        self.methods.get(&source_id(id))?.get(&id)
    }
    pub(super) fn live(&self, id: FunctionId) -> bool {
        if id.owner().is_some() {
            self.methods.contains_key(&source_id(id))
        } else {
            self.active.contains_key(&source_name(&id.name()))
        }
    }
    pub(super) fn source_template(&self, name: &str) -> Option<&FunctionDecl> {
        self.local.get(name).map(Rc::as_ref)
    }
    pub(super) fn locals(&self) -> impl Iterator<Item = &FunctionDecl> {
        self.local.values().map(|f| f.as_ref())
    }
    pub(super) fn shell(&self, id: FunctionId) -> Option<&FunctionDecl> {
        if id.owner().is_some() {
            return None;
        }
        let name = id.name();
        self.active
            .get(&crate::semantic::ids::source_name(&name))?
            .get(name.as_ref())
    }
    pub(super) fn insert(&mut self, f: &FunctionDecl, args: HashMap<String, Type>) {
        let mut shell = f.clone();
        shell.body.stmts = Vec::new();
        self.active
            .entry(crate::semantic::ids::source_name(&f.name))
            .or_default()
            .insert(f.name.clone(), shell);
        self.instances.insert(f.name.clone(), args);
    }
    pub(super) fn retired_constructors(&self, ids: &[FunctionId]) -> Vec<FunctionId> {
        let mut removed = HashMap::new();
        for owner in ids.iter().filter_map(|id| id.owner()) {
            *removed.entry(owner).or_insert(0usize) += 1;
        }
        removed
            .into_iter()
            .filter_map(|(name, count)| {
                (self.uses.get(name.as_ref()) == Some(&count)
                    && self.receivers.get(name.as_ref())?.0.constructors.is_empty())
                .then(|| FunctionId::method(TypeId::local(name), "init"))
            })
            .collect()
    }
    pub(super) fn remove(&mut self, id: FunctionId) {
        if let Some(owner) = id.owner() {
            let source = source_id(id);
            if let Some(set) = self.methods.get_mut(&source) {
                set.remove(&id);
                if set.is_empty() {
                    self.methods.remove(&source);
                }
            }
            if let Some(count) = self.uses.get_mut(owner.as_ref()) {
                *count -= 1;
                if *count == 0 {
                    self.uses.remove(owner.as_ref());
                    self.receivers.remove(owner.as_ref());
                }
            }
            return;
        }
        let binding = id.name();
        let name = binding.as_ref();
        self.instances.remove(name);
        let source = crate::semantic::ids::source_name(name);
        if let Some(set) = self.active.get_mut(&source) {
            set.remove(name);
            if set.is_empty() {
                self.active.remove(&source);
            }
        }
    }
    pub(super) fn has_receiver(&self, program: &Program) -> bool {
        matches!(&program.items[0],Item::Class(c) if !c.type_params.is_empty() || self.receivers.contains_key(&c.name))
            || matches!(&program.items[0],Item::Interface(i) if !i.type_params.is_empty())
    }
    // Select by the access keys installed by register_module and item
    // imports. A member of a qualified path isn't a bare reference. Keep
    // prefixes for generic receivers in module::Class::method expressions.
    pub(super) fn used(
        &self,
        tokens: &[crate::lexer::token::Token],
        names: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        use crate::lexer::token::TokenKind;
        use crate::qualified_name::QualifiedName;
        if self.functions.is_empty() && self.classes.is_empty() {
            return Vec::new();
        }
        let mut selected = std::collections::BTreeSet::new();
        let mut select = |name: &str| {
            if self.functions.contains_key(name) || self.classes.contains_key(name) {
                selected.insert(name.to_owned());
            }
        };
        // An inferred array receiver need not occur by name. Its access
        // key is already resolved by the declaring checker.
        if let Some(storage) = &self.storage
            && storage
                .class
                .methods
                .iter()
                .any(|m| names.contains(&m.name))
        {
            select(&storage.name);
        }
        for (i, token) in tokens.iter().enumerate() {
            let TokenKind::Ident(name) = &token.kind else {
                continue;
            };
            if i > 0 && tokens[i - 1].kind == TokenKind::ColonColon {
                continue;
            }
            select(name);
            if let [separator, member, ..] = &tokens[i + 1..]
                && separator.kind == TokenKind::ColonColon
                && let TokenKind::Ident(item) = &member.kind
            {
                select(&QualifiedName::join(name, item));
                if name == "std" {
                    let mut segments = vec![name.as_str(), item.as_str()];
                    for pair in tokens[i + 3..].chunks_exact(2) {
                        let TokenKind::Ident(part) = &pair[1].kind else {
                            break;
                        };
                        if pair[0].kind != TokenKind::ColonColon {
                            break;
                        }
                        segments.push(part);
                    }
                    select(&QualifiedName::from_segments(segments.iter().copied()));
                    segments.pop();
                    select(&QualifiedName::from_segments(segments));
                }
            }
        }
        selected.into_iter().collect()
    }

    pub(super) fn bind(&self, checker: &mut TypeChecker, names: &[String]) {
        checker.generics.inferred_storage = self.storage.clone();
        let mut functions = 0;
        let mut classes = 0;
        for name in names {
            if let Some((template, origin)) = self.functions.get(name) {
                functions += 1;
                checker
                    .generics
                    .functions
                    .insert(name.clone(), Rc::clone(template));
                if let Some(origin) = origin {
                    checker
                        .generics
                        .function_paths
                        .insert(name.clone(), origin.clone());
                }
            }
            if let Some((class, origin)) = self.classes.get(name) {
                classes += 1;
                checker.generics.bind_class(name, class, origin.as_ref());
                if let Some(info) = self.class_infos.get(name) {
                    if checker.symbols.lookup_class(&info.name).is_none() {
                        checker
                            .symbols
                            .define_class(info.name.clone(), info.as_ref().clone());
                    }
                    if name != &info.name && checker.symbols.lookup_class(name).is_none() {
                        checker
                            .symbols
                            .define_class(name.clone(), info.as_ref().clone());
                    }
                }
            }
        }
        if !names.is_empty() {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"template_bindings":{
                    "functions":functions, "classes":classes, "visits":functions+classes
                }})
                .to_string()
            });
        }
    }
    fn precheck(
        &self,
        checker: &mut TypeChecker,
        edit: &mut source::Edit,
        indexes: &HashMap<UnitId, source::SourceIndex>,
    ) -> Result<Vec<BodyId>> {
        checker.generics.registry.borrow_mut().retained_bindings = Some(Default::default());
        self.bind(checker, &edit.generics);
        if let Item::Interface(i) = &edit.program.items[0]
            && !i.type_params.is_empty()
        {
            let span = i.methods[0].span;
            checker.validate_template_region(span.file_id, &edit.program, Some(span));
            Stage::Template.stamp(&mut checker.errors, Some(span));
            report(1, 0, 0);
            return Ok(Vec::new());
        }
        if let Item::Class(c) = &edit.program.items[0]
            && !c.type_params.is_empty()
        {
            let span = c.member().1;
            let full = template_with_body(&self.local_classes[&c.name], c)?;
            checker.generics.registry.borrow_mut().intern_class(&full);
            checker
                .generics
                .classes
                .insert(c.name.clone(), Rc::new(full));
            checker.validate_template_region(span.file_id, &edit.program, Some(span));
            Stage::Template.stamp(&mut checker.errors, Some(span));
            report(1, 0, 0);
            return Ok(Vec::new());
        }
        if let Item::Function(f) = &edit.program.items[0]
            && !f.type_params.is_empty()
        {
            checker
                .generics
                .functions
                .insert(f.name.clone(), Rc::new(f.clone()));
            checker.validate_template_region(f.span.file_id, &edit.program, Some(f.span));
            Stage::Template.stamp(&mut checker.errors, Some(f.span));
            report(1, 0, 0);
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        let mut template_source = false;
        for item in &mut edit.program.items {
            match item {
                Item::Function(f) => {
                    ids.push(f.body.id);
                    if let Some(bindings) = self.instances.get(&f.name) {
                        if ids.len() == 1 {
                            let name = crate::semantic::ids::source_name(&f.name);
                            let mut template = checker
                                .generics
                                .functions
                                .get(&name)
                                .context("missing source template")?
                                .as_ref()
                                .clone();
                            template.span = f.span;
                            template.effect_contracts.clone_from(&f.effect_contracts);
                            template.body = f.body.clone();
                            checker
                                .generics
                                .functions
                                .insert(name, Rc::new(template.clone()));
                            // Check opaque parameters before accepting evidence
                            // from the concrete instances of this declaration.
                            let abstract_program = Program::single_function(template);
                            template_source = true;
                            checker.validate_template_region(
                                f.span.file_id,
                                &abstract_program,
                                Some(f.span),
                            );
                            Stage::Template.stamp(&mut checker.errors, Some(f.span));
                        }
                        crate::semantic::type_checker::generics::substitute_item(item, bindings);
                    } else {
                        anyhow::ensure!(
                            crate::semantic::ids::specialization_name(&f.name).is_empty(),
                            "missing concrete bindings"
                        );
                    }
                }
                Item::Interface(i) => {
                    ids.push(i.methods[0].default_body.as_ref().expect("default body").id)
                }
                Item::Class(c) => {
                    let (_, span, body) = c.member();
                    ids.push(body.id);
                    if let Some((signature, bindings)) = self.receivers.get(&c.name) {
                        checker.restore_receiver(c, signature, bindings);
                        edit.receivers
                            .insert(c.name.clone(), (signature.clone(), bindings.clone()));
                        if ids.len() == 1 {
                            let template = template_with_body(signature, c)?;
                            checker
                                .generics
                                .classes
                                .insert(template.name.clone(), Rc::new(template.clone()));
                            template_source = true;
                            let program = Program::single_item(Item::Class(template));
                            checker.validate_template_region(span.file_id, &program, Some(span));
                            Stage::Template.stamp(&mut checker.errors, Some(span));
                        }
                        crate::semantic::type_checker::generics::substitute_item(item, bindings);
                    }
                }
                _ => unreachable!("checked callable"),
            }
        }
        checker.template_precheck = true;
        let start = checker.errors.len();
        // Substitution gave every instance a body of its own.
        anchor_bodies(checker, indexes, &edit.program.items);
        checker.check_function_region(&edit.program)?;
        if template_source {
            Stage::Instance.stamp(
                &mut checker.errors[start..],
                Some(callable_block(&edit.program).span),
            );
        }
        report(usize::from(template_source), ids.len(), 0);
        if has_errors(&checker.errors) {
            return Ok(Vec::new());
        }
        edit.source_imports = Some(checker.take_region_imports());
        Ok(ids)
    }
    pub(super) fn expand(
        &self,
        checker: &mut TypeChecker,
        edit: &mut source::Edit,
        indexes: &HashMap<UnitId, source::SourceIndex>,
    ) -> Result<()> {
        let ids = self.precheck(checker, edit, indexes)?;
        if ids.is_empty() {
            edit.source_imports = Some(checker.take_region_imports());
            return Ok(());
        }
        // A successful instance precheck has already moved its import
        // contribution into the edit. Preserve it on abstract rejection.
        if edit.abstract_rejected {
            return Ok(());
        }
        self.finish_expansion(
            checker,
            indexes,
            ids,
            Expansion {
                program: &mut edit.program,
                shift: Some(edit.shift),
                added: &mut edit.added,
                receivers: &mut edit.receivers,
                foreign: &mut edit.foreign,
            },
        )?;
        // Existing receivers supply signatures during expansion. Only a
        // new binding belongs in the transaction's activation delta.
        edit.receivers.retain(|name, (_, bindings)| {
            self.receivers
                .get(name)
                .is_none_or(|(_, old)| old != bindings)
        });
        Ok(())
    }

    pub(super) fn expand_provider(
        &self,
        checker: &mut TypeChecker,
        indexes: &HashMap<UnitId, source::SourceIndex>,
        declaration: &mut Foreign,
    ) -> Result<Vec<Foreign>> {
        let mut nested = Vec::new();
        let names = std::mem::take(&mut declaration.names);
        let program = &mut declaration.program;
        if names.is_empty() && declaration.signature.is_none() {
            return Ok(nested);
        }
        checker.generics.registry.borrow_mut().retained_bindings = Some(Default::default());
        self.bind(checker, &names);
        // Both kinds of specialization use the declaring environment.
        // The receiver signature includes the fields and sibling methods
        // omitted from a method-only executable fragment.
        match &program.items[0] {
            Item::Function(f) => checker.register_instance_signature(f),
            Item::Class(c) => {
                if let Some((template, bindings)) = declaration.receivers.get(&c.name) {
                    checker.restore_receiver(c, template, bindings);
                } else if checker.symbols.lookup_class(&c.name).is_none() {
                    checker
                        .register_receiver_signature(declaration.signature.as_deref().unwrap_or(c));
                }
                declaration.signature = None;
            }
            _ => unreachable!("callable specialization"),
        }
        let ids = vec![instance_key(&program.items[0]).1];
        checker.template_precheck = true;
        checker.check_function_region(program)?;
        report(0, 1, 0);
        anyhow::ensure!(!has_errors(&checker.errors), "provider validation failed");
        self.finish_expansion(
            checker,
            indexes,
            ids,
            Expansion {
                program,
                shift: None,
                added: &mut declaration.added,
                receivers: &mut declaration.receivers,
                foreign: &mut nested,
            },
        )?;
        Ok(nested)
    }

    fn split_members(&self, program: &mut Program, ids: Vec<BodyId>) {
        let mut fragments = Vec::new();
        for item in program.items.drain(ids.len()..) {
            if let Item::Class(mut c) = item {
                if !c.constructors.is_empty() {
                    let mut ctor = c.clone();
                    ctor.methods.clear();
                    ctor.fields.retain(|f| !f.is_static());
                    let id = FunctionId::method(TypeId::local(&ctor.name), "init");
                    if self.method(id).is_none() {
                        fragments.push(Item::Class(ctor));
                    }
                }
                c.fields.clear();
                c.constructors.clear();
                for method in std::mem::take(&mut c.methods) {
                    let mut shell = c.clone();
                    shell.methods.push(method);
                    fragments.push(Item::Class(shell));
                }
            } else {
                fragments.push(item);
            }
        }
        program.items.extend(fragments);
        for (item, owner) in program.items.iter_mut().zip(ids) {
            match item {
                Item::Function(f) => f.body.id = owner,
                Item::Interface(i) => {
                    i.methods[0].default_body.as_mut().expect("default body").id = owner
                }
                Item::Class(c) => c.member_mut().1.id = owner,
                _ => unreachable!("checked callable"),
            }
        }
    }

    fn finish_expansion(
        &self,
        checker: &mut TypeChecker,
        indexes: &HashMap<UnitId, source::SourceIndex>,
        ids: Vec<BodyId>,
        edit: Expansion<'_>,
    ) -> Result<()> {
        // Resolve newly demanded specializations against the retained
        // source, never the empty signature used for lookup. The inference
        // queue also discovers instantiations called by this body.
        let unit = crate::module::ModuleId(callable_block(edit.program).span.file_id.0);
        let mut providers = HashMap::new();
        while let Some(mut instance) = checker.generics.pending.pop_front() {
            let source = match &mut instance.item {
                Item::Function(f) => {
                    if f.span.file_id == unit.file_id()
                        && checker.symbols.lookup_func(&f.name).is_some()
                    {
                        continue;
                    }
                    Some(FunctionId::free(source_name(&f.name)))
                }
                Item::Class(_) if instance.kind.is_method_fragment() => {
                    let id = instance_key(&instance.item).0;
                    if matches!(&instance.item, Item::Class(c) if c.span.file_id==unit.file_id())
                        && self.method(id).is_some()
                    {
                        continue;
                    }
                    Some(source_id(id))
                }
                Item::Class(c) => {
                    let (name, args) = checker
                        .receiver_template(c)
                        .context("missing generic receiver")?;
                    if !c.constructors.is_empty() {
                        let owner = FunctionId::method(TypeId::local(source_name(&c.name)), "init");
                        let provider = crate::module::ModuleId(c.span.file_id.0);
                        let index = indexes.get(&provider).context("constructor provider")?;
                        let (program, names) = index
                            .demand(owner, edit.shift.filter(|_| provider == unit))
                            .context("constructor source")?;
                        let Item::Class(template) = &program.items[0] else {
                            unreachable!()
                        };
                        let mut fragment = c.clone();
                        fragment.methods.clear();
                        fragment.fields.retain(|f| !f.is_static());
                        fragment.constructors[0].span = template.member().1;
                        fragment.constructors[0].body = template.member().2.clone();
                        let mut item = Item::Class(fragment);
                        crate::semantic::type_checker::generics::substitute_item(&mut item, &args);
                        if provider != unit {
                            let mut external = Program::single_item(item);
                            external.imports = program.imports;
                            let signature = index
                                .templates
                                .as_ref()
                                .context("constructor declaration")?
                                .local_classes[&source_name(&c.name)]
                                .clone();
                            edit.foreign.push(Foreign {
                                unit: provider,
                                signature: Some(Rc::new(c.clone())),
                                program: external,
                                names,
                                added: HashMap::new(),
                                receivers: HashMap::from([(
                                    c.name.clone(),
                                    (signature, args.clone()),
                                )]),
                            });
                        } else {
                            self.bind(checker, &names);
                            edit.program.imports.extend(program.imports);
                            let Item::Class(fragment) = item else {
                                unreachable!()
                            };
                            c.constructors = fragment.constructors;
                        }
                    }
                    if c.span.file_id != unit.file_id() {
                        providers.insert((c.span.file_id, c.name.clone()), Rc::new(c.clone()));
                        continue;
                    }
                    if let Some(template) = self.local_classes.get(&name) {
                        edit.receivers
                            .insert(c.name.clone(), (template.clone(), args));
                    }
                    None
                }
                _ => anyhow::bail!("new interface declaration"),
            };
            if let Some(source) = source {
                let file = match &instance.item {
                    Item::Function(f) => f.span.file_id,
                    Item::Class(c) => c.span.file_id,
                    _ => unreachable!(),
                };
                let provider = crate::module::ModuleId(file.0);
                let index = indexes.get(&provider).context("missing declaring module")?;
                let (program, names) = index
                    .demand(source, edit.shift.filter(|_| unit == provider))
                    .with_context(|| format!("missing specialization source for {source}"))?;
                if provider == unit {
                    self.bind(checker, &names);
                    edit.program.imports.extend(program.imports.iter().cloned());
                }
                let body = callable_block(&program).clone();
                let args = match &mut instance.item {
                    Item::Function(f) => {
                        let args = checker
                            .generics
                            .registry
                            .borrow_mut()
                            .retained_bindings
                            .as_mut()
                            .and_then(|b| b.remove(&f.body.id))
                            .context("missing inferred arguments")?;
                        f.body = body;
                        f.span = match &program.items[0] {
                            Item::Function(template) => template.span,
                            _ => unreachable!(),
                        };
                        if provider == unit {
                            edit.added.insert(f.name.clone(), args.clone());
                        }
                        args
                    }
                    Item::Class(c) => {
                        let Item::Class(template) = &program.items[0] else {
                            unreachable!()
                        };
                        c.span = template.span;
                        c.methods[0].body = body;
                        c.methods[0].span = template.methods[0].span;
                        checker
                            .receiver_template(c)
                            .context("missing receiver arguments")?
                            .1
                    }
                    _ => unreachable!(),
                };
                crate::semantic::type_checker::generics::substitute_item(&mut instance.item, &args);
                if provider != unit {
                    let mut receiver_signature = None;
                    if let Item::Class(c) = &mut instance.item
                        && let Some(signature) = providers.get(&(file, c.name.clone()))
                    {
                        c.abi_storage = signature.abi_storage.clone();
                        receiver_signature = Some(signature.clone());
                    }
                    let mut added = HashMap::new();
                    let mut receivers = HashMap::new();
                    match &instance.item {
                        Item::Function(f) => {
                            added.insert(f.name.clone(), args);
                        }
                        Item::Class(c) => {
                            if let Some(template) = index
                                .templates
                                .as_ref()
                                .and_then(|scope| scope.local_classes.get(&source_name(&c.name)))
                            {
                                receivers.insert(c.name.clone(), (template.clone(), args));
                            }
                        }
                        _ => unreachable!(),
                    }
                    let mut external = Program::single_item(instance.item);
                    external.imports = program.imports;
                    edit.foreign.push(Foreign {
                        unit: provider,
                        signature: receiver_signature,
                        program: external,
                        names,
                        added,
                        receivers,
                    });
                    report(0, 0, 1);
                    continue;
                }
            }
            let before = checker.errors.len();
            anchor_bodies(checker, indexes, std::slice::from_ref(&instance.item));
            checker.check_generic_instance(instance);
            Stage::Instance.stamp(&mut checker.errors[before..], None);
            report(0, 0, 1);
        }
        checker.expand_generics(edit.program, &mut Default::default());
        // Export the caller's qualified signature as well as the local
        // receiver. A cold module table cannot contain a later binding.
        let imported = checker.generics.logical_types.raw().keys().filter(|name| {
            name.contains("::")
                && !edit.receivers.contains_key(*name)
                && checker.symbols.lookup_class(name).is_some()
        });
        for name in edit.receivers.keys().chain(imported) {
            let info = checker
                .symbols
                .lookup_class(name)
                .context("missing receiver signature")?;
            edit.program.instantiation_types.push((
                name.clone(),
                crate::semantic::symbols::InstantiationType::Class(info.clone()),
            ));
        }
        self.split_members(edit.program, ids);
        Ok(())
    }
}

fn report(abstract_count: usize, concrete: usize, added: usize) {
    crate::query_stats::query_cache(|| {
        serde_json::json!({"region_inference":{"abstract_checks":abstract_count,"concrete_checks":concrete,"new_instances":added}}).to_string()
    });
}

// Expansion visits declarations in source order and materializes each
// binding at its first demand. A source-level lambda can refer to several
// concrete owners at the same span. Retain the origin used by the cold
// flow graph without caching another copy of its function bodies.
type Key = (UnitId, FunctionId);
pub(crate) type InstanceSites = HashMap<Key, Vec<(Key, usize)>>;
type Order = (usize, usize, usize, Key);
#[derive(Clone, Default)]
pub(super) struct DemandOrder {
    sites: im::HashMap<Key, Rc<Vec<(Key, Order)>>>,
    first: im::HashMap<Key, im::OrdSet<Order>>,
    owners: im::HashMap<Key, im::OrdSet<(Order, FunctionId)>>,
}

// A candidate shares the accepted trees. Only callers whose demand order
// changed copy paths. No consumer can see an intermediate producer choice.
#[derive(Default)]
pub(super) struct DemandPatch {
    next: Option<DemandOrder>,
    touched: std::collections::HashSet<Key>,
}
impl DemandPatch {
    pub(super) fn stage(
        &mut self,
        db: &RetainedFrontend,
        unit: UnitId,
        roots: &[FunctionId],
        mut sites: InstanceSites,
    ) {
        for &root in roots {
            let caller = (unit, root);
            let after = sites.remove(&caller).unwrap_or_default();
            let before = db
                .demands
                .sites
                .get(&caller)
                .map(|v| v.as_slice())
                .unwrap_or_default();
            if before.iter().map(|s| s.0).eq(after.iter().map(|s| s.0)) {
                continue;
            }
            self.touched.extend(before.iter().map(|s| s.0));
            self.touched.extend(after.iter().map(|s| s.0));
            self.next.get_or_insert_with(|| db.demands.clone()).replace(
                caller,
                after,
                &db.sources,
                &db.unit_order,
            );
        }
    }

    pub(super) fn accept(self, db: &mut RetainedFrontend) {
        if let Some(next) = self.next {
            db.demands = next;
        }
    }

    // Indirect calls at the same source site share the final producer's
    // resolution. A new winner with different targets changes callable
    // topology, even if the set of instantiated declarations is identical.
    pub(super) fn validate(&self, db: &RetainedFrontend) -> Result<()> {
        let Some(next) = &self.next else {
            return Ok(());
        };
        let base = &db.frontend.db.effects;
        let mut pending: Vec<_> = self.touched.iter().copied().collect();
        let mut seen = std::collections::HashSet::new();
        let mut requests = Vec::new();
        let mut edges = 0;
        while let Some(key) = pending.pop() {
            if !seen.insert(key) {
                continue;
            }
            if base.flow.borrow().has_owner(key) {
                requests.push(key);
            }
            if let Some(children) = next.sites.get(&key) {
                edges += children.len();
                pending.extend(children.iter().map(|s| s.0));
            }
        }
        let before = db.demands.selected(requests.iter().copied());
        let after = next.selected(requests.into_iter());
        let mut switches: Vec<_> = after
            .into_iter()
            .filter_map(|(key, id)| {
                let old = *before.get(&key)?;
                (old != id).then_some((key.0, old, id))
            })
            .collect();
        switches.sort_unstable();
        crate::query_stats::query_cache(|| {
            serde_json::json!({"demand_refresh":{
                "nodes":seen.len(), "edges":edges, "producer_changes":switches.len()
            }})
            .to_string()
        });
        for (unit, old, new) in switches {
            let resolve = |id| -> Result<_> {
                let source = db
                    .retained_body(unit, id)?
                    .context("indirect demand producer")?;
                let probe = EffectQueries::region(base);
                Ok(crate::semantic::function_flow::resident::replay(
                    unit,
                    &source.program,
                    &source.typed,
                    &source.children,
                    &probe,
                ))
            };
            let prior = resolve(old)?;
            let candidate = resolve(new)?;
            if prior
                .iter()
                .map(|c| (&c.targets, &c.unknown_reasons))
                .ne(candidate.iter().map(|c| (&c.targets, &c.unknown_reasons)))
            {
                return Err(topology_change(
                    "specialization changed indirect call targets",
                ));
            }
        }
        Ok(())
    }
}

impl DemandOrder {
    pub(super) fn active(&self, key: Key) -> bool {
        self.first.contains_key(&key)
    }
    // A selector can reach many nested generic declarations. Traverse the
    // union of their reverse closures once, then replay the first-demand
    // queue in source order. Removing unrelated branches preserves FIFO order.
    pub(super) fn selected(&self, requests: impl Iterator<Item = Key>) -> HashMap<Key, FunctionId> {
        let mut selected = HashMap::new();
        let mut pending = Vec::new();
        for (unit, id) in requests {
            let key = (unit, source_id(id));
            if selected.contains_key(&key) {
                continue;
            }
            let Some(instances) = self.owners.get(&key) else {
                continue;
            };
            selected.insert(key, instances.get_max().expect("active instance").1);
            if instances.len() > 1 {
                pending.extend(instances.iter().map(|(_, callee)| (unit, *callee)));
            }
        }
        if pending.is_empty() {
            return selected;
        }
        let mut successors = HashMap::<Key, Vec<(Order, Key)>>::new();
        let mut seeds = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut edges = 0;
        while let Some(target) = pending.pop() {
            if !visited.insert(target) {
                continue;
            }
            for &site in self.first.get(&target).into_iter().flatten() {
                edges += 1;
                let caller = site.3;
                if self.first.contains_key(&caller) {
                    successors.entry(caller).or_default().push((site, target));
                    pending.push(caller);
                } else {
                    // Sites are ordered. The first direct seed precedes
                    // every nested demand, and all remaining direct uses.
                    seeds.push((site, target));
                    break;
                }
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"demand_order":{"nodes":visited.len(),"edges":edges}}).to_string()
        });
        seeds.sort_unstable();
        let mut queue = std::collections::VecDeque::from(seeds);

        while let Some((_, target)) = queue.pop_front() {
            if !visited.remove(&target) {
                continue;
            }
            if let Some(owner) = selected.get_mut(&(target.0, source_id(target.1))) {
                *owner = target.1;
            }
            if let Some(mut children) = successors.remove(&target) {
                children.sort_unstable();
                queue.extend(children);
            }
        }
        selected
    }
    pub(super) fn replace(
        &mut self,
        caller: Key,
        sites: Vec<(Key, usize)>,
        sources: &HashMap<UnitId, source::SourceIndex>,
        units: &HashMap<UnitId, usize>,
    ) {
        if let Some(old) = self.sites.remove(&caller) {
            for &(target, order) in old.iter() {
                self.change(target, order, false);
            }
        }
        if sites.is_empty() {
            return;
        }
        let slot = sources[&caller.0].producer_order(caller.1);
        let mut records = Vec::with_capacity(sites.len());
        for (target, offset) in sites {
            let order = (units[&caller.0], slot, offset, caller);
            self.change(target, order, true);
            records.push((target, order));
        }
        self.sites.insert(caller, Rc::new(records));
    }
    fn change(&mut self, key: Key, order: Order, add: bool) {
        let uses = self.first.entry(key).or_default();
        let old = uses.get_min().copied();
        if add {
            uses.insert(order);
        } else {
            uses.remove(&order);
        }
        let new = uses.get_min().copied();
        if old == new {
            return;
        }
        let source = (key.0, source_id(key.1));
        let live = self.owners.entry(source).or_default();
        if let Some(before) = old {
            live.remove(&(before, key.1));
        }
        if let Some(after) = new {
            live.insert((after, key.1));
        } else {
            self.first.remove(&key);
        }
        if live.is_empty() {
            self.owners.remove(&source);
        }
    }
}
