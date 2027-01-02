//! Human-readable dump of the typed HIR — typed HIR lowering.
//!
//! Every expression is rendered with a trailing `: <type>` so the dump makes
//! the whole point of the HIR visible: types are attached to nodes, not
//! re-derived. Used by the `--emit-hir` build flag.

use crate::parser::ast::{BinOp, Type, UnaryOp};

use super::typed_ast::{
    HirDeferBody, HirExpr, HirExprKind, HirFunction, HirGuard, HirPattern, HirProgram, HirStmt,
    LocalArena, LocalId,
};

/// Render a whole HIR program as indented pseudo-code with inline types.
pub fn format_program(program: &HirProgram) -> String {
    let mut out = String::new();
    for f in &program.functions {
        format_function(f, 0, &mut out);
    }
    for c in &program.classes {
        out.push_str(&format!("class {} {{\n", c.name));
        for method in &c.methods {
            format_function(method, 1, &mut out);
        }
        out.push_str("}\n");
    }
    out
}

fn format_function(f: &HirFunction, level: usize, out: &mut String) {
    let locals = Some(&f.locals);
    let params = f
        .params
        .iter()
        .map(|p| {
            let amp = if p.by_reference { "&" } else { "" };
            format!("{}: {amp}{}", local_name(locals, p.name), type_str(&p.ty))
        })
        .collect::<Vec<_>>()
        .join(", ");
    indent(level, out);
    out.push_str(&format!(
        "fn {}({}) -> {}",
        f.name,
        params,
        type_str(&f.return_type)
    ));
    for (kind, clauses) in [("requires", &f.requires), ("ensures", &f.ensures)] {
        for clause in clauses {
            out.push_str(&format!(" {kind} {}", format_expr(clause, locals)));
        }
    }
    out.push_str(" {\n");
    for stmt in &f.body {
        format_stmt(stmt, level + 1, out, locals);
    }
    indent(level, out);
    out.push_str("}\n");
}

fn indent(level: usize, out: &mut String) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

