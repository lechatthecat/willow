//! Deliberately closed, straight-line wait regions. Unknown syntax invalidates a
//! region, never establishes safety. Summaries are built once; leaf task bodies
//! are instantiated without recursive call expansion or repeated AST walks.
use crate::id_collections::IdMap;
use crate::parser::ast::ExprKind;
use crate::semantic::builtin_constructors::BuiltinConstructor;
use std::collections::HashMap;

use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
use crate::semantic::ids::{FunctionId, TypeId};
use crate::semantic::intrinsics::{BuiltinCalls, Intrinsic};

#[derive(Default, Debug)]
pub(crate) struct Counts {
    pub syntax: usize,
    pub lexical_syntax: usize,
    pub summary_slots: usize,
    pub capture_entries: usize,
    pub operations: usize,
    pub tasks: usize,
    pub channels: usize,
    pub waits: usize,
    pub send_checks: usize,
    pub graph_steps: usize,
}

#[derive(Default)]
pub(crate) struct Analysis {
    pub diagnostics: Vec<Diagnostic>,
    pub counts: Counts,
    pub retained: Option<RetainedWaits>,
}

mod lexical;

type Slot = usize;

#[derive(Clone, Copy, serde::Serialize)]
enum Target {
    Named(usize),
    Local(usize),
}
#[derive(Clone, Copy)]
enum Value {
    Unknown,
    Channel(usize),
    Task(usize),
    Received(usize),
}

#[derive(serde::Serialize)]
enum Op {
    Channel {
        out: Slot,
        span: Span,
        bounded: bool,
        safe_capacity: bool,
    },
    Receive {
        out: Slot,
        channel: Slot,
        span: Span,
    },
    Send {
        channel: Slot,
        value: Slot,
    },
    Close(Slot),
    Await {
        value: Slot,
        span: Span,
    },
    Spawn {
        out: Slot,
        function: Target,
        args: Vec<Slot>,
        span: Span,
    },
    Call {
        function: Target,
        args: Vec<Slot>,
    },
    Escape(Slot),
}

#[derive(serde::Serialize)]
struct Summary {
    locals: Vec<Option<Summary>>,
    // Retained witnesses use the current start of this declaration. Offsets
    // and identities do not participate in semantic change detection.
    #[serde(skip)]
    owner: Option<FunctionId>,
    params: usize,
    slots: usize,
    ops: Vec<Op>,
    leaf: bool,
    span: Span,
}

/// Types distinguish builtins from user methods with the same spelling. Local
/// names are resolved in declaration order; function values are not direct calls.
fn tracked(e: &Expr, types: &IdMap<ExprId, Type>) -> bool {
    types
        .get(&e.id())
        .and_then(builtin_types::resolve)
        .is_some_and(|t| matches!(t.id, B::Channel | B::Task | B::TaskResult))
}

