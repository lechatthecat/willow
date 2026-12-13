//! Addressed saved baselines. Opening validates every record with bounded scratch
//! space; facts and derived indexes are decoded only for a differing comparison.
//! Diagnostics remain resident to preserve the borrowed diagnostics API.
use super::*;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::Mutex;

const MAGIC: &[u8; 8] = b"WILVFY01";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    schema_version: u32,
    compiler: String,
    compatibility: String,
    revision: String,
    complete: bool,
    #[serde(serialize_with = "serialize_stored_diagnostics")]
    diagnostics: Vec<DiagnosticFact>,
    facts: u64,
    inputs: u64,
}

fn serialize_stored_diagnostics<S: serde::Serializer>(
    facts: &[DiagnosticFact],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    StoredDiagnostics(facts).serialize(serializer)
}

#[derive(Debug)]
pub(super) struct Stored {
    state: Mutex<StoredState>,
    limit: usize,
}

#[derive(Debug)]
struct StoredState {
    file: File,
    // Materialization is a first-use cost. In particular, the two manifest
    // checks around analysis must not reload all facts twice.
    materialized: Option<Arc<Baseline>>,
}

/// Reuse one bounded record buffer for both its prefix and payload. No record
/// is serialized again for its length or for the trailing offset table.
fn encode_record(value: &impl Serialize, bytes: &mut Vec<u8>, limit: usize) -> Result<()> {
    bytes.clear();
    serde_json::to_writer(
        &mut LimitedWriter {
            inner: bytes,
            remaining: limit,
        },
        value,
    )?;
    Ok(())
}
fn word(writer: &mut impl Write, value: u64) -> Result<()> {
    writer.write_all(&value.to_le_bytes())?;
    Ok(())
}
fn read_word(file: &mut File) -> Result<u64> {
    let mut bytes = [0; 8];
    file.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

pub(super) fn save(baseline: &Baseline, path: &Path, limit: usize) -> Result<()> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let result = write(baseline, file, limit);
    if let Err(error) = result {
        std::fs::remove_file(path)
            .map_err(|cleanup| anyhow::anyhow!("{error}; baseline cleanup failed: {cleanup}"))?;
        return Err(error);
    }
    Ok(())
}

fn write(baseline: &Baseline, file: File, limit: usize) -> Result<()> {
    // Borrow the header's variable-sized fields and retain at most one encoded
    // record, bounded by the remaining output budget.
    #[derive(Serialize)]
    struct HeaderRef<'a> {
        schema_version: u32,
        compiler: &'a str,
        compatibility: &'a str,
        revision: &'a str,
        complete: bool,
        diagnostics: StoredDiagnostics<'a>,
        facts: u64,
        inputs: u64,
    }
    let header = HeaderRef {
        schema_version: baseline.schema_version,
        compiler: &baseline.compiler,
        compatibility: &baseline.compatibility,
        revision: &baseline.revision,
        complete: baseline.complete,
        diagnostics: StoredDiagnostics(&baseline.diagnostics),
        facts: baseline.facts.len() as u64,
        inputs: baseline.inputs.len() as u64,
    };
    let mut record = Vec::new();
    let mut writer = LimitedWriter {
        inner: BufWriter::new(file),
        remaining: limit,
    };
    writer.write_all(MAGIC)?;
    encode_record(&header, &mut record, writer.remaining.saturating_sub(8))?;
    word(&mut writer, record.len() as u64)?;
    writer.write_all(&record)?;
    let mut offsets = Vec::new();
    for (key, fact) in &baseline.facts {
        let offset = (limit - writer.remaining) as u64;
        word(&mut writer, key.len() as u64)?;
        encode_record(
            fact,
            &mut record,
            writer.remaining.saturating_sub(8 + key.len()),
        )?;
        word(&mut writer, record.len() as u64)?;
        writer.write_all(key.as_bytes())?;
        writer.write_all(&record)?;
        offsets.push(offset);
    }
    for (key, value) in &baseline.inputs {
        word(&mut writer, key.len() as u64)?;
        word(&mut writer, value.len() as u64)?;
        writer.write_all(key.as_bytes())?;
        writer.write_all(value.as_bytes())?;
    }
    // Keep only fixed-width positions, never a second copy of facts or keys.
    for offset in offsets {
        word(&mut writer, offset)?;
    }
    writer.flush()?;
    Ok(())
}

