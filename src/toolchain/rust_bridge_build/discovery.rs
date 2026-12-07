//! Optional, versioned API inspection. Nothing in the adapter build path calls
//! discovery, and its output is never evidence of ABI or lifetime safety.
use super::*;
use serde_json::json;

mod collect;
mod import;
#[cfg(test)]
mod tests;
pub use collect::{Request, discover};
pub use import::normalize;

pub const SCHEMA: u32 = 2;
pub const PROVIDER_FORMAT: u32 = 61;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub bytes: usize,
    pub nodes: usize,
    pub depth: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 32 * 1024 * 1024,
            nodes: 1_000_000,
            depth: 96,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Package {
    /// Digest of Cargo's exact package ID (URLs and credentials stay private).
    pub identity: String,
    pub name: String,
    pub version: String,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub schema: u32,
    pub package: Package,
    pub source_digest: String,
    pub lock_digest: String,
    pub cargo_version: String,
    pub compiler_version: String,
    pub provider_version: String,
    pub provider_format: u32,
    pub target: String,
    pub features: Vec<String>,
    pub cfg: Vec<String>,
    /// Cargo build scripts and user configuration can add opaque cfg values.
    /// False means `cfg` contains known facts only, not an exhaustive set.
    pub cfg_complete: bool,
    pub policy_digest: String,
    pub provider_digest: String,
}
impl Identity {
    pub fn digest(&self) -> String {
        hash(&serde_json::to_vec(self).expect("discovery identity serializes"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Type {
    Never,
    Primitive {
        name: String,
    },
    Tuple {
        elements: Vec<Type>,
    },
    Slice {
        element: Box<Type>,
    },
    Reference {
        mutable: bool,
        lifetime: Option<String>,
        referent: Box<Type>,
    },
    Named {
        path_identity: String,
        package: Option<String>,
    },
    /// Canonical standard-library definitions, never inferred from a leaf name.
    Standard {
        name: String,
        arguments: Vec<Type>,
    },
    Unknown,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TypePath {
    pub identity: String,
    pub path: Vec<String>,
    pub alias: Option<Type>,
    pub alias_public: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Signature {
    pub free_function: bool,
    pub inputs: Vec<Type>,
    pub output: Type,
    pub is_async: bool,
    pub is_unsafe: bool,
    pub is_const: bool,
    pub variadic: bool,
    pub generic_facts_known: bool,
    pub abi: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Public,
    Private,
    Restricted,
    Unknown,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Module,
    Function,
    Reexport,
    Struct,
    Enum,
    Union,
    Trait,
    TraitAlias,
    Implementation,
    TypeAlias,
    Constant,
    Static,
    Field,
    Variant,
    Macro,
    ProceduralMacro,
    Primitive,
    AssociatedType,
    AssociatedConstant,
    ExternalCrate,
    ExternalType,
    Unknown,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Namespace {
    Type,
    Value,
    Macro,
    TypeAndValue,
    Unknown,
}
impl Namespace {
    fn parts(self) -> &'static [Self] {
        match self {
            Self::TypeAndValue => &[Self::Type, Self::Value],
            Self::Type => &[Self::Type],
            Self::Value => &[Self::Value],
            Self::Macro => &[Self::Macro],
            Self::Unknown => &[Self::Unknown],
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub file: String,
    pub begin: [u64; 2],
    pub end: [u64; 2],
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub identity: String,
    pub path: Vec<String>,
    /// False when a canonical package-qualified path cannot be proved; `path`
    /// is then empty. Local definitions use source anchors, while unresolved
    /// external vertices are anchored to the importing declaration.
    pub path_known: bool,
    pub namespace: Namespace,
    pub visibility: Visibility,
    /// True is a proved public route, not merely a public declaration.
    pub publicly_reachable: bool,
    /// False means reachability is unresolved (for example competing globs).
    pub reachability_known: bool,
    pub kind: Kind,
    pub signature: Option<Signature>,
    pub location: Option<Location>,
    pub provenance: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Reexport {
    pub unambiguous: bool,
    pub from: String,
    pub target: String,
    pub visibility: Visibility,
    pub glob: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    Complete,
    Partial,
    Unavailable,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModuleChildren {
    pub parent: String,
    pub children: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub module_children: Vec<ModuleChildren>,
    pub schema: u32,
    pub identity: Identity,
    pub completeness: Completeness,
    pub diagnostics: Vec<String>,
    pub items: Vec<Item>,
    pub reexports: Vec<Reexport>,
    pub type_paths: Vec<TypePath>,
    pub binding_authority: String,
    pub graph_visits: usize,
}

pub(super) fn failure(kind: &'static str, reason: &str) -> anyhow::Error {
    crate::package::CommandError::new(kind, reason).into()
}
pub(super) fn invalid() -> anyhow::Error {
    failure("DiscoveryInvalidData", "malformed provider document")
}
pub(super) fn unavailable(reason: &str) -> anyhow::Error {
    let code = match reason {
        "unsupported rustdoc schema" => "unsupported_schema",
        "configured toolchain is missing"
        | "configured provider tool is missing"
        | "provider could not start" => "tool_missing",
        _ => "provider_unavailable",
    };
    crate::package::CommandError::new(
        "DiscoveryUnavailable",
        format!("{reason}; use an explicit Rust adapter"),
    )
    .with_field("reason", code)
    .with_field("completeness", "unavailable")
    .into()
}

/// Check allocation and recursion budgets before serde allocates the input tree.
/// Strings are counted as single nodes; escapes never change structural depth.
pub(super) fn bounded_json(bytes: &[u8], limits: Limits) -> Result<()> {
    anyhow::ensure!(
        bytes.len() <= limits.bytes,
        failure("DiscoveryInvalidData", "byte budget exceeded")
    );
    let (mut depth, mut nodes, mut quoted, mut escaped, mut atom) =
        (0usize, 0usize, false, false, false);
    for &byte in bytes {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
            continue;
        }
        match byte {
            b'{' | b'[' => {
                depth += 1;
                nodes += 1;
                atom = false;
            }
            b'}' | b']' => {
                depth = depth.checked_sub(1).ok_or_else(invalid)?;
                atom = false;
            }
            b'"' => {
                quoted = true;
                nodes += 1;
                atom = false;
            }
            b',' | b':' | b' ' | b'\n' | b'\r' | b'\t' => atom = false,
            _ => {
                if !atom {
                    nodes += 1;
                    atom = true;
                }
            }
        }
        anyhow::ensure!(
            depth <= limits.depth && nodes <= limits.nodes,
            failure("DiscoveryInvalidData", "node or depth budget exceeded")
        );
    }
    anyhow::ensure!(
        depth == 0 && !quoted,
        failure("DiscoveryInvalidData", "truncated JSON")
    );
    Ok(())
}

pub(super) fn read_bounded(path: &Path, limits: Limits) -> Result<Vec<u8>> {
    let file = File::open(path).map_err(|_| invalid())?;
    let mut bytes = Vec::new();
    file.take((limits.bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    bounded_json(&bytes, limits)?;
    Ok(bytes)
}

pub(super) fn publish(directory: &Path, document: &Document) -> Result<PathBuf> {
    anyhow::ensure!(
        document.schema == SCHEMA && document.identity.schema == SCHEMA,
        failure("DiscoveryInvalidData", "normalized schema mismatch")
    );
    let bytes = serde_json::to_vec(document)?;
    let cache = directory.join("discovery");
    fs::create_dir_all(&cache)?;
    let path = cache.join(format!("{}.json", document.identity.digest()));
    // Callers hold the bridge lease. Skip an identical entry, including on
    // Windows where replacing an existing file with rename is not portable.
    if fs::read(&path).ok().as_deref() != Some(&bytes) {
        if path.exists() {
            fs::remove_file(&path)?;
        }
        crate::workspace_transaction::durable_write(&path, &bytes)?;
    }
    Ok(path)
}
