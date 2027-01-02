//! Pure type helpers for the type checker (extracted from `mod.rs`): type
//! formatting/`type_name`, channel/range/task-handle classification, module
//! qualification, and call return-type derivation. Re-exported from `mod.rs` so
//! existing `crate::semantic::type_checker::*` paths keep working.

use crate::parser::ast::*;
use crate::qualified_name::QualifiedName;
use crate::semantic::builtin_types::{self, BuiltinTypeId as B, TypeName};
use crate::semantic::symbols::*;

/// True for the task-handle generic family produced by spawning/awaiting:
/// `Task<T>` / `Future<T>` / `JoinHandle<T>` (async task unification case A).
pub(crate) fn is_task_handle_type<N: TypeName + Clone>(ty: &Type<N>) -> bool {
    builtin_types::resolve(ty).is_some_and(|resolved| {
        resolved.args.len() == 1 && matches!(resolved.id, B::Task | B::Future | B::JoinHandle)
    })
}

/// The task's own result type `T` behind a panic-on-cancel handle:
/// `Task<T>` (an async call's eager task) or `JoinHandle<T>`. The frame's slot 0
/// holds the result.
pub(crate) fn join_handle_result_type<N: TypeName + Clone>(ty: &Type<N>) -> Option<Type<N>> {
    let resolved = builtin_types::resolve(ty)?;
    (resolved.args.len() == 1 && matches!(resolved.id, B::JoinHandle | B::Task | B::LocalTask))
        .then(|| resolved.args[0].clone())
}

/// Internal cancellation-aware task-result marker. Its payload type is `T`;
/// the supported surface operation `Task<T>.join_result()` returns
/// `Result<T, Cancelled>` directly.
pub(crate) fn task_result_output_type<N: TypeName + Clone>(ty: &Type<N>) -> Option<Type<N>> {
    builtin_types::unary_arg(ty, B::TaskResult).cloned()
}

/// The task's own result type `T` behind any awaitable task handle, plus whether
/// awaiting it is cancellation-aware (`Result<T, Cancelled>`) rather than
/// panic-on-cancel (`T`).
///
/// This internal handle classification is shared by type checking and
/// code generation. Source syntax uses `join` or `join_result`; it has no
/// separate await expression.
pub(crate) fn awaitable_task_type<N: TypeName + Clone>(ty: &Type<N>) -> Option<(Type<N>, bool)> {
    join_handle_result_type(ty)
        .map(|t| (t, false))
        .or_else(|| task_result_output_type(ty).map(|t| (t, true)))
}

pub(crate) fn type_name<N: std::fmt::Display>(ty: &Type<N>) -> String {
    type_name_with(ty, |name| name)
}

