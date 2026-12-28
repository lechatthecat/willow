//! Invocation-local proof entries. Disk artifacts are never trusted as proofs.
use super::*;
#[derive(Debug, Default, Clone)]
pub struct ProofCache {
    entries: HashMap<String, (String, Vec<Obligation>, usize)>,
    pub hits: usize,
    pub misses: usize,
}
impl ProofCache {
    pub(super) fn commit(&mut self, other: Self) {
        self.entries.extend(other.entries);
    }
    pub(super) fn get(&mut self, owner: &str, key: &str) -> Option<(Vec<Obligation>, usize)> {
        if let Some((identity, value, cost)) = self.entries.get(owner)
            && identity == key
        {
            self.hits += 1;
            Some((value.clone(), *cost))
        } else {
            self.misses += 1;
            None
        }
    }
    pub(super) fn insert(
        &mut self,
        owner: String,
        key: String,
        value: Vec<Obligation>,
        cost: usize,
    ) {
        self.entries.insert(owner, (key, value, cost));
    }
}
pub(super) fn identity(
    summary: &Summary,
    dependency_names: &[String],
    dependencies: &[String],
    f: &FunctionDecl,
    options: &Options,
    invocation: u64,
) -> String {
    digest(
        &serde_json::json!({
            "schema":"willow.proof-cache.v2", "typed_semantics":summary.definitions,
            "contracts":summary.contract_definitions, "dependencies":dependencies, "dependency_names":dependency_names,
            "signature":comparison::signature(f), "model":"checked-i64", "vc_generator":"9", "data_model":summary.data_digest,
            "compiler":crate::ai::compiler_identity(), "solver_version":solver::VERSION, "entry_state_contracts":1,
            "invocation":invocation, "solver":options.solver.as_os_str().as_encoded_bytes(), "timeout_ms":options.timeout_ms,
            "resource_limit":options.resource_limit
        })
        .to_string(),
    )
}
