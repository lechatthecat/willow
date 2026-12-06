//! Lexical query regions. Entry facts are persistent source-order snapshots.
use super::*;
use std::collections::BTreeSet;

#[derive(Clone, Default)]
struct Entry {
    roots: im::HashMap<String, Root>,
    lengths: im::HashMap<Root, usize>,
    escaped: im::HashSet<Root>,
    captured: im::HashSet<String>,
    loops: im::Vector<Span>,
}
struct Pending<'a> {
    block: &'a Block,
    kind: &'static str,
    restrictions: Vec<Reason>,
    entry: Entry,
}
impl Builder<'_, '_> {
    fn entry(&self) -> Entry {
        Entry {
            roots: self.roots.clone(),
            lengths: self.array_lengths.clone(),
            escaped: self.escaped_roots.clone(),
            captured: self.captured_bindings.clone(),
            loops: self.active_loops.clone(),
        }
    }
    fn enter(&mut self, entry: Entry) {
        self.roots = entry.roots;
        self.array_lengths = entry.lengths;
        self.escaped_roots = entry.escaped;
        self.captured_bindings = entry.captured;
        self.active_loops = entry.loops;
    }
    pub(super) fn loop_rebound(&self, symbol: &crate::ai::symbols::Symbol) -> bool {
        let Some(at) = &symbol.location else {
            return false;
        };
        // Find the outermost loop whose entry precedes neither this declaration
        // nor a fresh per-iteration initialization. Inner loops still matter.
        let mut lo = 0;
        let mut hi = self.active_loops.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.active_loops[mid].start <= at.start {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        self.active_loops.get(lo).is_some_and(|span| {
            self.loop_writes
                .get(&symbol.id)
                .is_some_and(|writes| writes.range(span.start..span.end).next().is_some())
        })
    }
    fn scope_escape(&mut self, op: &RawOperation) -> bool {
        let outstanding = op
            .rewrite
            .as_ref()
            .is_some_and(|s| s.spawn.is_some() && !s.immediate);
        let mut retains = false;
        for call in &op.calls {
            if outstanding
                || !self
                    .index
                    .nonretaining_targets
                    .contains(call.target.as_str())
            {
                retains = true;
                for root in &call.arguments {
                    if matches!(root, Root::Unknown) {
                        self.invalidate_roots();
                    } else if root.private() {
                        self.escaped_roots.insert(root.owner().clone());
                    }
                }
            }
        }
        retains
    }
    // One bounded flat pass indexes effects that can arrive via a loop backedge.
    // No loop recursively summarizes all its descendants; interval queries share
    // these sorted source events across every enclosing loop.
    fn loop_events(&mut self, root: &Block) -> BTreeSet<usize> {
        self.enter(Entry::default());
        let mut hazards = BTreeSet::new();
        let mut pending = vec![root];
        while let Some(block) = pending.pop() {
            for stmt in &block.stmts {
                if self.statements >= OP_LIMIT || self.expressions >= EXPR_LIMIT {
                    self.budget_exhausted = true;
                    return hazards;
                }
                if matches!(
                    stmt,
                    Stmt::If(_) | Stmt::For(_) | Stmt::While(_) | Stmt::Lock(_)
                ) {
                    self.statements += 1;
                    self.work.statements += 1;
                }
                let mut op = self.empty(stmt.span(), 0);
                match stmt {
                    Stmt::If(s) => {
                        self.expression(&mut op, &s.cond);
                        pending.push(&s.then_block);
                        if let Some(b) = &s.else_block {
                            pending.push(b);
                        }
                    }
                    Stmt::For(s) => {
                        self.expression(&mut op, &s.iterable);
                        pending.push(&s.body);
                    }
                    Stmt::While(s) => {
                        self.expression(&mut op, &s.cond);
                        pending.push(&s.body);
                    }
                    Stmt::Lock(s) => {
                        hazards.insert(s.span.start);
                        pending.push(&s.body);
                    }
                    _ => {
                        op = self.statement(stmt, 0);
                    }
                }
                if matches!(stmt, Stmt::Assign(_)) {
                    for a in &op.value.footprint.writes {
                        self.loop_writes
                            .entry(a.memory.clone())
                            .or_default()
                            .insert(stmt.span().start);
                    }
                }
                if self.scope_escape(&op) || !op.value.footprint.complete {
                    hazards.insert(stmt.span().start);
                }
                if matches!(stmt, Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_)) {
                    break;
                }
            }
        }
        hazards
    }
    pub(super) fn scopes(&mut self, root: &Block) -> Vec<Scope> {
        if !root.stmts.iter().any(|s| {
            matches!(
                s,
                Stmt::If(_) | Stmt::For(_) | Stmt::While(_) | Stmt::Lock(_)
            )
        }) {
            return Vec::new();
        }
        let before = (self.work.statements, self.work.expressions);
        self.scope_mode = true;
        self.statements = 0;
        self.expressions = 0;
        self.budget_exhausted = false;
        let hazards = if contains_loop(root) {
            self.loop_events(root)
        } else {
            BTreeSet::new()
        };
        let exhausted = self.budget_exhausted;
        self.statements = 0;
        self.expressions = 0;
        let mut pending = vec![Pending {
            block: root,
            kind: "function",
            restrictions: vec![],
            entry: Entry::default(),
        }];
        let mut result = Vec::new();
        while let Some(item) = pending.pop() {
            if self.statements >= OP_LIMIT || self.expressions >= EXPR_LIMIT {
                self.budget_exhausted = true;
                break;
            }
            self.enter(item.entry);
            let mut context = item.restrictions.clone();
            let mut children = Vec::new();
            let mut operations = Vec::new();
            for stmt in item.block.stmts.iter().take(OP_LIMIT) {
                self.scope_children(stmt, &context, &hazards, &mut children);
                let mut op = self.statement(stmt, operations.len());
                self.scope_escape(&op);
                op.value.reasons.extend(item.restrictions.iter().cloned());
                operations.push(op);
                if matches!(stmt, Stmt::Defer(_))
                    && !context.iter().any(|r| r.code == "rewrite.cleanup")
                {
                    context.push(Reason::new(
                        "rewrite.cleanup",
                        Certainty::Policy,
                        location(self.path, stmt.span()),
                    ));
                }
                if matches!(stmt, Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_)) {
                    break;
                }
            }
            self.budget_exhausted |= item.block.stmts.len() > OP_LIMIT;
            if item.kind != "function" {
                let mut maps = self.map_sites(item.block);
                for site in &mut maps {
                    site.operation
                        .value
                        .reasons
                        .extend(item.restrictions.iter().cloned());
                }
                result.push(Scope {
                    kind: item.kind,
                    restrictions: item.restrictions,
                    body: Body {
                        maps,
                        operations,
                        nonretaining: false,
                        location: location(self.path, item.block.span),
                        scalar_result: false,
                        exhausted: false,
                        total_statements: item.block.stmts.len(),
                        selectable: true,
                        effects: vec![],
                        inherited_contracts: false,
                    },
                });
            }
            pending.extend(children.into_iter().rev());
        }
        if exhausted || self.budget_exhausted || !pending.is_empty() {
            for scope in &mut result {
                scope.body.exhausted = true;
            }
        }
        self.work.scoped_statements += self.work.statements - before.0;
        self.work.scoped_expressions += self.work.expressions - before.1;
        self.scope_mode = false;
        result
    }
    fn scope_children<'c>(
        &mut self,
        stmt: &'c Stmt,
        context: &[Reason],
        hazards: &BTreeSet<usize>,
        children: &mut Vec<Pending<'c>>,
    ) {
        let mut add = |this: &mut Self, block, kind, restrictions: Vec<Reason>, repeated: bool| {
            let mut entry = this.entry();
            if repeated {
                let span = stmt.span();
                entry.loops.push_back(span);
                if hazards.range(span.start..span.end).next().is_some() {
                    entry.roots = im::HashMap::new();
                    entry.lengths = im::HashMap::new();
                } else if this
                    .array_mutations
                    .range(span.start..span.end)
                    .next()
                    .is_some()
                {
                    entry.lengths = im::HashMap::new();
                }
            }
            children.push(Pending {
                block,
                kind,
                restrictions,
                entry,
            });
        };
        let mut condition = self.empty(stmt.span(), 0);
        match stmt {
            Stmt::If(s) => {
                self.expression(&mut condition, &s.cond);
                self.scope_escape(&condition);
                if !condition.value.footprint.complete {
                    self.invalidate_roots();
                }
                add(self, &s.then_block, "branch_then", context.to_vec(), false);
                if let Some(b) = &s.else_block {
                    add(self, b, "branch_else", context.to_vec(), false);
                }
            }
            Stmt::For(s) => {
                self.expression(&mut condition, &s.iterable);
                self.scope_escape(&condition);
                if !condition.value.footprint.complete {
                    self.invalidate_roots();
                }
                add(self, &s.body, "loop_body", context.to_vec(), true);
            }
            Stmt::While(s) => {
                self.expression(&mut condition, &s.cond);
                self.scope_escape(&condition);
                if !condition.value.footprint.complete {
                    self.invalidate_roots();
                }
                add(self, &s.body, "loop_body", context.to_vec(), true);
            }
            Stmt::Lock(s) => {
                let mut locked = context.to_vec();
                if !locked.iter().any(|r| r.code == "rewrite.lock") {
                    locked.push(Reason::new(
                        "rewrite.lock",
                        Certainty::Policy,
                        location(self.path, s.span),
                    ));
                }
                add(self, &s.body, "lock_body", locked, false);
            }
            _ => {}
        }
    }
}

fn contains_loop(root: &Block) -> bool {
    let mut blocks = vec![root];
    let mut visited = 0;
    while let Some(block) = blocks.pop() {
        for stmt in &block.stmts {
            visited += 1;
            if visited >= OP_LIMIT {
                return true;
            }
            match stmt {
                Stmt::For(_) | Stmt::While(_) => return true,
                Stmt::If(s) => {
                    blocks.push(&s.then_block);
                    if let Some(b) = &s.else_block {
                        blocks.push(b);
                    }
                }
                Stmt::Lock(s) => blocks.push(&s.body),
                _ => {}
            }
        }
    }
    false
}