#[willow_continuations::function(format_expr, format_stmt)]
fn format_stmt(stmt: &HirStmt, level: usize, out: &mut String, locals: Option<&LocalArena>) {
    indent(level, out);
    match stmt {
        HirStmt::Break { .. } => out.push_str("break;\n"),
        HirStmt::Continue { .. } => out.push_str("continue;\n"),
        HirStmt::Defer { body, .. } => match body {
            HirDeferBody::Expr(e) => out.push_str(&format!("defer {};\n", format_expr(e, locals))),
            HirDeferBody::Block(stmts) => {
                out.push_str("defer {\n");
                for stmt in stmts {
                    format_stmt(stmt, level + 1, out, locals);
                }
                indent(level, out);
                out.push_str("}\n");
            }
        },
        HirStmt::Lock {
            walk,
            additional,
            mode,
            target,
            binding,
            mutable,
            body,
            ..
        } => {
            let binding = local_name(locals, *binding);
            let mutability = if *mutable { "mut " } else { "" };
            out.push_str(&format!(
                "{}{} {} as {mutability}{binding}",
                mode.keyword(),
                if *walk { " walk" } else { "" },
                format_expr(target, locals)
            ));
            for member in additional {
                let prefix = match member.mode {
                    crate::parser::ast::LockMode::Read => "read ",
                    crate::parser::ast::LockMode::Write => "write ",
                    _ => "",
                };
                let mutable = if member.mutable { "mut " } else { "" };
                out.push_str(&format!(
                    ", {prefix}{} as {mutable}{}",
                    format_expr(&member.target, locals),
                    local_name(locals, member.binding)
                ));
            }
            out.push_str(" {\n");
            for stmt in body {
                format_stmt(stmt, level + 1, out, locals);
            }
            indent(level, out);
            out.push_str("}\n");
        }
        HirStmt::Let {
            name,
            mutable,
            ty,
            value,
            ..
        } => {
            let name = local_name(locals, *name);
            let kw = if *mutable { "let mut" } else { "let" };
            // A binding type that differs from the initialiser's is a widening
            // annotation (`let a: Animal = new Dog();`) and is worth showing.
            if ty == &value.ty {
                out.push_str(&format!("{kw} {name} = {};\n", format_expr(value, locals)));
            } else {
                out.push_str(&format!(
                    "{kw} {name}: {} = {};\n",
                    type_text(ty),
                    format_expr(value, locals)
                ));
            }
        }
        HirStmt::Assign { name, value, .. } => {
            let name = local_name(locals, *name);
            out.push_str(&format!("{name} = {};\n", format_expr(value, locals)));
        }
        HirStmt::If {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            out.push_str(&format!("if {} {{\n", format_expr(cond, locals)));
            for s in then_branch {
                format_stmt(s, level + 1, out, locals);
            }
            indent(level, out);
            out.push('}');
            if let Some(else_branch) = else_branch {
                out.push_str(" else {\n");
                for s in else_branch {
                    format_stmt(s, level + 1, out, locals);
                }
                indent(level, out);
                out.push('}');
            }
            out.push('\n');
        }
        HirStmt::While { cond, body, .. } => {
            out.push_str(&format!("while {} {{\n", format_expr(cond, locals)));
            for s in body {
                format_stmt(s, level + 1, out, locals);
            }
            indent(level, out);
            out.push_str("}\n");
        }
        HirStmt::Return { value, .. } => match value {
            Some(v) => out.push_str(&format!("return {};\n", format_expr(v, locals))),
            None => out.push_str("return;\n"),
        },
        HirStmt::Expr(e) => out.push_str(&format!("{};\n", format_expr(e, locals))),
        HirStmt::For {
            name,
            iterable,
            body,
            ..
        } => {
            let name = local_name(locals, *name);
            out.push_str(&format!(
                "for {name} in {} {{\n",
                format_expr(iterable, locals)
            ));
            for s in body {
                format_stmt(s, level + 1, out, locals);
            }
            indent(level, out);
            out.push_str("}\n");
        }
        HirStmt::FieldAssign {
            object,
            field,
            value,
            ..
        } => {
            out.push_str(&format!(
                "{}.{field} = {};\n",
                format_expr(object, locals),
                format_expr(value, locals)
            ));
        }
        HirStmt::IndexAssign {
            array,
            index,
            value,
            ..
        } => {
            out.push_str(&format!(
                "{}[{}] = {};\n",
                format_expr(array, locals),
                format_expr(index, locals),
                format_expr(value, locals)
            ));
        }
        HirStmt::StaticFieldAssign {
            class,
            field,
            value,
            ..
        } => {
            out.push_str(&format!(
                "{class}::{field} = {};\n",
                format_expr(value, locals)
            ));
        }
        HirStmt::SuperInit { args, .. } => {
            let args = args
                .iter()
                .map(|expr| format_expr(expr, locals))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("super.init({args});\n"));
        }
    }
}

