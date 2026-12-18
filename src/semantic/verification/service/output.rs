//! Artifact output is a unit result. Individual proof attempts replace
//! contributions, never destinations. Only the final candidate is written.
use super::super::{Report, Span, Verification};
use super::*;
use crate::compiler_db::incremental::bytes::Bytes;
use std::collections::BTreeSet;

#[derive(Clone)]
pub(super) struct Part {
    pub(super) report: Report,
    pub(super) commands: Option<Bytes>,
}

#[derive(Clone, Default)]
pub(crate) struct Outputs {
    units: im::HashMap<u32, Unit>,
    missing: im::OrdSet<u32>,
}
impl Outputs {
    pub(crate) fn pending(&self) -> bool {
        !self.missing.is_empty()
    }
}

// Declaration changes rebuild this inventory. Ordinary edits replace slots
// in the producer's existing file order, including runtime-only contracts.
#[derive(Clone, Default)]
struct Unit {
    slots: im::HashMap<String, usize>,
    parts: im::Vector<Option<Rc<Part>>>,
    last_end: usize,
    anchor: Option<Span>,
}

#[derive(Default)]
pub(super) struct Candidate {
    inherited: Option<Receipt>,
    retained: Option<Outputs>,
    dirty: BTreeSet<u32>,
    deferred: bool,
}

impl Scope {
    pub(crate) fn edit(base: &Receipt) -> Guard {
        let guard = Self::begin();
        // The source phase can reject before verification output is due.
        // Only the publication phase can adopt any previous destinations.
        if !base.destinations.is_empty() {
            guard.scope.outputs.borrow_mut().inherited = Some(base.clone());
        }
        guard
    }

    pub(crate) fn retain_outputs(&self) {
        self.stage_outputs(&Outputs::default());
    }
    pub(crate) fn stage_outputs(&self, base: &Outputs) {
        self.outputs.borrow_mut().retained = Some(base.clone());
    }
    pub(crate) fn outputs(&self) -> Outputs {
        self.outputs.borrow().retained.clone().unwrap_or_default()
    }
    pub(super) fn observe(&self, v: &Verification, origin: &Origin) -> io::Result<bool> {
        let mut state = self.outputs.borrow_mut();
        let unit = origin.unit;
        let deferred = state.deferred;
        let Some(outputs) = &mut state.retained else {
            return Ok(origin.fragment);
        };
        if !origin.fragment {
            outputs.units.insert(
                unit,
                Unit {
                    anchor: origin.anchor,
                    last_end: origin.anchor.map_or(0, |span| span.end),
                    ..Default::default()
                },
            );
        }
        for report in &v.reports {
            let bytes = v.smt[report.commands.clone()].as_bytes();
            let inventory = outputs.units.entry(unit).or_default();
            // A provisional seed retains only the slot of a failed proof.
            let part = (origin.fragment || report.failure_kind.is_none()).then(|| {
                Rc::new(Part {
                    report: report.clone(),
                    commands: (!bytes.is_empty()).then(|| Bytes::from(bytes.to_vec())),
                })
            });
            if origin.fragment {
                let Some(&slot) = inventory.slots.get(&report.function) else {
                    return Err(io::Error::other("missing verification output owner"));
                };
                inventory.parts.set(slot, part);
            } else {
                inventory.last_end = inventory.last_end.max(report.location.end);
                inventory
                    .slots
                    .insert(report.function.clone(), inventory.parts.len());
                inventory.parts.push_back(part);
            }
        }
        if deferred {
            outputs.missing.insert(unit);
            return Ok(true);
        }
        if origin.fragment && !v.reports.is_empty() {
            state.dirty.insert(unit);
        }
        Ok(origin.fragment)
    }

    pub(super) fn published(&self, options: &Options, unit: u32, digest: Destination) {
        let Ok(key) = policy(options, None) else {
            self.cancel();
            return;
        };
        let mut receipt = self.receipt.borrow_mut();
        if receipt.output.is_some_and(|k| k != key) {
            drop(receipt);
            self.cancel();
            return;
        }
        receipt.output = Some(key);
        receipt.destinations.insert(unit, digest);
    }

    pub(super) fn output_failed(&self, unit: u32) {
        if let Some(outputs) = &mut self.outputs.borrow_mut().retained {
            outputs.missing.insert(unit);
        }
    }
    // A failed source pass can prepare concrete bodies, but must neither
    // launch a solver nor write artifacts until the source errors are fixed.
    pub(crate) fn defer_verification(&self) {
        self.outputs.borrow_mut().deferred = true;
    }
    pub(crate) fn deferred(&self) -> bool {
        self.outputs.borrow().deferred
    }

