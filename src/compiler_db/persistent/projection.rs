//! Persist only immutable projection results and their dependency indexes.
//! The analysis-cache generation binds body IDs across process boundaries.
use super::*;
use crate::ai::{
    effect_cache::{GraphReuse, Prepared, Projection},
    incremental_snapshot::VerificationSnapshotState,
};
use crate::semantic::effects::StoredEffectSolution;
use std::io::{Read, Write};

#[derive(Serialize, Deserialize)]
struct Envelope<S, G> {
    service: crate::semantic::verification::service::Receipt,
    key: CacheKey,
    generation: String,
    state: S,
    graph: G,
}
fn generation(path: &Path) -> Result<String> {
    let mut prefix = [0; 65];
    crate::regular_file::open(&path.with_file_name("analysis.cache"))?
        .0
        .read_exact(&mut prefix)?;
    anyhow::ensure!(
        prefix[64] == b'\n' && prefix[..64].iter().all(u8::is_ascii_hexdigit),
        "invalid analysis generation"
    );
    Ok(std::str::from_utf8(&prefix[..64])?.to_owned())
}
pub(super) fn load(path: &Path, key: &CacheKey) -> Result<Projection> {
    let mut bytes = Vec::new();
    crate::regular_file::open(path)?
        .0
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() > 65
            && bytes.len() as u64 <= MAX_BYTES
            && bytes[64] == b'\n'
            && digest(&bytes[65..]).as_bytes() == &bytes[..64],
        "invalid projection checksum"
    );
    let mut decoded = Vec::new();
    flate2::read::ZlibDecoder::new(&bytes[65..])
        .take(MAX_BYTES + 1)
        .read_to_end(&mut decoded)?;
    anyhow::ensure!(decoded.len() as u64 <= MAX_BYTES, "projection size limit");
    let compressed_bytes = bytes.len();
    let expanded_bytes = decoded.len();
    drop(bytes);
    let envelope: Envelope<VerificationSnapshotState, StoredEffectSolution<()>> =
        ciborium::de::from_reader(decoded.as_slice())?;
    drop(decoded);
    anyhow::ensure!(
        envelope.key == *key && envelope.generation == generation(path)?,
        "incompatible projection generation"
    );
    envelope.state.validate_cache()?;
    // The capture plan only records changed owners. Keep projected facts
    // provisional until the fresh frontend has established actual demand.
    anyhow::ensure!(envelope.service.reusable(), "unsealed projection");
    let graph = envelope.graph.restore()?;
    crate::query_stats::query_cache(|| {
        serde_json::json!({"cache_restoration": {"projection_compressed_bytes": compressed_bytes, "projection_expanded_bytes": expanded_bytes}}).to_string()
    });
    Ok(Projection {
        service: Some(envelope.service),
        state: envelope.state,
        graph: GraphReuse::new(Some(graph)),
        generation: Some(envelope.generation),
    })
}
pub(super) fn save(
    path: &Path,
    key: &CacheKey,
    observed: &completed::Observations,
    prepared: &Prepared,
) -> Result<()> {
    let state = prepared
        .state
        .as_ref()
        .context("missing projection state")?;
    // A failed analysis write must not associate new projection IDs with the
    // previous generation. Verify its bounded source inventory before pairing.
    let mut file = std::io::BufReader::new(
        crate::regular_file::open(&path.with_file_name("analysis.cache"))?
            .0
            .take(16 * 1024 * 1024),
    );
    let mut prefix = [0; 78];
    file.read_exact(&mut prefix)?;
    anyhow::ensure!(
        &prefix[64..] == b"\n{\"admission\":",
        "missing analysis inventory"
    );
    let admission = Admission::deserialize(&mut serde_json::Deserializer::from_reader(&mut file))?;
    anyhow::ensure!(admission.key == *key, "incompatible analysis inventory");
    let sources: std::collections::HashMap<_, _> = admission
        .sources
        .iter()
        .map(|input| {
            (
                &input.path,
                format!("{:x}", crate::hex::Hex(&input.fingerprint())),
            )
        })
        .collect();
    anyhow::ensure!(
        observed
            .sources
            .iter()
            .all(|(path, digest)| sources.get(path).is_some_and(|actual| actual == digest)),
        "analysis/projection source mismatch"
    );
    let generation = std::str::from_utf8(&prefix[..64])?.to_owned();
    let envelope = Envelope {
        service: observed.service.clone(),
        key: key.clone(),
        generation,
        state,
        graph: &prepared.graph,
    };
    let encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut writer = std::io::BufWriter::with_capacity(
        64 * 1024,
        super::packed_fields::Limited {
            inner: encoder,
            bytes: 0,
        },
    );
    ciborium::ser::into_writer(&envelope, &mut writer)?;
    let writer = writer.into_inner().map_err(|error| error.into_error())?;
    let expanded_bytes = writer.bytes;
    let payload = writer.inner.finish()?;
    crate::query_stats::query_cache(|| {
        serde_json::json!({"cache_output": {"projection_expanded_bytes": expanded_bytes, "projection_compressed_bytes": payload.len()}}).to_string()
    });
    anyhow::ensure!(
        payload.len() as u64 + 65 <= MAX_BYTES,
        "projection cache size limit"
    );
    replace_cache_with(path, |file| {
        file.write_all(digest(&payload).as_bytes())?;
        file.write_all(b"\n")?;
        file.write_all(&payload)?;
        file.sync_all()
    })
}
