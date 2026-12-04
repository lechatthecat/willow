//! Unresolved targets and function-flow widening are distinct semantic facts.
use crate::semantic::function_flow::FunctionFlowReason;

// Only the wire decoder reads stable machine codes. Producers construct the
// variant directly; arbitrary target names are never classified by their text.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum UnresolvedReason {
    FunctionFlow(FunctionFlowReason),
    Target(String),
}

impl UnresolvedReason {
    pub fn as_str(&self) -> &str {
        match self {
            Self::FunctionFlow(reason) => reason.as_str(),
            Self::Target(name) => name,
        }
    }
}
impl std::ops::Deref for UnresolvedReason {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}
impl From<String> for UnresolvedReason {
    fn from(name: String) -> Self {
        Self::Target(name)
    }
}
impl From<&str> for UnresolvedReason {
    fn from(name: &str) -> Self {
        Self::Target(name.into())
    }
}
impl Ord for UnresolvedReason {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str()).then_with(|| {
            matches!(self, Self::FunctionFlow(_)).cmp(&matches!(other, Self::FunctionFlow(_)))
        })
    }
}
impl PartialOrd for UnresolvedReason {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_flow_reason_wire_roundtrip_preserves_kind_and_order() {
        use FunctionFlowReason::*;
        let mut reasons = vec![
            UnresolvedReason::Target("z::callee".into()),
            UnresolvedReason::Target("function-flow-rephrased-target".into()),
        ];
        reasons.extend(
            [
                ExternalEscape,
                UnknownStorage,
                CandidateLimit,
                DepthLimit,
                UnresolvedSource,
            ]
            .map(UnresolvedReason::FunctionFlow),
        );
        let restored: Vec<UnresolvedReason> =
            serde_json::from_value(serde_json::to_value(&reasons).unwrap()).unwrap();
        assert_eq!(restored, reasons);
        reasons.sort();
        let names: Vec<_> = reasons.iter().map(UnresolvedReason::as_str).collect();
        let mut expected = names.clone();
        expected.sort();
        assert_eq!(names, expected);
        assert!(matches!(
            UnresolvedReason::from("function-flow-external-escape"),
            UnresolvedReason::Target(_)
        ));
    }
}
