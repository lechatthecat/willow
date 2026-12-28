//! Opt-in review material over normalized discovery. Never installs adapters.
use super::{BridgeOptions, build_bridge, discovery as d, hash};
use crate::rust_bridge_ir::{RustBridgeSymbol, Scalar};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

mod delivery;
#[cfg(test)]
mod tests;
pub use delivery::generate;

pub const SCHEMA: u32 = 1;
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub source_bytes: usize,
    pub nodes: usize,
    pub depth: usize,
    pub arity: usize,
    pub items: usize,
    pub output_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            source_bytes: 8 << 20,
            nodes: 100_000,
            depth: 16,
            arity: 32,
            items: 1024,
            output_bytes: 4 << 20,
        }
    }
}
impl Limits {
    pub fn validate(self) -> Result<()> {
        let hard = Self {
            source_bytes: 32 << 20,
            nodes: 1_000_000,
            depth: 32,
            arity: 128,
            items: 4096,
            output_bytes: 16 << 20,
        };
        for (value, ceiling) in [
            (self.source_bytes, hard.source_bytes),
            (self.nodes, hard.nodes),
            (self.depth, hard.depth),
            (self.arity, hard.arity),
            (self.items, hard.items),
            (self.output_bytes, hard.output_bytes),
        ] {
            ensure!(
                value > 0 && value <= ceiling,
                failure(Reason::Limit, "limit outside implementation ceiling")
            );
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// Canonical package-qualified public path, including a public reexport.
    pub item: String,
    pub name: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Supported,
    Unsupported,
    Ambiguous,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Generic,
    Lifetime,
    Ownership,
    Visibility,
    Type,
    Collision,
    Limit,
}
fn failure(reason: Reason, detail: &str) -> anyhow::Error {
    let (kind, code) = match reason {
        Reason::Generic => ("ProposalGeneric", "generic"),
        Reason::Lifetime => ("ProposalLifetime", "lifetime"),
        Reason::Ownership => ("ProposalOwnership", "ownership"),
        Reason::Visibility => ("ProposalVisibility", "visibility"),
        Reason::Type => ("ProposalType", "type"),
        Reason::Collision => ("ProposalCollision", "collision"),
        Reason::Limit => ("ProposalLimit", "limit"),
    };
    crate::package::CommandError::new(kind, format!("{detail}; use an explicit adapter"))
        .with_field("reason", code)
        .into()
}
#[derive(Debug, Clone, Serialize)]
pub struct ItemReport {
    pub item: String,
    pub name: String,
    pub status: Status,
    pub reason: Option<Reason>,
    pub detail: String,
    pub location: Option<d::Location>,
    pub identity: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize)]
pub struct Counts {
    pub type_visits: usize,
    pub alias_resolutions: usize,
    pub item_visits: usize,
    pub access_visits: usize,
}
#[derive(Debug, Serialize)]
pub struct Proposal {
    pub schema: u32,
    pub discovery_identity: String,
    pub cargo_alias: String,
    pub limits: Limits,
    pub items: Vec<ItemReport>,
    pub counts: Counts,
    pub rust_source: String,
    /// Imports declare native functions through the existing shared bridge IR.
    pub willow_source: String,
    pub effects: u16,
}
#[derive(Debug, Clone)]
struct Rejection(Status, Reason, &'static str);
type Resolved = std::result::Result<Rc<Ty>, Rejection>;
fn reject(reason: Reason, detail: &'static str) -> Rejection {
    Rejection(Status::Unsupported, reason, detail)
}
fn ambiguous(reason: Reason, detail: &'static str) -> Rejection {
    Rejection(Status::Ambiguous, reason, detail)
}
#[derive(Debug)]
struct Ty {
    name: &'static str,
    children: Vec<Rc<Ty>>,
    rust_len: usize,
    depth: usize,
    borrowed: bool,
    unit: bool,
}
impl Ty {
    fn boundary(&self) -> bool {
        !matches!(self.name, "u8" | "str" | "[u8]")
    }
    fn rust(&self) -> String {
        fn append(ty: &Ty, out: &mut String) {
            out.push_str(ty.name);
            if !ty.children.is_empty() {
                out.push('<');
                for (i, child) in ty.children.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    append(child, out);
                }
                out.push('>');
            }
        }
        let mut out = String::with_capacity(self.rust_len);
        append(self, &mut out);
        out
    }
}
struct Resolver<'a> {
    aliases: HashMap<&'a str, &'a d::TypePath>,
    memo: HashMap<&'a str, Resolved>,
    package: &'a str,
    limits: Limits,
    counts: Counts,
}
impl<'a> Resolver<'a> {
    fn resolve_aliases(&mut self) {
        // Reverse edges and a ready queue resolve each alias once, even for
        // deep chains. Residual vertices depend on cycles and fail closed.
        let mut remaining = HashMap::new();
        let mut users: HashMap<&str, Vec<&str>> = HashMap::new();
        for (&key, alias) in &self.aliases {
            let mut dependencies = 0usize;
            let mut types: Vec<_> = alias.alias.iter().collect();
            while let Some(ty) = types.pop() {
                self.counts.type_visits += 1;
                match ty {
                    d::Type::Named {
                        path_identity,
                        package,
                    } if package.as_deref() == Some(self.package) => {
                        if let Some(target) = self.aliases.get(path_identity.as_str()) {
                            users.entry(target.identity.as_str()).or_default().push(key);
                            dependencies += 1;
                        }
                    }
                    d::Type::Standard { arguments, .. }
                    | d::Type::Tuple {
                        elements: arguments,
                    } => types.extend(arguments),
                    d::Type::Reference { referent, .. } => types.push(referent),
                    d::Type::Slice { element } => types.push(element),
                    _ => {}
                }
            }
            remaining.insert(key, dependencies);
        }
        let mut ready: std::collections::VecDeque<_> = remaining
            .iter()
            .filter_map(|(&key, &count)| (count == 0).then_some(key))
            .collect();
        while let Some(key) = ready.pop_front() {
            let alias = self.aliases[key];
            self.counts.alias_resolutions += 1;
            let result = if !alias.alias_public {
                Err(ambiguous(Reason::Visibility, "alias visibility unproved"))
            } else {
                alias
                    .alias
                    .as_ref()
                    .ok_or_else(|| ambiguous(Reason::Type, "alias target unproved"))
                    .and_then(|t| self.ty(t, 0))
            };
            self.memo.insert(key, result);
            for &user in users.get(key).into_iter().flatten() {
                let count = remaining.get_mut(user).expect("indexed alias");
                *count -= 1;
                if *count == 0 {
                    ready.push_back(user);
                }
            }
        }
        for (key, count) in remaining {
            if count > 0 {
                self.counts.alias_resolutions += 1;
                self.memo
                    .insert(key, Err(ambiguous(Reason::Type, "alias cycle")));
            }
        }
    }
    fn ty(&mut self, ty: &d::Type, stack: usize) -> Resolved {
        if stack > 64 {
            return Err(reject(Reason::Limit, "type traversal depth"));
        }
        self.counts.type_visits += 1;
        let atom = |name: &'static str| {
            Rc::new(Ty {
                name,
                children: vec![],
                rust_len: name.len(),
                depth: 1,
                borrowed: false,
                unit: name == "()",
            })
        };
        match ty {
            d::Type::Primitive { name }
                if matches!(name.as_str(), "i64" | "f64" | "bool" | "u8" | "str") =>
            {
                Ok(atom(match name.as_str() {
                    "i64" => "i64",
                    "f64" => "f64",
                    "u8" => "u8",
                    "str" => "str",
                    _ => "bool",
                }))
            }
            d::Type::Tuple { elements } if elements.is_empty() => Ok(atom("()")),
            d::Type::Slice { element } => {
                if self.ty(element, stack + 1)?.name == "u8" {
                    Ok(atom("[u8]"))
                } else {
                    Err(reject(Reason::Type, "unsupported slice"))
                }
            }
            d::Type::Reference {
                mutable,
                lifetime,
                referent,
            } => {
                if lifetime.is_some() {
                    return Err(reject(Reason::Lifetime, "explicit lifetime"));
                }
                if *mutable {
                    return Err(reject(Reason::Ownership, "mutable reference"));
                }
                let referent = self.ty(referent, stack + 1)?;
                let rust = match referent.name {
                    "str" => "&str",
                    "[u8]" => "&[u8]",
                    _ => return Err(reject(Reason::Ownership, "unsupported borrow")),
                };
                Ok(Rc::new(Ty {
                    name: rust,
                    children: vec![],
                    rust_len: rust.len(),
                    depth: 1,
                    borrowed: true,
                    unit: false,
                }))
            }
            d::Type::Standard { name, arguments } => {
                if name == "String" && arguments.is_empty() {
                    return Ok(atom("String"));
                }
                if name == "Vec"
                    && arguments.len() == 1
                    && self.ty(&arguments[0], stack + 1)?.name == "u8"
                {
                    return Ok(atom("Vec<u8>"));
                }
                let arity = match name.as_str() {
                    "Option" => 1,
                    "Result" => 2,
                    _ => 0,
                };
                if arity == 0 || arguments.len() != arity {
                    return Err(reject(Reason::Type, "unsupported standard type"));
                }
                let children = arguments
                    .iter()
                    .map(|t| self.ty(t, stack + 1))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if children.iter().any(|t| !t.boundary()) {
                    return Err(reject(Reason::Type, "unsupported type argument"));
                }
                let depth = 1 + children.iter().map(|t| t.depth).max().unwrap_or(0);
                if depth > self.limits.depth {
                    return Err(reject(Reason::Limit, "type nesting"));
                }
                let size = name.len()
                    + 2
                    + children.iter().map(|t| t.rust_len).sum::<usize>()
                    + (children.len() - 1) * 2;
                if size > self.limits.output_bytes {
                    return Err(reject(Reason::Limit, "expanded type size"));
                }
                Ok(Rc::new(Ty {
                    name: if name == "Option" { "Option" } else { "Result" },
                    rust_len: size,
                    depth,
                    borrowed: children.iter().any(|t| t.borrowed),
                    children,
                    unit: false,
                }))
            }
            d::Type::Named {
                path_identity,
                package,
            } => {
                if package.as_deref() != Some(self.package) {
                    return Err(ambiguous(Reason::Type, "unresolved package identity"));
                }
                let Some(&alias) = self.aliases.get(path_identity.as_str()) else {
                    return Err(ambiguous(Reason::Type, "unresolved alias"));
                };
                self.memo
                    .get(alias.identity.as_str())
                    .cloned()
                    .unwrap_or_else(|| Err(ambiguous(Reason::Type, "unresolved alias")))
            }
            _ => Err(reject(Reason::Type, "unsupported or unresolved type")),
        }
    }
}
fn identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !matches!(s, "self" | "Self" | "super" | "crate" | "_")
}
fn adapter_name(s: &str) -> bool {
    use crate::lexer::{Lexer, token::TokenKind};
    // Both languages must accept the spelling. The generated entry point and
    // native module already occupy these names in the candidate project.
    if !identifier(s)
        || syn::parse_str::<syn::Ident>(s).is_err()
        || matches!(s, "main" | "proposed")
    {
        return false;
    }
    Lexer::new(s).tokenize().is_ok_and(|tokens| {
        tokens.len() == 2 && matches!(&tokens[0].kind, TokenKind::Ident(name) if name == s)
    })
}
/// Read a cache document or CLI envelope, bounding bytes before decoding.
pub fn read_document(path: &Path, limits: Limits) -> Result<d::Document> {
    limits.validate()?;
    let bytes = d::read_bounded(
        path,
        d::Limits {
            bytes: limits.source_bytes,
            nodes: limits.nodes,
            depth: 96,
        },
    )
    .map_err(|_| failure(Reason::Limit, "bounded metadata read failed"))?;
    let mut value: serde_json::Value = serde_json::from_slice(&bytes)?;
    if let Some(document) = value.get_mut("document") {
        value = document.take();
    }
    let doc: d::Document = serde_json::from_value(value)?;
    ensure!(
        doc.schema == d::SCHEMA && doc.identity.schema == d::SCHEMA,
        failure(Reason::Type, "unsupported discovery schema")
    );
    Ok(doc)
}

