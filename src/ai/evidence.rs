//! Compiler evidence remains typed from capture through presentation.
use super::Location;
use crate::{diagnostics::Span, parser::ast::Type, semantic::ids::FunctionId};
use serde::{Deserialize, Serialize};

macro_rules! spellings {
    ($name:ident { $($variant:ident => $text:literal),* $(,)? }) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum $name { $($variant,)* Other(String) }
        impl $name {
            pub fn as_str(&self) -> &str {
                match self { $(Self::$variant => $text,)* Self::Other(s) => s }
            }
        }
        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                match s { $($text => Self::$variant,)* _ => Self::Other(s.into()) }
            }
        }
        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                String::deserialize(d).map(|s| Self::from(s.as_str()))
            }
        }
    };
}

spellings!(WitnessKind {
    Wait => "wait", Panic => "panic", Allocation => "allocation", Declaration => "declared",
    ExternalBoundary => "external-boundary", Nonpreemptible => "nonpreemptible",
    Unavailable => "unavailable", RuntimeCapability => "runtime-capability",
    BuiltinEffectPaths => "builtin-effect-paths",
});
spellings!(EvidenceStatus {
    MissingWitness => "missing-witness", MissingSource => "missing-source",
    ConservativeBound => "conservative-bound", ExternalBoundary => "external-boundary",
    CompilerFact => "compiler-fact", Declaration => "declared",
});
spellings!(Certainty {
    ConservativeBound => "conservative-bound", CompilerFact => "compiler-fact",
});
spellings!(CapabilityOperation {
    DeclaredInteraction => "declared interaction bound",
    Await => "await", IndirectCall => "indirect-call", ExternRust => "extern rust",
    ExternalCall => "external-call", ArrayAllocation => "array-allocation",
    EnumAllocation => "enum-allocation", ObjectAllocation => "object-allocation",
    ObjectLiteralAllocation => "object-literal-allocation",
    StringLiteralAllocation => "string-literal-allocation",
    StringConcatenation => "string-concatenation", LambdaEnvironment => "lambda-environment",
    ArrayLengthNullPanic => "array-length-null-panic",
    PanicPayloadAllocation => "panic-payload-allocation", PanicGuard => "panic-guard",
    Allocation => "allocation", SynchronousLoop => "synchronous-loop",
    SynchronousRecursion => "synchronous-recursion", LoopSafepoint => "loop-safepoint",
    ChannelSend => "channel-send", ChannelRecv => "channel-recv", ChannelRecvOpt => "channel-recv-opt",
    BuiltinMethodCall => "builtin-method-call", BuiltinCall => "builtin-call",
});
impl CapabilityOperation {
    // First-use literal initialization stays below per-evaluation allocations
    // when choosing one representative witness. It still has concrete evidence.
    pub fn explicit_allocation(&self) -> bool {
        matches!(
            self,
            Self::ArrayAllocation
                | Self::EnumAllocation
                | Self::ObjectAllocation
                | Self::ObjectLiteralAllocation
                | Self::StringConcatenation
                | Self::LambdaEnvironment
        )
    }
    pub fn channel(&self) -> bool {
        matches!(
            self,
            Self::ChannelSend | Self::ChannelRecv | Self::ChannelRecvOpt
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CauseSource {
    Captured { span: Span },
    Located { location: Option<Location> },
}
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SourcePoint {
    Captured(Span),
    Located(Location),
}
/// Source lock mode, classified once when compiler or persisted data enters AI.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LockMode {
    Plain(String),
    Qualified(String),
}
impl From<&str> for LockMode {
    fn from(value: &str) -> Self {
        match value.strip_prefix("lock ") {
            Some(mode) => Self::Qualified(mode.into()),
            None => Self::Plain(value.into()),
        }
    }
}
impl LockMode {
    pub fn qualifier(&self) -> Option<&str> {
        match self {
            Self::Qualified(mode) => Some(mode),
            Self::Plain(_) => None,
        }
    }
}
impl Serialize for LockMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Plain(value) => serializer.serialize_str(value),
            Self::Qualified(mode) => serializer.collect_str(&format_args!("lock {mode}")),
        }
    }
}
impl<'de> Deserialize<'de> for LockMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|value| Self::from(value.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LockRecord {
    pub mode: LockMode,
    pub target: Option<SourcePoint>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub ty: Option<Type>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_display: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cause {
    #[serde(flatten)]
    pub source: CauseSource,
    pub operation: CapabilityOperation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<crate::compiler_db::effects::LockEffectKind>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_conservative: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock: Option<Box<LockRecord>>,
}
impl std::hash::Hash for Cause {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        use crate::compiler_db::effects::LockEffectKind;
        self.source.hash(state);
        self.operation.hash(state);
        self.kind
            .map(|kind| match kind {
                LockEffectKind::Io => 0u8,
                LockEffectKind::Suspend => 1,
                LockEffectKind::Block => 2,
                LockEffectKind::SuspendOrBlock => 3,
            })
            .hash(state);
        self.is_conservative.hash(state);
        self.lock.hash(state);
    }
}
impl Cause {
    pub fn captured(span: Span, operation: CapabilityOperation) -> Self {
        Self {
            source: CauseSource::Captured { span },
            operation,
            kind: None,
            is_conservative: false,
            lock: None,
        }
    }
    pub fn location(&self) -> Option<&Location> {
        match &self.source {
            CauseSource::Located { location } => location.as_ref(),
            _ => None,
        }
    }
    pub fn location_mut(&mut self) -> Option<&mut Location> {
        match &mut self.source {
            CauseSource::Located { location } => location.as_mut(),
            _ => None,
        }
    }
}

/// Live capture data, restored with other source types before presentation.
#[derive(Debug, Clone)]
pub(crate) struct AwaitType {
    pub operand: Option<Type>,
    pub parks: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Witness {
    pub kind: WitnessKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip)]
    pub(crate) owner_key: Option<FunctionId>,
    #[serde(skip)]
    pub(crate) target_key: Option<FunctionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certainty: Option<Certainty>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable"
    )]
    pub awaited_type: Option<Option<String>>,
    /// This operation executes inside an explicit spawned builtin wrapper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned: Option<bool>,
    #[serde(skip)]
    pub(crate) awaited: Option<AwaitType>,
}
impl Witness {
    pub fn new(kind: WitnessKind) -> Self {
        Self {
            kind,
            owner: None,
            owner_key: None,
            target_key: None,
            target: None,
            cause: None,
            certainty: None,
            reason: None,
            awaited_type: None,
            spawned: None,
            awaited: None,
        }
    }
    pub fn operation(&self) -> Option<&CapabilityOperation> {
        self.cause.as_ref().map(|c| &c.operation)
    }
    pub fn location(&self) -> Option<&Location> {
        self.cause.as_ref().and_then(Cause::location)
    }
    pub fn status(&self) -> EvidenceStatus {
        if self.kind == WitnessKind::Unavailable {
            EvidenceStatus::MissingWitness
        } else if self.cause.is_some() && self.location().is_none() {
            EvidenceStatus::MissingSource
        } else if self.kind == WitnessKind::RuntimeCapability {
            EvidenceStatus::ConservativeBound
        } else if self.kind == WitnessKind::Declaration {
            EvidenceStatus::Declaration
        } else if self.kind == WitnessKind::ExternalBoundary {
            EvidenceStatus::ExternalBoundary
        } else {
            EvidenceStatus::CompilerFact
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AllocationPath {
    May,
    None,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllocationPaths {
    pub may_allocate: AllocationPath,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltinPaths {
    pub normal: AllocationPaths,
    pub panic: AllocationPaths,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<CapabilityOperation>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable"
    )]
    pub location: Option<Option<Location>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    Spawn,
    Await,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRelationship {
    pub kind: TaskKind,
    pub function: String,
    pub location: Option<Location>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectFact {
    pub effect: u16,
    pub witness: Witness,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<BuiltinPaths>,
}

/// Shared parent links keep witness paths linear in the reachable call graph.
/// Paths are expanded only while emitting one evidence record.
#[derive(Debug, Clone)]
pub struct CallChain {
    pub(crate) nodes: std::sync::Arc<Vec<CallChainNode>>,
    pub(crate) leaf: usize,
}
#[derive(Debug, Clone)]
pub(crate) struct CallChainNode {
    pub name: Option<String>,
    pub parent: Option<usize>,
    pub depth: usize,
}
impl CallChain {
    pub fn len(&self) -> usize {
        self.nodes[self.leaf].depth
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn iter(&self) -> std::vec::IntoIter<&String> {
        let mut path = Vec::with_capacity(self.len());
        let mut cursor = Some(self.leaf);
        while let Some(index) = cursor {
            let node = &self.nodes[index];
            if let Some(name) = &node.name {
                path.push(name);
            }
            cursor = node.parent;
        }
        path.reverse();
        path.into_iter()
    }
    pub fn join(&self, separator: &str) -> String {
        self.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(separator)
    }
}
impl<'a> IntoIterator for &'a CallChain {
    type Item = &'a String;
    type IntoIter = std::vec::IntoIter<&'a String>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl From<Vec<String>> for CallChain {
    fn from(path: Vec<String>) -> Self {
        // An empty path has one nameless root so it remains a valid handle.
        let mut nodes: Vec<_> = path
            .into_iter()
            .enumerate()
            .map(|(index, name)| CallChainNode {
                name: Some(name),
                parent: index.checked_sub(1),
                depth: index + 1,
            })
            .collect();
        if nodes.is_empty() {
            nodes.push(CallChainNode {
                name: None,
                parent: None,
                depth: 0,
            });
        }
        Self {
            leaf: nodes.len() - 1,
            nodes: std::sync::Arc::new(nodes),
        }
    }
}
impl PartialEq for CallChain {
    fn eq(&self, other: &Self) -> bool {
        (std::sync::Arc::ptr_eq(&self.nodes, &other.nodes) && self.leaf == other.leaf)
            || self.iter().eq(other.iter())
    }
}
impl Eq for CallChain {}
impl std::hash::Hash for CallChain {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        for name in self.iter() {
            std::hash::Hash::hash(name, state);
        }
    }
}
impl Serialize for CallChain {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}
/// Relabel every shared tree once, preserving path order and adjacent deduplication.
pub(crate) fn map_call_chains<'a>(
    facts: impl Iterator<Item = &'a mut ExplainedEffect>,
    name: impl Fn(&str) -> Option<String>,
) {
    use std::sync::Arc;
    let mut mapped = std::collections::HashMap::new();
    for fact in facts {
        let Some(chain) = &mut fact.call_chain else {
            continue;
        };
        let nodes = mapped.entry(Arc::as_ptr(&chain.nodes)).or_insert_with(|| {
            let mut nodes: Vec<CallChainNode> = Vec::with_capacity(chain.nodes.len());
            for node in chain.nodes.iter() {
                let mut parent = node.parent;
                while let Some(index) = parent {
                    if nodes[index].name.is_some() {
                        break;
                    }
                    parent = nodes[index].parent;
                }
                let mut label = node.name.as_deref().and_then(&name);
                if parent.is_some_and(|p| nodes[p].name == label) {
                    label = None;
                }
                let depth = parent.map_or(0, |p| nodes[p].depth) + usize::from(label.is_some());
                nodes.push(CallChainNode {
                    name: label,
                    parent,
                    depth,
                });
            }
            (Arc::clone(&chain.nodes), Arc::new(nodes))
        });
        chain.nodes = Arc::clone(&nodes.1);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ExplainedEffect {
    pub effect: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<EvidenceStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub witness: Option<Witness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via_function: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<BuiltinPaths>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_relationship: Option<TaskRelationship>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_chain: Option<CallChain>,
}
impl ExplainedEffect {
    pub fn new(effect: u16, witness: Witness, via_function: String) -> Self {
        Self {
            effect,
            status: Some(witness.status()),
            witness: Some(witness),
            via_function: Some(via_function),
            reason: None,
            paths: None,
            task_relationship: None,
            call_chain: None,
        }
    }
}

/// A present null differs from an omitted optional field on the wire.
pub(crate) fn present_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

mod canonical;

// Stored evidence used JSON objects historically. Borrow each record through
// its canonical wire view to retain lexical key order without constructing an
// owned JSON tree, including when the consumer only needs its size.
pub(super) fn serialize_facts<S: serde::Serializer>(
    facts: &std::collections::BTreeMap<String, Vec<EffectFact>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::{SerializeMap, SerializeSeq};
    struct Records<'a>(&'a [EffectFact]);
    impl Serialize for Records<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
            for fact in self.0 {
                seq.serialize_element(&canonical::Canonical(fact))?;
            }
            seq.end()
        }
    }
    let mut map = serializer.serialize_map(Some(facts.len()))?;
    for (owner, records) in facts {
        map.serialize_entry(owner, &Records(records))?;
    }
    map.end()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stored_evidence_preserves_canonical_bytes_and_nullable_fields() {
        let input = serde_json::json!({"f":[{"effect":1,"witness":{
            "kind":"wait","awaited_type":null,"cause":{"operation":"await",
            "location":{"path":"main.wi","start":4,"end":9}}}},
            {"effect":2,"witness":{"kind":"builtin-effect-paths"},"paths":{
            "normal":{"may_allocate":"none"},"panic":{"may_allocate":"may"},
            "scope":"operation","location":null}}]});
        let facts: std::collections::BTreeMap<String, Vec<EffectFact>> =
            serde_json::from_value(input.clone()).unwrap();
        #[derive(Serialize)]
        struct Stored<'a>(
            #[serde(serialize_with = "serialize_facts")]
            &'a std::collections::BTreeMap<String, Vec<EffectFact>>,
        );
        assert_eq!(
            serde_json::to_string(&Stored(&facts)).unwrap(),
            serde_json::to_string(&input).unwrap()
        );
    }

    #[test]
    fn growing_witnesses_preserve_canonical_bytes_sizes_and_snapshot_digests() {
        use super::super::{SemanticFacts, Snapshot, hash, json_size};
        use std::collections::BTreeMap;
        #[derive(Serialize)]
        struct Facts<'a>(
            #[serde(serialize_with = "serialize_facts")] &'a BTreeMap<String, Vec<EffectFact>>,
        );
        for n in [1, 8, 64] {
            for width in [0, 16, 1024] {
                let text = "é\n\"\\".repeat(width);
                let location = super::super::Location {
                    path: text.clone(),
                    start: 9,
                    end: 100,
                    display: Some(Box::new(super::super::DisplayPosition {
                        line: 3,
                        column: 4,
                    })),
                };
                let records: Vec<_> = (0..n)
                    .map(|i| {
                        let source = match i % 3 {
                            0 => CauseSource::Captured {
                                span: Span::new(1, 100, 2, 3),
                            },
                            1 => CauseSource::Located { location: None },
                            _ => CauseSource::Located {
                                location: Some(location.clone()),
                            },
                        };
                        let target = match i % 3 {
                            0 => Some(SourcePoint::Captured(Span::new(1, 100, 2, 3))),
                            1 => None,
                            _ => Some(SourcePoint::Located(location.clone())),
                        };
                        let mut witness = Witness::new(WitnessKind::Wait);
                        witness.awaited_type = match i % 3 {
                            0 => None,
                            1 => Some(None),
                            _ => Some(Some(text.clone())),
                        };
                        witness.owner = (i % 2 == 0).then(|| text.clone());
                        witness.target = (i % 2 == 1).then(|| text.clone());
                        witness.reason = Some(text.clone());
                        witness.certainty = (i % 2 == 0).then_some(Certainty::ConservativeBound);
                        witness.spawned = (i % 3 != 0).then_some(i % 3 == 1);
                        witness.cause = Some(Cause {
                            source,
                            operation: CapabilityOperation::Other(text.clone()),
                            kind: (i % 2 == 0)
                                .then_some(crate::compiler_db::effects::LockEffectKind::Io),
                            is_conservative: i % 2 == 1,
                            lock: (i % 4 != 3).then(|| {
                                Box::new(LockRecord {
                                    mode: if i % 2 == 0 {
                                        LockMode::Qualified(text.clone())
                                    } else {
                                        LockMode::Plain(text.clone())
                                    },
                                    target,
                                    ty: (i % 2 == 0).then(|| {
                                        Type::Fn(
                                            vec![Type::Generic(
                                                text.clone(),
                                                vec![Type::Array(Box::new(Type::I64))],
                                            )],
                                            Box::new(Type::Closure(
                                                vec![Type::Named(text.clone())],
                                                Box::new(Type::Void),
                                                None,
                                            )),
                                            None,
                                        )
                                    }),
                                    type_display: (i % 2 == 0).then(|| text.clone()),
                                    expression: (i % 2 == 1).then(|| text.clone()),
                                })
                            }),
                        });
                        EffectFact {
                            effect: 1,
                            witness,
                            paths: (i % 4 != 0).then(|| BuiltinPaths {
                                normal: AllocationPaths {
                                    may_allocate: AllocationPath::None,
                                },
                                panic: AllocationPaths {
                                    may_allocate: AllocationPath::May,
                                },
                                scope: text.clone(),
                                operation: (i % 2 == 0).then_some(CapabilityOperation::Await),
                                location: match i % 3 {
                                    0 => None,
                                    1 => Some(None),
                                    _ => Some(Some(location.clone())),
                                },
                            }),
                        }
                    })
                    .collect();
                let facts = BTreeMap::from([(String::from("f"), records)]);
                // The original writer sorted every nested object via to_value.
                // Serialize the original derived records, not their new views.
                let legacy = serde_json::to_string(&serde_json::to_value(&facts).unwrap()).unwrap();
                let current = serde_json::to_string(&Facts(&facts)).unwrap();
                assert_eq!(current, legacy, "records={n} width={width}");
                assert_eq!(
                    json_size::size(&Facts(&facts), u64::MAX).unwrap(),
                    legacy.len() as u64
                );
                let snapshot = Snapshot {
                    edit_context: None,
                    version: 1,
                    compiler: "stable-compiler".into(),
                    compatibility: "stable-options".into(),
                    workspace: "/w".into(),
                    revision: String::new(),
                    sources: BTreeMap::new(),
                    functions: vec![],
                    semantic: SemanticFacts {
                        witnesses: facts,
                        ..Default::default()
                    },
                };
                let tuple = serde_json::to_string(&(
                    snapshot.version,
                    &snapshot.compiler,
                    &snapshot.compatibility,
                    &snapshot.workspace,
                    &snapshot.sources,
                    &snapshot.functions,
                    &snapshot.semantic,
                ))
                .unwrap();
                let needle = format!("\"witnesses\":{current}");
                assert_eq!(tuple.matches(&needle).count(), 1);
                let legacy_tuple = tuple.replacen(&needle, &format!("\"witnesses\":{legacy}"), 1);
                assert_eq!(snapshot.digest().unwrap(), hash(legacy_tuple.as_bytes()));
                let bytes = serde_json::to_vec(&snapshot).unwrap();
                assert_eq!(
                    json_size::size(&snapshot, u64::MAX).unwrap(),
                    bytes.len() as u64
                );
                let copy: Snapshot = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(copy.digest().unwrap(), snapshot.digest().unwrap());
            }
        }
    }
}
