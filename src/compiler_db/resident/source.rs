//! Source freshness finds the changed byte interval. The measured tree maps it
//! to an owner without replaying declarations or relocating untouched syntax.
use crate::semantic::ids::{FunctionId, TypeId};
use crate::{
    diagnostics::Span,
    lexer::{Lexer, token::TokenKind},
    parser::{Parser, ast::*},
};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Measure {
    bytes: usize,
    lines: usize,
    column: usize,
}
impl Measure {
    fn text(text: &str) -> Self {
        let mut result = Self {
            bytes: text.len(),
            ..Self::default()
        };
        for character in text.chars() {
            if character == '\n' {
                result.lines += 1;
                result.column = 0;
            } else {
                result.column += 1;
            }
        }
        result
    }
    fn then(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            lines: self.lines + other.lines,
            column: if other.lines == 0 {
                self.column + other.column
            } else {
                other.column
            },
        }
    }
}

struct Positions {
    nodes: Vec<Measure>,
    leaves: usize,
}
impl Positions {
    fn new(values: Vec<Measure>) -> Self {
        let leaves = values.len().next_power_of_two();
        let mut nodes = vec![Measure::default(); 2 * leaves];
        nodes[leaves..leaves + values.len()].copy_from_slice(&values);
        for index in (1..leaves).rev() {
            nodes[index] = nodes[2 * index].then(nodes[2 * index + 1]);
        }
        Self { nodes, leaves }
    }
    fn prefix(&self, leaf: usize) -> Measure {
        if leaf == self.leaves {
            return self.nodes[1];
        }
        let mut index = self.leaves + leaf;
        let mut result = Measure::default();
        while index > 1 {
            if index % 2 == 1 {
                result = self.nodes[index - 1].then(result);
            }
            index /= 2;
        }
        result
    }
    fn locate(&self, mut byte: usize) -> Option<usize> {
        if byte >= self.nodes[1].bytes {
            return None;
        }
        let mut index = 1;
        while index < self.leaves {
            index *= 2;
            if byte >= self.nodes[index].bytes {
                byte -= self.nodes[index].bytes;
                index += 1;
            }
        }
        Some(index - self.leaves)
    }
    fn replace(&mut self, leaf: usize, value: Measure) {
        let mut index = self.leaves + leaf;
        self.nodes[index] = value;
        while index > 1 {
            index /= 2;
            self.nodes[index] = self.nodes[index * 2].then(self.nodes[index * 2 + 1]);
        }
    }
}

// A method needs its receiver for checking, but none of its siblings.
// Hold one stripped receiver per class, shared across method shells.
enum Callable {
    Free(FunctionDecl),
    Default(std::rc::Rc<InterfaceDecl>, InterfaceMethodDecl),
    Method(std::rc::Rc<ClassDecl>, MethodDecl),
    Constructor(std::rc::Rc<ClassDecl>, ConstructorDecl),
}
impl Callable {
    fn id(&self) -> FunctionId {
        match self {
            Self::Free(f) => FunctionId::free(&f.name),
            Self::Default(i, m) => {
                crate::semantic::type_checker::interface_default_effect_id(&i.name, &m.name)
            }
            Self::Constructor(c, _) => FunctionId::method(TypeId::local(&c.name), "init"),
            Self::Method(c, m) => FunctionId::method(TypeId::local(&c.name), &m.name),
        }
    }
    fn span(&self) -> Span {
        match self {
            Self::Free(f) => f.span,
            Self::Default(_, m) => m.span,
            Self::Method(_, m) => m.span,
            Self::Constructor(_, m) => m.span,
        }
    }
    fn block(&self) -> &Block {
        match self {
            Self::Free(f) => &f.body,
            Self::Default(_, m) => m.default_body.as_ref().expect("default body"),
            Self::Method(_, m) => &m.body,
            Self::Constructor(_, m) => &m.body,
        }
    }
    fn shell(&self) -> Program {
        match self {
            Self::Free(f) => Program::single_function(f.clone()),
            Self::Default(i, m) => {
                let mut interface = (**i).clone();
                interface.methods.push(m.clone());
                Program::single_item(Item::Interface(interface))
            }
            Self::Constructor(c, m) => {
                let mut class = (**c).clone();
                class.constructors.push(m.clone());
                Program::single_item(Item::Class(class))
            }
            Self::Method(c, m) => {
                let mut class = (**c).clone();
                class.methods.push(m.clone());
                Program {
                    interaction_syntax: false,
                    items: vec![Item::Class(class)],
                    module: None,
                    imports: vec![],
                    instantiation_types: vec![],
                    type_uses: vec![],
                }
            }
        }
    }
}

