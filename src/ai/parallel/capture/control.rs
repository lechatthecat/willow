//! Union structured effects without unrolling loops or copying ancestor facts.
use super::*;

type Blocks<'a> = Vec<(std::slice::Iter<'a, Stmt>, bool)>;

impl Builder<'_, '_> {
    pub(super) fn prepare_loops(&mut self, block: &Block) {
        if self.checked.is_none() || !scopes::contains_loop(block) {
            return;
        }
        // One flat pass indexes backedge writes/escapes for both summary and
        // lexical-scope capture. Preserve the function's entry and budgets.
        let roots = self.roots.clone();
        let lengths = self.array_lengths.clone();
        let escaped = self.escaped_roots.clone();
        let captured = self.captured_bindings.clone();
        // The index is lexical-scope work with its own budget, accounted
        // like `scopes` so the summary capture keeps its separate bound.
        let before = (self.work.statements, self.work.expressions);
        self.scope_mode = true;
        self.loop_hazards = self.loop_events(block);
        self.scope_mode = false;
        self.work.scoped_statements += self.work.statements - before.0;
        self.work.scoped_expressions += self.work.expressions - before.1;
        self.statements = 0;
        self.expressions = 0;
        self.roots = roots;
        self.array_lengths = lengths;
        self.escaped_roots = escaped;
        self.captured_bindings = captured;
    }

    pub(super) fn structured(&mut self, op: &mut RawOperation, root: &Stmt, ordinal: usize) {
        let previous = std::mem::replace(&mut self.conditional, true);
        let mut blocks = Vec::new();
        self.control_blocks(op, root, &mut blocks);
        self.walk_blocks(op, &mut blocks, ordinal);
        self.conditional = previous;
        op.joined_handle = None;
        op.starts_task = false;
        op.value.execution = None;
        op.value.binding = None;
        op.value.call = false;
        op.rewrite = None;
        op.barrier = true;
        let branch = matches!(root, Stmt::If(_));
        op.value.kind = if branch { "conditional" } else { "loop" };
        self.reason(
            op,
            if branch {
                "control.branch"
            } else {
                "control.loop"
            },
            Certainty::Policy,
            root.span(),
        );
    }

    pub(super) fn block_effects(&mut self, op: &mut RawOperation, block: &Block) {
        let previous = std::mem::replace(&mut self.conditional, true);
        self.walk_blocks(op, &mut vec![(block.stmts.iter(), false)], 0);
        self.conditional = previous;
        op.value.kind = "conditional";
        op.barrier = true;
        op.rewrite = None;
        self.reason(op, "control.branch", Certainty::Policy, block.span);
    }

    fn walk_blocks(&mut self, op: &mut RawOperation, blocks: &mut Blocks<'_>, ordinal: usize) {
        while let Some((block, _)) = blocks.last_mut() {
            let Some(stmt) = block.next() else {
                if blocks.pop().expect("active block").1 {
                    self.active_loops.pop_back();
                }
                continue;
            };
            if self.statements >= OP_LIMIT {
                self.budget_exhausted = true;
                self.reason(op, "analysis.budget", Certainty::Unknown, stmt.span());
                self.unknown_memory(op, stmt.span());
                for (_, repeated) in blocks.drain(..).rev() {
                    if repeated {
                        self.active_loops.pop_back();
                    }
                }
                break;
            }
            if matches!(stmt, Stmt::If(_) | Stmt::For(_) | Stmt::While(_)) {
                self.statements += 1;
                self.work.statements += 1;
                self.control_blocks(op, stmt, blocks);
            } else {
                self.statement_into(op, stmt, ordinal);
                if matches!(stmt, Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_)) {
                    // This lexical path terminates; sibling arms and the loop's
                    // successor remain independent paths to inspect.
                    if blocks.pop().expect("active block").1 {
                        self.active_loops.pop_back();
                    }
                }
            }
        }
    }

    fn control_blocks<'s>(
        &mut self,
        op: &mut RawOperation,
        stmt: &'s Stmt,
        blocks: &mut Blocks<'s>,
    ) {
        if let Stmt::If(branch) = stmt {
            self.expression(op, &branch.cond);
            if let Some(block) = &branch.else_block {
                blocks.push((block.stmts.iter(), false));
            }
            blocks.push((branch.then_block.stmts.iter(), false));
            return;
        }
        let span = stmt.span();
        self.active_loops.push_back(span);
        // A later iteration can observe a rebinding, escape or resize from any
        // path. Indexed writes invalidate only the affected binding identities;
        // an opaque escape requires discarding all earlier fresh identities.
        if self
            .loop_hazards
            .range(span.start..span.end)
            .next()
            .is_some()
        {
            self.invalidate_roots();
        } else if self
            .array_mutations
            .range(span.start..span.end)
            .next()
            .is_some()
        {
            self.array_lengths = im::HashMap::new();
        }
        op.repeated = true;
        let (body, finite) = match stmt {
            Stmt::While(loop_) => {
                self.expression(op, &loop_.cond);
                (&loop_.body, false)
            }
            Stmt::For(loop_) => {
                if let ExprKind::Range { data: range } = &loop_.iterable.kind {
                    self.expression(op, &range.start);
                    self.expression(op, &range.end);
                } else {
                    self.expression(op, &loop_.iterable);
                    op.regions
                        .reads
                        .entry(self.root(&loop_.iterable, false).index(None))
                        .or_insert_with(|| location(self.path, loop_.iterable.span()));
                }
                (
                    &loop_.body,
                    super::super::checked::bounded_for(loop_, self.ty(&loop_.iterable)),
                )
            }
            _ => unreachable!("structured loop"),
        };
        if !finite {
            op.finite = false;
            self.reason(op, "progress.unknown", Certainty::Unknown, span);
        }
        blocks.push((body.stmts.iter(), true));
    }
}
