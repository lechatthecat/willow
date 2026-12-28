//! Direct I/O evidence. Aggregate runtime contracts remain authoritative.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IoOperation {
    pub category: String,
    pub operation: String,
    /// None means this operation does not designate a resource argument.
    pub resource: Option<Resource>,
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "kebab-case")]
pub enum Resource {
    Literal(String),
    Dynamic,
}

pub(super) fn builtin(
    target: crate::semantic::ids::FunctionId,
    aliases: &HashMap<String, String>,
    expr: &Expr,
    effects: RuntimeEffects,
) -> Option<IoOperation> {
    use crate::semantic::intrinsics::std_function_module;
    if !effects.contains(RuntimeEffects::MAY_IO) {
        return None;
    }
    let name = target.name();
    let owner = target.owner();
    let module = std_function_module(target)
        .or_else(|| {
            owner.as_ref().map(|owner| {
                aliases
                    .get(owner.as_ref())
                    .map_or(owner.as_ref(), String::as_str)
            })
        })
        .unwrap_or("");
    let module = module.strip_prefix("std::").unwrap_or(module);
    let (category, operation, resource_arg) = if let Some(output) = target.output() {
        ("console", output.name().to_owned(), false)
    } else {
        let category = match module {
            "fs" if matches!(
                name.as_ref(),
                "read_to_string" | "read_to_string_async" | "exists" | "exists_async"
            ) =>
            {
                "fs-read"
            }
            "fs" if matches!(
                name.as_ref(),
                "write_string" | "write_string_async" | "remove_file" | "remove_file_async"
            ) =>
            {
                "fs-write"
            }
            "net" => "net",
            "env" | "process" => "process",
            _ => "other",
        };
        (
            category,
            format!("{module}::{name}"),
            matches!(category, "fs-read" | "fs-write")
                || (module == "net" && matches!(name.as_ref(), "bind" | "connect_async")),
        )
    };
    let resource = resource_arg.then(|| {
        let args = match &expr.kind {
            ExprKind::Call { data } => data.args.as_slice(),
            ExprKind::StaticCall { data } => data.args.as_slice(),
            ExprKind::MethodCall { data } => data.args.as_slice(),
            _ => &[],
        };
        match args.first().map(|arg| &arg.kind) {
            Some(ExprKind::String { value }) => Resource::Literal(value.clone()),
            _ => Resource::Dynamic,
        }
    });
    Some(IoOperation {
        category: category.into(),
        operation,
        resource,
    })
}

pub(super) const CATEGORIES: [&str; 6] =
    ["console", "fs-read", "fs-write", "net", "process", "other"];
pub(super) fn category_bit(category: &str) -> u8 {
    1 << CATEGORIES
        .iter()
        .position(|candidate| *candidate == category)
        .unwrap_or(5)
}
pub(super) fn names(bits: u8) -> impl Iterator<Item = String> {
    CATEGORIES
        .into_iter()
        .enumerate()
        .filter(move |(i, _)| bits & (1 << i) != 0)
        .map(|(_, name)| format!("may-io:{name}"))
}
pub(super) fn operation_name(op: &IoOperation) -> String {
    let resource = match &op.resource {
        None => String::new(),
        Some(Resource::Dynamic) => " resource=<dynamic>".into(),
        Some(Resource::Literal(value)) => format!(
            " resource={}",
            serde_json::to_string(value).expect("string serialization")
        ),
    };
    format!("io-operation:{}:{}{resource}", op.category, op.operation)
}
