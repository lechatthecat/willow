//! AST collection passes for the Cranelift backend (extracted from `mod.rs`).
//! Iterative walkers that gather string literals, lambdas, runtime-checked
//! names, and reference-debug strings from a `Program` before codegen.

use crate::parser::ast::ExprKind;
use crate::qualified_name::QualifiedName;
use std::collections::HashSet;

use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};

use super::type_helpers::debug_type_name;
use super::{reference_mode_name, reference_place_kind, reference_place_name};

pub(crate) fn collect_reference_debug_strings_in_program(program: &Program) -> Vec<String> {
    let mut out = HashSet::new();
    for value in [
        "<unknown>",
        "&",
        "&mut",
        "value",
        "local",
        "field",
        "array_element",
        "expression",
    ] {
        out.insert(value.to_string());
    }

    for item in &program.items {
        match item {
            Item::Effect(_) => {}
            Item::Function(f) => {
                out.insert(f.name.clone());
                collect_reference_debug_param_strings(&f.params, &mut out);
                collect_reference_debug_strings_in_block(&f.body, &mut out);
            }
            Item::Class(c) => {
                for method in &c.methods {
                    out.insert(QualifiedName::join(&c.name, &method.name));
                    out.insert(method.name.clone());
                    collect_reference_debug_param_strings(&method.params, &mut out);
                    collect_reference_debug_strings_in_block(&method.body, &mut out);
                }
                for ctor in &c.constructors {
                    out.insert(QualifiedName::join(&c.name, "init"));
                    out.insert("init".to_string());
                    collect_reference_debug_param_strings(&ctor.params, &mut out);
                    collect_reference_debug_strings_in_block(&ctor.body, &mut out);
                }
            }
            Item::Enum(_) | Item::Interface(_) => {} // no bodies
        }
    }

    let mut out: Vec<_> = out.into_iter().collect();
    out.sort_unstable();
    out
}

pub(crate) fn collect_reference_debug_param_strings(params: &[Param], out: &mut HashSet<String>) {
    for param in params {
        out.insert(param.name.clone());
        out.insert(debug_type_name(&param.ty));
        out.insert(reference_mode_name(&param.mode).to_string());
    }
}

/// Visit every call argument passed as `&place`, in source order, together with
/// the callee name a debug reference report would use for that call.
///
/// One walker backs two consumers with very different jobs — pre-declaring the
/// string literals the debug hook passes, and deciding which locals must be
/// stack-backed because their address is taken — so the two can never drift
/// apart on which arguments count as reference arguments.
pub(crate) fn walk_reference_args_in_block(block: &Block, visit: &mut dyn FnMut(&str, &CallArg)) {
    for event in AstWalk::new(AstEvent::Block(block)) {
        match event {
            AstEvent::CallArguments(expr) => match expr {
                Expr {
                    kind: ExprKind::Call { data: c },
                    ..
                } => visit_reference_args(&c.callee, &c.args, visit),
                Expr {
                    kind: ExprKind::MethodCall { data: c },
                    ..
                } => visit_reference_args(&c.method, &c.args, visit),
                Expr {
                    kind: ExprKind::StaticCall { data: c },
                    ..
                } => {
                    visit_reference_args(&QualifiedName::join(&c.class, &c.method), &c.args, visit)
                }
                Expr {
                    kind: ExprKind::New { data: c },
                    ..
                } => visit_reference_args(
                    &QualifiedName::join(&c.class_name, "init"),
                    &c.args,
                    visit,
                ),
                _ => unreachable!("argument event must identify a call"),
            },
            AstEvent::SuperArguments(s) => visit_reference_args("super.init", &s.args, visit),
            _ => {}
        }
    }
}

fn visit_reference_args(callee: &str, args: &[CallArg], visit: &mut dyn FnMut(&str, &CallArg)) {
    for arg in args {
        if matches!(&arg.mode, CallArgMode::Reference { .. }) {
            visit(callee, arg);
        }
    }
}

pub(crate) fn collect_reference_debug_strings_in_block(block: &Block, out: &mut HashSet<String>) {
    walk_reference_args_in_block(block, &mut |callee, arg| {
        out.insert(callee.to_string());
        out.insert(reference_place_kind(&arg.expr).to_string());
        out.insert(reference_place_name(&arg.expr));
    });
}

