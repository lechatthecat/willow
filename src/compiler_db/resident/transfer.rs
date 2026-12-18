//! One checked body, including its declaration, resolved dependencies,
//! diagnostics, safety facts and local effect evidence. Structural changes
//! need the authoritative whole-project check (which can include extra files).
use super::super::persistent::completed::Observations;
use super::*;
use crate::compiler_db::captured::PublicationReads;
use crate::semantic::verification::service;
use crate::{compiler_db::effects::EffectWitness, semantic::effects::EffectSummary};
use serde::{Deserialize, Serialize};

pub(crate) const LIMIT: usize = 1024 * 1024;
pub(super) const DECLARATION_LIMIT: usize = 64 * 1024;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Plan {
    pub(crate) nonce: [u8; 16],
    pub(crate) service: service::Receipt,
    pub(super) key: String,
    pub(super) epoch: u64,
    pub(super) generation: String,
    pub(super) revision: String,
    pub(super) sources: String,
    pub(super) modules: String,
    pub(in crate::compiler_db) unit: UnitId,
    pub(super) ordinal: usize,
    pub(in crate::compiler_db) name: String,
}
pub(crate) fn envelope(plan: &Plan, record: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    digest.update(b"willow/compilation-record/v3");
    digest.update(limited_json(plan, LIMIT)?);
    for chunk in record.as_bytes().chunks(16 * 1024) {
        PublicationReads::check()?;
        digest.update(chunk);
    }
    PublicationReads::check()?;
    Ok(format!("{:x}", crate::hex::Hex(&digest.finalize())))
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Update {
    pub(crate) config: service::Config,
    pub(crate) plan: Plan,
    pub(crate) record: String,
    pub(crate) digest: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Body {
    pub(super) service: service::Receipt,
    function: crate::parser::ast::FunctionDecl,
    typed: TypedBody,
    seed: EffectSummary<EffectWitness>,
    summary: EffectSummary<EffectWitness>,
}

pub(super) fn modules(frontend: &Frontend, unit: UnitId) -> Result<(String, Option<&Program>)> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut selected = (unit == UnitId::ENTRY).then_some(&frontend.program);
    for file in &frontend.module_graph.files {
        PublicationReads::check()?;
        if unit != UnitId::ENTRY && file.id == unit {
            selected = Some(&file.program);
        }
        hash.update(file.id.0.to_le_bytes());
        for key in [
            file.path.as_os_str().as_encoded_bytes(),
            file.identity_path().as_bytes(),
        ] {
            hash.update(key.len().to_le_bytes());
            hash.update(key);
        }
    }
    Ok((format!("{:x}", crate::hex::Hex(&hash.finalize())), selected))
}

pub(crate) fn encode(
    frontend: &Frontend,
    observed: &Observations,
    plan: &Plan,
    limit: usize,
) -> Result<String> {
    PublicationReads::check()?;
    anyhow::ensure!(
        observed.service.reusable()
            && observed.service.contract() == plan.service
            && observed.source_identity(None)? == plan.sources,
        "compilation inputs changed"
    );
    PublicationReads::check()?;
    let unit = plan.unit;
    let (identity, program) = modules(frontend, unit)?;
    anyhow::ensure!(identity == plan.modules, "compilation modules changed");
    let program = program.context("missing provider")?;
    let Some(Item::Function(declaration)) = program.items.get(plan.ordinal) else {
        anyhow::bail!("declaration moved")
    };
    anyhow::ensure!(
        declaration.name == plan.name
            && declaration.span.end.saturating_sub(declaration.span.start)
                <= limit.min(DECLARATION_LIMIT),
        "unsupported declaration"
    );
    let artifacts = frontend
        .module_graph
        .artifacts
        .as_ref()
        .context("missing compilation artifacts")?;
    // The session pack is indexed. Decode only this block and typed
    // record, each at most one small read window, without cloning a unit.
    PublicationReads::check()?;
    let mut function = declaration.clone();
    function.body = artifacts.small_block(declaration.body.id)?;
    PublicationReads::check()?;
    let typed = frontend.db.typed_bodies.read_small(function.body.id)?;
    PublicationReads::check()?;
    let id = FunctionId::free(&plan.name);
    let effects = &frontend.db.effects;
    let record = Body {
        service: observed.service.for_unit(unit.0),
        typed,
        function,
        seed: effects
            .effect_seed(unit, id)
            .context("missing effect seed")?,
        summary: (*effects
            .effect_evidence(unit, id)
            .context("missing effect evidence")?)
        .clone(),
    };
    Ok(String::from_utf8(limited_json(&record, limit)?)?)
}

fn limited_json(value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut remaining = limit;
    PublicationReads::serialize(value, &mut remaining, |bytes| out.extend_from_slice(bytes))?;
    Ok(out)
}

impl Body {
    pub(super) fn bind(
        self,
        program: &mut Program,
    ) -> Result<(
        TypedBody,
        EffectSummary<EffectWitness>,
        EffectSummary<EffectWitness>,
    )> {
        let Item::Function(local) = &mut program.items[0] else {
            anyhow::bail!("missing local definition")
        };
        anyhow::ensure!(
            super::super::syntax::without_ids(local)
                == super::super::syntax::without_ids(&self.function),
            "changed declaration or expansion"
        );
        let record =
            super::super::syntax::rebind_body(&self, self.function.body.id, local.body.id)?;
        *local = record.function;
        Ok((record.typed, record.seed, record.summary))
    }
}

#[test]
fn publication_encoding_stops_on_expiry_during_serialization() {
    struct Expiring;
    impl Serialize for Expiring {
        fn serialize<S: serde::Serializer>(
            &self,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            let _expired = PublicationReads::enter(std::time::Instant::now());
            serializer.serialize_str("must not be emitted")
        }
    }
    assert!(
        limited_json(&Expiring, LIMIT)
            .unwrap_err()
            .to_string()
            .contains("timed out")
    );
    assert_eq!(limited_json(&[1, 2], LIMIT).unwrap(), b"[1,2]");
}
