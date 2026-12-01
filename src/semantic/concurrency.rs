use crate::compiler_db::checks::{CheckInput, CheckKind, CheckRecord, CheckValue};
use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::builtin_types::BuiltinTypeId as Builtin;
use crate::semantic::ids::{FunctionId, TypeId};
use crate::semantic::intrinsics::{BuiltinCalls, Intrinsic, MethodName};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConcurrencyReport {
    pub async_functions: usize,
    pub await_expressions: usize,
    pub await_outside_async: usize,
    pub select_expressions: usize,
    pub channel_operations: usize,
    /// Cancellation-aware await adapters (`task.result()`). Task waiting is
    /// counted by `await_expressions`.
    pub task_result_queries: usize,
}

/// Why a synchronous helper cannot yield to the scheduler when it is called
/// from a task context.
///
/// The two reasons are reported differently because claiming a source loop
/// exists where there is only recursion sends the programmer looking for a
/// `while` that is not there (§2.3 of the async completion spec).
///
/// The declaration order is load-bearing: this is the witness type carried
/// through [`crate::semantic::effects`], whose witnesses join by `min`, so
/// `Loop` sorting first is what makes a helper that both loops and reaches
/// recursion report as looping. The loop is visible in the helper's own body,
/// so it is the more concrete thing to point at, and it keeps the long-standing
/// wording for every program that was already rejected.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum NonpreemptibleReason {
    /// Contains, or transitively reaches, a synchronous loop.
    Loop,
    /// Belongs to, or transitively reaches, a recursive call cycle: direct self
    /// recursion, mutual recursion, or a longer cycle.
    Recursion,
}

impl NonpreemptibleReason {
    /// The E0810 headline for a call to `callee`.
    pub(crate) fn message(self, callee: &FunctionId) -> String {
        match self {
            Self::Loop => {
                format!("sync helper `{callee}` with a loop is not preemptible in task context")
            }
            Self::Recursion => {
                format!("sync helper `{callee}` can run unbounded recursive work in task context")
            }
        }
    }

    /// Secondary label on the helper's own definition.
    pub(crate) fn helper_label(self) -> &'static str {
        match self {
            Self::Loop => "this helper contains or reaches a synchronous loop",
            Self::Recursion => "this helper is part of, or reaches, a recursive call cycle",
        }
    }

    /// Stand-in for the secondary label when the helper lives in another file
    /// that the current diagnostic source map cannot render.
    pub(crate) fn module_note(self, callee: &FunctionId, module: &str) -> String {
        let what = match self {
            Self::Loop => "contains or reaches a synchronous loop",
            Self::Recursion => "is part of, or reaches, a recursive call cycle",
        };
        format!("`{callee}` is defined in imported module `{module}` and {what}")
    }
}

/// Help for known loops/recursion on targets without native sync stacks.
pub(crate) const NONPREEMPTIBLE_HELP: &str =
    "make the helper async, or use a target with task-aware sync-stack preemption";

/// Target limitation, not a general prohibition on synchronous task helpers.
pub(crate) const NONPREEMPTIBLE_NOTE: &str = "this target lacks task-aware synchronous-stack preemption; supported targets allow analyzed synchronous loops and recursion";

/// A synchronous helper that cannot be preempted when called from a task
/// context, with the reason and the span of its definition.
#[derive(Debug, Clone, Copy)]
pub struct NonpreemptibleHelper {
    pub span: Span,
    pub reason: NonpreemptibleReason,
}

/// A [`NonpreemptibleHelper`] as seen by the analyzer. `module` is `None` when
/// the helper is defined in the program being analyzed, or `Some(name)` when it
/// was seeded from an imported module (its `span` then points into that
/// module's file, which the current diagnostic source map cannot render, so the
/// cross-module diagnostic uses a note instead of a secondary source label).
#[derive(Debug, Clone)]
struct SyncHelperRef {
    span: Span,
    reason: NonpreemptibleReason,
    module: Option<String>,
}

#[derive(Debug)]
pub struct ConcurrencyAnalyzer {
    check_reads: std::cell::RefCell<HashSet<CheckInput>>,
    cache_checks: bool,
    pub errors: Vec<Diagnostic>,
    pub report: ConcurrencyReport,
    current_async_context: bool,
    sync_stack_preemption: bool,
    current_class: Option<TypeId>,
    reference_classes: HashSet<String>,
    nonpreemptible_sync_helpers: HashMap<FunctionId, SyncHelperRef>,
}

// The preemption default is true on supported native-stack targets, so deriving
// Default would change behavior even though this looks derivable elsewhere.
#[allow(
    clippy::derivable_impls,
    reason = "Preemption defaults differ across supported native-stack targets"
)]
impl Default for ConcurrencyAnalyzer {
    fn default() -> Self {
        Self {
            check_reads: Default::default(),
            cache_checks: false,
            errors: Vec::new(),
            report: ConcurrencyReport::default(),
            current_async_context: false,
            sync_stack_preemption: crate::compiler_db::inputs::TargetCapabilities::native()
                .sync_stack_preemption,
            current_class: None,
            reference_classes: HashSet::new(),
            nonpreemptible_sync_helpers: HashMap::new(),
        }
    }
}