pub(crate) fn collect_string_literals_in_program(
    program: &Program,
    builtins: &crate::semantic::intrinsics::BuiltinCalls,
) -> Vec<String> {
    let mut out = Vec::new();
    for item in &program.items {
        match item {
            Item::Effect(_) => {}
            Item::Function(f) => collect_string_literals_in_block(&f.body, &mut out, builtins),
            Item::Class(c) => {
                for method in &c.methods {
                    collect_string_literals_in_block(&method.body, &mut out, builtins);
                }
                for ctor in &c.constructors {
                    collect_string_literals_in_block(&ctor.body, &mut out, builtins);
                }
                // Static-property initializers are emitted in __willow_static_init, so their
                // string literals must be declared too.
                for field in &c.fields {
                    if let Some(init) = &field.initializer {
                        collect_string_literals_in_expr(init, &mut out, builtins);
                    }
                }
            }
            Item::Enum(_) | Item::Interface(_) => {} // no bodies
        }
    }
    out
}

pub(crate) fn collect_string_literals_in_block(
    block: &Block,
    out: &mut Vec<String>,
    builtins: &crate::semantic::intrinsics::BuiltinCalls,
) {
    collect_strings(AstWalk::new(AstEvent::Block(block)), out, builtins);
}
pub(crate) fn collect_string_literals_in_expr(
    expr: &Expr,
    out: &mut Vec<String>,
    builtins: &crate::semantic::intrinsics::BuiltinCalls,
) {
    collect_strings(AstWalk::new(AstEvent::Expr(expr)), out, builtins);
}
fn collect_strings(
    walk: AstWalk<'_>,
    out: &mut Vec<String>,
    builtins: &crate::semantic::intrinsics::BuiltinCalls,
) {
    for event in walk {
        match event {
            AstEvent::Expr(Expr {
                kind: ExprKind::String { value },
                ..
            })
            | AstEvent::Pattern(Pattern::LiteralString(value, ..)) => out.push(value.clone()),
            AstEvent::ExitExpr(Expr {
                kind: ExprKind::Call { data: c },

                id: _c_id,
                ..
            }) if matches!(
                builtins.free(&_c_id.to_owned()),
                Some(
                    crate::semantic::intrinsics::FreeBuiltin::Format
                        | crate::semantic::intrinsics::FreeBuiltin::Panic
                )
            ) =>
            {
                if let Some(Expr {
                    kind: ExprKind::String { value: spec },
                    ..
                }) = c.args.first().map(|a| &a.expr)
                    && let Ok(segments) = crate::interpolate::parse_spec(spec)
                {
                    out.push(String::new());
                    for segment in segments {
                        if let crate::interpolate::Segment::Literal(text) = segment {
                            out.push(text);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Collect borrowed nodes in the existing postorder. The retained Program owns
/// each body once, even when lambdas are deeply nested.
pub(crate) fn collect_lambda_nodes(program: &Program) -> Vec<Expr<&LambdaExpr>> {
    let mut out = Vec::new();
    for item in &program.items {
        match item {
            Item::Effect(_) => {}
            Item::Function(f) => {
                collect_lambda_nodes_from_walk(AstWalk::new(AstEvent::Block(&f.body)), &mut out)
            }
            Item::Class(c) => {
                for method in &c.methods {
                    collect_lambda_nodes_from_walk(
                        AstWalk::new(AstEvent::Block(&method.body)),
                        &mut out,
                    );
                }
                for ctor in &c.constructors {
                    collect_lambda_nodes_from_walk(
                        AstWalk::new(AstEvent::Block(&ctor.body)),
                        &mut out,
                    );
                }
                for field in &c.fields {
                    if let Some(init) = &field.initializer {
                        collect_lambda_nodes_from_walk(
                            AstWalk::new(AstEvent::Expr(init)),
                            &mut out,
                        );
                    }
                }
            }
            Item::Enum(_) | Item::Interface(_) => {}
        }
    }
    out
}

pub(crate) fn collect_lambdas_in_program(program: &Program) -> Vec<(String, Expr<&LambdaExpr>)> {
    collect_lambda_nodes(program)
        .into_iter()
        .enumerate()
        .map(|(index, lambda)| (super::symbols::lambda_symbol(index), lambda))
        .collect()
}

fn collect_lambda_nodes_from_walk<'a>(walk: AstWalk<'a>, out: &mut Vec<Expr<&'a LambdaExpr>>) {
    for event in walk {
        if let AstEvent::ExitExpr(
            node @ Expr {
                kind: ExprKind::Lambda { data },
                ..
            },
        ) = event
        {
            out.push(node.with_kind(data.as_ref()));
        }
    }
}

/// Every member name a debug build may have to name at runtime: the field and
/// method names a nil check reports, plus the callee names a call-stack frame
/// carries. Both are emitted as static bytes, so a name missing from this set
/// has no data segment to point at and the site that wanted it is silently
/// skipped.
pub(crate) fn collect_nil_check_names(program: &Program) -> Vec<String> {
    let mut out = std::collections::HashSet::new();
    for item in &program.items {
        match item {
            Item::Effect(_) => {}
            Item::Function(f) => collect_nil_check_names_in_block(&f.body, &mut out),
            Item::Class(c) => {
                for m in &c.methods {
                    collect_nil_check_names_in_block(&m.body, &mut out);
                }
                for ctor in &c.constructors {
                    collect_nil_check_names_in_block(&ctor.body, &mut out);
                }
            }
            Item::Enum(_) | Item::Interface(_) => {} // no bodies
        }
    }
    let mut out: Vec<_> = out.into_iter().collect();
    out.sort_unstable();
    out
}

pub(crate) fn collect_nil_check_names_in_block(block: &Block, out: &mut HashSet<String>) {
    for event in AstWalk::new(AstEvent::Block(block)) {
        match event {
            AstEvent::Expr(Expr {
                kind: ExprKind::FieldAccess { field: name, .. },
                ..
            }) => {
                out.insert(name.clone());
            }
            AstEvent::Expr(Expr {
                kind: ExprKind::MethodCall { data: m },
                ..
            }) => {
                out.insert(m.method.as_str().to_owned());
            }
            AstEvent::Expr(Expr {
                kind: ExprKind::StaticCall { data: s },
                ..
            }) => {
                out.insert(QualifiedName::join(&s.class, &s.method));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::Span;

    #[test]
    fn nested_lambda_inventory_borrows_each_body_once() {
        for depth in [128, 256, 512, 2048] {
            let tokens = crate::lexer::Lexer::new("fn main() {}").tokenize().unwrap();
            let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty());
            let mut node = Expr {
                kind: ExprKind::Integer { value: 1 },
                span: Span::dummy(),
                id: ExprId::fresh(),
            };
            let mut addresses = Vec::new();
            for level in 0..depth {
                let body = if level % 2 == 0 {
                    LambdaBody::Expr(Box::new(node))
                } else {
                    LambdaBody::Block(Block {
                        id: BodyId::fresh(),
                        span: Span::dummy(),
                        stmts: vec![Stmt::Expr(ExprStmt {
                            expr: node,
                            span: Span::dummy(),
                        })],
                    })
                };
                let data = Box::new(LambdaExpr {
                    params: Vec::new(),
                    return_type: None,
                    body,
                });
                addresses.push(std::ptr::from_ref(data.as_ref()));
                node = Expr {
                    kind: ExprKind::Lambda { data },
                    span: Span::dummy(),
                    id: ExprId::fresh(),
                };
            }
            let Item::Function(function) = &mut program.items[0] else {
                unreachable!()
            };
            function.body.stmts.push(Stmt::Expr(ExprStmt {
                expr: node,
                span: Span::dummy(),
            }));
            let expressions = AstWalk::new(AstEvent::Block(&function.body))
                .filter(|event| matches!(event, AstEvent::Expr(_)))
                .count();
            let entries = collect_lambdas_in_program(&program);
            assert_eq!(entries.len(), depth);
            for (index, (name, node)) in entries.iter().enumerate() {
                assert_eq!(name, &super::super::symbols::lambda_symbol(index));
                assert_eq!(
                    std::ptr::from_ref(node.kind),
                    addresses[index],
                    "must borrow the original body, not a subtree clone"
                );
            }
            assert_eq!(expressions, depth + 1);
            println!(
                "lambda depth={depth} source_nodes={expressions} borrowed_entries={} copied_nodes=0",
                entries.len()
            );
        }
    }

    #[test]
    fn deep_collection_uses_a_one_megabyte_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let span = Span::new(0, 0, 1, 1);
                let mut expr = Expr {
                    kind: ExprKind::String {
                        value: "deep".into(),
                    },
                    span,
                    id: ExprId::fresh(),
                };
                for _ in 0..50_000 {
                    expr = Expr {
                        kind: ExprKind::TryPropagate {
                            expr: Box::new(expr),
                        },
                        span,
                        id: ExprId::fresh(),
                    };
                }
                let mut strings = Vec::new();
                collect_string_literals_in_expr(&expr, &mut strings, &Default::default());
                assert_eq!(strings, ["deep"]);
                drop(expr);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
