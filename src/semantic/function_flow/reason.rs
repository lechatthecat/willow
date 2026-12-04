//! Stable function-flow reason codes, assigned by the solver, never inferred from prose.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum FunctionFlowReason {
    #[serde(rename = "function-flow-candidate-limit")]
    CandidateLimit,
    #[serde(rename = "function-flow-depth-limit")]
    DepthLimit,
    #[serde(rename = "function-flow-external-escape")]
    ExternalEscape,
    #[serde(rename = "function-flow-unknown-storage")]
    UnknownStorage,
    #[serde(rename = "function-flow-unresolved-source")]
    UnresolvedSource,
}

impl FunctionFlowReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CandidateLimit => "function-flow-candidate-limit",
            Self::DepthLimit => "function-flow-depth-limit",
            Self::ExternalEscape => "function-flow-external-escape",
            Self::UnknownStorage => "function-flow-unknown-storage",
            Self::UnresolvedSource => "function-flow-unresolved-source",
        }
    }
}