/// Render with borrowed nominal spellings, without cloning the type tree.
pub(super) fn type_name_with<'a, N: std::fmt::Display>(
    ty: &'a Type<N>,
    mut name_for: impl FnMut(&'a N) -> &'a N,
) -> String {
    enum Part<'a, N> {
        Type(&'a Type<N>),
        Text(&'static str),
        Length(u64),
        Name(&'a N),
        Bound(&'a crate::parser::ast::EffectClause),
    }
    let mut output = String::new();
    let mut work = vec![Part::Type(ty)];
    while let Some(part) = work.pop() {
        match part {
            Part::Text(text) => output.push_str(text),
            Part::Bound(bound) => {
                output.push(' ');
                output.push_str(&bound.source_text());
            }
            Part::Length(n) => output.push_str(&n.to_string()),
            Part::Name(name) => {
                use std::fmt::Write;
                let start = output.len();
                write!(output, "{}", name_for(name)).expect("write into string");
                // A real sibling mismatch may still mention a partially
                // recovered type. Never expose the internal marker in prose.
                if &output[start..] == "\0diagnostic-error" {
                    output.truncate(start);
                    output.push_str("<error>");
                } else if &output[start..] == crate::semantic::generic_inference::ENUM_HOLE {
                    output.truncate(start);
                    output.push('_');
                }
            }
            Part::Type(ty) => match ty {
                Type::I8 => output.push_str("i8"),
                Type::Reference(element, mutable) => {
                    output.push_str(if *mutable { "&mut " } else { "&" });
                    work.push(Part::Type(element));
                }
                Type::I16 => output.push_str("i16"),
                Type::I32 => output.push_str("i32"),
                Type::U16 => output.push_str("u16"),
                Type::U32 => output.push_str("u32"),
                Type::U64 => output.push_str("u64"),
                Type::Char => output.push_str("char"),
                Type::U8 => output.push_str("u8"),
                Type::I64 => output.push_str("i64"),
                Type::F64 => output.push_str("f64"),
                Type::Bool => output.push_str("bool"),
                Type::String => output.push_str("String"),
                Type::Void => output.push_str("void"),
                Type::Never => output.push('!'),
                Type::Named(name) => work.push(Part::Name(name)),
                Type::FixedArray(element, n) => {
                    work.extend([
                        Part::Text("]"),
                        Part::Length(*n),
                        Part::Text("; "),
                        Part::Type(element),
                        Part::Text("["),
                    ]);
                }
                Type::Array(element) => {
                    work.push(Part::Text(">"));
                    work.push(Part::Type(element));
                    work.push(Part::Text("Array<"));
                }
                Type::Generic(name, args) => {
                    let tuple = crate::parser::tuples::is_tuple(&name.to_string());
                    if tuple && args.is_empty() {
                        output.push_str("void");
                        continue;
                    }
                    work.push(Part::Text(if tuple { ")" } else { ">" }));
                    if tuple && args.len() == 1 {
                        work.push(Part::Text(","));
                    }
                    for (index, arg) in args.iter().enumerate().rev() {
                        work.push(Part::Type(arg));
                        if index > 0 {
                            work.push(Part::Text(", "));
                        }
                    }
                    work.push(Part::Text(if tuple { "(" } else { "<" }));
                    if !tuple {
                        work.push(Part::Name(name));
                    }
                }
                Type::Fn(params, ret, bound) | Type::Closure(params, ret, bound) => {
                    let bound = bound.as_deref().filter(|b| b.inferred.is_none());
                    if let Some(bound) = bound {
                        work.push(Part::Bound(bound));
                    }
                    let grouped =
                        bound.is_some() && matches!(ret.as_ref(), Type::Fn(..) | Type::Closure(..));
                    if grouped {
                        work.push(Part::Text(")"));
                    }
                    work.push(Part::Type(ret));
                    if grouped {
                        work.push(Part::Text("("));
                    }
                    work.push(Part::Text(") -> "));
                    for (index, param) in params.iter().enumerate().rev() {
                        work.push(Part::Type(param));
                        if index > 0 {
                            work.push(Part::Text(", "));
                        }
                    }
                    // One spelling for both callable kinds (see `Type::Fn`).
                    work.push(Part::Text("fn("));
                }
            },
        }
    }
    output
}

pub(crate) fn range_type() -> Type {
    B::Range.apply(vec![Type::I64])
}

pub(crate) fn is_i64_range_type<N: TypeName>(ty: &Type<N>) -> bool {
    matches!(ty, Type::Generic(name, args) if name.builtin_name().is_some_and(|n| B::from_name(n.as_ref()) == Some(B::Range)) && matches!(args.as_slice(), [Type::I64]))
}

pub(crate) fn function_call_return_type(info: &FuncInfo) -> Type {
    info.return_type.clone()
}

pub(crate) fn method_call_return_type(info: &MethodInfo) -> Type {
    info.return_type.clone()
}

pub(crate) fn channel_element_type<N: TypeName>(ty: &Type<N>) -> Option<&Type<N>> {
    builtin_types::unary_arg(ty, B::Channel)
}

pub(crate) fn qualify_type_for_module(ty: &Type, module_prefix: Option<&str>) -> Type {
    ty.map_names(|name| {
        module_prefix
            .filter(|_| !QualifiedName::new(&name).is_qualified())
            .map(|module| QualifiedName::join(module, name))
            .unwrap_or_else(|| name.clone())
    })
}

pub(crate) fn type_path_name(path: &TypePath) -> String {
    qualified_type_path_name(path, None)
}

/// Render a required interface method as `name(self, T, U) -> R` for diagnostics.
/// Whether two parameter modes are the same passing convention. `ParamMode`
/// carries spans, so it cannot be compared with `==` across declarations.
pub(crate) fn param_modes_match(a: &ParamMode, b: &ParamMode) -> bool {
    match (a, b) {
        (ParamMode::Value, ParamMode::Value) => true,
        (
            ParamMode::Reference { mutable: a_mut, .. },
            ParamMode::Reference { mutable: b_mut, .. },
        ) => a_mut == b_mut,
        _ => false,
    }
}

/// Render a parameter the way it is written in source, including its `&`/`&mut`
/// mode. The mode is part of the signature a class must match, because a
/// reference parameter is passed as a pointer.
pub(crate) fn param_info_name(p: &ParamInfo, type_name: impl Fn(&Type) -> String) -> String {
    match &p.mode {
        ParamMode::Reference { mutable: true, .. } => format!("&mut {}", type_name(&p.ty)),
        ParamMode::Reference { mutable: false, .. } => format!("& {}", type_name(&p.ty)),
        ParamMode::Value => type_name(&p.ty),
    }
}

pub(crate) fn interface_method_signature(
    m: &InterfaceMethodInfo,
    type_name: impl Fn(&Type) -> String,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !m.is_static {
        parts.push("self".to_string());
    }
    parts.extend(m.param_infos.iter().map(|p| param_info_name(p, &type_name)));
    let ret = if matches!(m.return_type, Type::Void) {
        String::new()
    } else {
        format!(" -> {}", type_name(&m.return_type))
    };
    format!("{}({}){}", m.name, parts.join(", "), ret)
}

pub(crate) fn qualified_type_path_name(path: &TypePath, module_prefix: Option<&str>) -> String {
    match path {
        TypePath::Local(name) => module_prefix
            .map(|module| QualifiedName::join(module, name))
            .unwrap_or_else(|| name.clone()),
        TypePath::Qualified(parts) => QualifiedName::from_segments(parts),
    }
}
