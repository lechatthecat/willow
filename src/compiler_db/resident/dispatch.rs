//! Schedule bodyless interface unions after their canonical foreign producers.
use super::*;
use std::collections::HashSet;

impl RetainedFrontend {
    pub(super) fn require_provider_order(
        order: &HashMap<UnitId, usize>,
        consumer: UnitId,
        targets: &[(UnitId, FunctionId)],
    ) -> Result<()> {
        let consumer_order = order.get(&consumer).context("dispatch consumer order")?;
        for &(provider, _) in targets {
            if provider != consumer {
                anyhow::ensure!(
                    order
                        .get(&provider)
                        .is_some_and(|rank| rank < consumer_order),
                    "foreign dependency requires a joint unit solve"
                );
            }
        }
        Ok(())
    }

    pub(super) fn require_dispatch_order(
        &self,
        unit: UnitId,
        targets: &[super::super::effects::resident::RegionEdges],
        capture: &EffectQueries,
    ) -> Result<()> {
        if let Some(dispatches) = self.dispatch_by_unit.get(&unit) {
            self.frontend
                .db
                .effects
                .require_dispatch_capture_reads(unit, capture, dispatches)?;
        }
        if !self.dispatch_imports.is_empty() {
            for (_, edges) in targets {
                Self::require_provider_order(&self.unit_order, unit, edges)?;
            }
        }
        Ok(())
    }

    pub(super) fn next_effect_reader(
        &self,
        queue: &mut ReaderQueue,
        candidate: &EffectQueries,
        batch: Option<&batch::Batch>,
        compared: &mut usize,
        recomputed: &mut usize,
    ) -> Result<Option<ReaderRank>> {
        while let Some(key @ (_, _, unit, id)) = queue.next() {
            if !self.dispatch_readers.contains(&(unit, id)) {
                return Ok(Some(key));
            }
            PublicationReads::check()?;
            let pending = queue
                .dispatch_pending
                .remove(&unit)
                .context("pending dispatch producers")?;
            for rank in pending.values() {
                queue.pending.remove(rank);
            }
            let ids: HashSet<_> = pending.into_keys().collect();
            let delta = candidate.refresh_dispatch_readers(
                unit,
                &ids,
                self.dispatch_imports
                    .get(&unit)
                    .context("dispatch import index")?,
            )?;
            *compared += delta.compared;
            *recomputed += delta.recomputed;
            let readers =
                self.affected_readers(unit, candidate, delta.changed, HashSet::new(), batch)?;
            queue.schedule(self, candidate, (unit, id), &[], readers)?;
        }
        Ok(None)
    }
}
