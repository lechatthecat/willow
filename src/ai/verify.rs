//! Versioned semantic edit evidence. Baseline capture is separate from comparison:
//! the radix index skips equal subtrees, and caller traversal visits each reached
//! edge once. Loading/capturing a baseline still costs its serialized input size.
use super::*;
use crate::ai::SymbolKind;
use crate::diagnostics::{Diagnostic, DiagnosticEmitter, source_map::SourceLookup};
use crate::qualified_name::QualifiedName;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;

#[path = "verify_storage.rs"]
mod saved;

const BASELINE_SIZE_LIMIT: usize = 64 * 1024 * 1024;

struct LimitedWriter<W> {
    inner: W,
    remaining: usize,
}
impl<W: std::io::Write> std::io::Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(std::io::Error::other(
                "verification baseline exceeds size limit",
            ));
        }
        let written = self.inner.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// The caller attests that this list contains every changed compiler input.
/// Paths are normalized workspace-relative paths; hashes are SHA-256 of bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditManifest {
    pub schema_version: u32,
    pub baseline_revision: String,
    pub complete: bool,
    pub changes: Vec<InputChange>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputChange {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}
impl EditManifest {
    pub fn load(path: &Path) -> Result<Self> {
        use std::io::Read;
        let mut reader = std::fs::File::open(path)?.take(BASELINE_SIZE_LIMIT as u64 + 1);
        let manifest: Self = serde_json::from_reader(std::io::BufReader::new(&mut reader))?;
        ensure!(reader.limit() > 0, "edit manifest exceeds size limit");
        manifest.validate()?;
        Ok(manifest)
    }
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 1 && self.complete,
            "complete version-1 edit manifest required"
        );
        let digest = |s: &str| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        ensure!(
            digest(&self.baseline_revision),
            "invalid manifest baseline revision"
        );
        let mut paths = BTreeSet::new();
        for change in &self.changes {
            let path = Path::new(&change.path);
            ensure!(
                !change.path.is_empty()
                    && !change.path.contains('\\')
                    && change
                        .path
                        .split('/')
                        .all(|part| !part.is_empty() && part != "." && part != "..")
                    && path
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_))),
                "invalid manifest path"
            );
            ensure!(paths.insert(&change.path), "duplicate manifest input");
            ensure!(change.before != change.after, "manifest input is unchanged");
            ensure!(
                change.before.iter().chain(&change.after).all(|s| digest(s)),
                "invalid manifest input digest"
            );
        }
        Ok(())
    }
    pub(super) fn check(&self, baseline: &Baseline, root: &Path) -> Result<()> {
        if let Some(stored) = &baseline.stored {
            return self.check(stored.materialize(baseline)?.as_ref(), root);
        }
        self.validate()?;
        ensure!(
            self.baseline_revision == baseline.revision,
            "manifest baseline revision mismatch"
        );
        for change in &self.changes {
            ensure!(
                baseline.inputs.get(&change.path) == change.before.as_ref(),
                "manifest before digest mismatch: {}",
                change.path
            );
            let path = root.join(&change.path);
            let after = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => {
                    ensure!(
                        metadata.is_file() && std::fs::canonicalize(&path)? == path,
                        "manifest input is not a regular canonical file"
                    );
                    Some(hash(std::fs::read(&path)?))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            ensure!(
                after == change.after,
                "manifest after digest mismatch: {}",
                change.path
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticFact {
    pub code: String,
    pub severity: String,
    pub message: String,
    pub locations: Vec<Site>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undetermined: bool,
    // Public diagnostic output stays unchanged. Saved baselines use the explicit
    // storage view below so classification survives save/load and prose edits.
    #[serde(default, skip_serializing)]
    pub(crate) invalid_join: bool,
    #[serde(default, skip_serializing)]
    pub(crate) purity_obligation: bool,
}
/// Private persistence view; report diagnostics deliberately omit semantic flags.
struct StoredDiagnostics<'a>(&'a [DiagnosticFact]);
impl Serialize for StoredDiagnostics<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        #[derive(Serialize)]
        struct StoredFact<'a> {
            #[serde(flatten)]
            fact: &'a DiagnosticFact,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            invalid_join: bool,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            purity_obligation: bool,
        }
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for fact in self.0 {
            seq.serialize_element(&StoredFact {
                fact,
                invalid_join: fact.invalid_join,
                purity_obligation: fact.purity_obligation,
            })?;
        }
        seq.end()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Site {
    pub path: String,
    pub owner: Option<String>,
    pub anchor: String,
    pub start: usize,
    pub end: usize,
}
#[derive(Default)]
pub(crate) struct Diagnostics {
    pub facts: Vec<DiagnosticFact>,
}
impl DiagnosticEmitter for Diagnostics {
    fn emit(&mut self, d: &Diagnostic, sources: &dyn SourceLookup) -> std::io::Result<()> {
        self.facts.push(DiagnosticFact {
            undetermined: d.undetermined,
            invalid_join: d.invalid_join,
            purity_obligation: d.purity_obligation,
            code: d.code.as_str().into(),
            severity: d.severity.as_str().into(),
            message: d.message.clone(),
            locations: d
                .labels
                .iter()
                .filter_map(|label| {
                    let map = sources.get(label.span.file_id)?;
                    Some(Site {
                        path: map.path.clone(),
                        owner: None,
                        anchor: hash(
                            map.source
                                .get(label.span.start..label.span.end)
                                .unwrap_or(""),
                        ),
                        start: label.span.start,
                        end: label.span.end,
                    })
                })
                .collect(),
        });
        Ok(())
    }
}
pub(crate) struct RecordingDiagnostics<'a> {
    pub downstream: &'a mut dyn DiagnosticEmitter,
    pub captured: Diagnostics,
}
impl DiagnosticEmitter for RecordingDiagnostics<'_> {
    fn emit(&mut self, diagnostic: &Diagnostic, sources: &dyn SourceLookup) -> std::io::Result<()> {
        self.captured.emit(diagnostic, sources)?;
        self.downstream.emit(diagnostic, sources)
    }
}
fn relative(path: &str, root: &str) -> String {
    Path::new(path)
        .strip_prefix(root)
        .ok()
        .and_then(Path::to_str)
        .unwrap_or(path)
        .replace(std::path::MAIN_SEPARATOR, "/")
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectState {
    /// Evidence-backed capabilities, including propagated known callees.
    pub may: u8,
    /// Capabilities retained solely because a reachable target is unknown.
    pub unknown: u8,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fact {
    signature: Option<DeclarationSignature>,
    effects: Option<EffectState>,
    body: String,
    callees: Vec<String>,
}
/// A compressed SHA-256 radix tree: at most two nodes per stored fact when
/// branches have two or more children; depth is bounded by 64 hex digits.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    prefix: String,
    digest: String,
    key: Option<String>,
    children: BTreeMap<char, Arc<Node>>,
}
impl Node {
    fn build(entries: &[(String, String, String)]) -> Option<Self> {
        let first = entries.first()?;
        let last = entries
            .last()
            .expect("the first entry established that this trie input is nonempty");
        let common = first
            .0
            .bytes()
            .zip(last.0.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        if entries.len() == 1 {
            return Some(Self {
                prefix: first.0.clone(),
                digest: first.2.clone(),
                key: Some(first.1.clone()),
                children: BTreeMap::new(),
            });
        }
        // Collision is not accepted as an identity equivalence.
        assert!(common < 64, "semantic identity hash collision");
        let mut children = BTreeMap::new();
        let mut start = 0;
        while start < entries.len() {
            let digit = entries[start].0.as_bytes()[common];
            let end = start + entries[start..].partition_point(|e| e.0.as_bytes()[common] == digit);
            children.insert(
                digit as char,
                Arc::new(
                    Self::build(&entries[start..end])
                        .expect("each trie partition includes its first entry"),
                ),
            );
            start = end;
        }
        let digest = hash_serialized(
            &children
                .iter()
                .map(|(k, n)| (k, &n.digest))
                .collect::<Vec<_>>(),
        )
        .expect("radix digest");
        Some(Self {
            prefix: first.0[..common].into(),
            digest,
            key: None,
            children,
        })
    }
    fn rehash(&mut self) {
        self.digest = hash_serialized(
            &self
                .children
                .iter()
                .map(|(digit, child)| (digit, &child.digest))
                .collect::<Vec<_>>(),
        )
        .expect("radix digest");
    }

    /// Replace one leaf by copying only its radix path. Unchanged child nodes
    /// remain shared with earlier revisions. Returns visited node count, including
    /// the newly occupied slot for an insertion into an empty tree or branch.
    fn insert(root: &mut Option<Self>, identity: &str, key: &str, digest: String) -> usize {
        assert!(
            identity.len() == 64 && identity.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid semantic identity hash"
        );
        match root {
            Some(node) => node.insert_leaf(identity, key, digest),
            None => {
                *root = Some(Self::leaf(identity, key, digest));
                1
            }
        }
    }

    fn leaf(identity: &str, key: &str, digest: String) -> Self {
        Self {
            prefix: identity.into(),
            digest,
            key: Some(key.into()),
            children: BTreeMap::new(),
        }
    }

    fn insert_leaf(&mut self, identity: &str, key: &str, digest: String) -> usize {
        let common = self
            .prefix
            .bytes()
            .zip(identity.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        if common < self.prefix.len() {
            let old_digit = self.prefix.as_bytes()[common] as char;
            let new_digit = identity.as_bytes()[common] as char;
            let old = std::mem::replace(
                self,
                Self {
                    prefix: identity[..common].into(),
                    digest: String::new(),
                    key: None,
                    children: BTreeMap::new(),
                },
            );
            self.children.insert(old_digit, Arc::new(old));
            self.children
                .insert(new_digit, Arc::new(Self::leaf(identity, key, digest)));
            self.rehash();
            return 1;
        }
        if let Some(existing) = &self.key {
            assert_eq!(existing, key, "semantic identity hash collision");
            self.digest = digest;
            return 1;
        }
        let digit = identity.as_bytes()[self.prefix.len()] as char;
        let visits = match self.children.get_mut(&digit) {
            Some(child) => Arc::make_mut(child).insert_leaf(identity, key, digest),
            None => {
                self.children
                    .insert(digit, Arc::new(Self::leaf(identity, key, digest)));
                1
            }
        };
        self.rehash();
        visits + 1
    }

    /// Delete one leaf and collapse a resulting single-child branch. A missing
    /// identity leaves the tree unchanged; an identity collision fails closed.
    fn remove(root: &mut Option<Self>, identity: &str, key: &str) -> usize {
        let Some(node) = root else {
            return 1;
        };
        let (empty, visits) = node.remove_leaf(identity, key);
        if empty {
            *root = None;
        }
        visits
    }

    fn remove_leaf(&mut self, identity: &str, key: &str) -> (bool, usize) {
        if !identity.starts_with(&self.prefix) {
            return (false, 1);
        }
        if let Some(existing) = &self.key {
            if self.prefix != identity {
                return (false, 1);
            }
            assert_eq!(existing, key, "semantic identity hash collision");
            return (true, 1);
        }
        let Some(&digit) = identity.as_bytes().get(self.prefix.len()) else {
            return (false, 1);
        };
        let digit = digit as char;
        let Some(child) = self.children.get_mut(&digit) else {
            return (false, 1);
        };
        let (empty, visits) = Arc::make_mut(child).remove_leaf(identity, key);
        if empty {
            self.children.remove(&digit);
        }
        match self.children.len() {
            0 => return (true, visits + 1),
            1 => {
                let (_, child) = self.children.pop_first().expect("one radix child");
                *self = Arc::try_unwrap(child).unwrap_or_else(|child| (*child).clone());
            }
            _ => self.rehash(),
        }
        (false, visits + 1)
    }

    fn collect(&self, keys: &mut BTreeSet<String>, work: &mut Work) {
        work.index_nodes += 1;
        if let Some(key) = &self.key {
            keys.insert(key.clone());
        }
        for child in self.children.values() {
            child.collect(keys, work);
        }
    }
    fn difference(
        a: Option<&Self>,
        b: Option<&Self>,
        keys: &mut BTreeSet<String>,
        work: &mut Work,
    ) {
        work.index_nodes += 1;
        let (a, b) = match (a, b) {
            (Some(a), Some(b)) => (a, b),
            (Some(n), None) | (None, Some(n)) => {
                n.collect(keys, work);
                return;
            }
            _ => return,
        };
        if a.prefix == b.prefix && a.digest == b.digest {
            return;
        }
        if a.prefix == b.prefix && a.key.is_none() && b.key.is_none() {
            for digit in a
                .children
                .keys()
                .chain(b.children.keys())
                .copied()
                .collect::<BTreeSet<_>>()
            {
                Self::difference(
                    a.children.get(&digit).map(Arc::as_ref),
                    b.children.get(&digit).map(Arc::as_ref),
                    keys,
                    work,
                );
            }
        } else if b.prefix.starts_with(&a.prefix) && a.key.is_none() {
            let digit = b.prefix.as_bytes()[a.prefix.len()] as char;
            for (k, child) in &a.children {
                Self::difference(Some(child), (*k == digit).then_some(b), keys, work);
            }
            if !a.children.contains_key(&digit) {
                b.collect(keys, work);
            }
        } else if a.prefix.starts_with(&b.prefix) && b.key.is_none() {
            Self::difference(Some(b), Some(a), keys, work);
        } else {
            a.collect(keys, work);
            b.collect(keys, work);
        }
    }
}

/// Persisted declaration signature. Optional fields retain older partial records.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct DeclarationSignature {
    #[serde(default, rename = "async", skip_serializing_if = "Option::is_none")]
    pub is_async: Option<bool>,
    #[serde(default, rename = "const", skip_serializing_if = "Option::is_none")]
    pub is_const: Option<bool>,
    #[serde(
        default,
        rename = "constant_value",
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::evidence::present_nullable"
    )]
    pub constant_value: Option<Option<crate::parser::ast::ConstValue>>,
    #[serde(
        default,
        rename = "constraint_alternatives",
        skip_serializing_if = "Option::is_none"
    )]
    pub constraint_alternatives: Option<Vec<String>>,
    #[serde(
        default,
        rename = "constraint_parameter",
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::evidence::present_nullable"
    )]
    pub constraint_parameter: Option<Option<String>>,
    #[serde(default, rename = "exported", skip_serializing_if = "Option::is_none")]
    pub exported: Option<bool>,
    #[serde(default, rename = "extends", skip_serializing_if = "Option::is_none")]
    pub extends: Option<Vec<String>>,
    #[serde(
        default,
        rename = "implements",
        skip_serializing_if = "Option::is_none"
    )]
    pub implements: Option<Vec<String>>,
    #[serde(default, rename = "kind", skip_serializing_if = "Option::is_none")]
    pub kind: Option<SymbolKind>,
    #[serde(default, rename = "mutable", skip_serializing_if = "Option::is_none")]
    pub mutable: Option<bool>,
    #[serde(default, rename = "open", skip_serializing_if = "Option::is_none")]
    pub open: Option<bool>,
    #[serde(default, rename = "override", skip_serializing_if = "Option::is_none")]
    pub is_override: Option<bool>,
    #[serde(
        default,
        rename = "parameter_modes",
        skip_serializing_if = "Option::is_none"
    )]
    pub parameter_modes: Option<Vec<String>>,
    #[serde(
        default,
        rename = "parameters",
        skip_serializing_if = "Option::is_none"
    )]
    pub parameters: Option<Vec<String>>,
    #[serde(default, rename = "payload", skip_serializing_if = "Option::is_none")]
    pub payload: Option<Vec<String>>,
    #[serde(default, rename = "protected", skip_serializing_if = "Option::is_none")]
    pub protected: Option<bool>,
    #[serde(default, rename = "public", skip_serializing_if = "Option::is_none")]
    pub public: Option<bool>,
    #[serde(default, rename = "static", skip_serializing_if = "Option::is_none")]
    pub is_static: Option<bool>,
    #[serde(
        default,
        rename = "type",
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::evidence::present_nullable"
    )]
    pub ty: Option<Option<String>>,
    #[serde(
        default,
        rename = "type_parameters",
        skip_serializing_if = "Option::is_none"
    )]
    pub type_parameters: Option<Vec<String>>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl Serialize for DeclarationSignature {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        let mut extra = self.extra.iter().peekable();
        // Merge preserved wire extensions with known fields without a JSON tree.
        macro_rules! field {
            ($key:literal, $field:ident) => {
                while extra.peek().is_some_and(|(key, _)| key.as_str() < $key) {
                    let (key, value) = extra
                        .next()
                        .expect("peek found the next signature extension field");
                    map.serialize_entry(key, value)?;
                }
                if let Some(value) = &self.$field {
                    map.serialize_entry($key, value)?;
                }
            };
        }
        field!("async", is_async);
        field!("const", is_const);
        field!("constant_value", constant_value);
        field!("constraint_alternatives", constraint_alternatives);
        field!("constraint_parameter", constraint_parameter);
        field!("exported", exported);
        field!("extends", extends);
        field!("implements", implements);
        field!("kind", kind);
        field!("mutable", mutable);
        field!("open", open);
        field!("override", is_override);
        field!("parameter_modes", parameter_modes);
        field!("parameters", parameters);
        field!("payload", payload);
        field!("protected", protected);
        field!("public", public);
        field!("static", is_static);
        field!("type", ty);
        field!("type_parameters", type_parameters);
        for (key, value) in extra {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

fn declaration_signature(s: &symbols::Symbol, names: &display::TypeNames) -> DeclarationSignature {
    let module = s.identity.as_ref().map(|i| i.module.as_str());
    let types = |ts: &[Type]| {
        ts.iter()
            .map(|t| names.render(t, module))
            .collect::<Vec<_>>()
    };
    DeclarationSignature {
        is_async: Some(s.details.is_async),
        is_const: Some(s.details.is_const),
        constant_value: Some(s.details.constant_value.clone()),
        constraint_alternatives: Some(types(&s.details.constraint_alternatives)),
        constraint_parameter: Some(s.details.constraint_parameter.clone()),
        exported: Some(s.details.public_api),
        extends: Some(types(&s.details.extends)),
        implements: Some(types(&s.details.implements)),
        kind: Some(s.kind.clone()),
        mutable: Some(s.details.is_mut),
        open: Some(s.details.is_open),
        is_override: Some(s.details.is_override),
        parameter_modes: Some(s.details.parameter_modes.clone()),
        parameters: Some(types(&s.details.parameters)),
        payload: Some(types(&s.details.payload)),
        protected: Some(s.details.is_protected),
        public: Some(s.details.is_public),
        is_static: Some(s.details.is_static),
        ty: Some(s.ty.as_ref().map(|ty| names.render(ty, module))),
        type_parameters: Some(s.details.type_params.clone()),
        extra: BTreeMap::new(),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "BaselineWire")]
pub struct Baseline {
    schema_version: u32,
    compiler: String,
    compatibility: String,
    revision: String,
    complete: bool,
    diagnostics: Vec<DiagnosticFact>,
    facts: im::OrdMap<String, Arc<Fact>>,
    inputs: im::OrdMap<String, String>,
    #[serde(skip)]
    callers: im::OrdMap<String, im::OrdSet<String>>,
    #[serde(skip)]
    index: Option<Node>,
    #[serde(skip)]
    diagnostic_index: Option<Node>,
    #[serde(skip)]
    diagnostic_lookup: BTreeMap<String, usize>,
    #[serde(skip)]
    public_count: usize,
    #[serde(skip)]
    stored: Option<Arc<saved::Stored>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BaselineWire {
    schema_version: u32,
    compiler: String,
    compatibility: String,
    revision: String,
    complete: bool,
    diagnostics: Vec<DiagnosticFact>,
    facts: im::OrdMap<String, Arc<Fact>>,
    inputs: im::OrdMap<String, String>,
}

impl TryFrom<BaselineWire> for Baseline {
    type Error = anyhow::Error;

    fn try_from(wire: BaselineWire) -> Result<Self> {
        let mut baseline = Self {
            schema_version: wire.schema_version,
            compiler: wire.compiler,
            compatibility: wire.compatibility,
            revision: wire.revision,
            complete: wire.complete,
            diagnostics: wire.diagnostics,
            facts: wire.facts,
            inputs: wire.inputs,
            callers: im::OrdMap::new(),
            index: None,
            diagnostic_index: None,
            diagnostic_lookup: BTreeMap::new(),
            public_count: 0,
            stored: None,
        };
        for (key, fact) in &baseline.facts {
            for callee in &fact.callees {
                baseline
                    .callers
                    .entry(callee.clone())
                    .or_default()
                    .insert(key.clone());
            }
        }
        baseline.reindex()?;
        Ok(baseline)
    }
}

impl Serialize for Baseline {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error, SerializeStruct};
        if let Some(stored) = &self.stored {
            return stored
                .materialize(self)
                .map_err(S::Error::custom)?
                .serialize(serializer);
        }
        let mut wire = serializer.serialize_struct("Baseline", 8)?;
        wire.serialize_field("schema_version", &self.schema_version)?;
        wire.serialize_field("compiler", &self.compiler)?;
        wire.serialize_field("compatibility", &self.compatibility)?;
        wire.serialize_field("revision", &self.revision)?;
        wire.serialize_field("complete", &self.complete)?;
        wire.serialize_field("diagnostics", &StoredDiagnostics(&self.diagnostics))?;
        wire.serialize_field("facts", &self.facts)?;
        wire.serialize_field("inputs", &self.inputs)?;
        wire.end()
    }
}
/// Identity metadata produced while constructing baseline declaration facts.
/// Report adapters reuse it rather than enumerating declarations again.
#[derive(Clone)]
struct SnapshotNames {
    type_names: Arc<display::TypeNames>,
    ids: im::OrdMap<String, String>,
    ambiguous: im::OrdSet<String>,
    contracts: im::OrdMap<String, BTreeSet<String>>,
}

#[derive(Debug, Default, Serialize)]
pub struct Work {
    pub index_nodes: usize,
    pub compared_symbols: usize,
    pub caller_edges: usize,
}
#[derive(Debug, Serialize)]
pub struct Change<T> {
    pub symbol: String,
    pub before: Option<T>,
    pub after: Option<T>,
}
#[derive(Debug, Serialize)]
pub struct Delta<T> {
    pub added: Vec<T>,
    pub removed: Vec<T>,
}
#[derive(Debug, Serialize)]
pub struct Effects {
    pub changed: Vec<Change<EffectState>>,
    pub new_e2604: Vec<DiagnosticFact>,
    /// Stable wire name for newly invalid task joins.
    #[serde(rename = "newly_non_awaitable")]
    pub newly_invalid_joins: Vec<DiagnosticFact>,
}
#[derive(Debug, Serialize)]
pub struct PublicApi {
    pub status: String,
    pub unchanged_count: usize,
    pub changed_symbols: Vec<String>,
}
#[derive(Debug, Default, Serialize)]
pub struct Signatures {
    pub added: Vec<Change<DeclarationSignature>>,
    pub removed: Vec<Change<DeclarationSignature>>,
    pub changed: Vec<Change<DeclarationSignature>>,
}
impl Signatures {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
    pub fn len(&self) -> usize {
        self.added.len() + self.removed.len() + self.changed.len()
    }
    pub fn iter(&self) -> impl Iterator<Item = &Change<DeclarationSignature>> {
        self.added.iter().chain(&self.removed).chain(&self.changed)
    }
}
#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub kind: &'static str,
    pub before_revision: String,
    pub after_revision: String,
    pub complete: bool,
    pub signatures: Signatures,
    pub effects: Effects,
    pub affected_callers: Vec<String>,
    pub diagnostics: Delta<DiagnosticFact>,
    pub public_api: PublicApi,
    pub work: Work,
}
fn public_signature(value: Option<&DeclarationSignature>) -> bool {
    value.is_some_and(|v| v.exported == Some(true))
}
fn configuration_inputs(root: &Path, inputs: &mut im::OrdMap<String, String>) -> Result<()> {
    for name in [
        "project.toml",
        "project.lock",
        "rust-review.toml",
        ".willow/rust/Cargo.lock",
    ] {
        match std::fs::read(root.join(name)) {
            Ok(bytes) => {
                inputs.insert(name.into(), hash(bytes));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}
impl Baseline {
    pub fn verify_manifest(
        &self,
        entry: &Path,
        project: Option<&Path>,
        manifest: &EditManifest,
    ) -> Result<Report> {
        let entry = std::fs::canonicalize(entry)?;
        let root =
            std::fs::canonicalize(project.unwrap_or(entry.parent().context("entry parent")?))?;
        manifest.check(self, &root)?;
        let after = Self::capture(&entry, project)?;
        manifest.check(self, &root)?;
        self.compare(&after)
    }
    /// Verify while retaining compiler analysis between calls. Cache files remain read-only.
    pub fn verify_manifest_retained(
        &self,
        entry: &Path,
        project: Option<&Path>,
        manifest: &EditManifest,
        revision: &mut crate::compiler_db::revision::AnalysisRevision,
    ) -> Result<Report> {
        let entry = std::fs::canonicalize(entry)?;
        let root =
            std::fs::canonicalize(project.unwrap_or(entry.parent().context("entry parent")?))?;
        manifest.check(self, &root)?;
        let after = Self::capture_retained(&entry, project, revision)?;
        manifest.check(self, &root)?;
        let started = std::time::Instant::now();
        let result = self.compare(&after);
        revision.incremental_stats["report_compare_us"] =
            serde_json::json!(started.elapsed().as_micros());
        result
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }
    pub fn is_complete(&self) -> bool {
        self.complete
    }
    pub fn diagnostics(&self) -> &[DiagnosticFact] {
        &self.diagnostics
    }
    #[cfg(test)]
    pub(crate) fn capture_overlay(
        entry: &Path,
        project: Option<&Path>,
        sources: BTreeMap<std::path::PathBuf, String>,
        inventory: Option<crate::compiler_db::captured::OverlayInventory>,
    ) -> Result<Self> {
        let _overlay =
            crate::compiler_db::captured::SourceOverlay::with_inventory(sources, inventory);
        Self::capture(entry, project)
    }
    pub fn capture(entry: &Path, project: Option<&Path>) -> Result<Self> {
        Self::capture_with_revision(entry, project, None)
    }
    /// Capture a baseline using caller-owned, read-only retained compiler state.
    pub fn capture_retained(
        entry: &Path,
        project: Option<&Path>,
        revision: &mut crate::compiler_db::revision::AnalysisRevision,
    ) -> Result<Self> {
        Self::capture_with_revision(entry, project, Some(revision))
    }
    pub(crate) fn capture_with_revision(
        entry: &Path,
        project: Option<&Path>,
        mut revision: Option<&mut crate::compiler_db::revision::AnalysisRevision>,
    ) -> Result<Self> {
        let entry = std::fs::canonicalize(entry)?;
        let root =
            std::fs::canonicalize(project.unwrap_or(entry.parent().context("entry parent")?))?;
        let mut diagnostics = Diagnostics::default();
        let session = crate::CompilerSession::new(
            entry.to_str().context("non UTF-8 entry")?,
            "",
            &crate::CompilerOptions::debug(),
            project.map(Path::to_owned),
        );
        let checked = match revision.as_deref_mut() {
            Some(revision) => revision.analyze_verification(session, &mut diagnostics),
            None => session.analysis_for_verification(&mut diagnostics),
        };
        match checked {
            Ok(snapshot) => {
                let start = std::time::Instant::now();
                let result = Self::from_snapshot(&snapshot, diagnostics.facts);
                if let Some(revision) = revision {
                    revision.incremental_stats["baseline_report_us"] =
                        serde_json::json!(start.elapsed().as_micros());
                }
                result
            }
            Err(error) => {
                // Infrastructure failures are not semantic edit results.
                ensure!(
                    diagnostics.facts.iter().any(|d| d.severity == "error"),
                    "{error:#}"
                );
                let mut result = Self {
                    schema_version: 1,
                    compiler: storage::compiler_stamp(),
                    compatibility: String::new(),
                    revision: hash(
                        crate::compiler_db::captured::FileInput::read(entry.clone())?.source,
                    ),
                    complete: false,
                    diagnostics: diagnostics.facts,
                    facts: im::OrdMap::new(),
                    inputs: im::OrdMap::new(),
                    callers: im::OrdMap::new(),
                    index: None,
                    diagnostic_index: None,
                    diagnostic_lookup: BTreeMap::new(),
                    public_count: 0,
                    stored: None,
                };
                result.inputs.insert(
                    relative(
                        entry.to_str().context("non UTF-8 entry")?,
                        root.to_str().context("non UTF-8 root")?,
                    ),
                    hash(crate::compiler_db::captured::FileInput::read(entry.clone())?.source),
                );
                configuration_inputs(&root, &mut result.inputs)?;
                result.normalize_diagnostics(root.to_str().context("non UTF-8 workspace")?);
                result.reindex()?;
                result.revision = result.digest()?;
                Ok(result)
            }
        }
    }
    fn normalize_diagnostics(&mut self, root: &str) {
        for d in &mut self.diagnostics {
            for location in &mut d.locations {
                location.path = relative(&location.path, root);
            }
        }
        self.diagnostics.sort();
        self.diagnostics.dedup();
    }
    pub(crate) fn from_snapshot(
        snapshot: &Snapshot,
        diagnostics: Vec<DiagnosticFact>,
    ) -> Result<Self> {
        Self::from_snapshot_with_names(snapshot, diagnostics).map(|(baseline, _)| baseline)
    }
    fn from_snapshot_with_names(
        snapshot: &Snapshot,
        diagnostics: Vec<DiagnosticFact>,
    ) -> Result<(Self, SnapshotNames)> {
        let started = std::time::Instant::now();
        let result = Self::from_snapshot_impl(snapshot, diagnostics);
        crate::query_stats::verification_phase("baseline_report", started);
        result
    }
    #[allow(
        clippy::too_many_lines,
        reason = "one snapshot projection shares declaration identities, callable ranges and reverse edges across capability propagation, reference attribution and diagnostic ownership"
    )]
    fn from_snapshot_impl(
        snapshot: &Snapshot,
        diagnostics: Vec<DiagnosticFact>,
    ) -> Result<(Self, SnapshotNames)> {
        let names = Arc::new(display::TypeNames::new(snapshot));
        let mut facts = BTreeMap::new();
        let mut ids = im::OrdMap::new();
        let mut ordinals = BTreeMap::new();
        let mut ambiguous = im::OrdSet::new();
        let mut contracts = im::OrdMap::new();
        let mut declarations: Vec<_> = snapshot
            .semantic
            .symbols
            .iter()
            .filter(|s| {
                matches!(
                    s.kind,
                    SymbolKind::Function
                        | SymbolKind::Method
                        | SymbolKind::Constructor
                        | SymbolKind::Class
                        | SymbolKind::Interface
                        | SymbolKind::Enum
                        | SymbolKind::Variant
                        | SymbolKind::Field
                        | SymbolKind::StaticField
                        | SymbolKind::Const
                )
            })
            .collect();
        declarations.sort_by_key(|s| s.location.as_ref().map(|l| (&l.path, l.start, l.end)));
        for s in declarations {
            let Some(location) = &s.location else {
                continue;
            };
            if super::bundled_source(&location.path).is_some() {
                continue;
            }
            let name = s.source_name.as_deref().unwrap_or(&s.name);
            let stem = QualifiedName::from_segments([
                relative(&location.path, &snapshot.workspace).as_str(),
                s.kind.as_str(),
                name,
            ]);
            let ordinal = ordinals.entry(stem.clone()).or_insert(0usize);
            let key = format!("{stem}#{ordinal}");
            *ordinal += 1;
            if *ordinal == 2 {
                ambiguous.insert(stem);
            }
            ids.insert(s.id.clone(), key.clone());
            if !s.details.effect_contracts.is_empty() {
                contracts.insert(
                    key.clone(),
                    s.details.effect_contracts.iter().cloned().collect(),
                );
            }
            let signature = declaration_signature(s, &names);
            facts.insert(
                key,
                Fact {
                    signature: Some(signature),
                    effects: None,
                    body: String::new(),
                    callees: vec![],
                },
            );
        }
        for f in &snapshot.functions {
            ids.entry(f.id.clone()).or_insert_with(|| {
                QualifiedName::from_segments([
                    relative(&f.module, &snapshot.workspace).as_str(),
                    "function",
                    &f.name,
                ])
            });
        }
        let mut callers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut known = BTreeMap::new();
        let mut queue = VecDeque::new();
        for f in &snapshot.functions {
            let key = ids[&f.id].clone();
            let mut bits = if f.unknown { 0 } else { f.runtime_effects };
            if f.unknown {
                for witness in snapshot.semantic.witnesses.get(&f.id).into_iter().flatten() {
                    if matches!(
                        witness.witness.kind,
                        super::evidence::WitnessKind::RuntimeCapability
                            | super::evidence::WitnessKind::Panic
                            | super::evidence::WitnessKind::Nonpreemptible
                            | super::evidence::WitnessKind::Wait
                    ) && !witness
                        .witness
                        .cause
                        .as_ref()
                        .is_some_and(|cause| cause.is_conservative)
                    {
                        bits |= witness.effect;
                    }
                }
            }
            let fact = facts.entry(key.clone()).or_insert_with(|| Fact {
                signature: None,
                effects: None,
                body: String::new(),
                callees: vec![],
            });
            // Synthetic candidate sets of one call type share a stable key.
            // The key summarizes their union, not whichever set came last.
            let merged = fact.effects.take();
            let mut callees: Vec<_> = f.callees.iter().map(|id| ids[id].clone()).collect();
            let mut unknown = if f.unknown {
                RuntimeEffects::ALL.bits()
            } else {
                0
            };
            let previous_bits = merged.as_ref().map_or(0, |previous| previous.may);
            if let Some(previous) = merged {
                bits |= previous.may;
                unknown |= previous.unknown;
                callees.append(&mut fact.callees);
            }
            callees.sort();
            callees.dedup();
            known.insert(key.clone(), bits);
            if bits != 0 && previous_bits == 0 {
                queue.push_back(key.clone());
            }
            for callee in &callees {
                callers
                    .entry(callee.clone())
                    .or_default()
                    .insert(key.clone());
            }
            let fact = facts.get_mut(&key).expect("function fact");
            fact.body = f.body_fingerprint.clone();
            fact.callees = callees;
            fact.effects = Some(EffectState { may: bits, unknown });
        }
        // Attribute resolved type/member references to their innermost callable
        // with one ordered sweep per source, rather than scanning all functions
        // for each reference. These edges affect edit impact, not effect flow.
        let mut owners: BTreeMap<&str, Vec<(usize, usize, &str)>> = BTreeMap::new();
        for f in &snapshot.functions {
            for location in &f.locations {
                owners.entry(&location.path).or_default().push((
                    location.start,
                    location.end,
                    &ids[&f.id],
                ));
            }
        }
        let mut references: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for reference in &snapshot.semantic.references {
            if let Some(target) = ids.get(&reference.target) {
                references
                    .entry(&reference.location.path)
                    .or_default()
                    .push((&reference.location, target));
            }
        }
        let mut reference_edges = Vec::new();
        for (path, refs) in &mut references {
            let Some(ranges) = owners.get_mut(path) else {
                continue;
            };
            // Default copies share the source method's exact span. Attribute
            // references to the declaration, never an arbitrary forwarding copy
            // selected by snapshot iteration order.
            ranges.sort_by_cached_key(|(start, end, owner)| {
                (
                    *start,
                    std::cmp::Reverse(*end),
                    facts[*owner].signature.is_some(),
                    *owner,
                )
            });
            refs.sort_by_key(|(location, _)| location.start);
            let mut next = 0;
            let mut stack: Vec<(usize, usize, &str)> = Vec::new();
            for (location, target) in refs {
                while next < ranges.len() && ranges[next].0 <= location.start {
                    let range = ranges[next];
                    next += 1;
                    while stack.last().is_some_and(|r| r.1 <= range.0) {
                        stack.pop();
                    }
                    stack.push(range);
                }
                while stack.last().is_some_and(|r| r.1 < location.end) {
                    stack.pop();
                }
                if let Some((_, _, owner)) = stack.last()
                    && *owner != target.as_str()
                {
                    reference_edges.push(((*owner).to_owned(), (*target).clone()));
                }
            }
        }
        // Each capability can enter a node once, bounding propagation by 8E.
        while let Some(key) = queue.pop_front() {
            let bits = known[&key];
            for caller in callers.get(&key).into_iter().flatten() {
                let old = known.get_mut(caller).expect("caller fact");
                if bits & !*old != 0 {
                    *old |= bits;
                    queue.push_back(caller.clone());
                }
            }
        }
        for (key, bits) in known {
            let effects = facts
                .get_mut(&key)
                .expect("propagated effect keys come from function facts")
                .effects
                .as_mut()
                .expect("propagated function facts were initialized with effect state");
            effects.may = bits;
            effects.unknown &= !bits;
        }
        for (owner, target) in reference_edges {
            callers
                .entry(target.clone())
                .or_default()
                .insert(owner.clone());
            facts
                .get_mut(&owner)
                .expect("reference owner")
                .callees
                .push(target);
        }
        for fact in facts.values_mut() {
            fact.callees.sort();
            fact.callees.dedup();
        }
        let mut diagnostics = diagnostics;
        let mut diagnostic_sites: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for diagnostic in &mut diagnostics {
            for site in &mut diagnostic.locations {
                diagnostic_sites.entry(&site.path).or_default().push((
                    &mut site.owner,
                    site.start,
                    site.end,
                ));
            }
        }
        for (path, sites) in &mut diagnostic_sites {
            let Some(ranges) = owners.get_mut(path) else {
                continue;
            };
            ranges.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
            sites.sort_by_key(|(_, start, _)| *start);
            let mut next = 0;
            let mut stack: Vec<(usize, usize, &str)> = Vec::new();
            for (owner, start, end) in sites {
                while next < ranges.len() && ranges[next].0 <= *start {
                    let range = ranges[next];
                    next += 1;
                    while stack.last().is_some_and(|r| r.1 <= range.0) {
                        stack.pop();
                    }
                    stack.push(range);
                }
                while stack.last().is_some_and(|r| r.1 < *end) {
                    stack.pop();
                }
                if let Some((_, _, key)) = stack.last() {
                    **owner = Some((*key).to_owned());
                }
            }
        }
        let mut result = Self {
            schema_version: 1,
            compiler: snapshot.compiler.clone(),
            compatibility: snapshot.compatibility.clone(),
            revision: snapshot.revision.clone(),
            complete: true,
            diagnostics,
            facts: facts
                .into_iter()
                .map(|(key, fact)| (key, Arc::new(fact)))
                .collect(),
            inputs: snapshot
                .sources
                .iter()
                .filter_map(|(path, digest)| {
                    Path::new(path)
                        .strip_prefix(&snapshot.workspace)
                        .ok()
                        .and_then(Path::to_str)
                        .map(|path| (path.replace(std::path::MAIN_SEPARATOR, "/"), digest.clone()))
                })
                .collect(),
            callers: callers
                .into_iter()
                .map(|(key, values)| (key, values.into_iter().collect::<im::OrdSet<_>>()))
                .collect(),
            index: None,
            diagnostic_index: None,
            diagnostic_lookup: BTreeMap::new(),
            public_count: 0,
            stored: None,
        };
        configuration_inputs(Path::new(&snapshot.workspace), &mut result.inputs)?;
        result.normalize_diagnostics(&snapshot.workspace);
        result.reindex()?;
        result.revision = result.digest()?;
        Ok((
            result,
            SnapshotNames {
                type_names: names,
                ids,
                ambiguous,
                contracts,
            },
        ))
    }
    fn digest(&self) -> Result<String> {
        hash_serialized(&(
            self.schema_version,
            &self.compiler,
            &self.compatibility,
            self.complete,
            &self.facts,
            StoredDiagnostics(&self.diagnostics),
            &self.inputs,
        ))
    }
    /// Refresh one fact's index leaf after an effects-only correction. A missing
    /// fact removes its leaf. This does not adjust declaration visibility,
    /// diagnostic indexes or caller edges: their owners apply those deltas.
    fn refresh_effect_fact_index(&mut self, key: &str) -> Result<usize> {
        let identity = hash(key);
        Ok(match self.facts.get(key) {
            Some(fact) => Node::insert(
                &mut self.index,
                &identity,
                key,
                hash_serialized(&(key, fact))?,
            ),
            None => Node::remove(&mut self.index, &identity, key),
        })
    }

    fn reindex(&mut self) -> Result<()> {
        let mut entries = self
            .facts
            .iter()
            .map(|(k, v)| Ok((hash(k), k.clone(), hash_serialized(&(k, v))?)))
            .collect::<Result<Vec<_>>>()?;
        entries.sort();
        self.index = Node::build(&entries);
        self.public_count = self
            .facts
            .values()
            .filter(|f| public_signature(f.signature.as_ref()))
            .count();
        self.reindex_diagnostics()
    }
    fn reindex_diagnostics(&mut self) -> Result<()> {
        self.diagnostic_lookup.clear();
        let mut diagnostics = Vec::new();
        let mut occurrences = BTreeMap::<String, usize>::new();
        for (i, diagnostic) in self.diagnostics.iter().enumerate() {
            let sites: Vec<_> = diagnostic
                .locations
                .iter()
                .map(|l| (&l.path, &l.owner, &l.anchor))
                .collect();
            let identity = hash_serialized(&(
                &diagnostic.code,
                &diagnostic.severity,
                &diagnostic.message,
                diagnostic.invalid_join,
                sites,
            ))?;
            let ordinal = occurrences.entry(identity.clone()).or_default();
            let digest = hash_serialized(&(identity, *ordinal))?;
            *ordinal += 1;
            self.diagnostic_lookup.insert(digest.clone(), i);
            diagnostics.push((digest.clone(), digest.clone(), digest));
        }
        diagnostics.sort();
        diagnostics.dedup();
        self.diagnostic_index = Node::build(&diagnostics);
        Ok(())
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(stored) = &self.stored {
            return stored.materialize(self)?.save(path);
        }
        saved::save(self, path, BASELINE_SIZE_LIMIT)
    }
    #[cfg(test)]
    fn save_with<W: std::io::Write>(
        &self,
        path: &Path,
        limit: usize,
        writer: impl FnOnce(std::fs::File) -> W,
    ) -> Result<()> {
        // Only remove files successfully created by this call, never existing output.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        let result = (|| -> Result<()> {
            use std::io::Write;
            let mut writer = LimitedWriter {
                inner: writer(file),
                remaining: limit,
            };
            serde_json::to_writer(&mut writer, self)?;
            writer.flush()?;
            Ok(())
        })();
        // The writer (including buffered data and its file handle) is dropped before
        // removal, including on Windows. Preserve cleanup errors rather than hiding them.
        if let Err(error) = result {
            std::fs::remove_file(path).map_err(|cleanup| {
                anyhow::anyhow!("{error}; baseline cleanup failed: {cleanup}")
            })?;
            return Err(error);
        }
        Ok(())
    }
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with_limit(path, BASELINE_SIZE_LIMIT)
    }
    fn load_with_limit(path: &Path, limit: usize) -> Result<Self> {
        if let Some(stored) = saved::load(path, limit)? {
            return Ok(stored);
        }
        use std::io::Read;
        let file = std::fs::File::open(path)?;
        ensure!(
            file.metadata()?.len() <= limit as u64,
            "verification baseline exceeds size limit"
        );
        // Bound reads too: metadata alone cannot protect against concurrent growth.
        // Decode directly to avoid retaining a second baseline-sized byte buffer.
        let mut reader = file.take(limit as u64 + 1);
        let mut result: Self = serde_json::from_reader(std::io::BufReader::new(&mut reader))?;
        ensure!(
            reader.limit() > 0,
            "verification baseline exceeds size limit"
        );
        ensure!(
            result.schema_version == 1 && result.compiler == storage::compiler_stamp(),
            "incompatible verification baseline"
        );
        ensure!(
            result.revision == result.digest()?,
            "corrupt verification baseline digest"
        );
        // Deserialization restored derived indexes once. The untrusted storage
        // boundary additionally rejects references outside the captured facts.
        for fact in result.facts.values() {
            for callee in &fact.callees {
                ensure!(
                    result.facts.contains_key(callee),
                    "dangling baseline callee"
                );
            }
        }
        result.diagnostics.sort();
        result.diagnostics.dedup();
        result.reindex_diagnostics()?;
        Ok(result)
    }
    pub fn compare(&self, after: &Self) -> Result<Report> {
        let started = std::time::Instant::now();
        let result = self.compare_impl(after);
        crate::query_stats::verification_phase("report_compare", started);
        result
    }
    fn compare_impl(&self, after: &Self) -> Result<Report> {
        ensure!(
            self.compiler == after.compiler,
            "incompatible verification compiler"
        );
        ensure!(
            !self.complete || !after.complete || self.compatibility == after.compatibility,
            "incompatible verification configuration"
        );
        if self.stored.is_some() || after.stored.is_some() {
            if self.stored.is_some() && after.stored.is_some() && self.revision == after.revision {
                return Ok(saved::unchanged_report(self, after));
            }
            let before_owned = self
                .stored
                .as_ref()
                .map(|s| s.materialize(self))
                .transpose()?;
            let after_owned = after
                .stored
                .as_ref()
                .map(|s| s.materialize(after))
                .transpose()?;
            return before_owned
                .as_deref()
                .unwrap_or(self)
                .compare_impl(after_owned.as_deref().unwrap_or(after));
        }
        let mut work = Work::default();
        let mut changed = BTreeSet::new();
        if self.complete && after.complete {
            Node::difference(
                self.index.as_ref(),
                after.index.as_ref(),
                &mut changed,
                &mut work,
            );
        }
        let mut signatures = Signatures::default();
        let mut effect_changes = vec![];
        let mut seeds = BTreeSet::new();
        let mut changed_public_before = 0;
        for key in &changed {
            work.compared_symbols += 1;
            let a = self.facts.get(key);
            let b = after.facts.get(key);
            let sa = a.and_then(|f| f.signature.clone());
            let sb = b.and_then(|f| f.signature.clone());
            if sa != sb {
                changed_public_before += usize::from(public_signature(sa.as_ref()));
                let group = if sa.is_none() {
                    &mut signatures.added
                } else if sb.is_none() {
                    &mut signatures.removed
                } else {
                    &mut signatures.changed
                };
                group.push(Change {
                    symbol: key.clone(),
                    before: sa,
                    after: sb,
                });
            }
            let ea = a.and_then(|f| f.effects.clone());
            let eb = b.and_then(|f| f.effects.clone());
            if ea != eb {
                effect_changes.push(Change {
                    symbol: key.clone(),
                    before: ea,
                    after: eb,
                });
            }
            if a.map(|f| (&f.signature, &f.body, &f.callees))
                != b.map(|f| (&f.signature, &f.body, &f.callees))
            {
                seeds.insert(key.clone());
            }
        }
        let mut reached = seeds.clone();
        let mut queue: VecDeque<_> = seeds.iter().cloned().collect();
        while let Some(key) = queue.pop_front() {
            for index in [&self.callers, &after.callers] {
                for caller in index.get(&key).into_iter().flatten() {
                    work.caller_edges += 1;
                    if reached.insert(caller.clone()) {
                        queue.push_back(caller.clone());
                    }
                }
            }
        }
        let mut changed_diagnostics = BTreeSet::new();
        if self.diagnostic_index.is_some() || after.diagnostic_index.is_some() {
            Node::difference(
                self.diagnostic_index.as_ref(),
                after.diagnostic_index.as_ref(),
                &mut changed_diagnostics,
                &mut work,
            );
        }
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for key in changed_diagnostics {
            if let Some(&i) = self.diagnostic_lookup.get(&key) {
                removed.push(self.diagnostics[i].clone());
            }
            if let Some(&i) = after.diagnostic_lookup.get(&key) {
                added.push(after.diagnostics[i].clone());
            }
        }
        added.sort();
        removed.sort();
        let complete = self.complete && after.complete;
        let changed_public: BTreeSet<_> = signatures
            .iter()
            .filter(|c| public_signature(c.before.as_ref()) || public_signature(c.after.as_ref()))
            .map(|c| c.symbol.clone())
            .collect();
        Ok(Report {
            schema_version: 1,
            kind: "semantic-difference",
            before_revision: self.revision.clone(),
            after_revision: after.revision.clone(),
            complete,
            public_api: PublicApi {
                status: if !complete {
                    "unknown"
                } else if changed_public.is_empty() {
                    "unchanged"
                } else {
                    "changed"
                }
                .into(),
                unchanged_count: if complete {
                    self.public_count - changed_public_before
                } else {
                    0
                },
                changed_symbols: changed_public.into_iter().collect(),
            },
            signatures,
            effects: Effects {
                changed: effect_changes,
                new_e2604: added
                    .iter()
                    .filter(|d| d.code == "E2604")
                    .cloned()
                    .collect(),
                newly_invalid_joins: added
                    .iter()
                    .filter(|d| d.code == "E0201" && d.invalid_join)
                    .cloned()
                    .collect(),
            },
            affected_callers: reached.difference(&seeds).cloned().collect(),
            diagnostics: Delta { added, removed },
            work,
        })
    }
}