pub(super) fn load(path: &Path, limit: usize) -> Result<Option<Baseline>> {
    let mut file = File::open(path)?;
    ensure!(
        file.metadata()?.len() <= limit as u64,
        "verification baseline exceeds size limit"
    );
    let mut magic = [0; 8];
    if file.read(&mut magic)? != magic.len() || &magic != MAGIC {
        return Ok(None);
    }
    let mut baseline = decode(&mut file, limit, false)?;
    baseline.stored = Some(Arc::new(Stored {
        state: Mutex::new(StoredState {
            file,
            materialized: None,
        }),
        limit,
    }));
    Ok(Some(baseline))
}

impl Stored {
    pub(super) fn materialize(&self, expected: &Baseline) -> Result<Arc<Baseline>> {
        let mut state = willow_abi::sync::recover_lock(self.state.lock());
        if let Some(result) = &state.materialized {
            return Ok(result.clone());
        }
        let result = decode(&mut state.file, self.limit, true)?;
        // Holding a file handle protects against path replacement, but not writes
        // through another handle. Never silently switch to changed payload data.
        ensure!(
            result.revision == expected.revision
                && result.compiler == expected.compiler
                && result.compatibility == expected.compatibility
                && result.complete == expected.complete,
            "verification baseline changed after opening"
        );
        let result = Arc::new(result);
        state.materialized = Some(result.clone());
        Ok(result)
    }
}

struct HashWriter(Sha256);
impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl HashWriter {
    fn value(&mut self, value: &impl Serialize) -> Result<()> {
        serde_json::to_writer(self, value)?;
        Ok(())
    }
}

fn range_end(start: u64, length: u64, bound: u64) -> Result<u64> {
    let end = start
        .checked_add(length)
        .context("corrupt verification baseline length")?;
    ensure!(end <= bound, "corrupt verification baseline length");
    Ok(end)
}
fn string(file: &mut File, length: u64, bound: u64) -> Result<String> {
    range_end(file.stream_position()?, length, bound)?;
    let mut bytes = vec![0; usize::try_from(length)?];
    file.read_exact(&mut bytes)?;
    Ok(String::from_utf8(bytes)?)
}
fn offset_at(file: &mut File, table: u64, index: u64, data_start: u64) -> Result<u64> {
    file.seek(SeekFrom::Start(table + index * 8))?;
    let offset = read_word(file)?;
    ensure!(
        offset >= data_start && offset < table,
        "corrupt verification baseline index"
    );
    Ok(offset)
}
fn contains_key(
    file: &mut File,
    table: u64,
    count: u64,
    data_start: u64,
    target: &str,
) -> Result<bool> {
    let (mut low, mut high) = (0, count);
    while low < high {
        let middle = low + (high - low) / 2;
        let offset = offset_at(file, table, middle, data_start)?;
        file.seek(SeekFrom::Start(offset))?;
        let key_len = read_word(file)?;
        let _value_len = read_word(file)?;
        let key = string(file, key_len, table)?;
        match key.as_str().cmp(target) {
            std::cmp::Ordering::Equal => return Ok(true),
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
        }
    }
    Ok(false)
}

type Facts = im::OrdMap<String, Arc<Fact>>;