impl ConcurrencyAnalyzer {
    pub(crate) fn with_reference_class(mut self, name: String) -> Self {
        self.reference_classes.insert(name);
        self
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Select the target runtime capability independently of source effects.
    pub fn with_sync_stack_preemption(mut self, supported: bool) -> Self {
        self.sync_stack_preemption = supported;
        self
    }

    /// Seed the nonpreemptible-helper index with the non-preemptible sync
    /// helpers of an imported module, keyed by their module-qualified names
    /// (`module::fn`, `module::Class::method`). This lets the entry program's
    /// task-aware check flag a direct cross-module call such as `await`-free
    /// `worker::heavy()` from an async fn. Call before
    /// `check_program`.
    pub fn with_module_helpers(self, module_name: &str, program: &Program) -> Self {
        self.with_module_helper_index(module_name, &compute_nonpreemptible_helpers(program))
    }

    pub fn with_module_helper_index(
        mut self,
        module_name: &str,
        index: &crate::compiler_db::HelperSummary,
    ) -> Self {
        for (name, helper) in index {
            self.nonpreemptible_sync_helpers.insert(
                (*name).in_namespace(module_name),
                SyncHelperRef {
                    span: helper.span,
                    reason: helper.reason,
                    module: Some(module_name.to_string()),
                },
            );
        }
        self
    }

    /// Seed the index for a single-item import (`import worker::heavy;`), which
    /// binds a module item under a bare local name. `item` is the item's name in
    /// `program`; `local` is the name it is called by in the importing file;
    /// `module_display` names the source module for the diagnostic note. Re-keys
    /// the module's non-preemptible helpers from the item's name to the local
    /// name so a free-fn import (`heavy` → `heavy()`) and a class import
    /// (`Work` → `Work::method()`) both resolve.
    pub fn with_item_helper(
        self,
        local: &str,
        item: &str,
        module_display: &str,
        program: &Program,
    ) -> Self {
        self.with_item_helper_index(
            local,
            item,
            module_display,
            &compute_nonpreemptible_helpers(program),
        )
    }

    pub fn with_item_helper_index(
        mut self,
        local: &str,
        item: &str,
        module_display: &str,
        index: &crate::compiler_db::HelperSummary,
    ) -> Self {
        for (name, helper) in index {
            let rekeyed = name.remap_imported_item(item, local);
            if let Some(key) = rekeyed {
                self.nonpreemptible_sync_helpers.insert(
                    key,
                    SyncHelperRef {
                        span: helper.span,
                        reason: helper.reason,
                        module: Some(module_display.to_string()),
                    },
                );
            }
        }
        self
    }

    pub fn check_program(self, program: &Program) -> Self {
        let (graph, calls) =
            crate::semantic::TypeChecker::resolved_effect_graph_and_builtins(program);
        let helpers = helpers_from_graph(program, &graph);
        self.check_program_with_helpers(program, &helpers, &calls)
    }

    pub(crate) fn check_program_with_helpers(
        self,
        program: &Program,
        helpers: &crate::compiler_db::HelperSummary,
        calls: &BuiltinCalls,
    ) -> Self {
        self.check_program_cached(program, helpers, calls, None)
    }

    pub(crate) fn check_program_cached(
        mut self,
        program: &Program,
        helpers: &crate::compiler_db::HelperSummary,
        calls: &BuiltinCalls,
        queries: Option<&crate::compiler_db::body::BodyQueries>,
    ) -> Self {
        self.cache_checks = queries.is_some();
        self.index_nonpreemptible_sync_helpers(helpers);
        for item in &program.items {
            if let Item::Class(class) = item {
                self.reference_classes.insert(class.name.clone());
            }
        }
        for item in &program.items {
            match item {
                Item::Function(function) => {
                    let Some(queries) = queries else {
                        self.check_function(function, calls);
                        continue;
                    };
                    let syntax = crate::compiler_db::syntax::semantic(
                        &serde_json::to_value(function).expect("function serialization"),
                    );
                    self.check_cached(function.body.id, syntax, calls, queries, |s| {
                        s.check_function(function, calls)
                    });
                }
                Item::Class(class) => {
                    for method in &class.methods {
                        let Some(queries) = queries else {
                            self.check_method(&class.name, method, calls);
                            continue;
                        };
                        let syntax = crate::compiler_db::syntax::semantic(
                            &serde_json::to_value((&class.name, method))
                                .expect("method serialization"),
                        );
                        self.check_cached(method.body.id, syntax, calls, queries, |s| {
                            s.check_method(&class.name, method, calls)
                        });
                    }
                }
                Item::Enum(_) => {}
                Item::Interface(_) => {} // no method bodies to check
            }
        }
        self
    }

    fn helper_exists(&self, id: &FunctionId) -> bool {
        if !self.sync_stack_preemption && self.current_async_context && self.cache_checks {
            self.check_reads
                .borrow_mut()
                .insert(CheckInput::Helper(*id));
        }
        self.nonpreemptible_sync_helpers.contains_key(id)
    }
    fn reference_class(&self, name: &str) -> bool {
        if self.cache_checks {
            self.check_reads
                .borrow_mut()
                .insert(CheckInput::Class(name.to_owned()));
        }
        self.reference_classes.contains(name)
    }
    fn check_input(&self, input: &CheckInput, calls: &BuiltinCalls) -> serde_json::Value {
        match input {
            CheckInput::SignatureType(..) | CheckInput::SignatureSymbol(..) => {
                unreachable!("signature dependency in concurrency check")
            }
            CheckInput::Method(id) => serde_json::json!(calls.get(id)),
            CheckInput::Target => serde_json::json!(self.sync_stack_preemption),
            CheckInput::Class(name) => serde_json::json!(self.reference_classes.contains(name)),
            CheckInput::Helper(id) => self
                .nonpreemptible_sync_helpers
                .get(id)
                .map_or(serde_json::Value::Null, |h| {
                    serde_json::json!([h.span, h.reason, h.module])
                }),
        }
    }
    fn check_cached(
        &mut self,
        body: BodyId,
        syntax: serde_json::Value,
        calls: &BuiltinCalls,
        queries: &crate::compiler_db::body::BodyQueries,
        compute: impl FnOnce(&mut Self),
    ) {
        let prior = std::mem::take(&mut self.report);
        if let Some(CheckValue::Concurrency(report, errors)) = queries
            .cached_check(body, CheckKind::Concurrency, &syntax, |key| {
                self.check_input(key, calls)
            })
            .ok()
            .flatten()
        {
            self.report = report;
            self.errors.extend(errors);
        } else {
            queries
                .concurrency_checks
                .set(queries.concurrency_checks.get() + 1);
            let start = self.errors.len();
            let reads = self.check_reads.get_mut();
            reads.clear();
            reads.insert(CheckInput::Target);
            compute(self);
            let inputs = self
                .check_reads
                .borrow()
                .iter()
                .map(|key| (key.clone(), self.check_input(key, calls)))
                .collect();
            queries.store_check(
                body,
                CheckKind::Concurrency,
                CheckRecord {
                    syntax: std::rc::Rc::new(syntax),
                    inputs,
                    value: CheckValue::Concurrency(
                        self.report.clone(),
                        self.errors[start..].to_vec(),
                    ),
                },
            );
        }
        self.report.async_functions += prior.async_functions;
        self.report.await_expressions += prior.await_expressions;
        self.report.await_outside_async += prior.await_outside_async;
        self.report.select_expressions += prior.select_expressions;
        self.report.channel_operations += prior.channel_operations;
        self.report.task_result_queries += prior.task_result_queries;
    }

    fn index_nonpreemptible_sync_helpers(&mut self, helpers: &crate::compiler_db::HelperSummary) {
        // Own (same-program) helpers carry `module: None` so the diagnostic can
        // point a secondary label at their definition. Keys are bare names or
        // `Class::method`; they never collide with seeded `module::*` keys.
        for (&name, helper) in helpers {
            self.nonpreemptible_sync_helpers
                .entry(name)
                .or_insert(SyncHelperRef {
                    span: helper.span,
                    reason: helper.reason,
                    module: None,
                });
        }
    }

    fn check_function(&mut self, function: &FunctionDecl, calls: &BuiltinCalls) {
        if function.is_async() {
            self.report.async_functions += 1;
            self.check_async_reference_params("async function", function.span, &function.params);
        }
        let previous_async_context = self.current_async_context;
        self.current_async_context = function.is_async();
        self.check_block(&function.body, calls);
        self.current_async_context = previous_async_context;
    }

    fn check_method(&mut self, class_name: &str, method: &MethodDecl, calls: &BuiltinCalls) {
        if method.is_async() {
            self.report.async_functions += 1;
            self.check_async_reference_params("async method", method.span, &method.params);
        }
        let previous_async_context = self.current_async_context;
        let previous_class = self
            .current_class
            .replace(TypeId::from_source_name(class_name));
        self.current_async_context = method.is_async();
        self.check_block(&method.body, calls);
        self.current_async_context = previous_async_context;
        self.current_class = previous_class;
    }

    fn check_block(&mut self, block: &Block, calls: &BuiltinCalls) {
        let mut lambda_contexts = Vec::new();
        for event in AstWalk::new(AstEvent::Block(block)) {
            match event {
                AstEvent::Expr(Expr::Call(call)) => {
                    self.check_task_sync_helper_call(
                        &FunctionId::free_from_source_name(&call.callee),
                        call.span,
                    );
                }
                AstEvent::Expr(Expr::MethodCall(method)) => {
                    if matches!(&method.object, Expr::Var(name, _, _) if name == "self")
                        && let Some(class_name) = &self.current_class
                    {
                        self.check_task_sync_helper_call(
                            &FunctionId::method(*class_name, method.method.as_str()),
                            method.span,
                        );
                    }
                }
                // Method operation accounting follows its receiver, as in the
                // original recursive traversal, and precedes its arguments.
                AstEvent::CallArguments(Expr::MethodCall(method)) => {
                    let name = method.method.kind();
                    if name != MethodName::Result && name.channel().is_none() {
                        continue;
                    }
                    // A candidate on a user receiver is a negative dependency: its
                    // checked identity may change while the body syntax stays the same.
                    if self.cache_checks {
                        self.check_reads
                            .get_mut()
                            .insert(CheckInput::Method(method.id));
                    }
                    match calls.get(&method.id) {
                        Some(Intrinsic::TaskResult) => self.report.task_result_queries += 1,
                        Some(
                            Intrinsic::ChannelSend
                            | Intrinsic::ChannelRecv
                            | Intrinsic::ChannelRecvOpt
                            | Intrinsic::ChannelClose,
                        ) => self.report.channel_operations += 1,
                        _ => {}
                    }
                }
                AstEvent::Expr(Expr::StaticCall(static_call)) => {
                    let callee = if static_call.class == "Self" {
                        FunctionId::method(
                            self.current_class.unwrap_or_else(|| TypeId::local("Self")),
                            static_call.method.as_str(),
                        )
                    } else {
                        // The parser shape `a::b()` can be a module function or a
                        // static method. Prefer a seeded module-function identity;
                        // otherwise retain the owner type explicitly.
                        let module_function = FunctionId::free(static_call.method.as_str())
                            .in_namespace(static_call.class.as_str());
                        if self.helper_exists(&module_function) {
                            module_function
                        } else {
                            FunctionId::method(
                                TypeId::from_source_name(&static_call.class),
                                static_call.method.as_str(),
                            )
                        }
                    };
                    self.check_task_sync_helper_call(&callee, static_call.span);
                }
                AstEvent::Expr(Expr::Await(_)) => {
                    self.report.await_expressions += 1;
                    if !self.current_async_context {
                        self.report.await_outside_async += 1;
                    }
                }
                AstEvent::Expr(Expr::Select(select)) => {
                    self.report.select_expressions += 1;
                    // Join counters commute with visiting case operands; all
                    // cases share this select's enclosing callable context.
                    let joins = select
                        .cases
                        .iter()
                        .filter(|case| matches!(case.kind, SelectCaseKind::Join { .. }))
                        .count();
                    self.report.await_expressions += joins;
                    if !self.current_async_context {
                        self.report.await_outside_async += joins;
                    }
                }
                AstEvent::Expr(Expr::Lambda(_)) => {
                    // A lambda has no async form and is a separate callable.
                    lambda_contexts.push(std::mem::replace(&mut self.current_async_context, false));
                }
                AstEvent::ExitExpr(Expr::Lambda(_)) => {
                    self.current_async_context = lambda_contexts.pop().expect("lambda context");
                }
                _ => {}
            }
        }
        debug_assert!(lambda_contexts.is_empty());
    }

    fn check_async_reference_params(&mut self, context: &str, owner_span: Span, params: &[Param]) {
        for param in params {
            if let ParamMode::Reference { mutable, .. } = &param.mode {
                if matches!(
                    param.ty,
                    Type::I64
                        | Type::F64
                        | Type::Bool
                        | Type::String
                        | Type::Array(_)
                        | Type::FixedArray(..)
                ) || matches!(&param.ty, Type::Named(name) if self.reference_class(name))
                    || matches!(&param.ty, Type::Generic(name, _) if Builtin::from_name(name) == Some(Builtin::Array) || self.reference_class(name))
                {
                    continue;
                }
                let mode = if *mutable { "&mut" } else { "&" };
                self.errors.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E1707,
                        format!(
                            "reference parameter `{}` has an unsupported type for {context}",
                            param.name
                        ),
                    )
                    .with_label(Label::primary(
                        param.span,
                        format!("`{mode}` parameter type has no supported async borrow representation"),
                    ))
                    .with_label(Label::secondary(
                        owner_span,
                        format!("{context} parsed here"),
                    ))
                    .with_help(
                        "async borrows support i64, f64, bool, String, array slots, and class slots; the caller must keep storage alive until task discharge, and Send/Sync checks still apply; pass other types by value",
                    ),
                );
            }
        }
    }

    fn check_task_sync_helper_call(&mut self, callee: &FunctionId, call_span: Span) {
        if self.sync_stack_preemption || !self.current_async_context {
            return;
        }
        if self.cache_checks {
            self.check_reads
                .get_mut()
                .insert(CheckInput::Helper(*callee));
        }
        let Some(helper) = self.nonpreemptible_sync_helpers.get(callee) else {
            return;
        };
        let reason = helper.reason;
        let diagnostic =
            Diagnostic::new(Severity::Error, ErrorCode::E0810, reason.message(callee)).with_label(
                Label::primary(call_span, "this call can monopolize the scheduler worker"),
            );
        // A helper defined in an imported module has its span in another file,
        // which this diagnostic's source map cannot render; describe it with a
        // note instead of a cross-file secondary label.
        let diagnostic = match &helper.module {
            Some(module) => diagnostic.with_note(reason.module_note(callee, module)),
            None => diagnostic.with_label(Label::secondary(helper.span, reason.helper_label())),
        };
        self.errors.push(
            diagnostic
                .with_note(NONPREEMPTIBLE_NOTE)
                .with_help(NONPREEMPTIBLE_HELP),
        );
    }
}

