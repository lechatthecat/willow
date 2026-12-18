//! Imported default receivers forward to an indexed source body. They own
//! declaration/equation evidence, not another independently checked body.
use super::*;

impl RetainedFrontend {
    pub(super) fn forwarder_source(
        &self,
        unit: UnitId,
        id: FunctionId,
        candidate: &EffectQueries,
    ) -> Result<Span> {
        let owner = *self
            .frontend
            .db
            .effects
            .methods
            .borrow()
            .owners
            .get(&(unit, id))
            .context("missing default source owner")?;
        let base = &self.frontend.db.effects;
        let target = *base
            .methods
            .borrow()
            .injected
            .get(&(unit, id))
            .context("missing default forwarding dependency")?;
        let imports = base
            .lock_imports(unit)
            .context("missing default import identities")?;
        let resolved = base
            .external_target(unit, &target, &imports)
            .context("unresolved default forwarding dependency")?;
        anyhow::ensure!(
            resolved == (owner.unit, owner.source),
            "mismatched default forwarding identity"
        );
        base.require_retained_proofs(owner.unit)?;
        candidate
            .default_purity(owner.unit, owner.source)
            .context("missing default purity evidence")?;
        candidate.require_evidence(
            owner.unit,
            owner.source,
            candidate
                .evidence_body(owner.unit, owner.source)
                .context("missing default body evidence")?,
        )?;
        let mut current = self
            .sources
            .get(&owner.unit)
            .and_then(|source| source.span(owner.source))
            .context("missing default source anchor")?;
        if !self.shifts.is_empty() {
            self.shifts.relocate(&mut current);
        } else if let Some(shift) = self.shift
            && shift.file == current.file_id
        {
            shift.relocate(&mut current);
        }
        Ok(current)
    }

    pub(super) fn evaluate_forwarder(
        &mut self,
        unit: UnitId,
        id: FunctionId,
        mut program: Program,
        candidate: &Rc<EffectQueries>,
    ) -> Result<BodyRegion> {
        let current = self.forwarder_source(unit, id, candidate)?;
        let origin = callable_span(&program.items[0]);
        program =
            source::move_owner(&program, origin, current).context("default source relocation")?;
        let mut region =
            self.evaluate_tree(unit, program, candidate, BodySeed::Fresh, &self.imported)?;
        region.diagnostic_slot = Some(self.diagnostics.len());
        self.diagnostics.push(BodyDiagnostics {
            span: current,
            items: std::mem::take(&mut region.diagnostics),
            additive: true,
        });
        crate::query_stats::query_cache(|| {
            r#"{"default_forwarders":{"owners":1,"edges":1}}"#.to_owned()
        });
        Ok(region)
    }
}