// Check typed callers iteratively before recursive serde traversal. The writer
// stops at the byte ceiling instead of allocating a second unbounded document.
fn bounded_document(doc: &d::Document, limits: Limits) -> Result<()> {
    let mut pending = Vec::new();
    for item in &doc.items {
        if let Some(sig) = &item.signature {
            pending.extend(sig.inputs.iter().map(|t| (t, 0usize)));
            pending.push((&sig.output, 0));
        }
    }
    pending.extend(
        doc.type_paths
            .iter()
            .filter_map(|p| p.alias.as_ref())
            .map(|t| (t, 0)),
    );
    let mut nodes = 0usize;
    while let Some((ty, depth)) = pending.pop() {
        nodes += 1;
        ensure!(
            nodes <= limits.nodes && depth <= 32,
            failure(Reason::Limit, "input type graph budget")
        );
        match ty {
            d::Type::Standard { arguments, .. }
            | d::Type::Tuple {
                elements: arguments,
            } => pending.extend(arguments.iter().map(|t| (t, depth + 1))),
            d::Type::Reference { referent, .. } => pending.push((referent, depth + 1)),
            d::Type::Slice { element } => pending.push((element, depth + 1)),
            _ => {}
        }
    }
    struct Bounded {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit - self.bytes.len() {
                return Err(std::io::Error::other(failure(
                    Reason::Limit,
                    "source bytes",
                )));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut encoded = Bounded {
        bytes: Vec::new(),
        limit: limits.source_bytes,
    };
    serde_json::to_writer(&mut encoded, doc)
        .map_err(|_| failure(Reason::Limit, "source byte budget"))?;
    d::bounded_json(
        &encoded.bytes,
        d::Limits {
            bytes: limits.source_bytes,
            nodes: limits.nodes,
            depth: 96,
        },
    )
    .map_err(|_| failure(Reason::Limit, "source graph budget"))
}

struct AccessPath {
    part: String,
    parent: Option<Rc<AccessPath>>,
}
impl AccessPath {
    fn rust(&self) -> String {
        let mut parts = Vec::new();
        let mut current = self;
        while let Some(parent) = &current.parent {
            parts.push(format!("r#{}", current.part));
            current = parent;
        }
        parts.reverse();
        parts.join("::")
    }
}
// Rebucket edges in the existing canonical item order. This is O(I + E),
// including repeated/fan-out edges, rather than sorting each provider list.
fn canonical_children<'a>(
    ordered: &[&'a d::Item],
    children: HashMap<&'a str, Vec<&'a d::Item>>,
) -> HashMap<&'a str, Vec<&'a d::Item>> {
    let mut parents: HashMap<&str, Vec<&str>> = HashMap::new();
    for (parent, items) in children {
        for item in items {
            parents
                .entry(item.identity.as_str())
                .or_default()
                .push(parent);
        }
    }
    let mut children: HashMap<&str, Vec<&d::Item>> = HashMap::new();
    for &item in ordered {
        for &parent in parents.get(item.identity.as_str()).into_iter().flatten() {
            children.entry(parent).or_default().push(item);
        }
    }
    children
}

// Public reachability does not imply that the canonical definition path is
// callable: private parents may be stripped. Follow public module/import edges
// from the root and keep one shared path per vertex, never enumerate routes.
fn access_paths<'a>(
    doc: &'a d::Document,
    ids: &HashMap<&str, &'a d::Item>,
    exports: &HashMap<&str, &d::Reexport>,
) -> (HashMap<&'a str, Rc<AccessPath>>, usize) {
    let modules: HashMap<_, _> = doc
        .items
        .iter()
        .filter(|i| i.kind == d::Kind::Module && i.path_known)
        .map(|i| (i.path.as_slice(), i.identity.as_str()))
        .collect();
    let mut ordered: Vec<_> = doc
        .items
        .iter()
        .filter(|i| i.path_known && !i.path.is_empty())
        .collect();
    ordered.sort_unstable_by(|a, b| (&a.path, &a.identity).cmp(&(&b.path, &b.identity)));
    let mut children: HashMap<&str, Vec<&d::Item>> = HashMap::new();
    let mut queue = std::collections::VecDeque::new();
    for &item in &ordered {
        let glob = exports.get(item.identity.as_str()).is_some_and(|e| e.glob)
            && item.path.len() > 1
            && item.path[..item.path.len() - 1]
                .iter()
                .all(|p| identifier(p));
        if item.visibility != d::Visibility::Public
            || (!glob && !item.path.iter().all(|p| identifier(p)))
        {
            continue;
        }
        if item.path.len() == 1 && item.kind == d::Kind::Module {
            queue.push_back((
                item,
                Rc::new(AccessPath {
                    part: item.path[0].clone(),
                    parent: None,
                }),
            ));
        } else if let Some(parent) = modules.get(&item.path[..item.path.len() - 1]) {
            children.entry(parent).or_default().push(item);
        }
    }
    for module in &doc.module_children {
        if ids
            .get(module.parent.as_str())
            .is_none_or(|i| i.kind != d::Kind::Module)
        {
            continue;
        }
        let public = module
            .children
            .iter()
            .filter_map(|id| ids.get(id.as_str()).copied())
            .filter(|i| {
                i.path_known
                    && i.visibility == d::Visibility::Public
                    && i.path.last().is_some_and(|part| {
                        identifier(part) || exports.get(i.identity.as_str()).is_some_and(|e| e.glob)
                    })
            })
            .collect();
        children.insert(module.parent.as_str(), public);
    }
    let children = canonical_children(&ordered, children);
    let mut paths = HashMap::new();
    let mut visits = 0;
    while let Some((item, path)) = queue.pop_front() {
        visits += 1;
        if paths.contains_key(item.identity.as_str()) {
            continue;
        }
        paths.insert(item.identity.as_str(), path.clone());
        if item.kind == d::Kind::Module {
            for child in children.get(item.identity.as_str()).into_iter().flatten() {
                let part = child.path.last().expect("indexed child");
                queue.push_back((
                    child,
                    Rc::new(AccessPath {
                        part: part.clone(),
                        parent: Some(path.clone()),
                    }),
                ));
            }
        } else if let Some(export) = exports.get(item.identity.as_str())
            && export.visibility == d::Visibility::Public
            && export.unambiguous
            && let Some(target) = ids.get(export.target.as_str())
        {
            if export.glob {
                if target.kind == d::Kind::Module
                    && let Some(parent) = &path.parent
                {
                    queue.push_back((target, parent.clone()));
                }
            } else if target.visibility == d::Visibility::Public {
                queue.push_back((target, path));
            }
        }
    }
    (paths, visits)
}

/// Pure classification. Explicit adapter reservations win before discovery.
#[allow(
    clippy::too_many_lines,
    reason = "One bounded proposal pass with shared indexes"
)]
pub fn plan(
    doc: &d::Document,
    selections: &[Selection],
    alias: &str,
    explicit: &HashSet<String>,
    limits: Limits,
) -> Result<Proposal> {
    limits.validate()?;
    ensure!(
        doc.schema == d::SCHEMA && doc.identity.schema == d::SCHEMA,
        failure(Reason::Type, "unsupported discovery schema")
    );
    ensure!(
        identifier(alias) && doc.identity.package.aliases.iter().any(|a| a == alias),
        failure(Reason::Type, "unproved dependency alias")
    );
    ensure!(
        !selections.is_empty() && selections.len() <= limits.items,
        failure(Reason::Limit, "selection count")
    );
    let mut selection_bytes = 0usize;
    for selection in selections {
        selection_bytes = selection_bytes
            .saturating_add(selection.item.len())
            .saturating_add(selection.name.len());
        ensure!(
            selection_bytes <= limits.source_bytes,
            failure(Reason::Limit, "selection byte budget")
        );
    }
    bounded_document(doc, limits)?;
    let mut paths: HashMap<String, Vec<&d::Item>> = HashMap::new();
    let mut ids = HashMap::new();
    for item in &doc.items {
        ensure!(
            ids.insert(item.identity.as_str(), item).is_none(),
            failure(Reason::Type, "duplicate item identity")
        );
        // Type-only declarations and macros can legally share a function's
        // path. Unknown namespace facts stay candidates so they fail closed.
        if item.path_known
            && matches!(
                item.namespace,
                d::Namespace::Value | d::Namespace::TypeAndValue | d::Namespace::Unknown
            )
        {
            paths.entry(item.path.join("::")).or_default().push(item);
        }
    }
    let mut exports = HashMap::new();
    for export in &doc.reexports {
        ensure!(
            exports.insert(export.from.as_str(), export).is_none(),
            failure(Reason::Type, "duplicate reexport identity")
        );
    }
    let mut module_ids = HashSet::new();
    for module in &doc.module_children {
        ensure!(
            module_ids.insert(&module.parent),
            failure(Reason::Type, "duplicate module identity")
        );
    }
    let (access, access_visits) = access_paths(doc, &ids, &exports);
    let mut resolver = Resolver {
        aliases: HashMap::new(),
        memo: HashMap::new(),
        package: &doc.identity.package.identity,
        limits,
        counts: Counts::default(),
    };
    for ty in &doc.type_paths {
        ensure!(
            resolver.aliases.insert(ty.identity.as_str(), ty).is_none(),
            failure(Reason::Type, "duplicate type identity")
        );
    }
    resolver.counts.access_visits = access_visits;
    resolver.resolve_aliases();
    let mut selected: Vec<_> = selections.iter().collect();
    selected.sort_unstable_by(|a, b| (&a.item, &a.name).cmp(&(&b.item, &b.name)));
    let mut names = HashMap::new();
    let mut selected_items = HashMap::new();
    for selection in &selected {
        *selected_items.entry(&selection.item).or_insert(0) += 1;
        *names.entry(&selection.name).or_insert(0) += 1;
    }
    let mut proposal = Proposal {
        schema: SCHEMA,
        discovery_identity: doc.identity.digest(),
        cargo_alias: alias.into(),
        limits,
        items: Vec::new(),
        counts: Counts::default(),
        rust_source: String::new(),
        willow_source: String::new(),
        effects: RustBridgeSymbol::new(String::new(), vec![], Scalar::Void).effects,
    };
    let mut routes = HashMap::new();
    for selection in selected {
        let candidate = paths
            .get(&selection.item)
            .filter(|v| v.len() == 1)
            .map(|v| v[0]);
        let mut report = ItemReport {
            item: selection.item.clone(),
            name: selection.name.clone(),
            status: Status::Supported,
            reason: None,
            detail: "review required; conservative foreign effects".into(),
            location: candidate.and_then(|i| i.location.clone()),
            identity: None,
        };
        let result = classify(
            candidate,
            selection,
            explicit,
            names[&selection.name].max(selected_items[&selection.item]),
            &ids,
            &exports,
            &mut routes,
            &mut resolver,
        );
        let result = result.and_then(|value| {
            if candidate.is_some_and(|item| access.contains_key(item.identity.as_str())) {
                Ok(value)
            } else {
                Err(ambiguous(Reason::Visibility, "no callable public route"))
            }
        });
        match result {
            Ok((inputs, output, signature)) => {
                let expanded = inputs.iter().map(|t| t.rust_len).sum::<usize>() + output.rust_len;
                if expanded
                    > limits
                        .output_bytes
                        .saturating_sub(proposal.rust_source.len() + proposal.willow_source.len())
                {
                    report.status = Status::Unsupported;
                    report.reason = Some(Reason::Limit);
                    report.detail = "expanded output budget; use an explicit adapter".into();
                    proposal.items.push(report);
                    continue;
                }
                let input_names: Vec<_> = inputs.iter().map(|t| t.rust()).collect();
                let output_name = output.rust();
                let target =
                    access[candidate.expect("classified candidate").identity.as_str()].rust();
                let identity = hash(&serde_json::to_vec(&(
                    SCHEMA,
                    &proposal.discovery_identity,
                    &selection.item,
                    &target,
                    signature,
                    &input_names,
                    &output_name,
                ))?);
                let params = input_names
                    .iter()
                    .enumerate()
                    .map(|(i, t)| format!("a{i}: {t}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let args = (0..inputs.len())
                    .map(|i| format!("a{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let source = format!(
                    "pub fn {}({params}) -> {} {{ r#{alias}::{target}({args}) }}\n",
                    selection.name, output_name
                );
                let declaration = format!("import proposed::{};\n", selection.name);
                if proposal.rust_source.len()
                    + proposal.willow_source.len()
                    + source.len()
                    + declaration.len()
                    > limits.output_bytes
                {
                    report.status = Status::Unsupported;
                    report.reason = Some(Reason::Limit);
                    report.detail = "output budget; use an explicit adapter".into();
                } else {
                    proposal.rust_source.push_str(&source);
                    proposal.willow_source.push_str(&declaration);
                    report.identity = Some(identity);
                }
            }
            Err(Rejection(status, reason, detail)) => {
                report.status = status;
                report.reason = Some(reason);
                report.detail = format!("{detail}; use an explicit adapter");
            }
        }
        proposal.items.push(report);
    }
    proposal.counts = resolver.counts;
    Ok(proposal)
}

type Route<'a> = std::result::Result<&'a d::Item, Rejection>;
fn route<'a>(
    item: &'a d::Item,
    ids: &HashMap<&str, &'a d::Item>,
    exports: &HashMap<&str, &d::Reexport>,
    memo: &mut HashMap<&'a str, Route<'a>>,
    counts: &mut Counts,
) -> Route<'a> {
    let mut current = item;
    let mut visited = HashSet::new();
    let mut chain = Vec::new();
    let result = loop {
        if let Some(result) = memo.get(current.identity.as_str()) {
            break result.clone();
        }
        counts.item_visits += 1;
        if !visited.insert(current.identity.as_str()) {
            break Err(ambiguous(Reason::Type, "reexport cycle"));
        }
        chain.push(current.identity.as_str());
        if current.kind != d::Kind::Reexport {
            break Ok(current);
        }
        let Some(export) = exports.get(current.identity.as_str()) else {
            break Err(ambiguous(Reason::Type, "missing reexport"));
        };
        if export.glob || !export.unambiguous || export.visibility != d::Visibility::Public {
            break Err(ambiguous(Reason::Visibility, "unproved reexport"));
        }
        let Some(next) = ids.get(export.target.as_str()) else {
            break Err(ambiguous(Reason::Type, "unresolved reexport"));
        };
        current = next;
    };
    for id in chain {
        memo.insert(id, result.clone());
    }
    result
}
#[allow(
    clippy::too_many_arguments,
    clippy::type_complexity,
    reason = "Classification shares indexes across the whole selection"
)]
fn classify<'a>(
    candidate: Option<&'a d::Item>,
    selection: &Selection,
    explicit: &HashSet<String>,
    name_count: usize,
    ids: &HashMap<&str, &'a d::Item>,
    exports: &HashMap<&str, &d::Reexport>,
    routes: &mut HashMap<&'a str, Route<'a>>,
    resolver: &mut Resolver<'_>,
) -> std::result::Result<(Vec<Rc<Ty>>, Rc<Ty>, &'a d::Signature), Rejection> {
    if explicit.contains(&selection.name) || explicit.contains(&selection.item) {
        return Err(reject(
            Reason::Collision,
            "explicit adapter takes precedence",
        ));
    }
    if name_count != 1 || !adapter_name(&selection.name) {
        return Err(reject(
            Reason::Collision,
            "duplicate selection, adapter name collision or invalid name",
        ));
    }
    let item = candidate.ok_or_else(|| ambiguous(Reason::Type, "missing or ambiguous item"))?;
    if !item.reachability_known || item.visibility == d::Visibility::Unknown {
        return Err(ambiguous(Reason::Visibility, "unknown visibility"));
    }
    if item.visibility != d::Visibility::Public || !item.publicly_reachable {
        return Err(reject(Reason::Visibility, "item is not public"));
    }
    if item.path.len() < 2 || !item.path.iter().all(|p| identifier(p)) {
        return Err(reject(Reason::Type, "unusable canonical path"));
    }
    let function = route(item, ids, exports, routes, &mut resolver.counts)?;
    if function.kind != d::Kind::Function {
        return Err(reject(Reason::Type, "not a free function"));
    }
    let sig = function
        .signature
        .as_ref()
        .ok_or_else(|| ambiguous(Reason::Type, "missing signature"))?;
    if !sig.free_function {
        return Err(reject(Reason::Type, "method or associated function"));
    }
    if !sig.generic_facts_known {
        return Err(reject(
            Reason::Generic,
            "generics, lifetimes or where clauses",
        ));
    }
    if sig.is_async || sig.is_unsafe || sig.variadic || sig.abi.as_deref() != Some("Rust") {
        return Err(reject(
            Reason::Type,
            "async, unsafe, variadic or foreign ABI",
        ));
    }
    if sig.inputs.len() > resolver.limits.arity {
        return Err(reject(Reason::Limit, "parameter arity"));
    }
    let mut inputs = Vec::new();
    for ty in &sig.inputs {
        let ty = resolver.ty(ty, 0)?;
        if ty.unit || !ty.boundary() {
            return Err(reject(Reason::Type, "unit parameter"));
        }
        inputs.push(ty);
    }
    let output = resolver.ty(&sig.output, 0)?;
    if !output.boundary() {
        return Err(reject(Reason::Type, "unsupported output"));
    }
    if output.borrowed {
        return Err(reject(Reason::Ownership, "borrowed output"));
    }
    Ok((inputs, output, sig))
}