/// Render an expression with its resolved type as a `<expr>: <type>` suffix.
#[willow_continuations::function(format_expr, format_stmt)]
fn format_expr(e: &HirExpr, locals: Option<&LocalArena>) -> String {
    let inner = match &e.kind {
        HirExprKind::StaticArray(value) => format!("static {value:?}"),
        HirExprKind::Int(n) => n.to_string(),
        HirExprKind::Float(f) => format!("{f:?}"),
        HirExprKind::Bool(b) => b.to_string(),
        HirExprKind::Str(s) => format!("{s:?}"),
        HirExprKind::Var(name) => local_name(locals, *name).into_owned(),
        HirExprKind::Storage(id) => format!("storage%{}", id.0),
        HirExprKind::FnRef(name) => name.to_string(),
        HirExprKind::Binary { op, lhs, rhs } => {
            format!(
                "({} {} {})",
                format_expr(lhs, locals),
                binop_str(op),
                format_expr(rhs, locals)
            )
        }
        HirExprKind::Unary { op, operand } => {
            format!("{}{}", unaryop_str(op), format_expr(operand, locals))
        }
        HirExprKind::Invoke { callee, args, .. } => format!(
            "({})({})",
            format_expr(callee, locals),
            args.iter()
                .map(|e| format_expr(e, locals))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        HirExprKind::Call { callee, args, .. } => {
            let args = args
                .iter()
                .map(|expr| format_expr(expr, locals))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{callee}({args})")
        }
        HirExprKind::Print {
            values,
            newline,
            stderr,
        } => {
            let name = if *stderr {
                if *newline { "eprintln" } else { "eprint" }
            } else if *newline {
                "println"
            } else {
                "print"
            };
            format!(
                "{name}({})",
                values
                    .iter()
                    .map(|e| format_expr(e, locals))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
        HirExprKind::Array { elements } => {
            let items = elements
                .iter()
                .map(|expr| format_expr(expr, locals))
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{items}]")
        }
        HirExprKind::Index { array, index } => {
            format!(
                "{}[{}]",
                format_expr(array, locals),
                format_expr(index, locals)
            )
        }
        HirExprKind::Ternary {
            condition,
            then_expr,
            else_expr,
        } => format!(
            "({} ? {} : {})",
            format_expr(condition, locals),
            format_expr(then_expr, locals),
            format_expr(else_expr, locals)
        ),
        HirExprKind::New { class, args } => {
            let args = args
                .iter()
                .map(|expr| format_expr(expr, locals))
                .collect::<Vec<_>>()
                .join(", ");
            format!("new {class}({args})")
        }
        HirExprKind::FieldAccess { object, field } => {
            format!("{}.{field}", format_expr(object, locals))
        }
        HirExprKind::MethodCall {
            object,
            method,
            args,
            super_class,
            ..
        } => {
            let args = args
                .iter()
                .map(|expr| format_expr(expr, locals))
                .collect::<Vec<_>>()
                .join(", ");
            match super_class {
                Some(base) => format!("super({base}).{method}({args})"),
                None => format!("{}.{method}({args})", format_expr(object, locals)),
            }
        }
        HirExprKind::ObjectLiteral { class, fields } => {
            let mut rendered = Vec::with_capacity(fields.len());
            for (name, value) in fields {
                let value = format_expr(value, locals);
                rendered.push(format!("{name}: {value}"));
            }
            let items = rendered.join(", ");
            format!("{class} {{ {items} }}")
        }
        HirExprKind::StaticField { class, field } => format!("{class}::{field}"),
        HirExprKind::StaticCall {
            class,
            method,
            args,
        } => {
            let args = args
                .iter()
                .map(|expr| format_expr(expr, locals))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{class}::{method}({args})")
        }
        HirExprKind::ReferenceArg { place } => format!("&{}", format_expr(place, locals)),
        HirExprKind::Range { start, end } => {
            format!(
                "({}..{})",
                format_expr(start, locals),
                format_expr(end, locals)
            )
        }
        HirExprKind::Spawn { call } => format!("spawn {}", format_expr(call, locals)),
        HirExprKind::TryPropagate { inner } => format!("{}?", format_expr(inner, locals)),
        HirExprKind::Lambda {
            locals: lambda_locals,
            params,
            captures,
            body,
            ..
        } => {
            let params = params
                .iter()
                .map(|p| {
                    format!(
                        "{}: {}",
                        local_name(Some(lambda_locals), p.name),
                        type_str(&p.ty)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            // The environment is printed before the parameters because that is
            // the order the lifted body binds them in.
            let captures = if captures.is_empty() {
                String::new()
            } else {
                format!(
                    "[{}] ",
                    captures
                        .iter()
                        .map(|c| format!(
                            "{} = {}: {}",
                            local_name(Some(lambda_locals), c.name),
                            local_name(locals, c.source),
                            type_str(&c.ty)
                        ))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            let mut body_text = String::new();
            for s in body {
                format_stmt(s, 0, &mut body_text, Some(lambda_locals));
            }
            format!(
                "{captures}|{params}| {{ {} }}",
                body_text.trim_end().replace('\n', " ")
            )
        }
        HirExprKind::Match { scrutinee, arms } => {
            let arms = arms
                .iter()
                .map(|arm| {
                    let mut body_text = String::new();
                    for s in &arm.body {
                        format_stmt(s, 0, &mut body_text, locals);
                    }
                    let mut guard = String::new();
                    for (index, step) in arm.guard.iter().enumerate() {
                        guard.push_str(if index == 0 { " if " } else { " && " });
                        if let HirGuard::Let { pattern, .. } = step {
                            guard.push_str("let ");
                            guard.push_str(&format_pattern(pattern, locals));
                            guard.push_str(" = ");
                        }
                        guard.push_str(&format_expr(step.expr(), locals));
                    }
                    format!(
                        "{}{guard} => {{ {} }}",
                        format_pattern(&arm.pattern, locals),
                        body_text.trim_end().replace('\n', " ")
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("match {} {{ {arms} }}", format_expr(scrutinee, locals))
        }
        HirExprKind::Select { .. } => "select { .. }".to_string(),
    };
    format!("{inner}: {}", type_str(&e.ty))
}

/// Expression rendering for private source-graph regression fixtures.
#[cfg(test)]
pub(crate) fn expr_text(e: &HirExpr) -> String {
    format_expr(e, None)
}

fn local_name(locals: Option<&LocalArena>, id: LocalId) -> std::borrow::Cow<'_, str> {
    match locals {
        Some(locals) => std::borrow::Cow::Borrowed(locals.name(id)),
        None => std::borrow::Cow::Owned(id.to_string()),
    }
}

/// Type rendering shared with the LIR dump (`lowered.rs`).
pub(crate) fn type_text<N: std::fmt::Display>(ty: &Type<N>) -> String {
    type_str(ty)
}

fn format_pattern(p: &HirPattern, locals: Option<&LocalArena>) -> String {
    match p {
        HirPattern::Wildcard => "_".to_string(),
        HirPattern::Binding { name, ty } => {
            format!("{}: {}", local_name(locals, *name), type_str(ty))
        }
        HirPattern::LiteralBool(b) => b.to_string(),
        HirPattern::LiteralInt(n) => n.to_string(),
        HirPattern::LiteralString(value) => format!("{value:?}"),
        HirPattern::EnumVariant { enum_name, variant } => format!("{enum_name}::{variant}"),
        HirPattern::EnumVariantTuple {
            enum_name,
            variant,
            bindings,
        } => {
            let bindings = bindings
                .iter()
                .map(|(name, ty)| {
                    format!(
                        "{}: {}",
                        name.map_or_else(|| "_".into(), |id| local_name(locals, id).into_owned()),
                        type_str(ty)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("{enum_name}::{variant}({bindings})")
        }
        HirPattern::ClassDowncast {
            class_name,
            binding,
            binding_ty,
        } => format!(
            "{class_name}({}: {})",
            binding.map_or_else(|| "_".into(), |id| local_name(locals, id).into_owned()),
            type_str(binding_ty)
        ),
    }
}

/// The source spelling of a binary operator. Shared with backend
/// diagnostics so an operator is named the same way everywhere.
pub(crate) fn binop_str(op: &BinOp) -> &'static str {
    op.symbol()
}

fn unaryop_str(op: &UnaryOp) -> &'static str {
    match op {
        UnaryOp::Neg => "-",
        UnaryOp::Not => "!",
    }
}

fn type_str<N: std::fmt::Display>(ty: &Type<N>) -> String {
    enum Part<'a, N> {
        Ty(&'a Type<N>),
        Text(&'static str),
        Length(u64),
    }
    let mut pending = vec![Part::Ty(ty)];
    let mut out = String::new();
    while let Some(part) = pending.pop() {
        let ty = match part {
            Part::Length(n) => {
                out.push_str(&n.to_string());
                continue;
            }
            Part::Ty(ty) => ty,
            Part::Text(text) => {
                out.push_str(text);
                continue;
            }
        };
        match ty {
            Type::I8 => out.push_str("i8"),
            Type::Reference(element, mutable) => {
                out.push_str(if *mutable { "&mut " } else { "&" });
                pending.push(Part::Ty(element));
            }
            Type::I16 => out.push_str("i16"),
            Type::I32 => out.push_str("i32"),
            Type::U16 => out.push_str("u16"),
            Type::U32 => out.push_str("u32"),
            Type::U64 => out.push_str("u64"),
            Type::Char => out.push_str("char"),
            Type::U8 => out.push_str("u8"),
            Type::I64 => out.push_str("i64"),
            Type::F64 => out.push_str("f64"),
            Type::Bool => out.push_str("bool"),
            Type::String => out.push_str("String"),
            Type::Void => out.push_str("void"),
            Type::Never => out.push_str("never"),
            Type::Named(name) => {
                use std::fmt::Write;
                let at = out.len();
                write!(out, "{name}").expect("string write");
                // A copied default's receiver is shown by its own name.
                //
                if out[at..].starts_with(crate::semantic::ids::FOREIGN_RECEIVER_PREFIX) {
                    out.replace_range(
                        at..at + crate::semantic::ids::FOREIGN_RECEIVER_PREFIX.len(),
                        "",
                    );
                }
            }
            Type::FixedArray(inner, n) => {
                out.push('[');
                pending.extend([
                    Part::Text("]"),
                    Part::Length(*n),
                    Part::Text("; "),
                    Part::Ty(inner),
                ]);
            }
            Type::Array(inner) => {
                out.push_str("Array<");
                pending.push(Part::Text(">"));
                pending.push(Part::Ty(inner));
            }
            Type::Generic(name, args) => {
                use std::fmt::Write;
                write!(out, "{name}<").expect("string write");
                pending.push(Part::Text(">"));
                for (index, arg) in args.iter().enumerate().rev() {
                    pending.push(Part::Ty(arg));
                    if index > 0 {
                        pending.push(Part::Text(", "));
                    }
                }
            }
            Type::Fn(params, ret, _) | Type::Closure(params, ret, _) => {
                // One user-facing function type: the shareable/task-local
                // kind is a checker fact, not part of the spelling.
                out.push_str("fn(");
                pending.push(Part::Ty(ret));
                pending.push(Part::Text(") -> "));
                for (index, param) in params.iter().enumerate().rev() {
                    pending.push(Part::Ty(param));
                    if index > 0 {
                        pending.push(Part::Text(", "));
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::lower::lower_program;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    fn dump(src: &str) -> String {
        let tokens = Lexer::new(src).tokenize().expect("lexing failed");
        let (program, errs) = Parser::new(tokens).parse();
        assert!(errs.is_empty(), "parse errors: {errs:?}");
        let (hir, diags) = lower_program(&program);
        assert!(diags.is_empty(), "lowering diagnostics: {diags:?}");
        format_program(&hir)
    }

    /// Like [`dump`], but checked first so std library methods resolve.
    fn dump_checked(src: &str) -> String {
        let source = format!("import std::collections::Array; {src}");
        let (program, errs) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errs.is_empty(), "parse errors: {errs:?}");
        let mut checker = crate::semantic::TypeChecker::new();
        crate::register_prelude(&mut checker).unwrap();
        checker.check_program(&program);
        let facts = crate::ir::lower::SemanticFacts::from_checker(&checker);
        let (hir, diags) = crate::ir::lower::lower_program_with(&program, &facts);
        assert!(diags.is_empty(), "lowering diagnostics: {diags:?}");
        format_program(&hir)
    }

    // 1. function signature renders params + return type
    #[test]
    fn dump_01_signature() {
        let text = dump("fn add(a: i64, b: i64) -> i64 { return a + b; }");
        assert!(text.contains("fn add(a: i64, b: i64) -> i64 {"), "{text}");
    }

    // 2. every expression carries its type as a `: ty` suffix
    #[test]
    fn dump_02_types_on_expressions() {
        let text = dump("fn add(a: i64, b: i64) -> i64 { return a + b; }");
        assert!(text.contains("return (a: i64 + b: i64): i64;"), "{text}");
    }

    // 3. comparison renders as bool
    #[test]
    fn dump_03_comparison_is_bool() {
        let text = dump("fn f(a: i64) -> bool { return a < 10; }");
        assert!(text.contains("(a: i64 < 10: i64): bool"), "{text}");
    }

    // 4. if/return nest with indentation and a typed condition
    #[test]
    fn dump_04_if_block() {
        let text = dump("fn f(n: i64) -> i64 { if n <= 1 { return n; } return 0; }");
        assert!(text.contains("if (n: i64 <= 1: i64): bool {"), "{text}");
        assert!(text.contains("    return n: i64;"), "{text}");
    }

    // 5. calls render with typed arguments and the callee return type
    #[test]
    fn dump_05_call() {
        let text = dump("fn g(x: i64) -> i64 { return x; } fn f() -> i64 { return g(2); }");
        assert!(text.contains("return g(2: i64): i64;"), "{text}");
    }

    // 6. print renders with void type
    #[test]
    fn dump_06_print_void() {
        let text = dump("fn f() { print(1); }");
        assert!(text.contains("print(1: i64): void;"), "{text}");
    }

    // 7. array literal renders with its element types and Array<_> type
    #[test]
    fn dump_07_array_literal() {
        let text = dump("fn f() { let xs = [1, 2]; }");
        assert!(
            text.contains("let xs = [1: i64, 2: i64]: Array<i64>;"),
            "{text}"
        );
    }

    // 8. index renders array and index with the element type
    #[test]
    fn dump_08_index() {
        let text = dump("fn f() -> i64 { let xs = [7]; return xs[0]; }");
        assert!(
            text.contains("return xs: Array<i64>[0: i64]: i64;"),
            "{text}"
        );
    }

    // 9. ternary renders cond/then/else with the branch type
    #[test]
    fn dump_09_ternary() {
        let text = dump("fn f(c: bool) -> i64 { return c ? 1 : 2; }");
        assert!(
            text.contains("return (c: bool ? 1: i64 : 2: i64): i64;"),
            "{text}"
        );
    }

    // 10. `new` renders with typed args and the class type
    #[test]
    fn dump_10_new() {
        let text = dump("class Box { pub v: i64; } fn f() { let b = new Box(7); }");
        assert!(text.contains("let b = new Box(7: i64): Box;"), "{text}");
    }

    // 11. field access renders object.field with the field type
    #[test]
    fn dump_11_field_access() {
        let text =
            dump("class Box { pub v: i64; } fn f() -> i64 { let b = new Box(7); return b.v; }");
        assert!(text.contains("return b: Box.v: i64;"), "{text}");
    }

    // 12. method call renders object.method(args) with the return type
    #[test]
    fn dump_12_method_call() {
        let text = dump(
            "class Box { pub v: i64; pub fn get(self) -> i64 { return self.v; } } \
             fn f() -> i64 { let b = new Box(7); return b.get(); }",
        );
        assert!(text.contains("return b: Box.get(): i64;"), "{text}");
    }

    // 13. a class method body renders nested under the class with a typed `self`
    #[test]
    fn dump_13_class_method_body() {
        let text = dump("class Box { pub v: i64; pub fn get(self) -> i64 { return self.v; } }");
        assert!(text.contains("class Box {"), "{text}");
        assert!(text.contains("  fn get(self: Box) -> i64 {"), "{text}");
        assert!(text.contains("    return self: Box.v: i64;"), "{text}");
    }

    // 14. a `for` loop renders with a typed iterable and body
    #[test]
    fn dump_14_for_loop() {
        let text = dump("fn f() { let xs = [1]; for v in xs { print(v); } }");
        assert!(text.contains("for v in xs: Array<i64> {"), "{text}");
        assert!(text.contains("    print(v: i64): void;"), "{text}");
    }

    // 15. an object literal renders class + typed field values
    #[test]
    fn dump_15_object_literal() {
        let text = dump("class P { x: i64; } fn f() { let p = P { x: 1 }; }");
        assert!(text.contains("let p = P { x: 1: i64 }: P;"), "{text}");
    }

    // 16. static field read and static call render with `::`
    #[test]
    fn dump_16_static_members() {
        let read = dump("class C { static v: i64 = 0; } fn f() -> i64 { return C::v; }");
        assert!(read.contains("return C::v: i64;"), "{read}");
        let call = dump(
            "class C { static fn make() -> i64 { return 1; } } fn f() -> i64 { return C::make(); }",
        );
        assert!(call.contains("return C::make(): i64;"), "{call}");
    }

    // 17. assignment statements render field/index/static targets
    #[test]
    fn dump_17_assignments() {
        let text = dump(
            "class C { x: i64; static mut t: i64 = 0; } \
             fn f() { let p = new C(1); p.x = 2; let xs = [1]; xs[0] = 9; C::t = 5; }",
        );
        assert!(text.contains("p: C.x = 2: i64;"), "{text}");
        assert!(text.contains("xs: Array<i64>[0: i64] = 9: i64;"), "{text}");
        assert!(text.contains("C::t = 5: i64;"), "{text}");
    }

    // 18. range and ordinary call render with their types
    #[test]
    fn dump_18_range_and_call() {
        let text = dump(
            "fn g() -> i64 { return 1; } fn f() -> i64 { for i in 0..2 { print(i); } return g(); }",
        );
        assert!(
            text.contains("for i in (0: i64..2: i64): Range<i64> {"),
            "{text}"
        );
        assert!(text.contains("return g(): i64;"), "{text}");
    }

    // 19. `?` renders with the unwrapped success type
    #[test]
    fn dump_19_try_propagate() {
        let text = dump("fn f(r: Result<i64, String>) -> i64 { return r?; }");
        assert!(
            text.contains("return r: Result<i64, String>?: i64;"),
            "{text}"
        );
    }

    // 20. a lambda renders params, body, and its fn type
    #[test]
    fn dump_20_lambda() {
        let text = dump("fn f() { let d = |x: i64| x * 2; }");
        assert!(
            text.contains("let d = |x: i64| { return (x: i64 * 2: i64): i64; }: fn(i64) -> i64;"),
            "{text}"
        );
    }

    // 21. super.init renders inside a lowered constructor
    #[test]
    fn dump_21_super_init() {
        let text = dump(
            "open class A { v: i64; init(self, v: i64) { self.v = v; } } \
             class B extends A { init(self, v: i64) { super.init(v); } }",
        );
        assert!(text.contains("super.init(v: i64);"), "{text}");
        assert!(
            text.contains("fn init(self: B, v: i64) -> void {"),
            "{text}"
        );
    }

    // 22. match renders arms with typed pattern bindings and the arm type
    #[test]
    fn dump_22_match() {
        let text =
            dump("fn f(o: Option<i64>) -> i64 { return match o { Some(v) => v, None => -1, }; }");
        assert!(text.contains("match o: Option<i64> {"), "{text}");
        assert!(
            text.contains("Option::Some(v: i64) => { v: i64; }"),
            "{text}"
        );
        assert!(text.contains("Option::None => {"), "{text}");
    }

    // 23. std collection methods inline to their typed runtime intrinsic
    #[test]
    fn dump_23_builtin_methods() {
        let text = dump_checked("fn f() -> i64 { let xs = [1, 2]; return xs.len(); }");
        assert!(
            text.contains("return xs: Array<i64>.__abi_len(): i64;"),
            "{text}"
        );
    }

    // 24. enum variant construction renders with the enum type
    #[test]
    fn dump_24_enum_construction() {
        let text = dump("enum Color { Red, Rgb(i64), } fn f() -> Color { return Color::Rgb(7); }");
        assert!(text.contains("return Color::Rgb(7: i64): Color;"), "{text}");
    }

    // 25. `**` survives lowering as a binary operator, and the `: ty` suffix
    // carries the i64/f64 distinction the backend needs.
    #[test]
    fn dump_25_pow_i64_keeps_operator_and_type() {
        let text = dump("fn f(a: i64, b: i64) -> i64 { return a ** b; }");
        assert!(text.contains("return (a: i64 ** b: i64): i64;"), "{text}");
    }

    // 26. the f64 power dumps with f64 operands and an f64 result.
    #[test]
    fn dump_26_pow_f64_keeps_operator_and_type() {
        let text = dump("fn f(a: f64, b: f64) -> f64 { return a ** b; }");
        assert!(text.contains("return (a: f64 ** b: f64): f64;"), "{text}");
    }

    // 27. right associativity is visible in the dump, so the HIR is not
    // silently re-associated during lowering.
    #[test]
    fn dump_27_pow_is_right_associative_in_hir() {
        let text = dump("fn f(a: i64, b: i64, c: i64) -> i64 { return a ** b ** c; }");
        assert!(
            text.contains("return (a: i64 ** (b: i64 ** c: i64): i64): i64;"),
            "{text}"
        );
    }

    // 28. `**` binds tighter than `*` in the lowered tree too.
    #[test]
    fn dump_28_pow_binds_tighter_than_mul_in_hir() {
        let text = dump("fn f(a: i64, b: i64, c: i64) -> i64 { return a * b ** c; }");
        assert!(
            text.contains("return (a: i64 * (b: i64 ** c: i64): i64): i64;"),
            "{text}"
        );
    }

    // 29. `**` renders as `**` and is never confused with `*`.
    #[test]
    fn dump_29_pow_symbol_is_distinct_from_mul() {
        assert_eq!(binop_str(&BinOp::Pow), "**");
        assert_ne!(binop_str(&BinOp::Pow), binop_str(&BinOp::Mul));
    }
}