fn read_facts(
    file: &mut File,
    count: u64,
    table: u64,
    data_start: u64,
    digest: &mut HashWriter,
    materialize: bool,
) -> Result<(Facts, usize, u64)> {
    let mut facts = im::OrdMap::new();
    let mut previous: Option<String> = None;
    let mut cursor = data_start;
    let mut public_count = 0;
    for index in 0..count {
        ensure!(
            offset_at(file, table, index, data_start)? == cursor,
            "corrupt verification baseline index"
        );
        file.seek(SeekFrom::Start(cursor))?;
        let key_len = read_word(file)?;
        let value_len = read_word(file)?;
        let key = string(file, key_len, table)?;
        ensure!(
            previous.as_ref().is_none_or(|p| p < &key),
            "unordered verification baseline facts"
        );
        cursor = range_end(file.stream_position()?, value_len, table)?;
        let fact: Fact = serde_json::from_reader(BufReader::new((&mut *file).take(value_len)))?;
        if index != 0 {
            digest.write_all(b",")?;
        }
        digest.value(&key)?;
        digest.write_all(b":")?;
        digest.value(&fact)?;
        public_count += usize::from(public_signature(fact.signature.as_ref()));
        for callee in &fact.callees {
            ensure!(
                contains_key(file, table, count, data_start, callee)?,
                "dangling baseline callee"
            );
        }
        if materialize {
            facts.insert(key.clone(), Arc::new(fact));
        }
        previous = Some(key);
    }
    Ok((facts, public_count, cursor))
}

fn read_inputs(
    file: &mut File,
    count: u64,
    table: u64,
    mut cursor: u64,
    digest: &mut HashWriter,
    materialize: bool,
) -> Result<(im::OrdMap<String, String>, u64)> {
    let mut previous: Option<String> = None;
    let mut inputs = im::OrdMap::new();
    for index in 0..count {
        file.seek(SeekFrom::Start(cursor))?;
        let key_len = read_word(file)?;
        let value_len = read_word(file)?;
        let key = string(file, key_len, table)?;
        ensure!(
            previous.as_ref().is_none_or(|p| p < &key),
            "unordered verification baseline inputs"
        );
        let value = string(file, value_len, table)?;
        cursor = file.stream_position()?;
        if index != 0 {
            digest.write_all(b",")?;
        }
        digest.value(&key)?;
        digest.write_all(b":")?;
        digest.value(&value)?;
        if materialize {
            inputs.insert(key.clone(), value);
        }
        previous = Some(key);
    }
    Ok((inputs, cursor))
}

fn decode(file: &mut File, limit: usize, materialize: bool) -> Result<Baseline> {
    let size = file.metadata()?.len();
    ensure!(
        size <= limit as u64,
        "verification baseline exceeds size limit"
    );
    file.seek(SeekFrom::Start(0))?;
    let mut magic = [0; 8];
    file.read_exact(&mut magic)?;
    ensure!(&magic == MAGIC, "corrupt verification baseline format");
    let header_len = read_word(file)?;
    let data_start = range_end(16, header_len, size)?;
    let header: Header = serde_json::from_reader(BufReader::new((&mut *file).take(header_len)))?;
    ensure!(
        header.schema_version == 1 && header.compiler == storage::compiler_stamp(),
        "incompatible verification baseline"
    );
    let index_bytes = header
        .facts
        .checked_mul(8)
        .context("corrupt verification baseline index")?;
    let table = size
        .checked_sub(index_bytes)
        .context("corrupt verification baseline index")?;
    ensure!(
        data_start <= table
            && header.facts <= (table - data_start) / 16
            && header.inputs <= (table - data_start) / 16,
        "corrupt verification baseline counts"
    );
    let mut digest = HashWriter(Sha256::new());
    digest.write_all(b"[")?;
    digest.value(&header.schema_version)?;
    digest.write_all(b",")?;
    digest.value(&header.compiler)?;
    digest.write_all(b",")?;
    digest.value(&header.compatibility)?;
    digest.write_all(b",")?;
    digest.value(&header.complete)?;
    digest.write_all(b",{")?;
    let (facts, public_count, cursor) = read_facts(
        file,
        header.facts,
        table,
        data_start,
        &mut digest,
        materialize,
    )?;
    digest.write_all(b"},")?;
    digest.value(&StoredDiagnostics(&header.diagnostics))?;
    digest.write_all(b",{")?;
    let (inputs, cursor) =
        read_inputs(file, header.inputs, table, cursor, &mut digest, materialize)?;
    ensure!(
        cursor == table,
        "corrupt verification baseline trailing data"
    );
    digest.write_all(b"}]")?;
    let actual = format!("{:x}", crate::hex::Hex(&digest.0.finalize()));
    ensure!(
        actual == header.revision,
        "corrupt verification baseline digest"
    );
    let mut result = Baseline {
        schema_version: header.schema_version,
        compiler: header.compiler,
        compatibility: header.compatibility,
        revision: header.revision,
        complete: header.complete,
        diagnostics: header.diagnostics,
        facts,
        inputs,
        callers: im::OrdMap::new(),
        index: None,
        diagnostic_index: None,
        diagnostic_lookup: BTreeMap::new(),
        public_count,
        stored: None,
    };
    result.diagnostics.sort();
    result.diagnostics.dedup();
    if materialize {
        for (key, fact) in &result.facts {
            for callee in &fact.callees {
                result
                    .callers
                    .entry(callee.clone())
                    .or_default()
                    .insert(key.clone());
            }
        }
        result.reindex()?;
    }
    ensure!(
        file.metadata()?.len() == size,
        "verification baseline changed while opening"
    );
    Ok(result)
}