#[cfg(test)]
mod radix_delta_tests {
    use super::*;

    fn cold(entries: &BTreeMap<String, (String, String)>) -> Option<Node> {
        let values: Vec<_> = entries
            .iter()
            .map(|(identity, (key, digest))| (identity.clone(), key.clone(), digest.clone()))
            .collect();
        Node::build(&values)
    }

    fn same(actual: &Option<Node>, expected: &Option<Node>) {
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }

    #[test]
    fn radix_delta_insert_update_delete_matches_cold_build() {
        for count in [8, 32, 128] {
            let mut entries = BTreeMap::new();
            let mut tree = None;
            for i in 0..count {
                let key = format!("declaration_{i}");
                let identity = hash(&key);
                let digest = hash(format!("fact_{i}"));
                assert!(Node::insert(&mut tree, &identity, &key, digest.clone()) <= 65);
                entries.insert(identity, (key, digest));
                same(&tree, &cold(&entries));
            }
            let saved = tree.clone();
            for i in (0..count).rev() {
                let key = format!("declaration_{i}");
                let identity = hash(&key);
                let digest = hash(format!("changed_{i}"));
                assert!(Node::insert(&mut tree, &identity, &key, digest.clone()) <= 65);
                entries.insert(identity, (key, digest));
                same(&tree, &cold(&entries));
            }
            assert_ne!(
                saved.as_ref().unwrap().digest,
                tree.as_ref().unwrap().digest
            );
            for i in (0..count).rev() {
                let key = format!("declaration_{i}");
                let identity = hash(&key);
                assert!(Node::remove(&mut tree, &identity, &key) <= 65);
                entries.remove(&identity);
                same(&tree, &cold(&entries));
            }
            assert!(tree.is_none());
            assert_eq!(Node::remove(&mut tree, &hash("missing"), "missing"), 1);
        }
    }