/// Standalone consumers use the same typed inventory and combined solve as a
/// compilation session. Session callers borrow the already-computed projection.
pub(crate) fn compute_nonpreemptible_helpers(
    program: &Program,
) -> crate::compiler_db::HelperSummary {
    let graph = crate::semantic::TypeChecker::resolved_effect_graph(program);
    helpers_from_graph(program, &graph)
}

fn helpers_from_graph(
    program: &Program,
    graph: &crate::semantic::call_graph::CallGraph,
) -> crate::compiler_db::HelperSummary {
    let effects = crate::compiler_db::effects::solve_unit(
        program,
        graph,
        &HashMap::<ExprId, Type>::new(),
        None,
        &HashMap::new(),
        &HashMap::new(),
        |_| crate::semantic::effects::RuntimeEffects::MAY_PANIC,
    );
    std::sync::Arc::try_unwrap(effects.helpers).expect("fresh helper projection")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::label::LabelKind;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    #[test]
    fn helper_collectors_use_a_one_megabyte_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut program = parse("fn wrapper() { heavy(); }");
                let Item::Function(function) = program.items.pop().unwrap() else {
                    unreachable!()
                };
                let mut body = function.body;
                let Stmt::Expr(statement) = &mut body.stmts.pop().unwrap() else {
                    unreachable!()
                };
                let span = statement.span;
                let mut expr = statement.expr.take();
                for _ in 0..50_000 {
                    expr = Expr::TryPropagate(Box::new(expr), span, ExprId::fresh());
                }
                body.stmts.push(Stmt::Expr(ExprStmt { expr, span }));
                let program = Program {
                    items: vec![Item::Function(FunctionDecl { body, ..function })],
                    ..program
                };
                let helpers = compute_nonpreemptible_helpers(&program);
                assert!(helpers.is_empty());
                let Item::Function(mut function) = program.items.into_iter().next().unwrap() else {
                    unreachable!()
                };
                let body = &mut function.body;
                let Stmt::Expr(statement) = &mut body.stmts.pop().unwrap() else {
                    unreachable!()
                };
                let expr = statement.expr.take();
                drop(expr);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn complete_analyzer_uses_a_one_megabyte_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut program = parse("async fn wrapper() { await task(); }");
                let Item::Function(function) = &mut program.items[0] else {
                    unreachable!()
                };
                function.body.stmts.clear();
            })
            .unwrap()
            .join()
            .unwrap();
    }

    fn parse(source: &str) -> Program {
        let tokens = Lexer::new(source).tokenize().unwrap();
        let (program, errors) = Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        program
    }

    #[test]
    fn cached_concurrency_tracks_negative_helper_reads_classes_and_target() {
        use crate::compiler_db::{body::BodyQueries, ids::BodyIndex};
        use crate::module::artifacts::UnitArtifacts;
        use std::rc::Rc;
        let program = parse("async fn run(x: &Thing) { helper(); } fn untouched() {}");
        let artifacts = UnitArtifacts::new().unwrap();
        let queries = BodyQueries::new(Rc::clone(&artifacts.store), Rc::new(BodyIndex::default()));
        let span = match &program.items[0] {
            Item::Function(f) => f.span,
            _ => unreachable!(),
        };
        for (helper, class, target, expected_checks) in [
            (false, false, false, 2),
            (false, false, false, 2),
            (true, false, false, 3),
            (true, true, false, 4),
            (true, true, true, 6),
            (false, true, true, 6),
        ] {
            let helpers = if helper {
                crate::compiler_db::HelperSummary::from(vec![(
                    FunctionId::free("helper"),
                    NonpreemptibleHelper {
                        span,
                        reason: NonpreemptibleReason::Loop,
                    },
                )])
            } else {
                crate::compiler_db::HelperSummary::new()
            };
            let analyzer = || {
                let analyzer = ConcurrencyAnalyzer::new().with_sync_stack_preemption(target);
                if class {
                    analyzer.with_reference_class("Thing".into())
                } else {
                    analyzer
                }
            };
            let warm = analyzer().check_program_cached(
                &program,
                &helpers,
                &builtin_calls(&program),
                Some(&queries),
            );
            let clean =
                analyzer().check_program_with_helpers(&program, &helpers, &builtin_calls(&program));
            assert_eq!(warm.report, clean.report);
            assert_eq!(
                serde_json::to_value(warm.errors).unwrap(),
                serde_json::to_value(clean.errors).unwrap()
            );
            assert_eq!(queries.concurrency_checks.get(), expected_checks);
        }
    }

    #[test]
    fn cached_method_dependencies_only_grow_with_concurrency_candidates() {
        use crate::compiler_db::{body::BodyQueries, ids::BodyIndex};
        use crate::module::artifacts::UnitArtifacts;
        use std::{cell::Cell, rc::Rc};

        for ordinary in [0, 1, 16, 128] {
            for groups in [0, 1, 8] {
                let program = parse(&format!(
                    "class C {{ pub fn tick(self) {{}} pub fn recv(self) {{}} pub fn len(self) -> i64 {{ return 0; }} }}
                     fn probe(c: C, ch: Channel<i64>, t: Task<i64>) {{ {} {} }}",
                    r#"c.tick(); c.len(); "s".len();"#.repeat(ordinary),
                    "c.recv(); ch.send(1); ch.recv(); ch.recv_opt(); ch.close(); t.result();"
                        .repeat(groups)
                ));
                let calls = builtin_calls(&program);
                let artifacts = UnitArtifacts::new().unwrap();
                let queries =
                    BodyQueries::new(Rc::clone(&artifacts.store), Rc::new(BodyIndex::default()));
                let analyzer = ConcurrencyAnalyzer::new().check_program_cached(
                    &program,
                    &Default::default(),
                    &calls,
                    Some(&queries),
                );
                assert_eq!(analyzer.report.channel_operations, 4 * groups);
                assert_eq!(analyzer.report.task_result_queries, groups);
                let Item::Function(probe) = program.items.last().unwrap() else {
                    unreachable!()
                };
                let syntax =
                    crate::compiler_db::syntax::semantic(&serde_json::to_value(probe).unwrap());
                let positive = Cell::new(0);
                let negative = Cell::new(0);
                // Replaying a hit enumerates the dependencies actually stored in the record.
                let cached = queries
                    .cached_check(probe.body.id, CheckKind::Concurrency, &syntax, |key| {
                        let value = analyzer.check_input(key, &calls);
                        if matches!(key, CheckInput::Method(_)) {
                            let n = if value.is_null() {
                                &negative
                            } else {
                                &positive
                            };
                            n.set(n.get() + 1);
                        }
                        value
                    })
                    .unwrap();
                assert!(matches!(cached, Some(CheckValue::Concurrency(..))));
                assert_eq!(
                    (positive.get(), negative.get()),
                    (5 * groups, groups),
                    "ordinary={ordinary} groups={groups}"
                );
            }
        }
    }

    #[test]
    fn cached_concurrency_tracks_receiver_identity_changes() {
        use crate::compiler_db::{body::BodyQueries, ids::BodyIndex};
        use crate::module::artifacts::UnitArtifacts;
        use std::rc::Rc;
        let program = parse("fn read(ch: Channel<i64>) { ch.recv(); } fn unchanged() {}");
        let artifacts = UnitArtifacts::new().unwrap();
        let queries = BodyQueries::new(Rc::clone(&artifacts.store), Rc::new(BodyIndex::default()));
        let helpers = crate::compiler_db::HelperSummary::new();
        let channel = builtin_calls(&program);
        let declared = BuiltinCalls::default();
        for (calls, count, computations) in [
            (&declared, 0, 2),
            (&channel, 1, 3),
            (&channel, 1, 3),
            (&declared, 0, 4),
        ] {
            let analyzer = ConcurrencyAnalyzer::new().check_program_cached(
                &program,
                &helpers,
                calls,
                Some(&queries),
            );
            assert_eq!(analyzer.report.channel_operations, count);
            assert_eq!(queries.concurrency_checks.get(), computations);
        }
    }

    #[test]
    fn native_stack_capability_accepts_task_calls_to_recursive_and_looping_helpers() {
        let program = parse(
            "fn recurse(n: i64) -> i64 { if n == 0 { return 0; } return recurse(n - 1); } fn spin() { while true {} } async fn task() { recurse(10); spin(); }",
        );
        let supported = ConcurrencyAnalyzer::new()
            .with_sync_stack_preemption(true)
            .check_program(&program);
        assert!(
            !supported
                .errors
                .iter()
                .any(|error| error.code == ErrorCode::E0810)
        );
        let unsupported = ConcurrencyAnalyzer::new()
            .with_sync_stack_preemption(false)
            .check_program(&program);
        assert_eq!(
            unsupported
                .errors
                .iter()
                .filter(|error| error.code == ErrorCode::E0810)
                .count(),
            2
        );
    }

    fn builtin_calls(program: &Program) -> BuiltinCalls {
        let mut checker = crate::semantic::TypeChecker::new();
        checker.check_program(program);
        checker.builtin_calls
    }

    fn analyze(source: &str) -> ConcurrencyAnalyzer {
        let program = parse(source);
        ConcurrencyAnalyzer::new()
            .with_sync_stack_preemption(false)
            .check_program(&program)
    }

    /// Analyze `entry` with one imported module's looping sync helpers seeded
    /// under `module_name::*`, mirroring the entry-program path in `main.rs`.
    fn analyze_with_module(entry: &str, module_name: &str, module: &str) -> ConcurrencyAnalyzer {
        let program = parse(entry);
        ConcurrencyAnalyzer::new()
            .with_sync_stack_preemption(false)
            .with_module_helpers(module_name, &parse(module))
            .check_program(&program)
    }

    fn assert_error_contains(source: &str, code: ErrorCode, message: &str) {
        let analyzer = analyze(source);
        assert!(
            analyzer
                .errors
                .iter()
                .any(|error| error.code == code && error.message.contains(message)),
            "expected {code:?} containing `{message}`, got {:#?}",
            analyzer.errors
        );
    }

    #[test]
    fn report_counts_concurrency_constructs() {
        let analyzer = analyze(
            r#"
async fn run(f: Future<i64>, h: JoinHandle<i64>, ch: Channel<i64>) {
    let value = await f;
    let task_result = await h.result();
    ch.close();
    select {};
}

fn main() {
    println(1);
}
"#,
        );
        assert_eq!(analyzer.report.async_functions, 1);
        assert_eq!(analyzer.report.await_expressions, 2);
        assert_eq!(analyzer.report.task_result_queries, 1);
        assert_eq!(analyzer.report.channel_operations, 1);
        assert_eq!(analyzer.report.select_expressions, 1);
    }

    /// A select task case is an `await` and must be reported as one; an inline
    /// `.result()` in a case is also reported as a task-result query.
    ///
    #[test]
    fn report_counts_select_task_cases_as_awaits() {
        let analyzer = analyze(
            r#"
async fn work() -> i64 { return 1; }

async fn run() {
    let plain = spawn work();
    let cancel_aware = spawn work();
    select {
        let a = await plain => { println(a); }
        let b = await cancel_aware.result() => { println(1); }
        default => { println(0); }
    }
}
"#,
        );
        // Two task cases; `default` and the task expressions are not awaits.
        assert_eq!(analyzer.report.await_expressions, 2);
        // Only the `.result()` case is cancellation-aware.
        assert_eq!(analyzer.report.task_result_queries, 1);
        assert_eq!(analyzer.report.await_outside_async, 0);
    }

    /// The `await` inside a sync select's task case is still an await, so it is
    /// counted AND flagged as occurring outside an async fn.
    #[test]
    fn report_flags_select_task_case_await_outside_async() {
        let analyzer = analyze(
            r#"
async fn work() -> i64 { return 1; }

fn run(t: Task<i64>) {
    select {
        let a = await t => { println(a); }
        default => { println(0); }
    }
}
"#,
        );
        assert_eq!(analyzer.report.await_expressions, 1);
        assert_eq!(analyzer.report.await_outside_async, 1);
    }

    #[test]
    fn allows_mutable_scalar_reference_parameters_in_async_functions_and_methods() {
        for ty in ["i64", "f64", "bool"] {
            for source in [
                format!("async fn update(x: &mut {ty}) {{ await sleep(1); }}"),
                format!(
                    "class Box {{ async fn update(self, x: &mut {ty}) {{ await sleep(1); }} }}"
                ),
            ] {
                let analyzer = analyze(&source);
                assert!(
                    analyzer.errors.is_empty(),
                    "{source}: {:?}",
                    analyzer.errors
                );
            }
        }
    }

    #[test]
    fn allows_gc_slot_reference_parameters_in_async_functions_and_methods() {
        for ty in ["String", "Array<String>", "Box", "GenericBox<String>"] {
            for mode in ["&", "&mut"] {
                let source = format!(
                    "class Box {{}} class GenericBox<T> {{}} async fn read(x: {mode} {ty}) {{ await sleep(1); }} class Reader {{ async fn read(self, x: {mode} {ty}) {{ await sleep(1); }} }}"
                );
                let analyzer = analyze(&source);
                assert!(
                    analyzer.errors.is_empty(),
                    "{source}: {:?}",
                    analyzer.errors
                );
            }
        }
    }

    #[test]
    fn gc_slot_support_keeps_other_async_reference_types_gated() {
        for ty in ["Choice", "Readable", "Option<String>", "fn(i64) -> i64"] {
            let source = format!(
                "enum Choice {{ A, B }} interface Readable {{ fn read(self); }} async fn read(x: &mut {ty}) {{ await sleep(1); }}"
            );
            let analyzer = analyze(&source);
            assert!(
                analyzer
                    .errors
                    .iter()
                    .any(|error| error.code == ErrorCode::E1707),
                "{source}: {:?}",
                analyzer.errors
            );
        }
    }

    #[test]
    fn async_reference_gate_matrix_and_diagnostic_counts() {
        // Each parameter is visited once; rejected parameters emit one diagnostic.
        for count in [1, 16, 64] {
            for mode in ["&", "&mut"] {
                for (ty, supported) in [
                    ("i64", true),
                    ("f64", true),
                    ("bool", true),
                    ("String", true),
                    ("Array<String>", true),
                    ("Box", true),
                    ("GenericBox<String>", true),
                    ("Choice", false),
                    ("Readable", false),
                    ("Option<String>", false),
                    ("fn(i64) -> i64", false),
                ] {
                    let params = (0..count)
                        .map(|i| format!("x{i}: {mode} {ty}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    for declaration in [
                        format!("async fn read({params}) {{}}"),
                        format!("class Reader {{ async fn read(self, {params}) {{}} }}"),
                    ] {
                        let source = format!(
                            "class Box {{}} class GenericBox<T> {{}} enum Choice {{ A, B }} interface Readable {{ fn read(self); }} {declaration}"
                        );
                        let analyzer = analyze(&source);
                        assert_eq!(
                            analyzer.errors.len(),
                            if supported { 0 } else { count },
                            "{source}: {:?}",
                            analyzer.errors
                        );
                        for error in &analyzer.errors {
                            assert_eq!(error.code, ErrorCode::E1707);
                            assert!(error.message.contains("unsupported type"));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn rejects_function_pointer_reference_parameter_in_async_function() {
        assert_error_contains(
            r#"
async fn read(x: & fn(i64) -> i64) {
}
"#,
            ErrorCode::E1707,
            "reference parameter `x` has an unsupported type for async function",
        );
    }

    #[test]
    fn rejects_function_pointer_reference_parameter_in_async_method() {
        assert_error_contains(
            r#"
class Box {
    async fn update(self, x: &mut fn(i64) -> i64) {
    }
}
"#,
            ErrorCode::E1707,
            "reference parameter `x` has an unsupported type for async method",
        );
    }

    #[test]
    fn allows_async_while_true_without_await() {
        let analyzer = analyze(
            r#"
async fn spin() {
    while true {
    }
}
"#,
        );
        assert!(
            analyzer.errors.is_empty(),
            "async loop backedges are preemptible: {:#?}",
            analyzer.errors
        );
    }

    #[test]
    fn allows_async_while_true_with_await() {
        let analyzer = analyze(
            r#"
async fn tick() {
    while true {
        await sleep(1);
    }
}
"#,
        );
        assert!(
            !analyzer
                .errors
                .iter()
                .any(|error| error.code == ErrorCode::E0808),
            "did not expect E0808, got {:#?}",
            analyzer.errors
        );
    }

    #[test]
    fn allows_async_while_true_that_returns() {
        let analyzer = analyze(
            r#"
async fn once() {
    while true {
        return;
    }
}
"#,
        );
        assert!(
            !analyzer
                .errors
                .iter()
                .any(|error| error.code == ErrorCode::E0808),
            "did not expect E0808, got {:#?}",
            analyzer.errors
        );
    }

    #[test]
    fn rejects_looping_sync_helper_called_from_async_function() {
        assert_error_contains(
            r#"
fn heavy(n: i64) -> i64 {
    let mut i = 0;
    while i < n {
        i = i + 1;
    }
    return i;
}

async fn run() -> i64 {
    return heavy(10);
}
"#,
            ErrorCode::E0810,
            "sync helper `heavy` with a loop is not preemptible in task context",
        );
    }

    #[test]
    fn rejects_transitive_looping_sync_helper_called_from_async_function() {
        assert_error_contains(
            r#"
fn heavy(n: i64) -> i64 {
    let mut i = 0;
    while i < n {
        i = i + 1;
    }
    return i;
}

fn wrapper(n: i64) -> i64 {
    return heavy(n);
}

async fn run() -> i64 {
    return wrapper(10);
}
"#,
            ErrorCode::E0810,
            "sync helper `wrapper` with a loop is not preemptible in task context",
        );
    }

    #[test]
    fn rejects_looping_static_helper_called_from_async_function() {
        assert_error_contains(
            r#"
class Work {
    static fn heavy(n: i64) -> i64 {
        let mut i = 0;
        while i < n {
            i = i + 1;
        }
        return i;
    }

    static fn wrapper(n: i64) -> i64 {
        return Self::heavy(n);
    }
}

async fn run() -> i64 {
    return Work::wrapper(10);
}
"#,
            ErrorCode::E0810,
            "sync helper `Work::wrapper` with a loop is not preemptible in task context",
        );
    }

    #[test]
    fn rejects_looping_self_helper_called_from_async_method() {
        assert_error_contains(
            r#"
class Work {
    fn heavy(self, n: i64) -> i64 {
        let mut i = 0;
        while i < n {
            i = i + 1;
        }
        return i;
    }

    async fn run(self) -> i64 {
        return self.heavy(10);
    }
}
"#,
            ErrorCode::E0810,
            "sync helper `Work::heavy` with a loop is not preemptible in task context",
        );
    }

    #[test]
    fn allows_loop_free_sync_helper_called_from_async_function() {
        let analyzer = analyze(
            r#"
fn add_one(n: i64) -> i64 {
    return n + 1;
}

async fn run() -> i64 {
    return add_one(10);
}
"#,
        );
        assert!(
            analyzer.errors.is_empty(),
            "loop-free helper should remain callable: {:#?}",
            analyzer.errors
        );
    }

    #[test]
    fn local_function_value_shadow_does_not_inherit_free_helper_loop_effect() {
        let analyzer = analyze(
            r#"
fn heavy(n: i64) -> i64 {
    let mut i = 0;
    while i < n { i = i + 1; }
    return i;
}

fn wrapper() -> i64 {
    let heavy = |n: i64| -> i64 { return n + 100; };
    return heavy(1);
}

async fn run() { println(wrapper()); }
fn main() {}
"#,
        );
        assert!(
            analyzer.errors.is_empty(),
            "the indirect local call must not create an edge to the shadowed loop helper: {:#?}",
            analyzer.errors
        );
    }

    #[test]
    fn rejects_looping_sync_helper_called_in_select_default_case() {
        assert_error_contains(
            r#"
fn heavy(n: i64) -> i64 {
    let mut i = 0;
    while i < n {
        i = i + 1;
    }
    return i;
}

async fn run(ch: Channel<i64>) {
    select {
        default => { heavy(10); }
    }
}
"#,
            ErrorCode::E0810,
            "sync helper `heavy` with a loop is not preemptible in task context",
        );
    }

    #[test]
    fn rejects_looping_sync_helper_called_in_select_recv_case() {
        assert_error_contains(
            r#"
fn heavy(n: i64) -> i64 {
    let mut i = 0;
    while i < n {
        i = i + 1;
    }
    return i;
}

async fn run(ch: Channel<i64>) {
    select {
        let v = ch.recv() => { heavy(v); }
    }
}
"#,
            ErrorCode::E0810,
            "sync helper `heavy` with a loop is not preemptible in task context",
        );
    }

    #[test]
    fn allows_loop_free_select_case_in_async_function() {
        let analyzer = analyze(
            r#"
fn add_one(n: i64) -> i64 {
    return n + 1;
}

async fn run(ch: Channel<i64>) {
    select {
        let v = ch.recv() => { println(add_one(v)); }
        default => { println(0); }
    }
}
"#,
        );
        assert!(
            analyzer.errors.is_empty(),
            "loop-free select case should remain callable: {:#?}",
            analyzer.errors
        );
    }

    // --- Cross-module call reachability (entry async fn -> module::helper) ---

    const LOOPING_MODULE: &str = r#"
fn heavy(n: i64) -> i64 {
    let mut i = 0;
    while i < n {
        i = i + 1;
    }
    return i;
}

fn wrapper(n: i64) -> i64 {
    return heavy(n);
}

class Work {
    static fn heavy(n: i64) -> i64 {
        let mut i = 0;
        while i < n {
            i = i + 1;
        }
        return i;
    }
}

fn add_one(n: i64) -> i64 {
    return n + 1;
}
"#;

    fn assert_e0810_with_module_note(analyzer: &ConcurrencyAnalyzer, callee: &str, module: &str) {
        let found = analyzer.errors.iter().any(|e| {
            e.code == ErrorCode::E0810
                && e.message.contains(&format!("sync helper `{callee}`"))
                && e.notes
                    .iter()
                    .any(|n| n.contains(&format!("imported module `{module}`")))
                // Cross-module diagnostics must NOT carry a secondary source
                // label (it would point into another file the map cannot show).
                && e.labels.len() == 1
        });
        assert!(
            found,
            "expected cross-module E0810 for `{callee}` noting module `{module}`, got {:#?}",
            analyzer.errors
        );
    }

    #[test]
    fn rejects_cross_module_looping_free_fn_from_async() {
        let analyzer = analyze_with_module(
            r#"
async fn run() -> i64 {
    return worker::heavy(10);
}
"#,
            "worker",
            LOOPING_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "worker::heavy", "worker");
    }

    #[test]
    fn rejects_cross_module_transitive_helper_from_async() {
        let analyzer = analyze_with_module(
            r#"
async fn run() -> i64 {
    return worker::wrapper(10);
}
"#,
            "worker",
            LOOPING_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "worker::wrapper", "worker");
    }

    #[test]
    fn rejects_cross_module_static_method_from_async() {
        let analyzer = analyze_with_module(
            r#"
async fn run() -> i64 {
    return worker::Work::heavy(10);
}
"#,
            "worker",
            LOOPING_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "worker::Work::heavy", "worker");
    }

    #[test]
    fn allows_cross_module_loop_free_helper_from_async() {
        let analyzer = analyze_with_module(
            r#"
async fn run() -> i64 {
    return worker::add_one(41);
}
"#,
            "worker",
            LOOPING_MODULE,
        );
        assert!(
            analyzer.errors.is_empty(),
            "loop-free cross-module helper should remain callable: {:#?}",
            analyzer.errors
        );
    }

    #[test]
    fn allows_cross_module_looping_helper_from_sync_context() {
        // Same call outside a task context is fine — preemption only matters for
        // task-driven code.
        let analyzer = analyze_with_module(
            r#"
fn run() -> i64 {
    return worker::heavy(10);
}
"#,
            "worker",
            LOOPING_MODULE,
        );
        assert!(
            analyzer.errors.is_empty(),
            "sync-context cross-module call should not warn: {:#?}",
            analyzer.errors
        );
    }

    #[test]
    fn respects_module_alias_for_cross_module_helpers() {
        // Modules imported under an alias are accessed (and seeded) by the alias.
        let analyzer = analyze_with_module(
            r#"
async fn run() -> i64 {
    return w::heavy(10);
}
"#,
            "w",
            LOOPING_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "w::heavy", "w");
    }

    // --- Single-item imports (`import worker::heavy;` -> bare local call) ---

    /// Analyze `entry` with one imported item (`local` bound to `item` of the
    /// module), mirroring the item-import path in `main.rs`.
    fn analyze_with_item(
        entry: &str,
        local: &str,
        item: &str,
        module: &str,
        module_src: &str,
    ) -> ConcurrencyAnalyzer {
        let program = parse(entry);
        ConcurrencyAnalyzer::new()
            .with_sync_stack_preemption(false)
            .with_item_helper(local, item, module, &parse(module_src))
            .check_program(&program)
    }

    #[test]
    fn rejects_item_imported_looping_free_fn_from_async() {
        let analyzer = analyze_with_item(
            r#"
async fn run() -> i64 {
    return heavy(10);
}
"#,
            "heavy",
            "heavy",
            "worker",
            LOOPING_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "heavy", "worker");
    }

    #[test]
    fn respects_item_import_alias_for_helpers() {
        // `import worker::heavy as h;` — called by the local alias `h`.
        let analyzer = analyze_with_item(
            r#"
async fn run() -> i64 {
    return h(10);
}
"#,
            "h",
            "heavy",
            "worker",
            LOOPING_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "h", "worker");
    }

    #[test]
    fn rejects_item_imported_class_static_method_from_async() {
        // `import worker::Work;` — the class's looping static method is reachable
        // through the bare local class name (`Work::heavy()`).
        let analyzer = analyze_with_item(
            r#"
async fn run() -> i64 {
    return Work::heavy(10);
}
"#,
            "Work",
            "Work",
            "worker",
            LOOPING_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "Work::heavy", "worker");
    }

    #[test]
    fn allows_item_imported_loop_free_helper_from_async() {
        let analyzer = analyze_with_item(
            r#"
async fn run() -> i64 {
    return add_one(41);
}
"#,
            "add_one",
            "add_one",
            "worker",
            LOOPING_MODULE,
        );
        assert!(
            analyzer.errors.is_empty(),
            "loop-free item-imported helper should remain callable: {:#?}",
            analyzer.errors
        );
    }

    // ------------------------------------------------------------------
    // Stage A-prime: recursion is unbounded work too.
    //
    // Before Stage A-prime the analysis seeded only from `contains a loop`,
    // so a loop-free recursive helper — `fib(n-1) + fib(n-2)` — was admitted
    // into task context and could hold a scheduler worker for billions of
    // calls. These 25 perspectives pin the SCC-based seeding, the reason
    // selection that picks between the loop and recursion wordings, and the
    // cases that must keep compiling.
    //
    //  1. direct self recursion is rejected from a task
    //  2. the recursion wording is used, and the loop wording is not
    //  3. mutual recursion: caller side of the 2-cycle
    //  4. mutual recursion: callee side of the same 2-cycle
    //  5. a 3-node cycle is a cycle
    //  6. a helper that only *reaches* an SCC is rejected
    //  7. reaching an SCC through two hops is rejected
    //  8. loop + recursion in one helper reports the loop
    //  9. reaching both a looping and a recursive helper reports the loop
    // 10. recursion called from sync context is accepted
    // 11. a straight-line helper is still accepted (no false positive)
    // 12. a self-recursive *async* fn is not a sync cycle
    // 13. a sync helper calling an async fn is not a cycle through the task
    // 14. `self.`-call instance-method recursion is rejected
    // 15. `Self::`-call static-method recursion is rejected
    // 16. mutual recursion across two classes' static methods
    // 17. recursion in a select default case is rejected
    // 18. recursion in a select recv case is rejected
    // 19. cross-module recursion is rejected with the module note
    // 20. cross-module reach-into-SCC is rejected
    // 21. item-imported recursion is rejected
    // 22. an aliased item-imported recursive helper is rejected
    // 23. the diagnostic carries the target-capability note, both remedies, and the
    //     recursion secondary label
    // 24. two independent cycles are both flagged, deterministically
    // 25. the primary label points at the sole task-context entry into the
    //     cycle, and only that call is reported

    /// A loop-free recursive helper. The shape Stage A-prime exists to catch.
    const RECURSIVE_FIB: &str = r#"
fn fib(n: i64) -> i64 {
    if n < 2 {
        return n;
    }
    return fib(n - 1) + fib(n - 2);
}
"#;

    fn assert_recursion_rejected(source: &str, callee: &str) {
        assert_error_contains(
            source,
            ErrorCode::E0810,
            &format!("sync helper `{callee}` can run unbounded recursive work in task context"),
        );
    }

    fn assert_accepted(source: &str, why: &str) {
        let analyzer = analyze(source);
        assert!(analyzer.errors.is_empty(), "{why}: {:#?}", analyzer.errors);
    }

    /// Perspective 1: Direct self recursion, with no loop anywhere, is unbounded work.
    #[test]
    fn rejects_self_recursive_sync_helper_called_from_async_function() {
        assert_recursion_rejected(
            &format!(
                "{RECURSIVE_FIB}
async fn run() -> i64 {{
    return fib(30);
}}
"
            ),
            "fib",
        );
    }

    /// Perspective 2: The recursion case must not borrow the loop wording — there is no
    /// loop to point the reader at, and "with a loop" would be a lie.
    #[test]
    fn recursion_diagnostic_does_not_claim_a_loop() {
        let analyzer = analyze(&format!(
            "{RECURSIVE_FIB}
async fn run() -> i64 {{
    return fib(30);
}}
"
        ));
        let recursion = analyzer
            .errors
            .iter()
            .find(|e| e.code == ErrorCode::E0810)
            .expect("expected an E0810");
        assert!(
            !recursion.message.contains("with a loop"),
            "recursion diagnostic must not claim a loop: {}",
            recursion.message
        );
    }

    /// Perspective 3: Mutual recursion is a cycle: the entered side is rejected.
    #[test]
    fn rejects_mutually_recursive_sync_helper_from_async_function() {
        assert_recursion_rejected(
            r#"
fn is_even(n: i64) -> bool {
    if n == 0 {
        return true;
    }
    return is_odd(n - 1);
}

fn is_odd(n: i64) -> bool {
    if n == 0 {
        return false;
    }
    return is_even(n - 1);
}

async fn run() -> bool {
    return is_even(30);
}
"#,
            "is_even",
        );
    }

    /// Perspective 4: Every member of the cycle is non-preemptible, not just the one the
    /// task happens to enter through.
    #[test]
    fn rejects_other_member_of_mutual_recursion_cycle() {
        assert_recursion_rejected(
            r#"
fn is_even(n: i64) -> bool {
    if n == 0 {
        return true;
    }
    return is_odd(n - 1);
}

fn is_odd(n: i64) -> bool {
    if n == 0 {
        return false;
    }
    return is_even(n - 1);
}

async fn run() -> bool {
    return is_odd(30);
}
"#,
            "is_odd",
        );
    }

    /// Perspective 5: Cycles longer than two nodes are cycles. A pairwise "does A call
    /// something that calls A back" check would miss this one.
    #[test]
    fn rejects_three_node_recursive_cycle() {
        assert_recursion_rejected(
            r#"
fn a(n: i64) -> i64 {
    if n <= 0 {
        return 0;
    }
    return b(n - 1);
}

fn b(n: i64) -> i64 {
    return c(n);
}

fn c(n: i64) -> i64 {
    return a(n);
}

async fn run() -> i64 {
    return a(30);
}
"#,
            "a",
        );
    }

    /// Perspective 6: A helper outside the cycle that can call into it inherits the
    /// verdict: entering it can still run unbounded work.
    #[test]
    fn rejects_helper_that_reaches_a_recursive_cycle() {
        assert_recursion_rejected(
            &format!(
                "{RECURSIVE_FIB}
fn wrapper(n: i64) -> i64 {{
    return fib(n) + 1;
}}

async fn run() -> i64 {{
    return wrapper(30);
}}
"
            ),
            "wrapper",
        );
    }

    /// Perspective 7: Reachability is transitive, so distance from the cycle does not
    /// launder the call.
    #[test]
    fn rejects_helper_two_hops_from_a_recursive_cycle() {
        assert_recursion_rejected(
            &format!(
                "{RECURSIVE_FIB}
fn inner(n: i64) -> i64 {{
    return fib(n);
}}

fn outer(n: i64) -> i64 {{
    return inner(n);
}}

async fn run() -> i64 {{
    return outer(30);
}}
"
            ),
            "outer",
        );
    }

    /// Perspective 8: When a helper both loops and recurses, the loop wins the wording:
    /// the loop is visible in the helper's own body, and every program that
    /// was already rejected keeps its long-standing message.
    #[test]
    fn helper_with_loop_and_recursion_reports_the_loop() {
        assert_error_contains(
            r#"
fn both(n: i64) -> i64 {
    let mut i = 0;
    while i < n {
        i = i + 1;
    }
    if n <= 0 {
        return 0;
    }
    return both(n - 1);
}

async fn run() -> i64 {
    return both(10);
}
"#,
            ErrorCode::E0810,
            "sync helper `both` with a loop is not preemptible in task context",
        );
    }

    /// Perspective 9: The reason join is monotone and loop-absorbing across edges too: a
    /// helper reaching one looping and one recursive callee reports the loop.
    #[test]
    fn helper_reaching_loop_and_recursion_reports_the_loop() {
        assert_error_contains(
            &format!(
                "{RECURSIVE_FIB}
fn spin(n: i64) -> i64 {{
    let mut i = 0;
    while i < n {{
        i = i + 1;
    }}
    return i;
}}

fn wrapper(n: i64) -> i64 {{
    return fib(n) + spin(n);
}}

async fn run() -> i64 {{
    return wrapper(10);
}}
"
            ),
            ErrorCode::E0810,
            "sync helper `wrapper` with a loop is not preemptible in task context",
        );
    }

    /// Perspective 10: Recursion is not illegal. Only calling it from a task is, and only
    /// until sync-stack preemption ships — a synchronous caller holds no
    /// scheduler worker, so there is nothing to starve.
    #[test]
    fn allows_recursive_helper_called_from_sync_context() {
        assert_accepted(
            &format!(
                "{RECURSIVE_FIB}
fn main() {{
    println(fib(10));
}}
"
            ),
            "sync-context recursion must stay callable",
        );
    }

    /// Perspective 11: The SCC seeding must not flag acyclic graphs. A helper calling
    /// another helper is not a cycle, however many of them there are.
    #[test]
    fn allows_acyclic_sync_helper_chain_from_async_function() {
        assert_accepted(
            r#"
fn leaf(n: i64) -> i64 {
    return n + 1;
}

fn middle(n: i64) -> i64 {
    return leaf(n) + leaf(n);
}

fn top(n: i64) -> i64 {
    return middle(n);
}

async fn run() -> i64 {
    return top(10);
}
"#,
            "an acyclic loop-free chain must remain callable",
        );
    }

    /// Perspective 12: A recursive *async* fn is not a sync helper: each recursive call
    /// spawns a task and the awaits are safepoints, so the worker is released.
    #[test]
    fn allows_self_recursive_async_function() {
        assert_accepted(
            r#"
async fn count(n: i64) -> i64 {
    if n <= 0 {
        return 0;
    }
    return 1 + await count(n - 1);
}

async fn run() -> i64 {
    return await count(10);
}
"#,
            "async recursion is preemptible and must not be flagged",
        );
    }

    /// Perspective 13: A sync helper that calls an async fn only creates a task; the async
    /// callee is not a node in the sync call graph, so no cycle is formed
    /// through it.
    #[test]
    fn sync_helper_calling_async_fn_is_not_a_cycle() {
        assert_accepted(
            r#"
async fn work(n: i64) -> i64 {
    return n + 1;
}

fn spawn_work(n: i64) -> Task<i64> {
    return spawn work(n);
}

async fn run() -> i64 {
    return await spawn_work(10);
}
"#,
            "an async callee must not make its sync caller a cycle",
        );
    }

    /// Perspective 14: Instance-method recursion through `self.` is a cycle. The call is
    /// recorded under the qualified method id, so the self-edge is visible.
    #[test]
    fn rejects_self_recursive_instance_method_from_async_method() {
        assert_recursion_rejected(
            r#"
class Work {
    fn down(self, n: i64) -> i64 {
        if n <= 0 {
            return 0;
        }
        return self.down(n - 1);
    }

    async fn run(self) -> i64 {
        return self.down(30);
    }
}
"#,
            "Work::down",
        );
    }

    /// Perspective 15: The same for a static method recursing through `Self::`.
    #[test]
    fn rejects_self_recursive_static_method_from_async_function() {
        assert_recursion_rejected(
            r#"
class Work {
    static fn down(n: i64) -> i64 {
        if n <= 0 {
            return 0;
        }
        return Self::down(n - 1);
    }
}

async fn run() -> i64 {
    return Work::down(30);
}
"#,
            "Work::down",
        );
    }

    /// Perspective 16: A cycle that crosses class boundaries is still a cycle.
    #[test]
    fn rejects_mutual_recursion_across_two_classes() {
        assert_recursion_rejected(
            r#"
class Even {
    static fn check(n: i64) -> bool {
        if n == 0 {
            return true;
        }
        return Odd::check(n - 1);
    }
}

class Odd {
    static fn check(n: i64) -> bool {
        if n == 0 {
            return false;
        }
        return Even::check(n - 1);
    }
}

async fn run() -> bool {
    return Even::check(30);
}
"#,
            "Even::check",
        );
    }

    /// Perspective 17: A select default case runs on the task's worker, so the rule
    /// applies there too.
    #[test]
    fn rejects_recursive_helper_in_select_default_case() {
        assert_recursion_rejected(
            &format!(
                "{RECURSIVE_FIB}
async fn run(ch: Channel<i64>) {{
    select {{
        default => {{ println(fib(30)); }}
    }}
}}
"
            ),
            "fib",
        );
    }

    /// Perspective 18: And in a receive case's body.
    #[test]
    fn rejects_recursive_helper_in_select_recv_case() {
        assert_recursion_rejected(
            &format!(
                "{RECURSIVE_FIB}
async fn run(ch: Channel<i64>) {{
    select {{
        let v = ch.recv() => {{ println(fib(v)); }}
    }}
}}
"
            ),
            "fib",
        );
    }

    /// Perspective 19: Imported modules are seeded through the same computation, so a
    /// recursive helper in another file is caught with the module note.
    #[test]
    fn rejects_cross_module_recursive_helper_from_async() {
        let analyzer = analyze_with_module(
            r#"
async fn run() -> i64 {
    return worker::fib(30);
}
"#,
            "worker",
            RECURSIVE_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "worker::fib", "worker");
        assert!(
            analyzer
                .errors
                .iter()
                .any(|e| e.message.contains("can run unbounded recursive work")),
            "cross-module recursion must use the recursion wording: {:#?}",
            analyzer.errors
        );
    }

    /// Perspective 20: The fixpoint runs inside the module too, so a module helper that
    /// merely reaches the module's cycle is rejected as well.
    #[test]
    fn rejects_cross_module_helper_reaching_recursion() {
        let analyzer = analyze_with_module(
            r#"
async fn run() -> i64 {
    return worker::wrapper(30);
}
"#,
            "worker",
            RECURSIVE_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "worker::wrapper", "worker");
    }

    /// Perspective 21: Single-item imports call the helper by a bare local name; the
    /// recursion verdict must follow the item, not the spelling.
    #[test]
    fn rejects_item_imported_recursive_helper_from_async() {
        let analyzer = analyze_with_item(
            r#"
async fn run() -> i64 {
    return fib(30);
}
"#,
            "fib",
            "fib",
            "worker",
            RECURSIVE_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "fib", "worker");
    }

    /// Perspective 22: `import worker::fib as f;` — the alias is the local name.
    #[test]
    fn respects_item_import_alias_for_recursive_helpers() {
        let analyzer = analyze_with_item(
            r#"
async fn run() -> i64 {
    return f(30);
}
"#,
            "f",
            "fib",
            "worker",
            RECURSIVE_MODULE,
        );
        assert_e0810_with_module_note(&analyzer, "f", "worker");
    }

    /// Perspective 23: the diagnostic names the target limitation and both
    /// remedies, and the secondary label must describe the
    /// cycle rather than a loop.
    #[test]
    fn recursion_diagnostic_carries_note_help_and_cycle_label() {
        let analyzer = analyze(&format!(
            "{RECURSIVE_FIB}
async fn run() -> i64 {{
    return fib(30);
}}
"
        ));
        let error = analyzer
            .errors
            .iter()
            .find(|e| e.code == ErrorCode::E0810)
            .expect("expected an E0810");
        assert!(
            error.notes.iter().any(|n| n == NONPREEMPTIBLE_NOTE),
            "missing the target-capability note: {error:#?}"
        );
        assert!(
            error.helps.iter().any(|h| h == NONPREEMPTIBLE_HELP),
            "help must name both remedies: {error:#?}"
        );
        assert!(
            error.labels.iter().any(|l| l.kind == LabelKind::Secondary
                && l.message == "this helper is part of, or reaches, a recursive call cycle"),
            "missing the recursion secondary label: {error:#?}"
        );
    }

    /// Perspective 24: Independent cycles are independent: both are flagged, and the
    /// result does not depend on iteration order. `calls` is a `HashSet`, so
    /// the SCC input is sorted; without that the component numbering — and
    /// with it the diagnostics — could vary between runs.
    #[test]
    fn flags_independent_cycles_deterministically() {
        let source = r#"
fn a(n: i64) -> i64 {
    if n <= 0 {
        return 0;
    }
    return a(n - 1);
}

fn b(n: i64) -> i64 {
    if n <= 0 {
        return 0;
    }
    return c(n - 1);
}

fn c(n: i64) -> i64 {
    return b(n);
}

fn plain(n: i64) -> i64 {
    return n + 1;
}

async fn run() -> i64 {
    return a(10) + b(10) + plain(10);
}
"#;
        let first = analyze(source);
        let messages: Vec<&str> = first.errors.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            messages,
            vec![
                "sync helper `a` can run unbounded recursive work in task context",
                "sync helper `b` can run unbounded recursive work in task context",
            ],
            "both cycles must be flagged, and `plain` must not be"
        );

        for _ in 0..8 {
            let again = analyze(source);
            let repeat: Vec<&str> = again.errors.iter().map(|e| e.message.as_str()).collect();
            assert_eq!(repeat, messages, "analysis must be deterministic");
        }
    }

    /// Perspective 25: the §2.3 probe verbatim. Exactly one call crosses from
    /// task context into the recursive SCC, so exactly one diagnostic is
    /// reported and its primary label sits on that call — not on `fib`'s
    /// definition, and not on the recursive calls inside `fib` itself, which
    /// are synchronous callers and perfectly legal.
    #[test]
    fn recursion_diagnostic_points_at_the_sole_task_context_entry() {
        let source = format!(
            "{RECURSIVE_FIB}
async fn fib_task() -> i64 {{
    return fib(40);
}}
"
        );
        let analyzer = analyze(&source);
        let reported: Vec<&Diagnostic> = analyzer
            .errors
            .iter()
            .filter(|e| e.code == ErrorCode::E0810)
            .collect();
        assert_eq!(
            reported.len(),
            1,
            "one task-context entry means one diagnostic: {:#?}",
            analyzer.errors
        );

        let primary = reported[0]
            .labels
            .iter()
            .find(|l| l.kind == LabelKind::Primary)
            .expect("expected a primary label");
        assert_eq!(
            primary.message,
            "this call can monopolize the scheduler worker"
        );
        assert_eq!(
            &source[primary.span.start..primary.span.end],
            "fib",
            "the primary label must sit on the `fib(40)` call inside `fib_task`"
        );
        // And that call is inside `fib_task`, past every recursive call in
        // `fib`'s own body.
        let fib_task_start = source.find("async fn fib_task").expect("fib_task");
        assert!(
            primary.span.start > fib_task_start,
            "the label must point into `fib_task`, not into `fib`"
        );
    }

    /// Module counterpart of [`RECURSIVE_FIB`], with a wrapper that only
    /// reaches the cycle.
    const RECURSIVE_MODULE: &str = r#"
fn fib(n: i64) -> i64 {
    if n < 2 {
        return n;
    }
    return fib(n - 1) + fib(n - 2);
}

fn wrapper(n: i64) -> i64 {
    return fib(n) + 1;
}

fn add_one(n: i64) -> i64 {
    return n + 1;
}
"#;

    // --- Shared structural AST walk ---
    //
    // The loop detector and the helper call graph both read the shared walk in
    // `parser::iter` instead of carrying their own hand-written traversals.
    // Both failure modes are silent: a loop the walk never reaches makes a
    // helper look preemptible, and a call the walk never reaches makes a
    // helper look loop-free. So every container gets its own program.

    /// `heavy`'s only loop sits somewhere inside `body`, and a task context
    /// calls it directly. The walk must find the loop wherever it is.
    fn assert_loop_is_reached(body: &str) {
        let source = format!(
            "fn heavy(n: i64) -> i64 {{\n{body}\n}}\n\nasync fn run() -> i64 {{\n    return heavy(10);\n}}\n"
        );
        assert_error_contains(
            &source,
            ErrorCode::E0810,
            "sync helper `heavy` with a loop is not preemptible in task context",
        );
    }

    /// `body` holds no loop that belongs to `heavy` itself, so a task context
    /// may call it.
    fn assert_no_loop_is_attributed(body: &str) {
        let source = format!(
            "fn heavy(n: i64) -> i64 {{\n{body}\n}}\n\nasync fn run() -> i64 {{\n    return heavy(10);\n}}\n"
        );
        let analyzer = analyze(&source);
        assert!(
            analyzer.errors.is_empty(),
            "no loop belongs to `heavy` here: {:#?}",
            analyzer.errors
        );
    }

    /// `wrapper` reaches the looping `heavy` from one expression position, and
    /// a task context calls `wrapper`. The walk must find the call edge.
    fn assert_call_edge_is_reached(wrapper: &str) {
        let source = format!(
            "fn heavy(n: i64) -> i64 {{\n    let mut i = 0;\n    while i < n {{\n        i = i + 1;\n    }}\n    return i;\n}}\n\n{wrapper}\n\nasync fn run() -> i64 {{\n    return wrapper(10);\n}}\n"
        );
        assert_error_contains(
            &source,
            ErrorCode::E0810,
            "sync helper `wrapper` with a loop is not preemptible in task context",
        );
    }

    #[test]
    fn walk_reaches_a_loop_in_an_if_then_branch() {
        assert_loop_is_reached(
            r#"    if n > 0 {
        let mut i = 0;
        while i < n {
            i = i + 1;
        }
    }
    return n;"#,
        );
    }

    /// Two statement levels down, in an else-branch: reaching it needs the walk
    /// to descend nested blocks, not only the statements of the outer one.
    #[test]
    fn walk_reaches_a_loop_in_a_nested_else_branch() {
        assert_loop_is_reached(
            r#"    if n > 0 {
        if n > 5 {
            return 0;
        } else {
            let mut i = 0;
            while i < n {
                i = i + 1;
            }
        }
    }
    return n;"#,
        );
    }

    #[test]
    fn walk_reaches_a_loop_in_a_match_arm_body() {
        assert_loop_is_reached(
            r#"    match n {
        1 => {
            let mut i = 0;
            while i < n {
                i = i + 1;
            }
        },
        _ => { println(0); }
    }
    return n;"#,
        );
    }

    /// A `for` statement is itself a loop, not merely a container for one.
    #[test]
    fn walk_reaches_a_for_statement_itself() {
        assert_loop_is_reached(
            r#"    let xs: Array<i64> = [1, 2, 3];
    for x in xs {
        println(x);
    }
    return n;"#,
        );
    }

    #[test]
    fn walk_reaches_a_loop_in_a_for_body() {
        assert_loop_is_reached(
            r#"    let xs: Array<i64> = [1, 2, 3];
    for x in xs {
        let mut i = 0;
        while i < x {
            i = i + 1;
        }
    }
    return n;"#,
        );
    }

    /// A lambda body is a separate callable, so a loop inside one is not the
    /// enclosing function's loop. The loop detector prunes lambda bodies.
    #[test]
    fn walk_does_not_attribute_a_lambda_body_loop_to_its_enclosing_function() {
        assert_no_loop_is_attributed(
            r#"    let spin: fn(i64) -> i64 = |x: i64| -> i64 {
        let mut i = 0;
        while i < x {
            i = i + 1;
        }
        return i;
    };
    return n;"#,
        );
    }

    /// A `defer` body runs at scope exit and is attributed to the deferred
    /// callable, so its loop is not the enclosing helper's loop either. This
    /// skip predates the shared walk and is preserved deliberately.
    #[test]
    fn walk_does_not_attribute_a_defer_body_loop_to_its_enclosing_function() {
        assert_no_loop_is_attributed(
            r#"    defer {
        let mut i = 0;
        while i < 3 {
            i = i + 1;
        }
    }
    return n;"#,
        );
    }

    #[test]
    fn walk_reaches_a_call_in_a_ternary_branch() {
        assert_call_edge_is_reached(
            r#"fn wrapper(n: i64) -> i64 {
    return n > 0 ? heavy(n) : 0;
}"#,
        );
    }

    #[test]
    fn walk_reaches_a_call_in_a_binary_operand() {
        assert_call_edge_is_reached(
            r#"fn wrapper(n: i64) -> i64 {
    return n + heavy(n);
}"#,
        );
    }

    #[test]
    fn walk_reaches_a_call_in_an_array_element() {
        assert_call_edge_is_reached(
            r#"fn wrapper(n: i64) -> i64 {
    let xs: Array<i64> = [heavy(n)];
    return n;
}"#,
        );
    }

    #[test]
    fn walk_reaches_a_call_in_a_unary_operand() {
        assert_call_edge_is_reached(
            r#"fn wrapper(n: i64) -> i64 {
    return -heavy(n);
}"#,
        );
    }

    #[test]
    fn walk_reaches_a_call_in_a_match_arm_body() {
        assert_call_edge_is_reached(
            r#"fn wrapper(n: i64) -> i64 {
    return match n {
        1 => heavy(n),
        _ => 0
    };
}"#,
        );
    }

    #[test]
    fn walk_reaches_a_call_in_a_constructor_argument() {
        assert_call_edge_is_reached(
            r#"class Cell {
    pub value: i64;

    pub static fn of(value: i64) -> i64 {
        return value;
    }

    pub fn take(self, other: i64) -> i64 {
        return self.value + other;
    }
}

fn wrapper(n: i64) -> i64 {
    let cell = new Cell(heavy(n));
    return n;
}"#,
        );
    }

    #[test]
    fn walk_reaches_a_call_in_a_static_call_argument() {
        assert_call_edge_is_reached(
            r#"class Cell {
    pub value: i64;

    pub static fn of(value: i64) -> i64 {
        return value;
    }
}

fn wrapper(n: i64) -> i64 {
    return Cell::of(heavy(n));
}"#,
        );
    }

    #[test]
    fn walk_reaches_a_call_in_a_method_call_argument() {
        assert_call_edge_is_reached(
            r#"class Cell {
    pub value: i64;

    pub fn take(self, other: i64) -> i64 {
        return self.value + other;
    }
}

fn wrapper(n: i64) -> i64 {
    let cell = new Cell(1);
    return cell.take(heavy(n));
}"#,
        );
    }

    /// A select case's own expressions are searched, not only its body. The
    /// hand-written detector this replaced looked at case bodies only, so this
    /// edge is newly visible — strictly safer, since missing it hides a loop.
    #[test]
    fn walk_reaches_a_call_in_a_select_case_expression() {
        assert_error_contains(
            r#"
fn heavy(n: i64) -> i64 {
    let mut i = 0;
    while i < n {
        i = i + 1;
    }
    return i;
}

fn wrapper(ch: Channel<i64>) -> i64 {
    select {
        ch.send(heavy(3)) => { println(1); }
        default => { println(0); }
    }
    return 0;
}

async fn run(ch: Channel<i64>) -> i64 {
    return wrapper(ch);
}
"#,
            ErrorCode::E0810,
            "sync helper `wrapper` with a loop is not preemptible in task context",
        );
    }

    /// A `let` binding becomes visible only after its own initializer, so the
    /// call on the right-hand side still names the top-level helper.
    #[test]
    fn a_let_binding_does_not_shadow_its_own_initializer() {
        assert_call_edge_is_reached(
            r#"fn wrapper(n: i64) -> i64 {
    let heavy = heavy(n);
    return heavy;
}"#,
        );
    }

    /// A shadowing binding dies with its block. After the block closes, the
    /// name resolves to the top-level helper again — this is the walk's
    /// `exit_scope` being observed from outside.
    #[test]
    fn a_shadowing_binding_does_not_outlive_its_block() {
        assert_call_edge_is_reached(
            r#"fn wrapper(n: i64) -> i64 {
    if n > 0 {
        let heavy: fn(i64) -> i64 = |x: i64| -> i64 { return x + 1; };
        println(heavy(1));
    }
    return heavy(n);
}"#,
        );
    }

    /// A parameter shadows a top-level helper for the whole body, so the call
    /// is indirect through a function value and creates no static edge.
    #[test]
    fn a_parameter_shadows_a_top_level_helper_for_the_whole_body() {
        let analyzer = analyze(
            r#"
fn heavy(n: i64) -> i64 {
    let mut i = 0;
    while i < n {
        i = i + 1;
    }
    return i;
}

fn wrapper(heavy: fn(i64) -> i64) -> i64 {
    return heavy(1);
}

async fn run() -> i64 {
    let op: fn(i64) -> i64 = |x: i64| -> i64 { return x + 1; };
    return wrapper(op);
}
"#,
        );
        assert!(
            analyzer.errors.is_empty(),
            "the parameter makes the call indirect: {:#?}",
            analyzer.errors
        );
    }

    /// A `for` binding shadows only inside the loop, and the walk's scope stack
    /// has to pop it: the call after the loop is a real edge again.
    #[test]
    fn a_for_binding_shadows_only_inside_its_loop() {
        assert_call_edge_is_reached(
            r#"fn wrapper(n: i64) -> i64 {
    let ops: Array<fn(i64) -> i64> = [];
    for heavy in ops {
        println(heavy(1));
    }
    return heavy(n);
}"#,
        );
    }
}