pub(super) fn unchanged_report(before: &Baseline, after: &Baseline) -> Report {
    let complete = before.complete && after.complete;
    Report {
        schema_version: 1,
        kind: "semantic-difference",
        before_revision: before.revision.clone(),
        after_revision: after.revision.clone(),
        complete,
        signatures: Signatures::default(),
        effects: Effects {
            changed: vec![],
            new_e2604: vec![],
            newly_invalid_joins: vec![],
        },
        affected_callers: vec![],
        diagnostics: Delta {
            added: vec![],
            removed: vec![],
        },
        public_api: PublicApi {
            status: if complete { "unchanged" } else { "unknown" }.into(),
            unchanged_count: if complete { before.public_count } else { 0 },
            changed_symbols: vec![],
        },
        work: Work::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "willow-addressed-baseline-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&root).unwrap();
            Self(std::fs::canonicalize(root).unwrap())
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sample(body: &str, complete: bool) -> Baseline {
        let mut baseline = Baseline {
            schema_version: 1,
            compiler: storage::compiler_stamp(),
            compatibility: "test".into(),
            revision: String::new(),
            complete,
            diagnostics: if complete {
                vec![]
            } else {
                vec![DiagnosticFact {
                    undetermined: false,
                    invalid_join: true,
                    purity_obligation: false,
                    code: "E0201".into(),
                    severity: "error".into(),
                    message: "no method `join` on type `i64`".into(),
                    locations: vec![],
                }]
            },
            facts: [
                (
                    String::from("f0"),
                    Arc::new(Fact {
                        signature: Some(DeclarationSignature {
                            exported: Some(true),
                            ..Default::default()
                        }),
                        effects: Some(EffectState { may: 0, unknown: 0 }),
                        body: body.into(),
                        callees: vec![],
                    }),
                ),
                (
                    String::from("f1"),
                    Arc::new(Fact {
                        signature: Some(DeclarationSignature {
                            exported: Some(true),
                            ..Default::default()
                        }),
                        effects: Some(EffectState { may: 0, unknown: 0 }),
                        body: "caller".into(),
                        callees: vec![String::from("f0")],
                    }),
                ),
            ]
            .into_iter()
            .collect(),
            inputs: [(String::from("input.wi"), hash("one"))]
                .into_iter()
                .collect(),
            callers: [(
                String::from("f0"),
                [String::from("f1")]
                    .into_iter()
                    .collect::<im::OrdSet<String>>(),
            )]
            .into_iter()
            .collect(),
            index: None,
            diagnostic_index: None,
            diagnostic_lookup: BTreeMap::new(),
            public_count: 0,
            stored: None,
        };
        baseline.reindex().unwrap();
        baseline.revision = baseline.digest().unwrap();
        baseline
    }

    fn stored(fixture: &Fixture, name: &str, baseline: &Baseline) -> Baseline {
        let path = fixture.path(name);
        baseline.save(&path).unwrap();
        Baseline::load(&path).unwrap()
    }

    #[test]
    fn addressed_poison_recovery_rewinds_and_validates_backing() {
        let fixture = Fixture::new();
        let original = sample("one", true);
        for corrupt in [false, true] {
            let name = if corrupt {
                "poisoned-corrupt"
            } else {
                "poisoned-valid"
            };
            let loaded = stored(&fixture, name, &original);
            let store = loaded.stored.as_ref().unwrap();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut guard = store.state.lock().unwrap();
                guard.file.seek(SeekFrom::End(0)).unwrap();
                panic!("interrupt materialization after moving the file cursor");
            }));
            if corrupt {
                std::fs::write(fixture.path(name), b"broken header").unwrap();
                assert!(store.materialize(&loaded).is_err());
            } else {
                let materialized = store.materialize(&loaded).unwrap();
                assert_eq!(materialized.revision, original.revision);
                assert_eq!(materialized.facts.len(), original.facts.len());
                assert!(Arc::ptr_eq(
                    &materialized,
                    &store.materialize(&loaded).unwrap()
                ));
            }
            assert!(store.state.is_poisoned());
        }
    }

    #[test]
    fn addressed_save_reuses_encoded_records_and_preserves_wire_bytes() {
        let fixture = Fixture::new();
        for count in [0, 1, 16, 64] {
            let mut baseline = sample("", true);
            baseline.facts.clear();
            for i in 0..count {
                baseline.facts.insert(
                    format!("key-{i:03}-日本語"),
                    Arc::new(Fact {
                        signature: None,
                        effects: None,
                        body: "escaped\n\"\\日本語".repeat(i + 1),
                        callees: if i == 0 {
                            vec![]
                        } else {
                            vec!["key-000-日本語".into()]
                        },
                    }),
                );
            }
            baseline.reindex().unwrap();
            baseline.revision = baseline.digest().unwrap();
            let header = Header {
                schema_version: baseline.schema_version,
                compiler: baseline.compiler.clone(),
                compatibility: baseline.compatibility.clone(),
                revision: baseline.revision.clone(),
                complete: baseline.complete,
                diagnostics: baseline.diagnostics.clone(),
                facts: baseline.facts.len() as u64,
                inputs: baseline.inputs.len() as u64,
            };
            // Independently construct the established length-prefixed wire
            // format, including each absolute position in the trailing table.
            let mut expected = MAGIC.to_vec();
            let header = serde_json::to_vec(&header).unwrap();
            word(&mut expected, header.len() as u64).unwrap();
            expected.extend(header);
            let mut offsets = vec![];
            for (key, fact) in &baseline.facts {
                offsets.push(expected.len() as u64);
                let bytes = serde_json::to_vec(fact).unwrap();
                word(&mut expected, key.len() as u64).unwrap();
                word(&mut expected, bytes.len() as u64).unwrap();
                expected.extend(key.bytes());
                expected.extend(bytes);
            }
            for (key, value) in &baseline.inputs {
                word(&mut expected, key.len() as u64).unwrap();
                word(&mut expected, value.len() as u64).unwrap();
                expected.extend(key.bytes());
                expected.extend(value.bytes());
            }
            for offset in offsets {
                word(&mut expected, offset).unwrap();
            }
            let path = fixture.path(&format!("exact-{count}"));
            save(&baseline, &path, expected.len()).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), expected);
            let loaded = load(&path, expected.len()).unwrap().unwrap();
            let restored = loaded
                .stored
                .as_ref()
                .unwrap()
                .materialize(&loaded)
                .unwrap();
            assert_eq!(
                serde_json::to_value(&*restored).unwrap(),
                serde_json::to_value(&baseline).unwrap()
            );
            for limit in [0, 8, expected.len() - 1] {
                let rejected = fixture.path(&format!("rejected-{count}-{limit}"));
                assert!(save(&baseline, &rejected, limit).is_err());
                assert!(!rejected.exists());
            }
        }
    }

    #[test]
    fn addressed_record_encoding_is_single_pass_bounded_and_reuses_scratch() {
        struct Observed<'a> {
            visits: &'a std::cell::Cell<usize>,
            payload: &'a str,
        }
        impl Serialize for Observed<'_> {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                self.visits.set(self.visits.get() + 1);
                serializer.serialize_str(self.payload)
            }
        }
        for count in [1, 16, 64, 256] {
            let visits = std::cell::Cell::new(0);
            let payload = "日本語\n\"\\".repeat(count);
            let value = Observed {
                visits: &visits,
                payload: &payload,
            };
            let expected = serde_json::to_vec(&payload).unwrap();
            let mut bytes = Vec::new();
            for _ in 0..count {
                encode_record(&value, &mut bytes, expected.len()).unwrap();
                assert_eq!(bytes, expected);
            }
            assert_eq!(visits.get(), count);
            let capacity = bytes.capacity();
            encode_record(&"short", &mut bytes, expected.len()).unwrap();
            assert_eq!(bytes, b"\"short\"");
            assert_eq!(bytes.capacity(), capacity);
            assert!(encode_record(&value, &mut bytes, expected.len() - 1).is_err());
            assert!(bytes.len() < expected.len());
        }
    }

    #[test]
    fn addressed_differing_comparisons_match_eager_reports() {
        let fixture = Fixture::new();
        let before = sample("one", true);
        let after = sample("two", true);
        let loaded_before = stored(&fixture, "before", &before);
        let loaded_after = stored(&fixture, "after", &after);
        let expected = serde_json::to_value(before.compare(&after).unwrap()).unwrap();
        assert_eq!(expected["affected_callers"], json!(["f1"]));
        for (a, b) in [
            (&loaded_before, &after),
            (&before, &loaded_after),
            (&loaded_before, &loaded_after),
        ] {
            assert_eq!(
                serde_json::to_value(a.compare(b).unwrap()).unwrap(),
                expected
            );
        }
        let backing = loaded_before.stored.as_ref().unwrap();
        let first = backing.materialize(&loaded_before).unwrap();
        let second = backing.materialize(&loaded_before).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn addressed_equal_comparisons_keep_facts_unmaterialized() {
        let fixture = Fixture::new();
        let before = sample("one", true);
        let a = stored(&fixture, "a", &before);
        let b = stored(&fixture, "b", &before);
        for _ in 0..10 {
            let result = a.compare(&b).unwrap();
            assert!(result.complete);
            assert_eq!(result.public_api.unchanged_count, 2);
            assert_eq!(result.work.compared_symbols, 0);
            assert_eq!(result.work.index_nodes, 0);
        }
        for loaded in [&a, &b] {
            assert!(loaded.facts.is_empty());
            assert!(
                loaded
                    .stored
                    .as_ref()
                    .unwrap()
                    .state
                    .lock()
                    .unwrap()
                    .materialized
                    .is_none()
            );
        }
    }

    #[test]
    fn addressed_serde_resave_and_legacy_json_preserve_logical_fields() {
        let fixture = Fixture::new();
        let original = sample("one", true);
        let loaded = stored(&fixture, "addressed", &original);
        let logical = serde_json::to_value(&original).unwrap();
        assert_eq!(serde_json::to_value(&loaded).unwrap(), logical);
        loaded.save(&fixture.path("resaved")).unwrap();
        let resaved = Baseline::load(&fixture.path("resaved")).unwrap();
        assert_eq!(serde_json::to_value(&resaved).unwrap(), logical);
        std::fs::write(
            fixture.path("legacy.json"),
            serde_json::to_vec(&original).unwrap(),
        )
        .unwrap();
        let legacy = Baseline::load(&fixture.path("legacy.json")).unwrap();
        assert!(legacy.stored.is_none());
        assert_eq!(serde_json::to_value(&legacy).unwrap(), logical);
    }

    #[test]
    fn addressed_corrupt_digest_index_and_lengths_are_rejected() {
        let fixture = Fixture::new();
        let baseline = sample("one", true);
        baseline.save(&fixture.path("valid")).unwrap();
        let valid = std::fs::read(fixture.path("valid")).unwrap();
        let header_len = u64::from_le_bytes(valid[8..16].try_into().unwrap()) as usize;
        let record = 16 + header_len;
        for kind in [
            "digest",
            "index",
            "key-length",
            "value-length",
            "header-length",
            "trailing",
        ] {
            let mut bytes = valid.clone();
            match kind {
                "digest" => {
                    let at = bytes.windows(5).position(|w| w == b"\"one\"").unwrap();
                    bytes[at + 1..at + 4].copy_from_slice(b"two");
                }
                "index" => {
                    let at = bytes.len() - 16;
                    bytes[at..at + 8].copy_from_slice(&0u64.to_le_bytes());
                }
                "key-length" => bytes[record..record + 8].copy_from_slice(&u64::MAX.to_le_bytes()),
                "value-length" => {
                    bytes[record + 8..record + 16].copy_from_slice(&u64::MAX.to_le_bytes())
                }
                "header-length" => bytes[8..16].copy_from_slice(&u64::MAX.to_le_bytes()),
                "trailing" => bytes.push(0),
                _ => unreachable!(),
            }
            let path = fixture.path(kind);
            std::fs::write(&path, bytes).unwrap();
            assert!(Baseline::load(&path).is_err(), "accepted corrupt {kind}");
        }
    }

    #[test]
    fn addressed_valid_digest_does_not_admit_dangling_callees() {
        let fixture = Fixture::new();
        let mut baseline = sample("one", true);
        Arc::make_mut(baseline.facts.get_mut("f1").unwrap()).callees = vec!["missing".into()];
        baseline.revision = baseline.digest().unwrap();
        baseline.save(&fixture.path("dangling")).unwrap();
        assert!(
            Baseline::load(&fixture.path("dangling"))
                .unwrap_err()
                .to_string()
                .contains("dangling")
        );
    }

    #[test]
    fn addressed_mutated_backing_is_rejected_before_materialization() {
        let fixture = Fixture::new();
        let original = sample("one", true);
        let loaded = stored(&fixture, "active", &original);
        let replacement = sample("two", true);
        replacement.save(&fixture.path("replacement")).unwrap();
        // Mutate the same file, not just the pathname, after the verified open.
        std::fs::write(
            fixture.path("active"),
            std::fs::read(fixture.path("replacement")).unwrap(),
        )
        .unwrap();
        assert_eq!(loaded.compare(&loaded).unwrap().work.compared_symbols, 0);
        assert!(
            serde_json::to_value(&loaded)
                .unwrap_err()
                .to_string()
                .contains("changed after opening")
        );
        assert!(loaded.compare(&replacement).is_err());
    }

    #[test]
    fn addressed_incomplete_diagnostics_match_eager_comparisons() {
        let fixture = Fixture::new();
        let before = sample("one", false);
        let mut after = before.clone();
        after.diagnostics[0].message.push_str(" at another site");
        after.reindex().unwrap();
        after.revision = after.digest().unwrap();
        let a = stored(&fixture, "a", &before);
        let same = stored(&fixture, "same", &before);
        let b = stored(&fixture, "b", &after);
        assert_eq!(a.diagnostics(), before.diagnostics());
        for (left, right, expected) in [
            (&a, &same, before.compare(&before).unwrap()),
            (&a, &b, before.compare(&after).unwrap()),
        ] {
            let actual = left.compare(right).unwrap();
            // Equal stored revisions skip even the eager diagnostic-root visit.
            // Keep the semantic report exact and assert that optimization's work.
            assert!(actual.work.index_nodes <= expected.work.index_nodes);
            assert_eq!(actual.work.compared_symbols, expected.work.compared_symbols);
            assert_eq!(actual.work.caller_edges, expected.work.caller_edges);
            let mut actual = serde_json::to_value(actual).unwrap();
            let mut expected = serde_json::to_value(expected).unwrap();
            actual.as_object_mut().unwrap().remove("work");
            expected.as_object_mut().unwrap().remove("work");
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn addressed_manifest_checks_use_retained_input_inventory() {
        let fixture = Fixture::new();
        let baseline = sample("one", true);
        let loaded = stored(&fixture, "baseline", &baseline);
        std::fs::write(fixture.path("input.wi"), "two").unwrap();
        let mut manifest = EditManifest {
            schema_version: 1,
            baseline_revision: baseline.revision.clone(),
            complete: true,
            changes: vec![InputChange {
                path: "input.wi".into(),
                before: Some(hash("one")),
                after: Some(hash("two")),
            }],
        };
        manifest.check(&loaded, &fixture.0).unwrap();
        manifest.changes[0].before = Some(hash("incorrect"));
        assert!(manifest.check(&loaded, &fixture.0).is_err());
    }

    #[test]
    fn serde_decoded_differences_restore_indexes_callers_and_visibility() {
        let before = sample("one", true);
        let mut after = sample("two", true);
        Arc::make_mut(after.facts.get_mut("f0").unwrap())
            .effects
            .as_mut()
            .unwrap()
            .may = 4;
        after.reindex().unwrap();
        after.revision = after.digest().unwrap();
        let decoded_before: Baseline =
            serde_json::from_slice(&serde_json::to_vec(&before).unwrap()).unwrap();
        let decoded_after: Baseline =
            serde_json::from_slice(&serde_json::to_vec(&after).unwrap()).unwrap();
        let expected = serde_json::to_value(before.compare(&after).unwrap()).unwrap();
        let actual = serde_json::to_value(decoded_before.compare(&decoded_after).unwrap()).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(actual["affected_callers"], json!(["f1"]));
        assert_eq!(actual["effects"]["changed"].as_array().unwrap().len(), 1);
        assert_eq!(actual["public_api"]["unchanged_count"], 2);
    }

    #[test]
    fn compatibility_is_digest_bound_in_addressed_and_legacy_formats() {
        let fixture = Fixture::new();
        let original = sample("one", true);
        original.save(&fixture.path("addressed")).unwrap();
        let mut bytes = std::fs::read(fixture.path("addressed")).unwrap();
        let at = bytes.windows(6).position(|w| w == b"\"test\"").unwrap();
        bytes[at + 1] = b'b';
        std::fs::write(fixture.path("addressed"), bytes).unwrap();
        assert!(
            Baseline::load(&fixture.path("addressed"))
                .unwrap_err()
                .to_string()
                .contains("digest")
        );
        let mut logical = serde_json::to_value(&original).unwrap();
        logical["compatibility"] = json!("best");
        std::fs::write(
            fixture.path("legacy"),
            serde_json::to_vec(&logical).unwrap(),
        )
        .unwrap();
        assert!(
            Baseline::load(&fixture.path("legacy"))
                .unwrap_err()
                .to_string()
                .contains("digest")
        );
        // Deserialize remains an ordinary logical-data boundary, not artifact
        // compatibility validation. Public load enforces the stored digest.
        let decoded: Baseline = serde_json::from_value(logical).unwrap();
        assert_eq!(decoded.compatibility, "best");
        assert!(decoded.index.is_some());
    }
}