    #[test]
    fn radix_delta_shares_unrelated_subtrees_and_bounds_fixed_edit_work() {
        let target = format!("a{}", "0".repeat(63));
        for count in [8, 32, 128] {
            let mut entries: BTreeMap<_, _> = (0..count)
                .map(|i| {
                    (
                        format!("b{i:063x}"),
                        (format!("other_{i}"), hash(format!("fact_{i}"))),
                    )
                })
                .collect();
            entries.insert(target.clone(), ("target".into(), hash("old")));
            let original = cold(&entries);
            let mut changed = original.clone();
            let untouched = &original.as_ref().unwrap().children[&'b'];
            assert_eq!(
                Node::insert(&mut changed, &target, "target", hash("new")),
                2
            );
            assert!(Arc::ptr_eq(
                untouched,
                &changed.as_ref().unwrap().children[&'b']
            ));
            entries.insert(target.clone(), ("target".into(), hash("new")));
            same(&changed, &cold(&entries));
            assert_eq!(Node::remove(&mut changed, &target, "target"), 2);
            entries.remove(&target);
            same(&changed, &cold(&entries));
            assert_eq!(changed.as_ref().unwrap().prefix, untouched.prefix);
            for (digit, child) in &changed.as_ref().unwrap().children {
                assert!(Arc::ptr_eq(child, &untouched.children[digit]));
            }
            let wire = serde_json::to_vec(&changed).unwrap();
            let restored: Option<Node> = serde_json::from_slice(&wire).unwrap();
            same(&restored, &changed);
            println!("radix_delta unrelated={count} updated_nodes=2 removed_nodes=2");
        }
    }

    #[test]
    fn radix_delta_splits_and_collapses_compressed_branches() {
        let identities = [
            format!("aa{}", "0".repeat(62)),
            format!("ab{}", "0".repeat(62)),
            format!("b{}", "0".repeat(63)),
        ];
        for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
            let mut tree = None;
            let mut entries = BTreeMap::new();
            for i in order {
                let key = format!("key_{i}");
                let digest = hash(&key);
                Node::insert(&mut tree, &identities[i], &key, digest.clone());
                entries.insert(identities[i].clone(), (key, digest));
                same(&tree, &cold(&entries));
            }
            let before_missing = serde_json::to_value(&tree).unwrap();
            Node::remove(&mut tree, &format!("c{}", "0".repeat(63)), "missing");
            assert_eq!(serde_json::to_value(&tree).unwrap(), before_missing);
            for i in order {
                Node::remove(&mut tree, &identities[i], &format!("key_{i}"));
                entries.remove(&identities[i]);
                same(&tree, &cold(&entries));
            }
        }
    }
}

#[cfg(test)]
#[path = "verify_tests.rs"]
mod tests;

#[path = "semantic_diff.rs"]
pub mod semantic_diff;