pub(super) struct SourceIndex {
    pub(super) source: String,
    inferred_signatures: bool,
    // Preserve the compilation ordinal beside its shell in a single exact
    // allocation. Most imported source files contain only one declaration.
    functions: Box<[(usize, Callable)]>,
    // Injected declarations have no editable source interval in this unit.
    forwarders: HashMap<FunctionId, Callable>,
    positions: Positions,
    // The static-sharing proof keeps original declaration and access labels.
    // Its sparse error path translates them through the current prefix tree.
    proof_ends: Vec<(Measure, Measure)>,
    imports: HashMap<String, Vec<ImportDecl>>,
    pub(super) templates: Option<Box<super::Templates>>,
    by_name: HashMap<crate::semantic::ids::FunctionId, usize>,
    /// Spans at capture of the declarations an accepted edit replaced.
    captured: HashMap<usize, Span>,
    /// Project-wide names of methods with their own type parameters, shared
    /// by every unit; `None` when the project declares none. Expansion strips
    /// those templates from the retained declarations, so a reparsed body
    /// that names one cannot be re-checked here: it is handed to the
    /// authoritative frontend. Other bodies stay incremental.
    pub(super) method_type_params: Option<std::rc::Rc<HashSet<String>>>,
}
#[derive(Clone, Copy)]
pub(super) struct Shift {
    pub(super) file: crate::diagnostics::FileId,
    end: usize,
    before: Measure,
    after: Measure,
}
#[derive(Default)]
pub(super) struct Shifts(HashMap<crate::module::UnitId, Vec<Shift>>);
impl Shifts {
    pub(super) fn units(&self) -> impl Iterator<Item = crate::module::UnitId> + '_ {
        self.0.keys().copied()
    }
    pub(super) fn moved(&self) -> impl Iterator<Item = (u32, usize)> + '_ {
        self.0
            .values()
            .filter_map(|shifts| shifts.iter().find_map(|s| s.moved()))
    }
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(super) fn insert(&mut self, unit: crate::module::UnitId, edits: &[Edit]) {
        self.0.insert(unit, edits.iter().map(|e| e.shift).collect());
    }
    pub(super) fn relocate(&self, span: &mut Span) {
        let Some(shifts) = self.0.get(&crate::module::ModuleId(span.file_id.0)) else {
            return;
        };
        let old_end = span.end;
        let start = shifts.partition_point(|s| s.end <= span.start);
        if start > 0 {
            shifts[start - 1].relocate(span);
        }
        let end = shifts.partition_point(|s| s.end <= old_end);
        if end > start {
            let s = shifts[end - 1];
            span.end = old_end - s.before.bytes + s.after.bytes;
        }
    }
}
impl Shift {
    pub(super) fn moved(self) -> Option<(u32, usize)> {
        (self.before != self.after).then_some((self.file.0, self.end))
    }
    pub(super) fn relocate(self, span: &mut Span) {
        let add = |value: usize, old: usize, new: usize| value.saturating_sub(old) + new;
        if span.start >= self.end {
            span.start = add(span.start, self.before.bytes, self.after.bytes);
            if span.line == self.before.lines + 1 {
                span.col = add(span.col, self.before.column, self.after.column);
            }
            span.line = add(span.line, self.before.lines, self.after.lines);
        }
        if span.end >= self.end {
            span.end = add(span.end, self.before.bytes, self.after.bytes);
        }
    }
}
pub(crate) fn rebase(from: Span, to: Span, location: &mut Span) {
    if from.file_id == location.file_id {
        let move_by = |value: usize, a: usize, b: usize| {
            if b >= a {
                value + (b - a)
            } else {
                value.saturating_sub(a - b)
            }
        };
        location.start = move_by(location.start, from.start, to.start);
        location.end = move_by(location.end, from.start, to.start);
        if location.line == from.line {
            location.col = move_by(location.col, from.col, to.col);
        }
        location.line = move_by(location.line, from.line, to.line);
    }
}

// Contract attributes precede the declaration token. Their offsets belong
// to this owner too, even though the parser excludes them from its span.
pub(super) fn move_owner(program: &Program, origin: Span, current: Span) -> Option<Program> {
    let contracts: &[_] = match &program.items[0] {
        Item::Function(f) => &f.effect_contracts,
        Item::Interface(i) => &i.methods[0].effect_contracts,
        Item::Class(c) => c
            .methods
            .first()
            .map_or(&[][..], |m| m.effect_contracts.as_slice()),
        _ => return None,
    };
    let first = contracts
        .iter()
        .fold(origin.start, |first, c| first.min(c.span.start));
    let extent = Span {
        start: first,
        ..origin
    };
    crate::compiler_db::syntax::move_program(program, &|mut location| {
        if extent.contains(location) {
            rebase(origin, current, &mut location);
        }
        Some(location)
    })
    .ok()
}

pub(super) struct Edit {
    pub(super) first_change: usize,
    pub(super) shift: Shift,
    pub(super) lowered: bool,
    pub(super) generics: Vec<String>,
    pub(super) added: HashMap<String, HashMap<String, Type>>,
    pub(super) retired: Vec<FunctionId>,
    pub(super) receivers: HashMap<String, super::templates::Receiver>,
    pub(super) foreign: Vec<super::templates::Foreign>,
    pub(super) abstract_rejected: bool,
    pub(super) source_imports: Option<std::collections::HashSet<String>>,
    pub(super) early: Option<Vec<crate::diagnostics::Diagnostic>>,
    pub(super) program: Program,
    owner: usize,
    pub(super) source: String,
    segment: Measure,
    local: Measure,
}
impl SourceIndex {
    pub(super) fn import(&self, name: &str) -> Option<&ImportDecl> {
        if crate::semantic::ids::has_internal_module_prefix(name) {
            return None;
        }
        self.imports.get(name)?.first()
    }
    pub(super) fn body_identity(&self, id: FunctionId) -> Option<BodyId> {
        Some(self.functions.get(*self.by_name.get(&id)?)?.1.block().id)
    }
    pub(super) fn declaration_at(&self, span: Span) -> Option<FunctionId> {
        let slot = self.positions.locate(span.start)?.checked_sub(1)?;
        let id = self.functions.get(slot)?.1.id();
        (self.span(id)? == span).then_some(id)
    }