fn summarize(
    f: &FunctionDecl,
    functions: &impl Fn(&str) -> Option<usize>,
    types: &IdMap<ExprId, Type>,
    owners: &IdMap<ExprId, TypeId>,
    builtin_calls: &BuiltinCalls,
    resolved_calls: &IdMap<ExprId, Option<FunctionId>>,
    counts: &mut Counts,
) -> Option<Summary> {
    if !f.type_params.is_empty()
        || f.rust_bridge.is_some()
        || !f.requires.is_empty()
        || !f.ensures.is_empty()
    {
        return None;
    }
    let lexical = lexical::Lexical::collect(f);
    counts.lexical_syntax += lexical.syntax;
    counts.capture_entries += lexical
        .callables
        .iter()
        .map(|c| c.captures.len())
        .sum::<usize>();
    let mut summary = summarize_body(
        AstEvent::Block(&f.body),
        f.params.iter().map(|p| p.name.as_str()).collect(),
        f.span,
        &lexical,
        functions,
        types,
        owners,
        builtin_calls,
        resolved_calls,
        counts,
    )?;
    for callable in &lexical.callables {
        let root = match &callable.data.body {
            LambdaBody::Block(b) => AstEvent::Block(b),
            LambdaBody::Expr(e) => AstEvent::Expr(e),
        };
        let names = callable
            .data
            .params
            .iter()
            .map(|p| p.name.as_str())
            .chain(
                callable
                    .captures
                    .iter()
                    .map(|&id| lexical.bindings[id].name),
            )
            .collect();
        summary.locals.push(if callable.uncertain {
            None
        } else {
            summarize_body(
                root,
                names,
                f.span,
                &lexical,
                functions,
                types,
                owners,
                builtin_calls,
                resolved_calls,
                counts,
            )
        });
    }
    Some(summary)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Shared borrowed inputs for named and lexical summaries"
)]
#[expect(
    clippy::too_many_lines,
    reason = "Shared exhaustive operation dispatch"
)]
fn summarize_body<'a>(
    root: AstEvent<'a>,
    parameters: Vec<&'a str>,
    span: Span,
    lexical: &lexical::Lexical<'a>,
    functions: &impl Fn(&str) -> Option<usize>,
    types: &IdMap<ExprId, Type>,
    owners: &IdMap<ExprId, TypeId>,
    builtin_calls: &BuiltinCalls,
    resolved_calls: &IdMap<ExprId, Option<FunctionId>>,
    counts: &mut Counts,
) -> Option<Summary> {
    let mut summary = Summary {
        locals: Vec::new(),
        owner: None,
        params: parameters.len(),
        slots: parameters.len() + 1,
        ops: vec![],
        leaf: true,
        span,
    };
    // Slot zero represents untracked scalar values, never a known handle.
    let mut names: HashMap<&str, Slot> = parameters
        .iter()
        .enumerate()
        .map(|(i, n)| (*n, i + 1))
        .collect();
    type Callable = std::rc::Rc<(usize, Vec<Slot>)>;
    type SavedBinding<'a> = (&'a str, Option<Slot>, Option<Callable>);
    let mut callable_values: HashMap<ExprId, Callable> = HashMap::new();
    let mut callable_names: HashMap<&str, Callable> = HashMap::new();
    let mut scopes: Vec<Vec<SavedBinding<'_>>> = vec![Vec::new()];
    let mut patterns = HashMap::new();
    let mut values = HashMap::new();
    // Only zero, one and many sends matter. Keep the first two per identity;
    // later sends cannot restore unique delivery or introduce an earlier
    // closed/bounded-send barrier. Argument ASTs are still fully traversed.
    let mut sends: HashMap<Slot, u8> = HashMap::new();
    let mut walk = AstWalk::new(root);
    while let Some(event) = walk.next() {
        counts.syntax += 1;
        match event {
            AstEvent::EnterScope => scopes.push(Vec::new()),
            AstEvent::ExitScope => {
                for (name, old, callable) in scopes.pop()?.into_iter().rev() {
                    if let Some(value) = old {
                        names.insert(name, value);
                    } else {
                        names.remove(name);
                    }
                    if let Some(value) = callable {
                        callable_names.insert(name, value);
                    } else {
                        callable_names.remove(name);
                    }
                }
            }
            AstEvent::Pattern(pattern) => {
                if let Some(&source) = patterns.get(&pattern.id()) {
                    let Pattern::Binding { name, .. } = pattern else {
                        return None;
                    };
                    let old = names.insert(name, *values.get(&source)?);
                    let previous = callable_names.remove(name.as_str());
                    if let Some(callable) = callable_values.get(&source) {
                        callable_names.insert(name, callable.clone());
                    }
                    scopes.last_mut()?.push((name, old, previous));
                }
            }
            AstEvent::Stmt(stmt)
                if !matches!(stmt, Stmt::Let(_) | Stmt::Expr(_) | Stmt::Return(_)) =>
            {
                return None;
            }
            AstEvent::Lambda(_) => walk.skip_children(),
            AstEvent::ExitStmt(Stmt::Let(s)) => {
                let previous = callable_names.remove(s.name.as_str());
                let old = names.get(s.name.as_str()).copied();
                scopes.last_mut()?.push((&s.name, old, previous));
                if let Some(callable) = callable_values.get(&s.init.id()) {
                    if s.mutable {
                        return None;
                    }
                    callable_names.insert(&s.name, callable.clone());
                }
                names.insert(&s.name, *values.get(&s.init.id())?);
            }
            AstEvent::ExitStmt(Stmt::Return(s)) => {
                if s.value
                    .as_ref()
                    .is_some_and(|e| callable_values.contains_key(&e.id()))
                {
                    return None;
                }
                if let Some(e) = &s.value
                    && tracked(e, types)
                {
                    summary.ops.push(Op::Escape(*values.get(&e.id())?));
                }
                break; // Unreachable suffixes cannot send, cancel or wait.
            }
            AstEvent::Expr(e) => {
                if let ExprKind::Match { data } = &e.kind {
                    let [arm] = data.arms.as_slice() else {
                        return None;
                    };
                    if !arm.guard.is_empty() || !matches!(arm.pattern, Pattern::Binding { .. }) {
                        return None;
                    }
                    patterns.insert(arm.pattern.id(), data.scrutinee.id());
                    continue;
                }
                if let ExprKind::Lambda { .. } = &e.kind {
                    let id = lexical.by_expr[&e.id()];
                    let callable = &lexical.callables[id - 1];
                    let captures = callable
                        .captures
                        .iter()
                        .map(|&binding| names.get(lexical.bindings[binding].name).copied())
                        .collect::<Option<Vec<_>>>()?;
                    callable_values.insert(e.id(), std::rc::Rc::new((id - 1, captures)));
                    values.insert(e.id(), 0);
                    walk.skip_children();
                    continue;
                }
                if !matches!(
                    e,
                    Expr {
                        kind: ExprKind::Integer { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::Char { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::Float { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::Bool { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::String { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::Var { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::StaticCall { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::MethodCall { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::Call { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::Print { .. },
                        ..
                    }
                ) {
                    return None;
                }
            }
            AstEvent::ExitExpr(e) => {
                let slot = summary.slots;
                let mut out = 0;
                let builtin = |e: &Expr, id| {
                    types
                        .get(&e.id())
                        .and_then(builtin_types::resolve)
                        .is_some_and(|t| t.id == id)
                };
                match e {
                    Expr {
                        kind: ExprKind::Match { data },
                        ..
                    } => {
                        let body = match &data.arms[0].body {
                            MatchBody::Expr(body) => body.as_ref(),
                            MatchBody::Block(block) if data.block_arm_tail => {
                                let Some(Stmt::Expr(tail)) = block.stmts.last() else {
                                    return None;
                                };
                                &tail.expr
                            }
                            _ => return None,
                        };
                        out = *values.get(&body.id())?;
                        if let Some(callable) = callable_values.get(&body.id()) {
                            callable_values.insert(e.id(), callable.clone());
                        }
                    }
                    Expr {
                        kind: ExprKind::Var { name },
                        ..
                    } => {
                        out = *names.get(name.as_str())?;
                        if let Some(callable) = callable_names.get(name.as_str()) {
                            callable_values.insert(e.id(), callable.clone());
                        }
                    }
                    Expr {
                        kind: ExprKind::Call { .. },
                        ..
                    }
                    | Expr {
                        kind: ExprKind::StaticCall { .. },
                        ..
                    } if resolved_calls
                        .get(&e.id())
                        .copied()
                        .flatten()
                        .is_some_and(|target| target.output().is_some()) =>
                    {
                        // The postorder walk already summarized the argument,
                        // including any receive/call. Output itself neither
                        // invalidates the region nor makes this a non-leaf body.
                        let value = match e {
                            Expr {
                                kind: ExprKind::Call { data: c },
                                ..
                            } => &c.args.first()?.expr,
                            Expr {
                                kind: ExprKind::StaticCall { data: c },
                                ..
                            } => &c.args.first()?.expr,
                            _ => unreachable!(),
                        };
                        if tracked(value, types) {
                            summary.ops.push(Op::Escape(*values.get(&value.id())?));
                        }
                    }
                    Expr {
                        kind: ExprKind::StaticCall { data: c },
                        span: _c_span,
                        id: _c_id,
                        ..
                    } if builtin(e, B::Channel)
                        && owners.get(&_c_id.to_owned()).is_some_and(|owner| {
                            matches!(
                                BuiltinConstructor::resolve(owner, &c.method),
                                Some(
                                    BuiltinConstructor::Channel
                                        | BuiltinConstructor::BoundedChannel
                                )
                            )
                        }) =>
                    {
                        let bounded =
                            BuiltinConstructor::resolve(&owners[&_c_id.to_owned()], &c.method)
                                == Some(BuiltinConstructor::BoundedChannel);
                        summary.ops.push(Op::Channel {
                            out: slot,
                            span: _c_span.to_owned(),
                            bounded,
                            safe_capacity: !bounded
                                || matches!(c.args.first().map(|a| &a.expr), Some(Expr { kind: ExprKind::Integer { value: n }, .. }) if *n > 0),
                        });
                        out = slot;
                    }
                    Expr {
                        kind: ExprKind::MethodCall { data: c },
                        span: _c_span,
                        id: _c_id,
                        ..
                    } => {
                        let channel = *values.get(&c.object.id())?;
                        match builtin_calls.get(&_c_id.to_owned())? {
                            Intrinsic::ChannelRecv | Intrinsic::ChannelRecvOpt => {
                                summary.ops.push(Op::Receive {
                                    out: slot,
                                    channel,
                                    span: _c_span.to_owned(),
                                });
                                // recv_opt carries an Option, not a Task handle.
                                out = slot;
                            }
                            Intrinsic::ChannelSend => {
                                let count = sends.entry(channel).or_default();
                                if *count < 2 {
                                    summary.ops.push(Op::Send {
                                        channel,
                                        value: *values.get(&c.args.first()?.expr.id())?,
                                    });
                                    *count += 1;
                                }
                            }
                            Intrinsic::TaskJoin | Intrinsic::TaskJoinResult
                                if builtin(&c.object, B::Task) =>
                            {
                                summary.ops.push(Op::Await {
                                    value: channel,
                                    span: _c_span.to_owned(),
                                });
                            }
                            Intrinsic::ChannelClose => summary.ops.push(Op::Close(channel)),
                            _ => return None,
                        }
                    }
                    Expr {
                        kind: ExprKind::Call { data: c },
                        span: _c_span,
                        ..
                    } => {
                        let local = callable_names
                            .get(c.callee.as_str())
                            .map(|value| value.as_ref());
                        let function = if let Some((id, _)) = local {
                            Target::Local(*id)
                        } else {
                            if names.contains_key(c.callee.as_str()) {
                                return None;
                            }
                            Target::Named(functions(c.callee.as_str())?)
                        };
                        let mut args = c
                            .args
                            .iter()
                            .map(|a| {
                                if callable_values.contains_key(&a.expr.id()) {
                                    return None;
                                }
                                if a.mode != CallArgMode::Value && e.spawn_keyword().is_some() {
                                    return None;
                                }
                                values.get(&a.expr.id()).copied()
                            })
                            .collect::<Option<Vec<_>>>()?;
                        if let Some((_, captures)) = local {
                            args.extend(captures);
                        }
                        if e.spawn_keyword().is_some() {
                            summary.ops.push(Op::Spawn {
                                out: slot,
                                function,
                                args,
                                span: _c_span.to_owned(),
                            });
                            out = slot;
                        } else {
                            summary.ops.push(Op::Call { function, args });
                        }
                        summary.leaf = false;
                    }
                    Expr {
                        kind: ExprKind::Print { expr: value, .. },
                        ..
                    } => {
                        if tracked(value, types) {
                            summary.ops.push(Op::Escape(*values.get(&value.id())?));
                        }
                    }
                    Expr {
                        kind: ExprKind::Integer { .. },
                        ..
                    }
                    | Expr {
                        kind: ExprKind::Char { .. },
                        ..
                    }
                    | Expr {
                        kind: ExprKind::Float { .. },
                        ..
                    }
                    | Expr {
                        kind: ExprKind::Bool { .. },
                        ..
                    }
                    | Expr {
                        kind: ExprKind::String { .. },
                        ..
                    } => {}
                    _ => return None,
                }
                if out == slot {
                    summary.slots += 1;
                }
                values.insert(e.id(), out);
            }
            _ => {}
        }
    }
    if let AstEvent::Expr(expr) = root {
        if callable_values.contains_key(&expr.id()) {
            return None;
        }
        if tracked(expr, types) {
            summary.ops.push(Op::Escape(*values.get(&expr.id())?));
        }
    }
    counts.summary_slots += summary.slots;
    Some(summary)
}

struct Channel {
    span: Span,
    bounded: bool,
    closed: bool,
    sends: usize,
    receives: usize,
    payload: Value,
}
enum Wait {
    Receive(usize, Span),
    Send(usize),
    Await(Value, Span),
    Barrier,
}
struct Task {
    span: Span,
    waits: Vec<Wait>,
}
#[derive(Default)]
struct Region {
    channels: Vec<Channel>,
    tasks: Vec<Task>,
}

impl Region {
    // A helper may be detached, cancelled or bounded by a select. Only
    // the entry's reachable chain establishes a permanent program wait.
    fn check_entry<'a>(
        summary: &Summary,
        summaries: impl Fn(usize) -> Option<&'a Summary>,
        locate: impl Fn(&Summary, Span) -> Span,
        counts: &mut Counts,
    ) -> Option<Diagnostic> {
        let mut region = Self::default();
        region.tasks.push(Task {
            span: locate(summary, summary.span),
            waits: Vec::new(),
        });
        counts.tasks += 1;
        region.instantiate(
            summary,
            &summary.locals,
            &[],
            0,
            &summaries,
            &locate,
            counts,
        )?;
        region.diagnose(counts)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Shared named/local summary instantiation with owner table and diagnostic mapping"
    )]
    fn instantiate<'a>(
        &mut self,
        summary: &Summary,
        locals: &[Option<Summary>],
        args: &[Value],
        task: usize,
        summaries: &impl Fn(usize) -> Option<&'a Summary>,
        locate: &impl Fn(&Summary, Span) -> Span,
        counts: &mut Counts,
    ) -> Option<()> {
        let mut slots = vec![Value::Unknown; summary.slots];
        for (slot, value) in slots[1..=summary.params].iter_mut().zip(args) {
            *slot = *value;
        }
        for op in &summary.ops {
            counts.operations += 1;
            match op {
                Op::Channel {
                    out,
                    span,
                    bounded,
                    safe_capacity,
                } => {
                    // Invalid capacities panic before any subsequent wait.
                    // Nonliteral capacities are unknown without scalar proof.
                    if !safe_capacity {
                        self.tasks[task].waits.push(Wait::Barrier);
                    }
                    slots[*out] = Value::Channel(self.channels.len());
                    self.channels.push(Channel {
                        span: locate(summary, *span),
                        bounded: *bounded,
                        closed: false,
                        sends: 0,
                        receives: 0,
                        payload: Value::Unknown,
                    });
                    counts.channels += 1;
                }
                Op::Receive { out, channel, span } => {
                    if let Value::Channel(c) = slots[*channel] {
                        self.channels[c].receives += 1;
                        slots[*out] = Value::Received(c);
                        self.tasks[task]
                            .waits
                            .push(Wait::Receive(c, locate(summary, *span)));
                    } else {
                        self.tasks[task].waits.push(Wait::Barrier);
                    }
                    counts.waits += 1;
                }
                Op::Send { channel, value } => {
                    let Value::Channel(c) = slots[*channel] else {
                        return None;
                    };
                    let ch = &mut self.channels[c];
                    ch.sends += 1;
                    ch.payload = slots[*value];
                    // A peer may close even an unbounded channel, causing a
                    // panic before later waits. Resolve closure after collection.
                    self.tasks[task].waits.push(Wait::Send(c));
                    counts.send_checks += 1;
                }
                Op::Close(channel) => {
                    let Value::Channel(c) = slots[*channel] else {
                        return None;
                    };
                    self.channels[c].closed = true;
                }
                Op::Await { value, span } => {
                    self.tasks[task]
                        .waits
                        .push(Wait::Await(slots[*value], locate(summary, *span)));
                    counts.waits += 1;
                }
                Op::Spawn {
                    out,
                    function,
                    args,
                    span,
                } => {
                    let callee = match function {
                        Target::Named(id) => summaries(*id)?,
                        Target::Local(id) => locals.get(*id)?.as_ref()?,
                    };
                    // No recursive expansion: nested/recursive task factories are unknown.
                    if !callee.leaf {
                        return None;
                    }
                    let args: Vec<_> = args.iter().map(|s| slots[*s]).collect();
                    let child = self.tasks.len();
                    self.tasks.push(Task {
                        span: locate(summary, *span),
                        waits: vec![],
                    });
                    counts.tasks += 1;
                    self.instantiate(
                        callee,
                        &callee.locals,
                        &args,
                        child,
                        summaries,
                        locate,
                        counts,
                    )?;
                    slots[*out] = Value::Task(child);
                }
                Op::Call { function, args } => {
                    let callee = match function {
                        Target::Named(id) => summaries(*id)?,
                        Target::Local(id) => locals.get(*id)?.as_ref()?,
                    };
                    if !callee.leaf {
                        return None;
                    }
                    let args: Vec<_> = args.iter().map(|s| slots[*s]).collect();
                    self.instantiate(
                        callee,
                        &callee.locals,
                        &args,
                        task,
                        summaries,
                        locate,
                        counts,
                    )?;
                }
                Op::Escape(value) if !matches!(slots[*value], Value::Unknown) => return None,
                Op::Escape(_) => {}
            }
        }
        Some(())
    }

    fn target(&self, value: Value) -> Option<usize> {
        match value {
            Value::Task(t) => Some(t),
            Value::Received(c) => {
                let channel = &self.channels[c];
                if channel.sends == 1
                    && channel.receives == 1
                    && !channel.closed
                    && let Value::Task(t) = channel.payload
                {
                    return Some(t);
                }
                None
            }
            _ => None,
        }
    }

    fn diagnose(&self, counts: &mut Counts) -> Option<Diagnostic> {
        // Follow only the first unresolved await of each task. A later await
        // could be unreachable because an earlier task panics/cancels. Root
        // reachability also excludes detached cycles after the caller returns.
        let mut visited = vec![false; self.tasks.len()];
        let mut task = 0;
        let mut labels = Vec::new();
        loop {
            counts.graph_steps += 1;
            if visited[task] {
                let mut diagnostic = Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E2607,
                    "permanent Task await cycle",
                )
                .with_label(Label::primary(
                    self.tasks[task].span,
                    "witness: this Task waits for its own completion through the await chain",
                ));
                for label in labels {
                    diagnostic = diagnostic.with_label(label);
                }
                return Some(diagnostic.with_help("break the await cycle; an acyclic dependency or a timeout/select escape is required"));
            }
            visited[task] = true;
            let mut next = None;
            for wait in &self.tasks[task].waits {
                counts.graph_steps += 1;
                match *wait {
                    Wait::Send(c) => {
                        if self.channels[c].bounded || self.channels[c].closed {
                            return None;
                        }
                    }
                    Wait::Receive(c, span) => {
                        let channel = &self.channels[c];
                        if channel.closed {
                            return None;
                        }
                        if channel.sends == 0 {
                            let mut diagnostic = Diagnostic::new(Severity::Error, ErrorCode::E2607, "permanent receive on a channel without a sender")
                                .with_label(Label::primary(span, "witness: receive waits here"))
                                .with_label(Label::secondary(channel.span, "fresh channel: no send, close or external escape in this closed region"));
                            for label in labels {
                                diagnostic = diagnostic.with_label(label);
                            }
                            return Some(diagnostic.with_help("provide a sender, close the channel, or use select with a timeout/default escape"));
                        }
                        // Multiple receives or sends do not establish which value arrives.
                        if channel.sends != 1 || channel.receives != 1 {
                            return None;
                        }
                    }
                    Wait::Await(value, span) => {
                        let target = self.target(value)?;
                        next = Some(target);
                        labels.push(Label::secondary(
                            span,
                            "witness: awaits the next Task in this chain",
                        ));
                        labels.push(Label::secondary(
                            self.tasks[target].span,
                            "witness: awaited Task was created here",
                        ));
                        if let Value::Received(channel) = value {
                            labels.push(Label::secondary(
                                self.channels[channel].span,
                                "witness: this channel delivers that Task (one send and one receive)",
                            ));
                        }
                        break;
                    }
                    Wait::Barrier => return None,
                }
            }
            task = next?;
        }
    }
}

pub(crate) fn check(
    program: &Program,
    types: &IdMap<ExprId, Type>,
    owners: &IdMap<ExprId, TypeId>,
    builtin_calls: &BuiltinCalls,
    resolved_calls: &IdMap<ExprId, Option<FunctionId>>,
) -> Analysis {
    check_impl(program, types, owners, builtin_calls, resolved_calls, false)
}

pub(crate) fn check_retained(
    program: &Program,
    types: &IdMap<ExprId, Type>,
    owners: &IdMap<ExprId, TypeId>,
    builtin_calls: &BuiltinCalls,
    resolved_calls: &IdMap<ExprId, Option<FunctionId>>,
) -> Analysis {
    check_impl(program, types, owners, builtin_calls, resolved_calls, true)
}

fn check_impl(
    program: &Program,
    types: &IdMap<ExprId, Type>,
    owners: &IdMap<ExprId, TypeId>,
    builtin_calls: &BuiltinCalls,
    resolved_calls: &IdMap<ExprId, Option<FunctionId>>,
    retain: bool,
) -> Analysis {
    let mut result = Analysis::default();
    let functions: Vec<_> = program
        .items
        .iter()
        .filter_map(|item| {
            if let Item::Function(f) = item {
                Some(f)
            } else {
                None
            }
        })
        .collect();
    let index: HashMap<_, _> = functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.as_str(), i))
        .collect();
    let summaries: Vec<_> = functions
        .iter()
        .map(|f| {
            summarize(
                f,
                &|name| index.get(name).copied(),
                types,
                owners,
                builtin_calls,
                resolved_calls,
                &mut result.counts,
            )
            .map(|mut s| {
                if retain && !s.ops.is_empty() {
                    s.owner = Some(FunctionId::free(&f.name));
                    for local in s.locals.iter_mut().flatten() {
                        local.owner = s.owner;
                    }
                }
                s
            })
        })
        .collect();
    let entry = index.get("main").copied();
    if let Some(summary) = entry.and_then(|i| summaries[i].as_ref())
        && let Some(diagnostic) = Region::check_entry(
            summary,
            |i| summaries.get(i).and_then(Option::as_ref),
            |_, span| span,
            &mut result.counts,
        )
    {
        result.diagnostics.push(diagnostic);
    }
    if retain {
        let reads = entry
            .and_then(|index| summaries[index].as_ref())
            .map(wait_dependencies)
            .unwrap_or_default();
        result.retained = Some(RetainedWaits {
            added: Default::default(),
            vacant: Default::default(),
            index: std::rc::Rc::new(
                index
                    .into_iter()
                    .map(|(name, index)| (name.to_owned(), index))
                    .collect(),
            ),
            summaries: summaries
                .into_iter()
                .map(|summary| summary.map(std::sync::Arc::new))
                .collect(),
            entry,
            reads: std::sync::Arc::new(reads),
        });
    }
    result
}

fn wait_dependencies(summary: &Summary) -> std::collections::HashSet<usize> {
    std::iter::once(summary)
        .chain(summary.locals.iter().filter_map(Option::as_ref))
        .flat_map(|summary| summary.ops.iter())
        .filter_map(|op| match op {
            Op::Call { function, .. } | Op::Spawn { function, .. } => match function {
                Target::Named(id) => Some(*id),
                Target::Local(_) => None,
            },
            _ => None,
        })
        .collect()
}

#[derive(Clone)]
pub(crate) struct RetainedWaits {
    // Immutable slots for cold declarations. New instantiations share an
    // overlay with the candidate and recycle only retired overlay slots.
    added: im::HashMap<String, usize>,
    vacant: im::Vector<usize>,
    index: std::rc::Rc<HashMap<String, usize>>,
    summaries: im::Vector<Option<std::sync::Arc<Summary>>>,
    entry: Option<usize>,
    reads: std::sync::Arc<std::collections::HashSet<usize>>,
}
impl RetainedWaits {
    fn slot(&self, name: &str) -> Option<usize> {
        self.index
            .get(name)
            .or_else(|| self.added.get(name))
            .copied()
    }

    pub(crate) fn reserve(&mut self, name: &str) {
        if self.slot(name).is_none() {
            let id = self.vacant.pop_back().unwrap_or_else(|| {
                self.summaries.push_back(None);
                self.summaries.len() - 1
            });
            self.added.insert(name.to_owned(), id);
        }
    }

    pub(crate) fn retire(&mut self, name: &str) {
        if let Some(id) = self.added.remove(name) {
            self.summaries.set(id, None);
            self.vacant.push_back(id);
        } else if let Some(&id) = self.index.get(name) {
            self.summaries.set(id, None);
        }
    }

    pub(crate) fn update(
        &mut self,
        function: &FunctionDecl,
        types: &IdMap<ExprId, Type>,
        owners: &IdMap<ExprId, TypeId>,
        builtin_calls: &BuiltinCalls,
        resolved_calls: &IdMap<ExprId, Option<FunctionId>>,
    ) -> bool {
        let id = self.slot(&function.name).expect("reserved wait summary");
        let mut counts = Counts::default();
        let mut summary = summarize(
            function,
            &|name| self.slot(name),
            types,
            owners,
            builtin_calls,
            resolved_calls,
            &mut counts,
        );
        if let Some(summary) = &mut summary {
            summary.owner = Some(FunctionId::free(&function.name));
            for local in summary.locals.iter_mut().flatten() {
                local.owner = summary.owner;
            }
        }
        let changed = crate::compiler_db::syntax::semantic(&summary)
            != crate::compiler_db::syntax::semantic(&self.summaries[id]);
        if self.entry == Some(id) {
            self.reads =
                std::sync::Arc::new(summary.as_ref().map(wait_dependencies).unwrap_or_default());
        }
        self.summaries.set(id, summary.map(std::sync::Arc::new));
        crate::query_stats::query_cache(|| {
            serde_json::json!({"retained_waits":{"syntax":counts.syntax,"operations":counts.operations,"graph_steps":counts.graph_steps}}).to_string()
        });
        changed && (self.entry == Some(id) || self.reads.contains(&id))
    }

    pub(crate) fn diagnostic(
        &self,
        position: impl Fn(FunctionId) -> Option<Span>,
    ) -> anyhow::Result<Option<Diagnostic>> {
        let mut counts = Counts::default();
        let missing = std::cell::Cell::new(false);
        let locate = |summary: &Summary, mut span| {
            if let Some(owner) = summary.owner {
                if let Some(current) = position(owner) {
                    crate::compiler_db::resident::rebase(summary.span, current, &mut span);
                } else {
                    missing.set(true);
                }
            }
            span
        };
        let diagnostic = self
            .entry
            .and_then(|entry| self.summaries[entry].as_deref())
            .and_then(|summary| {
                Region::check_entry(
                    summary,
                    |index| self.summaries.get(index).and_then(Option::as_deref),
                    locate,
                    &mut counts,
                )
            });
        anyhow::ensure!(!missing.get(), "missing wait source owner");
        crate::query_stats::query_cache(|| {
            serde_json::json!({"retained_waits":{"syntax":counts.syntax,"operations":counts.operations,"graph_steps":counts.graph_steps}}).to_string()
        });
        Ok(diagnostic)
    }
}

#[cfg(test)]
mod tests;
