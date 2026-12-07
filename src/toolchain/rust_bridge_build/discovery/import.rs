use super::*;
use serde::de::{MapAccess, Visitor};
use std::collections::{HashMap, HashSet, VecDeque};

mod graph;

#[derive(Deserialize)]
struct Provider {
    root: u64,
    format_version: u32,
    target: Target,
    #[serde(deserialize_with = "unique_map")]
    index: HashMap<u64, ProviderItem>,
    #[serde(deserialize_with = "unique_map")]
    paths: HashMap<u64, ProviderPath>,
}
#[derive(Deserialize)]
struct Target {
    triple: String,
    target_features: Vec<BoundedValue>,
}
#[derive(Deserialize)]
struct ProviderPath {
    crate_id: u64,
    path: Vec<String>,
    kind: String,
}
#[derive(Deserialize)]
struct ProviderItem {
    id: u64,
    crate_id: u64,
    name: Option<String>,
    visibility: BoundedValue,
    span: Option<BoundedValue>,
    inner: BoundedValue,
}
/// Provider object shapes have a fixed, small field set. Bound opaque objects
/// as they are decoded, and reject duplicate fields instead of overwriting a
/// reference. Only the top-level ID indexes may have unbounded field counts;
/// those use the unique hash-map decoder below.
struct BoundedValue(Value);
impl std::ops::Deref for BoundedValue {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.0
    }
}
impl<'de> Deserialize<'de> for BoundedValue {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Json;
        impl<'de> Visitor<'de> for Json {
            type Value = BoundedValue;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("bounded provider fields")
            }
            fn visit_bool<E: serde::de::Error>(
                self,
                v: bool,
            ) -> std::result::Result<Self::Value, E> {
                Ok(BoundedValue(Value::Bool(v)))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(BoundedValue(json!(v)))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(BoundedValue(json!(v)))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
                Ok(BoundedValue(json!(v)))
            }
            fn visit_str<E: serde::de::Error>(
                self,
                v: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(BoundedValue(Value::String(v.into())))
            }
            fn visit_string<E: serde::de::Error>(
                self,
                v: String,
            ) -> std::result::Result<Self::Value, E> {
                Ok(BoundedValue(Value::String(v)))
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(BoundedValue(Value::Null))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(BoundedValue(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(BoundedValue(Value::Array(values)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.len() >= 64 || values.contains_key(&key) {
                        return Err(serde::de::Error::custom(
                            "duplicate or over-budget provider fields",
                        ));
                    }
                    let BoundedValue(value) = map.next_value()?;
                    values.insert(key, value);
                }
                Ok(BoundedValue(Value::Object(values)))
            }
        }
        d.deserialize_any(Json)
    }
}

fn unique_map<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> std::result::Result<HashMap<u64, T>, D::Error> {
    struct Unique<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Unique<T> {
        type Value = HashMap<u64, T>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("unique provider IDs")
        }
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut result = HashMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if result.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate ID"));
                }
            }
            Ok(result)
        }
    }
    d.deserialize_map(Unique(std::marker::PhantomData))
}
fn text(value: &Value) -> Result<&str> {
    value.as_str().ok_or_else(invalid)
}
fn boolean(value: &Value) -> Result<bool> {
    value.as_bool().ok_or_else(invalid)
}
fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '#' | '-'))
}
fn visibility(value: &Value) -> Result<Visibility> {
    match value.as_str() {
        Some("public") => Ok(Visibility::Public),
        Some("crate") => Ok(Visibility::Private),
        Some("default") => Ok(Visibility::Unknown),
        _ if value.get("restricted").is_some() => {
            let restricted = &value["restricted"];
            restricted["parent"].as_u64().ok_or_else(invalid)?;
            text(&restricted["path"])?;
            Ok(Visibility::Restricted)
        }
        _ => Err(invalid()),
    }
}
// Preserve semantic kinds even where type extraction is unavailable. Distinct
// Rust namespaces may legally have the same path (for example a macro and a
// struct); collapsing both to Unknown would create a false identity ambiguity.
fn opaque_kind(kind: &str) -> Kind {
    match kind {
        "struct" => Kind::Struct,
        "enum" => Kind::Enum,
        "union" => Kind::Union,
        "trait" => Kind::Trait,
        "trait_alias" => Kind::TraitAlias,
        "impl" => Kind::Implementation,
        "type_alias" => Kind::TypeAlias,
        "constant" => Kind::Constant,
        "static" => Kind::Static,
        "struct_field" => Kind::Field,
        "variant" => Kind::Variant,
        "macro" => Kind::Macro,
        "proc_macro" => Kind::ProceduralMacro,
        "primitive" => Kind::Primitive,
        "assoc_type" => Kind::AssociatedType,
        "assoc_const" => Kind::AssociatedConstant,
        "extern_crate" => Kind::ExternalCrate,
        "extern_type" => Kind::ExternalType,
        _ => Kind::Unknown,
    }
}
fn body(item: &ProviderItem) -> Result<(&str, &Value)> {
    let inner = item.inner.as_object().ok_or_else(invalid)?;
    if inner.len() != 1 {
        return Err(invalid());
    }
    let (kind, body) = inner.iter().next().ok_or_else(invalid)?;
    Ok((kind, body))
}
fn children(item: &ProviderItem) -> Result<Vec<u64>> {
    let (kind, value) = body(item)?;
    let entries = match kind {
        "module" | "trait" => Some(&value["items"]),
        "enum" => Some(&value["variants"]),
        "union" => value.get("fields"),
        "struct" => value["kind"]
            .get("tuple")
            .or_else(|| value["kind"]["plain"].get("fields")),
        "variant" => value["kind"]
            .get("tuple")
            .or_else(|| value["kind"]["struct"].get("fields")),
        _ => None,
    };
    let Some(entries) = entries else {
        return Ok(Vec::new());
    };
    entries
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .filter(|id| !id.is_null())
        .map(|id| id.as_u64().ok_or_else(invalid))
        .collect()
}
fn location(span: Option<&Value>, source_root: Option<&Path>) -> Option<Location> {
    let span = span?;
    let name = span["filename"].as_str()?;
    let original = Path::new(name);
    let path = if original.is_absolute() {
        original.strip_prefix(source_root?).ok()?
    } else {
        original
    };
    let name = path.to_str()?;
    // Absolute source paths and URL-like names can contain user credentials.
    if path.is_absolute()
        || name.contains([':', '@', '\\'])
        || path.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return None;
    }
    Some(Location {
        file: name.into(),
        begin: serde_json::from_value(span["begin"].clone()).ok()?,
        end: serde_json::from_value(span["end"].clone()).ok()?,
    })
}
struct Import<'a> {
    provider: &'a Provider,
    paths: HashMap<u64, Vec<String>>,
    path_keys: HashMap<u64, String>,
    path_sizes: HashMap<u64, usize>,
    type_paths: HashMap<String, TypePath>,
    local_crate: u64,
    package: &'a str,
    partial: bool,
    visits: usize,
}
impl Import<'_> {
    fn standard_type(&mut self, id: u64, args: &Value) -> Result<Option<Type>> {
        let Some(path) = self.provider.paths.get(&id) else {
            return Ok(None);
        };
        if path.crate_id == self.local_crate {
            return Ok(None);
        }
        let [krate, module, name] = path.path.as_slice() else {
            return Ok(None);
        };
        let name = match (krate.as_str(), module.as_str(), name.as_str()) {
            ("alloc", "string", "String") => "String",
            ("alloc", "vec", "Vec") => "Vec",
            ("core", "option", "Option") => "Option",
            ("core", "result", "Result") => "Result",
            _ => return Ok(None),
        };
        let mut arguments = Vec::new();
        if !args.is_null() {
            let Some(angle) = args.get("angle_bracketed") else {
                return Ok(None);
            };
            if angle["constraints"]
                .as_array()
                .is_none_or(|v| !v.is_empty())
            {
                return Ok(None);
            }
            for arg in angle["args"].as_array().ok_or_else(invalid)? {
                let Some(ty) = arg.get("type") else {
                    return Ok(None);
                };
                arguments.push(self.type_ref(ty)?);
            }
        }
        Ok(Some(Type::Standard {
            name: name.into(),
            arguments,
        }))
    }
    fn type_ref(&mut self, value: &Value) -> Result<Type> {
        if value.as_object().is_none_or(|v| v.len() != 1) {
            return Err(invalid());
        }
        if let Some(name) = value.get("primitive") {
            let name = text(name)?;
            if name == "never" {
                return Ok(Type::Never);
            }
            if !matches!(
                name,
                "u8" | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "bool"
                    | "char"
                    | "str"
                    | "f16"
                    | "f32"
                    | "f64"
                    | "f128"
            ) {
                return Err(invalid());
            }
            return Ok(Type::Primitive { name: name.into() });
        }
        if let Some(elements) = value.get("tuple") {
            return Ok(Type::Tuple {
                elements: elements
                    .as_array()
                    .ok_or_else(invalid)?
                    .iter()
                    .map(|v| self.type_ref(v))
                    .collect::<Result<_>>()?,
            });
        }
        if let Some(element) = value.get("slice") {
            return Ok(Type::Slice {
                element: Box::new(self.type_ref(element)?),
            });
        }
        if let Some(reference) = value.get("borrowed_ref") {
            let lifetime = reference.get("lifetime").ok_or_else(invalid)?;
            // A lifetime spelling is not a proof of an ownership relationship.
            let lifetime = if lifetime.is_null() {
                None
            } else {
                let lifetime = text(lifetime)?;
                if !lifetime.starts_with("'") || !identifier(&lifetime[1..]) {
                    return Err(invalid());
                }
                Some(lifetime.into())
            };
            return Ok(Type::Reference {
                mutable: boolean(&reference["is_mutable"])?,
                lifetime,
                referent: Box::new(self.type_ref(&reference["type"])?),
            });
        }
        if let Some(reference) = value.get("resolved_path") {
            let id = reference["id"].as_u64().ok_or_else(invalid)?;
            let local = self
                .provider
                .index
                .get(&id)
                .map(|i| i.crate_id)
                .or_else(|| self.provider.paths.get(&id).map(|p| p.crate_id))
                == Some(self.local_crate);
            if !local && let Some(ty) = self.standard_type(id, &reference["args"])? {
                return Ok(ty);
            }
            // A rustdoc crate ID/path is not a Cargo package/version identity.
            // Unknown is not an equality claim between two foreign types.
            if !local || !reference["args"].is_null() {
                self.partial = true;
                return Ok(Type::Unknown);
            }
            let Some(path_identity) = self.path_keys.get(&id).cloned() else {
                self.partial = true;
                return Ok(Type::Unknown);
            };
            if !self.type_paths.contains_key(&path_identity) {
                self.type_paths.insert(
                    path_identity.clone(),
                    TypePath {
                        identity: path_identity.clone(),
                        path: self.paths.get(&id).ok_or_else(invalid)?.clone(),
                        alias: None,
                        alias_public: false,
                    },
                );
            }
            return Ok(Type::Named {
                path_identity,
                package: local.then(|| self.package.into()),
            });
        }
        if value.is_null() {
            return Err(invalid());
        }
        self.partial = true;
        Ok(Type::Unknown)
    }
    fn signature(&mut self, body: &Value, free_function: bool) -> Result<Signature> {
        let sig = &body["sig"];
        let inputs = sig["inputs"]
            .as_array()
            .ok_or_else(invalid)?
            .iter()
            .map(|pair| {
                let pair = pair
                    .as_array()
                    .filter(|p| p.len() == 2)
                    .ok_or_else(invalid)?;
                text(&pair[0])?;
                self.type_ref(&pair[1])
            })
            .collect::<Result<_>>()?;
        let output = match sig.get("output").ok_or_else(invalid)? {
            Value::Null => Type::Tuple {
                elements: Vec::new(),
            },
            value => self.type_ref(value)?,
        };
        let params = body["generics"]["params"].as_array().ok_or_else(invalid)?;
        let predicates = body["generics"]["where_predicates"]
            .as_array()
            .ok_or_else(invalid)?;
        let generic_facts_known = params.is_empty() && predicates.is_empty();
        self.partial |= !generic_facts_known;
        let header = &body["header"];
        let abi = match header["abi"].as_str() {
            Some("Rust") => Some("Rust".into()),
            _ => {
                self.partial = true;
                None
            }
        };
        Ok(Signature {
            free_function,
            inputs,
            output,
            is_async: boolean(&header["is_async"])?,
            is_unsafe: boolean(&header["is_unsafe"])?,
            is_const: boolean(&header["is_const"])?,
            variadic: boolean(&sig["is_c_variadic"])?,
            generic_facts_known,
            abi,
        })
    }
    /// Validate ID-bearing fields even inside types we cannot yet normalize.
    fn references(&mut self, value: &Value) -> Result<()> {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    self.visits += 1;
                    if matches!(key.as_str(), "id" | "parent") && !value.is_null() {
                        let id = value.as_u64().ok_or_else(invalid)?;
                        if !self.provider.index.contains_key(&id)
                            && !self.provider.paths.contains_key(&id)
                        {
                            return Err(invalid());
                        }
                    } else if matches!(
                        key.as_str(),
                        "items" | "impls" | "implementations" | "variants" | "fields"
                    ) && value.is_array()
                    {
                        for id in value.as_array().ok_or_else(invalid)? {
                            if id.is_null() {
                                continue;
                            }
                            let id = id.as_u64().ok_or_else(invalid)?;
                            if !self.provider.index.contains_key(&id)
                                && !self.provider.paths.contains_key(&id)
                            {
                                return Err(invalid());
                            }
                            self.visits += 1;
                        }
                    } else {
                        self.references(value)?;
                    }
                }
            }
            Value::Array(values) => {
                for value in values {
                    self.references(value)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Import one rustdoc JSON result; numeric provider IDs never escape this call.
#[allow(
    clippy::too_many_lines,
    reason = "One bounded graph import with shared indexes and passes"
)]
pub fn normalize(bytes: &[u8], identity: Identity, limits: Limits) -> Result<Document> {
    normalize_with_root(bytes, identity, limits, None)
}
#[allow(
    clippy::too_many_lines,
    reason = "One bounded graph import with shared indexes and passes"
)]
pub(super) fn normalize_with_root(
    bytes: &[u8],
    mut identity: Identity,
    limits: Limits,
    source_root: Option<&Path>,
) -> Result<Document> {
    bounded_json(bytes, limits)?;
    #[derive(Deserialize)]
    struct Version {
        format_version: u32,
    }
    let version: Version = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if version.format_version != PROVIDER_FORMAT {
        return Err(unavailable("unsupported rustdoc schema"));
    }
    let provider: Provider = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if provider.format_version != PROVIDER_FORMAT || identity.provider_format != PROVIDER_FORMAT {
        return Err(unavailable("unsupported rustdoc schema"));
    }
    anyhow::ensure!(
        identity.schema == SCHEMA,
        failure("DiscoveryInvalidData", "normalized schema mismatch")
    );
    anyhow::ensure!(
        provider.target.triple == identity.target,
        failure("DiscoveryInvalidData", "target mismatch")
    );
    anyhow::ensure!(
        identity.provider_digest == hash(bytes),
        failure("DiscoveryInvalidData", "provider digest mismatch")
    );
    let root = provider.index.get(&provider.root).ok_or_else(invalid)?;
    if body(root)?.0 != "module" {
        return Err(invalid());
    }
    let mut state = Import {
        provider: &provider,
        paths: HashMap::new(),
        path_keys: HashMap::new(),
        path_sizes: HashMap::new(),
        type_paths: HashMap::new(),
        local_crate: root.crate_id,
        package: &identity.package.identity,
        partial: !identity.cfg_complete,
        visits: 0,
    };
    for feature in &provider.target.target_features {
        let name = text(&feature["name"])?;
        if !identifier(name)
            && !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(invalid());
        }
        if boolean(&feature["globally_enabled"])? {
            identity.cfg.push(format!("target_feature=\"{name}\""));
        }
    }
    identity.cfg.sort_unstable();
    identity.cfg.dedup();
    for (&id, path) in &provider.paths {
        if path.path.is_empty()
            || !path.path.iter().all(|name| identifier(name))
            || path.kind.is_empty()
        {
            return Err(invalid());
        }
        if let Some(item) = provider.index.get(&id)
            && item.crate_id != path.crate_id
        {
            return Err(invalid());
        }
        anyhow::ensure!(
            path.path.len() <= limits.depth,
            failure(
                "DiscoveryInvalidData",
                "canonical path depth budget exceeded"
            )
        );
        state
            .path_sizes
            .insert(id, path.path.iter().map(String::len).sum());
        state.paths.insert(id, path.path.clone());
        state.visits += 1;
    }
    for (&id, item) in &provider.index {
        if id != item.id {
            return Err(invalid());
        }
        visibility(&item.visibility)?;
        state.references(&item.inner)?;
        state.references(&item.visibility)?;
        state.visits += 1;
    }
    let graph = graph::Graph::new(&provider)?;
    state.visits += graph.visits;
    // Module containment provides paths for private items and import aliases.
    // It is not the reexport graph, and each module is expanded once.
    state.paths.insert(
        provider.root,
        vec![
            root.name
                .clone()
                .filter(|n| identifier(n))
                .ok_or_else(invalid)?,
        ],
    );
    state.path_sizes.insert(
        provider.root,
        state.paths[&provider.root].iter().map(String::len).sum(),
    );
    // Provider paths already occupy O(input bytes). Expansion of missing paths
    // gets an additional input-sized budget, preventing a compact adversarial
    // graph from forcing quadratic path allocation.
    let mut expanded_bytes = 0usize;
    let mut queue: VecDeque<_> = state
        .paths
        .keys()
        .copied()
        .filter(|id| graph.containment.contains_key(id))
        .collect();
    let mut expanded = HashSet::new();
    while let Some(id) = queue.pop_front() {
        if !expanded.insert(id) {
            continue;
        }
        let Some(descendants) = graph.containment.get(&id) else {
            continue;
        };
        for &child in descendants {
            let item = provider.index.get(&child).ok_or_else(invalid)?;
            let (kind, value) = body(item)?;
            let name = if kind == "use" {
                Some(text(&value["name"])?)
            } else {
                item.name.as_deref()
            };
            if let Some(name) = name {
                if !identifier(name) {
                    return Err(invalid());
                }
                if !state.paths.contains_key(&child) {
                    let parent = state.paths.get(&id).ok_or_else(invalid)?;
                    let size = state.path_sizes[&id]
                        .checked_add(name.len())
                        .ok_or_else(invalid)?;
                    expanded_bytes = expanded_bytes.checked_add(size).ok_or_else(invalid)?;
                    anyhow::ensure!(
                        expanded_bytes <= bytes.len() && parent.len() < limits.depth,
                        failure(
                            "DiscoveryInvalidData",
                            "canonical path expansion budget exceeded"
                        )
                    );
                    let mut path = parent.clone();
                    path.push(name.into());
                    state.path_sizes.insert(child, size);
                    state.paths.insert(child, path);
                }
                if graph.containment.contains_key(&child) {
                    queue.push_back(child);
                }
            } else {
                state.partial = true;
            }
            state.visits += 1;
        }
    }
    for (&id, path) in &state.paths {
        state.path_keys.insert(id, hash(&serde_json::to_vec(path)?));
    }
    let mut items = Vec::new();
    let mut ids = HashMap::new();
    // Module containment is the proof of a free function; an impl/trait path
    // that happens to look callable does not confer that proof.
    let mut free_functions = HashSet::new();
    for (&id, children) in &graph.containment {
        if body(provider.index.get(&id).ok_or_else(invalid)?)?.0 == "module" {
            free_functions.extend(children.iter().copied());
        }
    }
    // Rust `use` can name a free function, but cannot import an associated
    // function out of a type/trait. This also proves functions whose private
    // containing module rustdoc stripped from the containment graph.
    for &(target, glob) in graph.exports.values() {
        if !glob
            && provider
                .index
                .get(&target)
                .is_some_and(|i| body(i).is_ok_and(|(k, _)| k == "function"))
        {
            free_functions.insert(target);
        }
    }
    // Resolve aliases once after all canonical paths have been indexed. A
    // reference stores only the identity, so cycles do not recurse on import.
    for (&id, item) in &provider.index {
        let (kind, value) = body(item)?;
        if kind != "type_alias" {
            continue;
        }
        let Some(key) = state.path_keys.get(&id).cloned() else {
            continue;
        };
        let concrete = value["generics"]["params"]
            .as_array()
            .is_some_and(Vec::is_empty)
            && value["generics"]["where_predicates"]
                .as_array()
                .is_some_and(Vec::is_empty);
        let alias = if concrete {
            Some(state.type_ref(&value["type"])?)
        } else {
            None
        };
        state.type_paths.insert(
            key.clone(),
            TypePath {
                identity: key,
                path: state.paths.get(&id).ok_or_else(invalid)?.clone(),
                alias,
                alias_public: graph.visibility.get(&id) == Some(&Visibility::Public),
            },
        );
    }
    let mut unique = HashSet::new();
    for (&id, item) in &provider.index {
        if item.crate_id != state.local_crate {
            continue;
        }
        let (provider_kind, value) = body(item)?;
        let namespace = graph
            .namespaces
            .get(&id)
            .copied()
            .unwrap_or(Namespace::Unknown);
        let path_known = state.paths.contains_key(&id);
        let path = state.paths.get(&id).cloned().unwrap_or_default();
        let definition = if path_known {
            None
        } else {
            state.partial = true;
            // Stripped modules and imports still belong to the graph. A source
            // span supplies a provider-ID-independent definition anchor without
            // inventing the canonical path omitted by rustdoc.
            if !matches!(provider_kind, "module" | "use") && !graph.targets.contains(&id) {
                continue;
            }
            let Some(span) = &item.span else {
                continue;
            };
            Some(hash(&serde_json::to_vec(&(&item.name, &span.0))?))
        };
        let (kind, value) = (provider_kind, value);
        let (kind, signature) = match kind {
            "module" => (Kind::Module, None),
            "function" => (
                Kind::Function,
                Some(state.signature(value, free_functions.contains(&id))?),
            ),
            "use" => match value.get("id").ok_or_else(invalid)? {
                Value::Null => {
                    state.partial = true;
                    (Kind::Unknown, None)
                }
                _ => (Kind::Reexport, None),
            },
            other => {
                state.partial = true;
                (opaque_kind(other), None)
            }
        };
        let glob = graph.exports.get(&id).is_some_and(|(_, glob)| *glob);
        let definition = if glob || graph.anonymous.contains(&id) {
            Some(hash(&serde_json::to_vec(&(
                "import_declaration",
                &definition,
                text(&value["source"])?,
                item.span.as_ref().map(|span| &span.0),
                graph.positions.get(&id),
            ))?))
        } else {
            definition
        };
        for occupied in namespace.parts() {
            if !unique.insert(serde_json::to_string(&(
                &path,
                &kind,
                occupied,
                glob,
                &definition,
            ))?) {
                return Err(failure(
                    "DiscoveryInvalidData",
                    "ambiguous canonical identity",
                ));
            }
        }
        let stable = hash(&serde_json::to_vec(&(
            &identity.package.identity,
            &path,
            &kind,
            namespace,
            glob,
            &definition,
            &signature,
        ))?);
        let visibility = graph
            .visibility
            .get(&id)
            .cloned()
            .unwrap_or(Visibility::Unknown);
        state.partial |= visibility == Visibility::Unknown || namespace == Namespace::Unknown;
        ids.insert(id, items.len());
        items.push(Item {
            identity: stable,
            path,
            path_known,
            namespace,
            kind,
            signature,
            visibility,
            publicly_reachable: false,
            reachability_known: false,
            location: location(item.span.as_ref().map(|value| &value.0), source_root),
            provenance: if path_known {
                "rustdoc_json"
            } else {
                "rustdoc_json_path_unknown"
            }
            .into(),
        });
        state.visits += 1;
    }
    // Public reachability is a worklist, not recursive path enumeration. Cycles
    // and fan-out cost one vertex visit plus one visit per outgoing edge.
    let mut queue = VecDeque::from([provider.root]);
    let mut reached = HashSet::new();
    let mut expanded_modules = HashSet::new();
    let mut uncertain_reachability = false;
    while let Some(id) = queue.pop_front() {
        if !reached.insert(id) {
            continue;
        }
        if graph.visibility.get(&id) != Some(&Visibility::Public) {
            continue;
        }
        if graph.anonymous.contains(&id) || graph.namespaces.get(&id) == Some(&Namespace::Unknown) {
            uncertain_reachability = true;
            continue;
        }
        if let Some(&index) = ids.get(&id) {
            items[index].publicly_reachable = true;
        } else {
            state.partial = true;
        }
        state.visits += 1;
        if let Some(children) = graph.containment.get(&id)
            && expanded_modules.insert(id)
        {
            queue.extend(children);
            state.visits += children.len();
        }
        if let Some(&(target, glob)) = graph.exports.get(&id) {
            if glob {
                if !graph.safe_globs.contains(&id) {
                    uncertain_reachability = true;
                    continue;
                }
                // A public glob exposes a private module's public children,
                // not the module itself. Shared targets are expanded once.
                if let Some(children) = graph.containment.get(&target) {
                    if expanded_modules.insert(target) {
                        queue.extend(children);
                        state.visits += children.len();
                    }
                } else {
                    state.partial = true;
                }
            } else {
                queue.push_back(target);
            }
            state.visits += 1;
        }
    }
    state.partial |= uncertain_reachability;
    for item in &mut items {
        item.reachability_known = item.publicly_reachable
            || (!uncertain_reachability && item.visibility != Visibility::Unknown);
    }
    let mut reexports = Vec::new();
    let mut external_items = Vec::new();
    for (&id, &(target, glob)) in &graph.exports {
        let Some(&from_index) = ids.get(&id) else {
            state.partial = true;
            continue;
        };
        let from = &items[from_index];
        let target = if let Some(&index) = ids.get(&target) {
            items[index].identity.clone()
        } else {
            state.partial = true;
            if !state.paths.contains_key(&target) {
                continue;
            }
            let namespace = graph
                .namespaces
                .get(&target)
                .copied()
                .unwrap_or(Namespace::Unknown);
            let stable = hash(&serde_json::to_vec(&(
                "external_reference_unresolved",
                &from.identity,
            ))?);
            // The external package/version is unresolved. Retain a distinct
            // reference vertex, but do not copy an unproven full path per alias.
            // This keeps both memory and serialized output independent of the
            // product of alias count and external path length.
            external_items.push(Item {
                identity: stable.clone(),
                path: Vec::new(),
                path_known: false,
                namespace,
                visibility: Visibility::Unknown,
                publicly_reachable: false,
                reachability_known: false,
                kind: Kind::Unknown,
                signature: None,
                location: None,
                provenance: "external_package_unknown".into(),
            });
            stable
        };
        reexports.push(Reexport {
            unambiguous: !glob || graph.safe_globs.contains(&id),
            from: from.identity.clone(),
            target,
            visibility: from.visibility.clone(),
            glob,
        });
    }
    // Retain module edges even when rustdoc strips a private module path.
    // Public glob proposals need these edges to prove the callable route.
    let mut module_children = Vec::new();
    for (&parent, children) in &graph.containment {
        let Some(&index) = ids.get(&parent) else {
            continue;
        };
        if items[index].kind != Kind::Module {
            continue;
        }
        module_children.push(ModuleChildren {
            parent: items[index].identity.clone(),
            children: children
                .iter()
                .filter_map(|id| ids.get(id).map(|&index| items[index].identity.clone()))
                .collect(),
        });
    }
    module_children.sort_unstable_by(|a, b| a.parent.cmp(&b.parent));
    items.extend(external_items);
    items.sort_unstable_by(|a, b| a.identity.cmp(&b.identity));
    reexports.sort_unstable_by(|a, b| a.from.cmp(&b.from));
    let mut type_paths: Vec<_> = state.type_paths.into_values().collect();
    type_paths.sort_unstable_by(|a, b| a.identity.cmp(&b.identity));
    let partial = state.partial;
    let visits = state.visits;
    Ok(Document {
        module_children,
        schema: SCHEMA,
        identity,
        completeness: if partial {
            Completeness::Partial
        } else {
            Completeness::Complete
        },
        diagnostics: if partial {
            vec!["DiscoveryPartialExtraction: unknown facts require manual adapter review".into()]
        } else {
            Vec::new()
        },
        items,
        reexports,
        type_paths,
        binding_authority: "compiled_explicit_adapter".into(),
        graph_visits: visits,
    })
}
