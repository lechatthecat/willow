//! Private context identities never escape an effects query. Source identities
//! let the existing CLI name HOFs and lambdas using their declaration locations.
use super::*;

pub(in crate::ai) fn canonical(id: &mut String) {
    if let Some(source) = id.strip_prefix("$hof-body:") {
        *id = source.into();
    } else if let Some((source, _)) = id.strip_prefix("$hof:").and_then(|s| s.rsplit_once(':')) {
        *id = source.into();
    }
}

pub(in crate::ai) fn canonicalize(result: &mut query_result::QueryResult) {
    let query_result::QueryData::Effects(result) = &mut result.data else {
        return;
    };
    for state in &mut result.effects {
        if let Some(witness) = &mut state.witness {
            canonical(&mut witness.function);
        }
    }
    for fact in result
        .effect_evidence
        .iter_mut()
        .flatten()
        .chain(result.compiler_witnesses.iter_mut().flatten().flatten())
    {
        if let Some(id) = &mut fact.via_function {
            canonical(id);
        }
        if let Some(witness) = &mut fact.witness {
            for id in [&mut witness.owner, &mut witness.target]
                .into_iter()
                .flatten()
            {
                canonical(id);
            }
        }
    }
    evidence::map_call_chains(
        result
            .effect_evidence
            .iter_mut()
            .flatten()
            .chain(result.compiler_witnesses.iter_mut().flatten().flatten()),
        |id| {
            let mut id = id.to_owned();
            canonical(&mut id);
            Some(id)
        },
    );
    for cause in result.unknown_causes.iter_mut().flatten() {
        canonical(&mut cause.function);
    }
    if let Some(witness) = &mut result.witness {
        // The residual body is already represented by its source context hop.
        witness.retain(|hop| !hop.function.starts_with("$hof-body:"));
        for hop in witness {
            canonical(&mut hop.function);
            if let Some(id) = &mut hop.via {
                canonical(id);
            }
        }
    }
}