    // Called only when capturing a provisional revision. All coordinates
    // still belong to the source from which the position tree was built.
    pub(super) fn site_owner(&self, span: Span) -> Option<FunctionId> {
        let next = self.positions.locate(span.start)?;
        if let Some(slot) = next.checked_sub(1)
            && let Some((_, owner)) = self.functions.get(slot)
            && owner.span().contains(span)
        {
            return Some(owner.id());
        }
        // Contract annotations precede the declaration's start token.
        let owner = &self.functions.get(next)?.1;
        let contracts = match owner {
            Callable::Free(f) => &f.effect_contracts,
            Callable::Default(_, m) => &m.effect_contracts,
            Callable::Method(_, m) => &m.effect_contracts,
            Callable::Constructor(..) => return None,
        };
        contracts
            .iter()
            .any(|c| c.span.contains(span))
            .then(|| owner.id())
    }

    pub(super) fn producer_order(&self, id: FunctionId) -> usize {
        self.by_name.get(&id).copied().unwrap_or(usize::MAX)
    }
    // Imports belong to the declaration before concrete expansion.
    pub(super) fn source_id(&self, edit: &Edit) -> FunctionId {
        self.functions[edit.owner].1.id()
    }
    pub(super) fn id(&self, edit: &Edit) -> FunctionId {
        super::instance_key(&edit.program.items[0]).0
    }
    #[cfg(test)]
    pub(super) fn new(source: String, program: &Program) -> Self {
        Self::capture(source, program, None)
    }
    fn constructors(
        ordered: &mut Vec<(usize, Callable)>,
        ordinal: usize,
        class: &ClassDecl,
        len: usize,
        mut templates: Option<&mut super::Templates>,
    ) {
        for ctor in &class.constructors {
            if ctor.span.end > len || !class.span.contains(ctor.span) {
                continue;
            }
            let mut c = crate::semantic::type_checker::generics::class_signature(class);
            c.methods.clear();
            c.fields.retain(|f| !f.is_static());
            if templates
                .as_mut()
                .is_some_and(|scope| scope.concrete_member(&c))
            {
                continue;
            }
            let ctor = c.constructors.remove(0);
            ordered.push((ordinal, Callable::Constructor(std::rc::Rc::new(c), ctor)));
        }
    }
    pub(super) fn capture(
        source: String,
        program: &Program,
        mut templates: Option<super::Templates>,
    ) -> Self {
        let mut ordered = Vec::with_capacity(program.items.len());
        let mut forwarders = HashMap::new();
        for (i, item) in program.items.iter().enumerate() {
            match item {
                Item::Function(f)
                    if f.type_params.is_empty()
                        && f.constant.is_none()
                        && f.rust_bridge.is_none()
                        && f.span.end <= source.len() =>
                {
                    let mut f = f.clone();
                    f.body.stmts = Vec::new();
                    if let Some(scope) = &mut templates
                        && !crate::semantic::ids::specialization_name(&f.name).is_empty()
                    {
                        // Expansion assigns final body keys after checking
                        // instances. Use the very shell written to the pack.
                        let name = crate::semantic::ids::source_name(&f.name);
                        scope
                            .active
                            .entry(name.clone())
                            .or_default()
                            .insert(f.name.clone(), f.clone());
                        if scope.source_template(&name).is_some() {
                            continue;
                        }
                    }
                    ordered.push((i, Callable::Free(f)));
                }
                Item::Interface(interface) if interface.instance_of.is_none() => {
                    let mut shell = interface.clone();
                    shell.template_checked = false;
                    let methods = std::mem::take(&mut shell.methods);
                    let receiver = std::rc::Rc::new(shell);
                    for mut m in methods {
                        if let Some(body) = &mut m.default_body
                            && m.span.end <= source.len()
                            && interface.span.contains(m.span)
                        {
                            body.stmts = Vec::new();
                            ordered.push((i, Callable::Default(std::rc::Rc::clone(&receiver), m)));
                        }
                    }
                }
                Item::Class(c)
                    if c.type_params.is_empty()
                        && (!c.methods.is_empty() || !c.constructors.is_empty()) =>
                {
                    Self::constructors(&mut ordered, i, c, source.len(), templates.as_mut());
                    let mut class = c.clone();
                    class.fields = Vec::new();
                    class.constructors = Vec::new();
                    let methods = std::mem::take(&mut class.methods);
                    let receiver = std::rc::Rc::new(class);
                    for mut m in methods {
                        if m.is_default_injected && m.span.file_id != c.span.file_id {
                            m.body.stmts.clear();
                            let declaration = Callable::Method(std::rc::Rc::clone(&receiver), m);
                            forwarders.insert(declaration.id(), declaration);
                            continue;
                        }
                        if !m.is_interface_default
                            && m.span.end <= source.len()
                            && c.span.contains(m.span)
                        {
                            m.body.stmts = Vec::new();
                            if let Some(scope) = &mut templates
                                && scope.concrete_method(&receiver, &m)
                            {
                                continue;
                            }
                            ordered.push((i, Callable::Method(std::rc::Rc::clone(&receiver), m)));
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(scope) = &templates {
            for template in scope.local_classes.values() {
                Self::constructors(
                    &mut ordered,
                    program.items.len(),
                    template,
                    source.len(),
                    None,
                );
                let mut class = template.as_ref().clone();
                let methods = std::mem::take(&mut class.methods);
                class.fields.clear();
                class.constructors.clear();
                let class = std::rc::Rc::new(class);
                for method in methods {
                    if template.span.contains(method.span) && method.span.end <= source.len() {
                        ordered
                            .push((program.items.len(), Callable::Method(class.clone(), method)));
                    }
                }
            }
            for template in scope.locals() {
                ordered.push((program.items.len(), Callable::Free(template.clone())));
            }
        }
        ordered.sort_by_key(|(_, function)| function.span().start);
        let functions = ordered.into_boxed_slice();
        let mut starts = vec![0];
        starts.extend(functions.iter().map(|(_, function)| function.span().start));
        starts.push(source.len());
        let positions = Positions::new(
            starts
                .windows(2)
                .map(|range| Measure::text(&source[range[0]..range[1]]))
                .collect(),
        );
        let mut imports: HashMap<String, Vec<ImportDecl>> = HashMap::new();
        let declared = templates
            .as_mut()
            .map(|t| std::mem::take(&mut t.source_imports));
        for import in declared.as_deref().unwrap_or(&program.imports) {
            let name = import
                .alias
                .as_deref()
                .unwrap_or_else(|| import.path.rsplit("::").next().expect("import segment"));
            imports
                .entry(name.to_owned())
                .or_insert_with(|| Vec::with_capacity(1))
                .push(import.clone());
        }
        let mut by_name: HashMap<_, _> = functions
            .iter()
            .enumerate()
            .map(|(index, (_, function))| (function.id(), index))
            .collect();
        let mut inferred_signatures = false;
        for (slot, (_, declaration)) in functions.iter().enumerate() {
            inferred_signatures |= matches!(declaration, Callable::Free(f) if f.inferred_array());
            if let Callable::Default(i, m) = declaration {
                // Effects selectors use the source spelling, while readers use the synthetic body.
                by_name.insert(FunctionId::method(TypeId::local(&i.name), &m.name), slot);
            }
            if let Some(peers) = templates
                .as_ref()
                .and_then(|scope| scope.methods.get(&declaration.id()))
            {
                for &id in peers.keys() {
                    by_name.insert(id, slot);
                }
            }
            if let Callable::Method(c, m) = declaration
                && !crate::semantic::ids::specialization_name(&c.name).is_empty()
            {
                by_name.insert(
                    FunctionId::method(
                        TypeId::local(crate::semantic::ids::source_name(&c.name)),
                        &m.name,
                    ),
                    slot,
                );
            }
            if let Callable::Free(f) = declaration
                && !f.type_params.is_empty()
                && let Some(active) = templates
                    .as_ref()
                    .and_then(|scope| scope.active.get(&f.name))
            {
                for concrete in active.keys() {
                    by_name.insert(FunctionId::free(concrete), slot);
                }
            }
            if let Callable::Free(f) = declaration
                && !crate::semantic::ids::specialization_name(&f.name).is_empty()
            {
                by_name.insert(
                    FunctionId::free(crate::semantic::ids::source_name(&f.name)),
                    slot,
                );
            }
        }
        Self {
            source,
            inferred_signatures,
            functions,
            forwarders,
            positions,
            proof_ends: Vec::new(),
            imports,
            templates: templates.map(Box::new),
            by_name,
            captured: HashMap::new(),
            method_type_params: None,
        }
    }

    pub(super) fn index_proof_positions(&mut self, global: bool) {
        if !global
            && !self
                .functions
                .iter()
                .any(|(_, item)| !matches!(item, Callable::Free(..)))
        {
            return;
        }
        let mut cursor = 0;
        let mut prefix = Measure::default();
        for (_, function) in &self.functions {
            let end = function.span().end;
            if end < cursor {
                self.proof_ends.push((prefix, Measure::default()));
                continue;
            }
            let start = function.span().start.max(cursor);
            let local = Measure::text(&self.source[start..end]);
            prefix = prefix
                .then(Measure::text(&self.source[cursor..start]))
                .then(local);
            self.proof_ends.push((prefix, local));
            cursor = end;
        }
    }

    pub(super) fn relocate_proof(&self, location: &mut Span) {
        // A declaration label can enclose the changed method. Its start
        // and end therefore need independent prefix deltas.
        let file = location.file_id;
        let position = |byte: usize| {
            let count = self
                .proof_ends
                .partition_point(|(prefix, _)| prefix.bytes <= byte);
            if count == 0 {
                return None;
            }
            let (before, local) = self.proof_ends[count - 1];
            let after = self.positions.prefix(count).then(local);
            Some(Shift {
                file,
                end: before.bytes,
                before,
                after,
            })
        };
        let old_end = location.end;
        if let Some(shift) = position(location.start) {
            shift.relocate(location);
        }
        if let Some(shift) = position(old_end) {
            location.end = old_end - shift.before.bytes + shift.after.bytes;
        }
    }

    pub(super) fn has_imports(&self) -> bool {
        !self.imports.is_empty()
    }

    pub(super) fn has_contract(&self, id: FunctionId) -> bool {
        !self.contracts(id).is_empty()
    }

    pub(super) fn contracts(&self, id: FunctionId) -> &[EffectContract] {
        let Some(&slot) = self.by_name.get(&id) else {
            return &[];
        };
        match &self.functions[slot].1 {
            Callable::Free(f) if f.type_params.is_empty() => &f.effect_contracts,
            Callable::Method(c, m) if c.type_params.is_empty() => &m.effect_contracts,
            Callable::Default(i, m) if i.type_params.is_empty() => &m.effect_contracts,
            _ => &[],
        }
    }

    /// Where the declaration of a callable was when this unit was captured.
    /// An instance belongs to its source declaration.
    pub(super) fn captured(&self, id: FunctionId) -> Option<Span> {
        let slot = self
            .by_name
            .get(&id)
            .or_else(|| self.by_name.get(&super::templates::source_id(id)))?;
        let span = self.captured.get(slot).copied();
        Some(span.unwrap_or_else(|| self.functions[*slot].1.span()))
    }

    pub(super) fn anchor(&self, id: FunctionId) -> Option<Span> {
        Some(self.functions.get(*self.by_name.get(&id)?)?.1.span())
    }

    pub(super) fn span(&self, id: crate::semantic::ids::FunctionId) -> Option<Span> {
        let owner = *self.by_name.get(&id)?;
        let declaration = &self.functions[owner].1;
        let start = self.positions.prefix(owner + 1);
        Some(Span {
            start: start.bytes,
            end: start.bytes + declaration.span().end - declaration.span().start,
            line: start.lines + 1,
            col: start.column + 1,
            ..declaration.span()
        })
    }

    pub(super) fn text(&self, id: crate::semantic::ids::FunctionId) -> Option<&str> {
        let owner = *self.by_name.get(&id)?;
        let declaration = &self.functions[owner].1;
        let start = self.positions.prefix(owner + 1).bytes;
        self.source
            .get(start..start + declaration.span().end - declaration.span().start)
    }

    pub(super) fn rebase(
        &self,
        id: crate::semantic::ids::FunctionId,
        from: Span,
        location: &mut Span,
    ) {
        if let Some(to) = self.span(id) {
            rebase(from, to, location);
        }
    }

    pub(super) fn forwarder(&self, id: FunctionId) -> Option<Program> {
        Some(self.forwarders.get(&id)?.shell())
    }

    pub(super) fn retained_shell(&self, id: FunctionId) -> Option<Program> {
        let mut program =
            if let Some(method) = self.templates.as_ref().and_then(|scope| scope.method(id)) {
                Program::single_item(Item::Class(method.clone()))
            } else if let Some(shell) = self.templates.as_ref().and_then(|scope| scope.shell(id)) {
                Program::single_function(shell.clone())
            } else {
                self.functions.get(*self.by_name.get(&id)?)?.1.shell()
            };
        if !self.imports.is_empty() {
            let tokens =
                Lexer::with_file_id(self.text(id)?, super::callable_block(&program).span.file_id)
                    .tokenize()
                    .ok()?;
            let names: HashSet<_> = tokens
                .iter()
                .filter_map(|token| match &token.kind {
                    TokenKind::Ident(name) => Some(name),
                    _ => None,
                })
                .collect();
            program.imports = names
                .into_iter()
                .filter_map(|name| self.imports.get(name))
                .flatten()
                .cloned()
                .collect();
            program.imports.sort_by_key(|i| i.span.start);
        }
        Some(program)
    }

    // A plan needs only a declaration identity. Do not parse speculative
    // bodies or allocate a batch of edits on the single serving thread.
    // The producer and normal import path still validate the actual syntax.
    pub(super) fn publication_target(&self, source: &str) -> Option<(usize, &str)> {
        self.single_target(source, || {
            crate::compiler_db::captured::PublicationReads::check().ok()
        })
    }

    fn single_target(
        &self,
        source: &str,
        mut checkpoint: impl FnMut() -> Option<()>,
    ) -> Option<(usize, &str)> {
        use super::transfer::DECLARATION_LIMIT;
        const CHUNK: usize = 16 * 1024;
        checkpoint()?;
        if self.source.len().abs_diff(source.len()) > DECLARATION_LIMIT {
            return None;
        }
        let original = self.source.as_bytes();
        let next = source.as_bytes();
        let mut first = 0;
        for (a, b) in original.chunks(CHUNK).zip(next.chunks(CHUNK)) {
            checkpoint()?;
            if a != b {
                first += a.iter().zip(b).take_while(|(x, y)| x == y).count();
                break;
            }
            first += a.len();
        }
        let slot = self.positions.locate(first)?;
        let (ordinal, Callable::Free(function)) = self.functions.get(slot.checked_sub(1)?)? else {
            return None;
        };
        if !function.type_params.is_empty() {
            return None;
        }
        let start = self.positions.prefix(slot).bytes;
        let old_len = function.span.end.checked_sub(function.span.start)?;
        let body = start + function.body.span.start.checked_sub(function.span.start)?;
        let old_end = start + old_len;
        let end = source
            .len()
            .checked_sub(original.len().checked_sub(old_end)?)?;
        if first <= body
            || first >= old_end
            || first >= end
            || old_len > DECLARATION_LIMIT
            || end.checked_sub(start)? > DECLARATION_LIMIT
        {
            return None;
        }
        // The first mismatch fixes the only possible owner. Any further
        // difference outside it rules out a single-record transfer.
        for (a, b) in original[old_end..]
            .chunks(CHUNK)
            .zip(next[end..].chunks(CHUNK))
        {
            checkpoint()?;
            if a != b {
                return None;
            }
        }
        checkpoint()?;
        let block = source.get(body..end)?;
        if Lexer::new(block).block_end()? != block.len() {
            return None;
        }
        checkpoint()?;
        Some((*ordinal, &function.name))
    }

    #[cfg(test)]
    pub(super) fn edit(&self, source: String) -> Option<Edit> {
        let mut edits = self.edits(source)?;
        (edits.len() == 1).then(|| edits.pop().expect("one replacement"))
    }

    // Match unchanged text between changed declarations. Skip a replacement
    // by its lexed closing brace so braces inside strings, interpolations or
    // comments cannot desynchronize the two cursors. No unchanged owner is
    // parsed. Shifts are cumulative in the original source coordinates.
    #[cfg(test)]
    pub(super) fn edits(&self, source: String) -> Option<Vec<Edit>> {
        self.edits_including(source, &[])
    }

    // Merge outstanding proof owners with the changed intervals in one
    // source pass. A retried declaration uses the same parser, body id,
    // candidate coordinates and dependency propagation as a changed one.
    pub(super) fn edits_including(
        &self,
        source: String,
        required: &[FunctionId],
    ) -> Option<Vec<Edit>> {
        // Even an unrelated body can add the first call or remove the last
        // witness for a signature. Reparse this unit before reusing shells.
        if self.inferred_signatures && source != self.source {
            return None;
        }
        let mut slots = required
            .iter()
            .map(|id| self.by_name.get(id).copied())
            .collect::<Option<Vec<_>>>()?;
        slots.sort_unstable();
        slots.dedup();
        let mut slots = slots.into_iter().peekable();
        let mut edits = Vec::new();
        let mut cursor = 0;
        let mut prefix = Measure::default();
        loop {
            let before = self.source.as_bytes().get(cursor..)?;
            let after = source.as_bytes().get(prefix.bytes..)?;
            let limit = if let Some(&index) = slots.peek() {
                let f = &self.functions[index].1;
                self.positions.prefix(index + 1).bytes + (f.block().span.start - f.span().start) + 1
                    - cursor
            } else {
                before.len()
            };
            let equal = before
                .iter()
                .zip(after)
                .take(limit)
                .take_while(|(a, b)| a == b)
                .count();
            if equal == before.len() && equal == after.len() && slots.peek().is_none() {
                break;
            }
            let first = cursor + equal;
            let slot = self.positions.locate(first)?;
            let owner = slot.checked_sub(1)?;
            if slots.peek() == Some(&owner) {
                slots.next();
            }
            let old = &self.functions.get(owner)?.1;
            let start = self.positions.prefix(slot);
            let body = old.block().span.start.checked_sub(old.span().start)?;
            let old_end = start.bytes + old.span().end - old.span().start;
            if first <= start.bytes + body || first >= old_end {
                return None;
            }
            let new_start = prefix.bytes + start.bytes.checked_sub(cursor)?;
            let origin = if cursor == 0 {
                start
            } else {
                prefix.then(Measure::text(source.get(prefix.bytes..new_start)?))
            };
            let tail = source.get(new_start + body..)?;
            // A common suffix beyond this body certifies a single final
            // replacement without a second lexical pass over that body.
            let remaining = self.source.len() - old_end;
            let last = slots.peek().is_none()
                && cursor == 0
                && source
                    .as_bytes()
                    .ends_with(&self.source.as_bytes()[old_end - 1..]);
            let end = if last {
                source.len() - remaining
            } else {
                new_start + body + Lexer::new(tail).block_end()?
            };
            let text = source.get(new_start..end)?;
            let (program, generics) = self.parse_owner(owner, origin, end, text)?;
            let lowered = !matches!(old, Callable::Free(..)) || !generics.is_empty();
            let local = Measure::text(text);
            let segment = local.then(Measure::text(
                self.source
                    .get(old_end..self.positions.prefix(slot + 1).bytes)?,
            ));
            prefix = origin.then(local);
            let shift = Shift {
                file: old.span().file_id,
                end: old_end,
                before: start.then(Measure::text(self.source.get(start.bytes..old_end)?)),
                after: prefix,
            };
            cursor = old_end;
            edits.push(Edit {
                // Value sites use candidate coordinates. A preceding edit
                // may have moved every lambda, including unchanged ones.
                first_change: if origin == start { first } else { new_start },
                lowered,
                generics,
                added: HashMap::new(),
                retired: Vec::new(),
                receivers: HashMap::new(),
                early: None,
                foreign: Vec::new(),
                abstract_rejected: false,
                source_imports: None,
                shift,
                program,
                owner,
                source: String::new(),
                segment,
                local,
            });
            if last {
                break;
            }
        }
        edits.first_mut()?.source = source;
        Some(edits)
    }

    // The declaration shell, including its receiver, is the stable identity.
    // The entire block is fresh syntax. No expression or binding is matched
    // against the previous parse, even for an already expanded declaration.
    fn parse_owner(
        &self,
        slot: usize,
        start: Measure,
        end: usize,
        text: &str,
    ) -> Option<(Program, Vec<String>)> {
        let owner = &self.functions[slot].1;
        let origin = owner.span();
        let mut current = self.span(owner.id())?;
        current.start = start.bytes;
        current.line = start.lines + 1;
        current.col = start.column + 1;
        current.end = end;
        let body_start = owner.block().span.start.checked_sub(origin.start)?;
        let mut tokens = Lexer::with_file_id(text, origin.file_id).tokenize().ok()?;
        let first = tokens.iter().position(|t| t.span.start == body_start)?;
        let mut names = HashSet::new();
        for t in &mut tokens {
            if let TokenKind::Ident(name) = &t.kind {
                names.insert(name.clone());
            }
            t.span.start += start.bytes;
            t.span.end += start.bytes;
            if t.span.line == 1 {
                t.span.col += start.column;
            }
            t.span.line += start.lines;
        }
        if let Some(methods) = &self.method_type_params
            && names.iter().any(|name| methods.contains(name))
        {
            return None;
        }
        let generics = self
            .templates
            .as_ref()
            .map(|scope| scope.used(&tokens, &names))
            .unwrap_or_default();
        let (mut block, uses) = Parser::new(tokens.split_off(first)).checked_callable_block()?;
        if block.span.end != end {
            return None;
        }
        block.id = owner.block().id;
        let mut program = move_owner(&owner.shell(), origin, current)?;
        match &mut program.items[0] {
            Item::Function(f) => {
                f.span = current;
                f.body = block;
            }
            Item::Interface(i) => {
                self.relocate_proof(&mut i.span);
                i.span.end = i
                    .span
                    .end
                    .checked_add_signed(end as isize - self.span(owner.id())?.end as isize)?;
                i.methods[0].span = current;
                i.methods[0].default_body = Some(block);
            }
            Item::Class(c) => {
                let mut last = c.span;
                last.start = last.end;
                self.relocate_proof(&mut last);
                self.relocate_proof(&mut c.span);
                c.span.end = last
                    .end
                    .checked_add_signed(end as isize - self.span(owner.id())?.end as isize)?;
                let (span, body) = c.member_mut();
                *span = current;
                *body = block;
            }
            _ => return None,
        }
        // Each source interval owns its active concrete declarations.
        if let Item::Class(c) = &program.items[0]
            && let Some(peers) = self
                .templates
                .as_ref()
                .and_then(|t| t.methods.get(&owner.id()))
        {
            let block = c.member().2;
            program.items = peers
                .values()
                .map(|shell| {
                    let mut peer = shell.clone();
                    peer.span = c.span;
                    let (span, body) = peer.member_mut();
                    *span = current;
                    *body = Block {
                        id: body.id,
                        ..block.clone()
                    };
                    Item::Class(peer)
                })
                .collect();
        }
        if let Item::Function(f) = &program.items[0]
            && let Some(scope) = &self.templates
        {
            let name = crate::semantic::ids::source_name(&f.name);
            if let Some(active) = scope.active.get(&name) {
                let block = f.body.clone();
                program.items = active
                    .values()
                    .rev()
                    .map(|shell| {
                        let mut peer = shell.clone();
                        peer.span = current;
                        peer.effect_contracts.clone_from(&f.effect_contracts);
                        peer.body = Block {
                            id: shell.body.id,
                            ..block.clone()
                        };
                        Item::Function(peer)
                    })
                    .collect();
            }
        }
        program.type_uses = uses;
        program.imports = names
            .into_iter()
            .filter_map(|name| self.imports.get(&name))
            .flatten()
            .cloned()
            .collect();
        program.imports.sort_by_key(|i| i.span.start);
        Some((program, generics))
    }

    // Restore the original binder, before substituting any concrete peer.
    // The candidate block already has current source coordinates.
    pub(super) fn declaration(&self, id: FunctionId, item: &Item) -> Option<Item> {
        let owner = &self.functions[*self.by_name.get(&id)?].1;
        let mut shell = move_owner(&owner.shell(), owner.span(), super::callable_span(item))?
            .items
            .pop()?;
        match (&mut shell, item) {
            (Item::Function(f), Item::Function(current)) => {
                f.body = current.body.clone();
                f.span = current.span;
            }
            (Item::Class(c), Item::Class(current)) => {
                let (_, span, body) = current.member();
                c.span = current.span;
                let (s, b) = c.member_mut();
                *s = span;
                *b = body.clone();
            }
            (Item::Interface(_), Item::Interface(current)) => {
                return Some(Item::Interface(current.clone()));
            }
            _ => return None,
        }
        Some(shell)
    }

    pub(super) fn demand(
        &self,
        id: FunctionId,
        shift: Option<Shift>,
    ) -> Option<(Program, Vec<String>)> {
        let slot = *self.by_name.get(&id)?;
        let span = self.span(id)?;
        let (program, names) = self.parse_owner(
            slot,
            self.positions.prefix(slot + 1),
            span.end,
            self.text(id)?,
        )?;
        let mut new = span;
        if let Some(shift) = shift {
            shift.relocate(&mut new);
        }
        Some((move_owner(&program, span, new)?, names))
    }
    pub(super) fn update_instances(
        &mut self,
        items: &[Item],
        mut added: HashMap<String, HashMap<String, Type>>,
        receivers: HashMap<String, super::templates::Receiver>,
        retired: &[FunctionId],
    ) {
        if let Some(scope) = &mut self.templates {
            for &id in retired {
                scope.remove(id);
                self.by_name.remove(&id);
            }
            scope.receivers.extend(receivers);
            for item in items {
                if let Item::Class(c) = item
                    && c.type_params.is_empty()
                    && scope.concrete_member(c)
                {
                    let id = super::instance_key(item).0;
                    if let Some(&slot) = self.by_name.get(&super::templates::source_id(id)) {
                        self.by_name.insert(id, slot);
                    }
                }
                if let Item::Function(f) = item
                    && let Some(args) = added.remove(&f.name)
                {
                    let source = FunctionId::free(crate::semantic::ids::source_name(&f.name));
                    if let Some(&slot) = self.by_name.get(&source) {
                        self.by_name.insert(FunctionId::free(&f.name), slot);
                    }
                    scope.insert(f, args);
                }
            }
        }
    }
    pub(super) fn accept(&mut self, edit: Edit) {
        self.update_instances(
            &edit.program.items,
            edit.added,
            edit.receivers,
            &edit.retired,
        );
        let declaration = &mut self.functions[edit.owner].1;
        self.captured
            .entry(edit.owner)
            .or_insert_with(|| declaration.span());
        match (declaration, edit.program.items.into_iter().next()) {
            (Callable::Free(old), Some(Item::Function(mut f))) => {
                if old.type_params.is_empty() {
                    f.body.stmts = Vec::new();
                    *old = f;
                } else {
                    old.span = f.span;
                    old.effect_contracts = f.effect_contracts;
                    old.body.span = f.body.span;
                }
            }
            (Callable::Default(_, old), Some(Item::Interface(mut i))) => {
                *old = i.methods.pop().expect("edited default");
                old.default_body.as_mut().expect("default body").stmts = Vec::new();
            }
            (Callable::Constructor(_, old), Some(Item::Class(c))) => {
                old.span = c.member().1;
                old.body.span = c.member().2.span;
            }
            (Callable::Method(class, old), Some(Item::Class(mut c))) => {
                if !class.type_params.is_empty() {
                    old.span = c.methods[0].span;
                    old.body.span = c.methods[0].body.span;
                } else {
                    let mut method = c.methods.pop().expect("edited method");
                    method.body.stmts = Vec::new();
                    *old = method;
                }
            }
            _ => unreachable!("edited declaration changed kind"),
        }
        if let Some((_, local)) = self.proof_ends.get_mut(edit.owner) {
            *local = edit.local;
        }
        self.positions.replace(edit.owner + 1, edit.segment);
        self.source = edit.source;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(source: &str) -> Program {
        let (program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        program
    }
    #[test]
    fn publication_target_stops_at_changed_boundaries_without_parsing_a_batch() {
        use crate::compiler_db::captured::PublicationReads;
        let original = "fn first(){println(1);}fn second(){println(2);}fn main(){}";
        let index = SourceIndex::new(original.into(), &parse(original));
        let single = original.replace("println(1)", "println(123)");
        assert_eq!(index.publication_target(&single), Some((0, "first")));
        assert_eq!(
            index.publication_target(&original.replace("2", "22")),
            Some((1, "second"))
        );
        assert!(index.publication_target(original).is_none());
        assert!(
            index
                .publication_target(&single.replace("println(2)", "println(3)"))
                .is_none()
        );
        assert!(
            index
                .publication_target(&original.replace("first", "renamed"))
                .is_none()
        );
        assert!(
            index
                .publication_target(&original.replace("println(1);", "}fn extra(){"))
                .is_none()
        );
        for size in [128, 16384, 65536, 131072] {
            let candidate = original.replace(
                "println(1);",
                &format!("// {}\nprintln(1);", "a".repeat(size)),
            );
            assert_eq!(index.publication_target(&candidate).is_some(), size < 65536);
        }
        let _expired = PublicationReads::enter(std::time::Instant::now());
        assert!(index.publication_target(&single).is_none());
    }

    #[test]
    fn publication_target_bounds_work_on_multiple_edits_and_interrupts_long_suffixes() {
        for count in [64, 1024, 4096] {
            let original = (0..count)
                .map(|n| format!("fn body_{n}(){{println(1);}}"))
                .collect::<String>();
            let index = SourceIndex::new(original.clone(), &parse(&original));
            let mut steps = 0;
            let all = original.replace("println(1)", "println(2)");
            let result = index.single_target(&all, || {
                steps += 1;
                Some(())
            });
            // Entry, first differing chunk, first suffix chunk. No lexer.
            assert!(result.is_none());
            assert_eq!(steps, 3);
            let one = original.replacen("println(1)", "println(2)", 1);
            assert_eq!(index.publication_target(&one), Some((0, "body_0")));
            if count == 4096 {
                let mut steps = 0;
                let interrupted = index.single_target(&one, || {
                    steps += 1;
                    (steps < 4).then_some(())
                });
                assert!(interrupted.is_none());
                assert_eq!(steps, 4);
            }
        }
    }

    #[test]
    fn source_owner_index_tracks_length_lines_and_unicode_without_relocating_neighbors() {
        let original = "// 🌳\npub fn a() -> i64 { return 1; } pub fn b() -> i64 { return 2; }\nfn main() {}\n";
        let mut index = SourceIndex::new(original.into(), &parse(original));
        for source in [
            original.replace("return 1;", "\n    let text = \"🌳\";\n    return 100;\n"),
            original.replace("return 2;", "\n return 200;\n"),
            original.to_owned(),
        ] {
            // Apply independent edits, including a second owner after a shift.
            let next = if source == original {
                source
            } else if index.source.contains("return 100") {
                index.source.replace("return 2;", "\n return 200;\n")
            } else {
                source
            };
            let expected = parse(&next);
            let edits = index.edits(next.clone()).expect("body replacements");
            assert_eq!(edits.len(), if next == original { 2 } else { 1 });
            for edit in edits {
                let Item::Function(actual) = &edit.program.items[0] else {
                    unreachable!()
                };
                let expected = expected
                    .items
                    .iter()
                    .find_map(|item| match item {
                        Item::Function(f) if f.name == actual.name => Some(f),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(
                    crate::compiler_db::syntax::without_ids(actual),
                    crate::compiler_db::syntax::without_ids(expected)
                );
                index.accept(edit);
            }
            index.source = next;
        }
        assert!(
            index
                .edit(index.source.replace("fn a", "fn renamed"))
                .is_none()
        );
        assert!(
            index
                .edit(
                    index
                        .source
                        .replace("return 1;", "return true; } fn injected() {")
                )
                .is_none()
        );
    }
}