    // Only unmodified destinations can be inherited. In particular, after
    // withdrawal the failed proof has its own new report while independent
    // providers still have to publish to their original content addresses.
    fn destinations_to_write(
        &self,
        outputs: &Outputs,
        dirty: &mut BTreeSet<u32>,
        options: &Options,
    ) {
        dirty.extend(outputs.missing.iter().copied());
        if self.publication.is_some() {
            // The invoking compiler owns the final filesystem confirmation.
            return;
        }
        let mut receipt = self.receipt.borrow_mut();
        let stale: Vec<_> = receipt
            .invalid_destinations(
                |target| policy(options, Some(target)),
                |u| dirty.contains(&u),
            )
            .collect();
        dirty.extend(stale);
        if dirty.len() == outputs.units.len() {
            // No inherited output pins the previous directory policy.
            receipt.output = None;
        }
    }

    // An ordinary edit can move a report even when no VC changed. Positions
    // come from the same source index as diagnostics. A hydrated reader may
    // still have the coordinates of the revision in which it was checked.
    pub(crate) fn publish_outputs(
        &self,
        moved: impl IntoIterator<Item = (u32, usize)>,
        mut locate: impl FnMut(u32, &str) -> Option<Span>,
        relocate: impl Fn(&mut Span),
    ) -> io::Result<Vec<super::super::Diagnostic>> {
        let mut errors = Vec::new();
        // The shared acceptance guard validates the completed receipt
        // after publication, including any newly written destinations.
        let (mut outputs, mut dirty) = {
            let mut state = self.outputs.borrow_mut();
            let Some(outputs) = state.retained.clone() else {
                return Ok(errors);
            };
            if let Some(base) = state.inherited.take() {
                let mut receipt = self.receipt.borrow_mut();
                receipt.output = base.output;
                receipt.destinations = base.destinations;
            }
            (outputs, std::mem::take(&mut state.dirty))
        };
        if outputs.units.is_empty() {
            return Ok(errors);
        }
        let options = Options::default();
        let Some(dir) = &options.artifacts else {
            return Ok(errors);
        };
        // Adjust changed or displaced report slots before deciding which
        // previous destinations still apply. Repair-only units reuse their
        // existing positions and never walk the declaration index.
        let mut units = dirty.clone();
        units.extend(moved.into_iter().filter_map(|(unit, offset)| {
            outputs
                .units
                .get(&unit)
                .is_some_and(|u| u.last_end >= offset)
                .then_some(unit)
        }));
        for unit in units {
            let Some(inventory) = outputs.units.get_mut(&unit) else {
                continue;
            };
            if let Some(span) = &mut inventory.anchor {
                relocate(span);
            }
            inventory.last_end = inventory.anchor.map_or(0, |span| span.end);
            for slot in inventory.parts.iter_mut() {
                let part = slot
                    .as_mut()
                    .ok_or_else(|| io::Error::other("missing verification output"))?;
                let from = part.report.location;
                if let Some(to) = locate(unit, local_name(&part.report.function))
                    && from != to
                {
                    dirty.insert(unit);
                    let r = &mut Rc::make_mut(part).report;
                    let shift = |location: &mut Span| {
                        crate::compiler_db::resident::rebase_owner_span(from, to, location)
                    };
                    r.location = to;
                    for a in &mut r.inferred_loop_annotations {
                        shift(&mut a.location);
                    }
                    for o in &mut r.obligations {
                        if let Some(location) =
                            o.presentation.as_mut().and_then(|p| p.location.as_mut())
                        {
                            shift(location);
                        }
                    }
                }
                inventory.last_end = inventory.last_end.max(part.report.location.end);
            }
        }
        self.destinations_to_write(&outputs, &mut dirty, &options);
        for unit in dirty {
            let inventory = outputs
                .units
                .get(&unit)
                .ok_or_else(|| io::Error::other("missing verification unit"))?;
            let ordered = inventory
                .parts
                .iter()
                .map(Option::as_deref)
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| io::Error::other("incomplete verification output"))?;
            let confirm = self.publication.is_some();
            let digest = match artifacts::compose(dir, &ordered, confirm) {
                Err(error) if !confirm => {
                    // This attempt reports a publication failure. Its old
                    // destination is no longer evidence for the candidate.
                    // Keep validating the successful sibling destinations.
                    outputs.missing.insert(unit);
                    let mut receipt = self.receipt.borrow_mut();
                    receipt.destinations.remove(&unit);
                    if receipt.destinations.is_empty() {
                        receipt.output = None;
                    }
                    let span = inventory.anchor.unwrap_or_else(Span::dummy);
                    errors.push(super::super::artifact_diagnostic(span, &error.to_string()));
                    continue;
                }
                result => result?,
            };
            if confirm {
                if self.receipt.borrow().destinations.get(&unit) != Some(&digest) {
                    return Err(io::Error::other("compiled verification output mismatch"));
                }
            } else {
                self.published(&options, unit, digest);
                outputs.missing.remove(&unit);
            }
            crate::query_stats::query_cache(|| {
                serde_json::json!({"verification_output":{"reports":ordered.len(),"unit":unit}})
                    .to_string()
            });
        }
        self.outputs.borrow_mut().retained = Some(outputs);
        Ok(errors)
    }
}

fn local_name(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}
