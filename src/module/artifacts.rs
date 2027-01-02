//! Session-private backing for bodies. Global declaration shells retain source
//! coordinates and syntax identities, but no statements or initializer trees.
//! Desugaring can therefore compose default signatures without retaining their
//! bodies; a copied default shell refers to the same immutable body artifact.
use crate::id_collections::IdMap;
use crate::parser::ast::ExprKind;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};

use crate::diagnostics::FileId;
use crate::parser::ast::{Block, BodyId, Expr, Item, Program};
use crate::semantic::callable_slots::RawStore;
use crate::semantic::field_writes::{BodyRef, FieldWrites, RawFieldWrite, WriteContext};

#[cfg(test)]
#[path = "artifact_property_tests.rs"]
mod property_tests;

#[cfg(test)]
#[path = "artifact_failure_tests.rs"]
mod failure_tests;

#[derive(Clone, Copy)]
pub(crate) enum UnitKind {
    Ast,
    Checker,
    Declared,
    Lir,
}

#[derive(Debug, Default)]
struct UnitMetrics {
    live: [usize; 4],
    peak: [usize; 4],
}

pub(crate) struct LiveUnit<T> {
    value: T,
    _lease: UnitLease,
}
impl<T> LiveUnit<T> {
    pub(crate) fn into_inner(self) -> T {
        self.value
    }
}
impl<T> std::ops::Deref for LiveUnit<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}
impl<T> std::ops::DerefMut for LiveUnit<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}
pub(crate) struct UnitLease {
    metrics: Rc<RefCell<UnitMetrics>>,
    kind: UnitKind,
}
impl Drop for UnitLease {
    fn drop(&mut self) {
        self.metrics.borrow_mut().live[self.kind as usize] -= 1;
    }
}

pub(crate) type ParsedRecords = HashMap<FileId, (String, usize)>;

/// The program a source checker sees, and the evidence solved over it. A
/// retained check solves it again when an edit changes a source body.
#[derive(Debug)]
pub(crate) struct SourceArrays {
    /// Unit identities and declarations, in checking order.
    pub(crate) programs: Vec<(String, Program)>,
    pub(crate) evidence: Rc<crate::semantic::array_evidence::ArrayEvidence>,
}

#[derive(Debug)]
pub(crate) struct UnitArtifacts {
    pub(crate) store: Rc<ArtifactStore>,
    metrics: Rc<RefCell<UnitMetrics>>,
    blocks: HashMap<BodyId, usize>,
    /// Keyed by expression: a parsed initializer and its expanded copy share
    /// one body identity, so the body cannot tell their syntax apart.
    initializers: IdMap<crate::parser::ast::ExprId, usize>,
    /// Field writes of each offloaded body or initializer, recorded while its
    /// syntax is still resident.
    field_writes: HashMap<BodyId, HashSet<RawFieldWrite>>,
    array_methods: HashMap<BodyId, crate::semantic::array_method_effects::Raw>,
    /// Declarations before expansion and the evidence solved over them.
    pub(crate) source_arrays: Option<SourceArrays>,
    /// Function-value stores of each offloaded body or initializer, recorded
    /// with its field writes.
    callable_stores: HashMap<BodyId, HashSet<RawStore>>,
    sources: HashMap<FileId, usize>,
    pub(crate) templates: Option<HashMap<FileId, crate::compiler_db::resident::Templates>>,
    pub(crate) bodies: Rc<crate::compiler_db::ids::BodyIndex>,
    pub(crate) revision_enabled: bool,
    pub(crate) parsed: ParsedRecords,
    pub(crate) expanded: HashMap<FileId, usize>,
    // Reconciliation can split a shared expanded root into several retained
    // identities. Every alias must retain the declaring syntax owner.
    reconciled_bodies: HashMap<BodyId, Vec<BodyId>>,
    #[cfg(test)]
    owner_mapping_visits: std::cell::Cell<usize>,
    reconciled_initializers: IdMap<crate::parser::ast::ExprId, crate::parser::ast::ExprId>,
    pub(crate) previous_expanded: Option<(Rc<ArtifactStore>, HashMap<FileId, usize>)>,
    pub(crate) previous_parsed: Option<(Rc<ArtifactStore>, ParsedRecords)>,
    pub(crate) correspondence: crate::compiler_db::syntax::Correspondence,
    pub(crate) syntax_queries: Option<Rc<RefCell<crate::compiler_db::incremental::SyntaxQueries>>>,
    pub(crate) previous_modules: Vec<(super::UnitId, PathBuf)>,
    pub(crate) syntax_owners: HashMap<BodyId, (FileId, String)>,
    pub(crate) initializer_owners: IdMap<crate::parser::ast::ExprId, (FileId, String)>,
}

/// Shared session pack. Query handles can retain it independently of declaration
/// shells; the final owner closes the file and removes its private directory.
#[derive(Debug)]
pub(crate) struct ArtifactStore {
    symbols: crate::semantic::ids::SymbolInterner,
    directory: PathBuf,
    pack: RefCell<Option<ArtifactPack>>,
    entries: RefCell<Vec<(u64, u64)>>,
    read_windows: RefCell<ReadWindows>,
}

/// Read-ahead copies of flushed pack ranges, most recently used first. The
/// pack is append-only, so a filled range never goes stale; nearby small
/// records decode from memory without a seek/read pair each. A few windows let
/// a unit's records and a hot shared record (read once per unit) coexist.
#[derive(Debug, Default)]
struct ReadWindows {
    windows: Vec<ReadWindow>,
    /// Pack reads issued to fill windows, for deterministic I/O counts.
    #[cfg(test)]
    fills: usize,
}

#[derive(Debug, Default)]
struct ReadWindow {
    start: u64,
    bytes: Vec<u8>,
}

/// Small query records decode from memory; larger syntax artifacts stream.
const READ_WINDOW_BYTES: u64 = 64 * 1024;
/// Retained read scratch is at most `READ_WINDOWS * READ_WINDOW_BYTES`.
const READ_WINDOWS: usize = 4;
/// Keep appends buffered across a unit's many small declaration records.
const WRITE_BUFFER_BYTES: usize = 64 * 1024;

/// Appends and reads have independent file offsets. Keeping the writer alive
/// amortizes allocation and flushing across consecutive small query records.
#[derive(Debug)]
struct ArtifactPack {
    writer: BufWriter<File>,
    reader: File,
    written: u64,
}

/// Count bytes accepted by the buffered writer without flushing or seeking.
/// Failed serialization still advances the append offset for its partial data.
struct CountedWriter<'a> {
    writer: &'a mut BufWriter<File>,
    written: &'a mut u64,
}

impl Write for CountedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        failure_tests::before_write()?;
        let count = self.writer.write(bytes)?;
        *self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

impl ArtifactStore {
    /// Copy one immutable record without decoding it. Scratch remains bounded
    /// by the buffered I/O implementation, including for very large records.
    pub(crate) fn copy_record(&self, source: &Self, id: usize) -> Result<usize> {
        self.copy_record_inner(source, id)
            .map_err(|error| crate::diagnostics::storage::context(&self.directory, error))
    }

    fn copy_record_inner(&self, source: &Self, id: usize) -> Result<usize> {
        anyhow::ensure!(
            !std::ptr::eq(self, source),
            "cannot copy within the same artifact pack"
        );
        let &(start, length) = source
            .entries
            .borrow()
            .get(id)
            .context("missing compiler unit artifact")?;
        let mut old = source.pack.borrow_mut();
        let old = old.as_mut().expect("open artifact pack");
        let mut new = self.pack.borrow_mut();
        let new = new.as_mut().expect("open artifact pack");
        let target_start = new.written;
        let mut writer = CountedWriter {
            writer: &mut new.writer,
            written: &mut new.written,
        };
        let flushed = old.written - old.writer.buffer().len() as u64;
        if start >= flushed {
            writer.write_all(
                &old.writer.buffer()
                    [(start - flushed) as usize..(start + length - flushed) as usize],
            )?;
        } else {
            old.writer.flush().map_err(|error| {
                crate::diagnostics::storage::context(&source.directory, error.into())
            })?;
            old.reader.seek(SeekFrom::Start(start))?;
            let copied = std::io::copy(&mut (&mut old.reader).take(length), &mut writer)?;
            anyhow::ensure!(copied == length, "truncated compiler unit artifact");
        }
        let mut entries = self.entries.borrow_mut();
        let target = entries.len();
        entries.push((target_start, length));
        crate::query_stats::artifact_io(length, length);
        Ok(target)
    }

    pub(crate) fn write<T: Serialize>(&self, value: &T) -> Result<usize> {
        self.write_inner(value)
            .map_err(|error| crate::diagnostics::storage::context(&self.directory, error))
    }

    fn write_inner<T: Serialize>(&self, value: &T) -> Result<usize> {
        let mut borrowed = self.pack.borrow_mut();
        let pack = borrowed.as_mut().expect("open artifact pack");
        let start = pack.written;
        let mut writer = CountedWriter {
            writer: &mut pack.writer,
            written: &mut pack.written,
        };
        serde_json::to_writer(&mut writer, value).context("write compiler unit artifact")?;
        let end = pack.written;
        let mut entries = self.entries.borrow_mut();
        let id = entries.len();
        entries.push((start, end - start));
        crate::query_stats::artifact_io(0, end - start);
        #[cfg(test)]
        failure_tests::record_written();
        Ok(id)
    }

    /// Bytes written to the pack so far, for deterministic size measurements.
    pub(crate) fn written(&self) -> u64 {
        self.pack.borrow().as_ref().map_or(0, |pack| pack.written)
    }

    pub(crate) fn read<T: DeserializeOwned>(&self, id: usize) -> Result<T> {
        self.read_inner(id)
            .map_err(|error| crate::diagnostics::storage::context(&self.directory, error))
    }

    /// Optional consumers may decline records requiring streaming decode.
    /// Check the indexed size before allocating or reading any payload.
    pub(crate) fn read_small<T: DeserializeOwned>(&self, id: usize) -> Result<T> {
        anyhow::ensure!(
            self.entries
                .borrow()
                .get(id)
                .is_some_and(|&(_, len)| len <= READ_WINDOW_BYTES),
            "artifact requires streaming decode"
        );
        self.read(id)
    }

    fn read_inner<T: DeserializeOwned>(&self, id: usize) -> Result<T> {
        let _symbols = self.symbols.enter();
        let &(start, length) = self
            .entries
            .borrow()
            .get(id)
            .context("missing compiler unit artifact")?;
        crate::query_stats::artifact_io(length, 0);
        let end = start + length;
        let mut borrowed = self.pack.borrow_mut();
        let pack = borrowed.as_mut().expect("open artifact pack");
        // Records still in the append buffer decode in place: no flush, no I/O.
        let flushed = pack.written - pack.writer.buffer().len() as u64;
        if start >= flushed {
            let buffered =
                &pack.writer.buffer()[(start - flushed) as usize..(end - flushed) as usize];
            return serde_json::from_slice(buffered).context("decode compiler unit artifact");
        }
        if end > flushed {
            pack.writer
                .flush()
                .context("flush compiler unit artifacts")?;
        }
        let reader = &mut pack.reader;
        if length > READ_WINDOW_BYTES {
            reader.seek(SeekFrom::Start(start))?;
            return serde_json::from_reader(BufReader::new(reader.take(length)))
                .context("read compiler unit artifact");
        }
        let mut cache = self.read_windows.borrow_mut();
        let hit = cache.windows.iter().position(|window| {
            window.start <= start && end <= window.start + window.bytes.len() as u64
        });
        let index = match hit {
            Some(index) => index,
            None => {
                // Fill the aligned block holding the record, so reads that walk
                // back to a unit's earlier records hit too; a record crossing a
                // block boundary starts its own window. Windows never cover
                // bytes still in the writer (flushing cannot change them anyway).
                let offset = start % READ_WINDOW_BYTES;
                let fill_start = if offset + length <= READ_WINDOW_BYTES {
                    start - offset
                } else {
                    start
                };
                let available = (pack.written - pack.writer.buffer().len() as u64) - fill_start;
                let fill = READ_WINDOW_BYTES.min(available) as usize;
                let mut window = if cache.windows.len() < READ_WINDOWS {
                    ReadWindow::default()
                } else {
                    cache.windows.pop().expect("full window cache")
                };
                window.bytes.clear();
                if window.bytes.capacity() < fill {
                    window.bytes.reserve_exact(fill);
                }
                window.bytes.resize(fill, 0);
                window.start = fill_start;
                reader.seek(SeekFrom::Start(fill_start))?;
                reader
                    .read_exact(&mut window.bytes)
                    .context("read compiler unit artifact")?;
                cache.windows.push(window);
                #[cfg(test)]
                {
                    cache.fills += 1;
                }
                cache.windows.len() - 1
            }
        };
        // Keep most recently used first; eviction pops the last.
        cache.windows[..=index].rotate_right(1);
        let window = &cache.windows[0];
        let offset = (start - window.start) as usize;
        serde_json::from_slice(&window.bytes[offset..offset + length as usize])
            .context("decode compiler unit artifact")
    }
}

impl Drop for ArtifactStore {
    fn drop(&mut self) {
        self.pack.get_mut().take();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl std::ops::Deref for UnitArtifacts {
    type Target = ArtifactStore;
    fn deref(&self) -> &Self::Target {
        &self.store
    }
}

impl UnitArtifacts {
    pub(crate) fn body_index_mut(&mut self) -> &mut crate::compiler_db::ids::BodyIndex {
        Rc::get_mut(&mut self.bodies).expect("body inputs are frozen after CompilerDb creation")
    }

    pub(crate) fn new() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let directory = std::env::temp_dir().join(format!(
                "willow-units-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            match builder.create(&directory) {
                Ok(()) => {
                    // Own the directory before opening its pack, so an open
                    // failure follows the same cleanup path as every later error.
                    let mut store = ArtifactStore {
                        symbols: crate::semantic::ids::SymbolInterner::current(),
                        pack: RefCell::new(None),
                        directory,
                        entries: RefCell::default(),
                        read_windows: RefCell::default(),
                    };
                    let path = store.directory.join("artifacts.pack");
                    let writer = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .map_err(|error| {
                            crate::diagnostics::storage::context(&store.directory, error.into())
                        })?;
                    // try_clone shares a seek position on Unix; reopen instead.
                    let reader = File::open(&path).map_err(|error| {
                        crate::diagnostics::storage::context(&store.directory, error.into())
                    })?;
                    // Both handles are open for the pack's lifetime. Unlink
                    // now so a crashed owner cannot leave entire old projects
                    // behind. Windows defers deletion until the last close.
                    // Filesystems without open-file unlink keep Drop cleanup.
                    let _ = std::fs::remove_file(&path);
                    *store.pack.get_mut() = Some(ArtifactPack {
                        writer: BufWriter::with_capacity(WRITE_BUFFER_BYTES, writer),
                        reader,
                        written: 0,
                    });
                    let artifacts = Self {
                        store: Rc::new(store),
                        metrics: Rc::default(),
                        blocks: HashMap::new(),
                        initializers: Default::default(),
                        field_writes: HashMap::new(),
                        array_methods: HashMap::new(),
                        source_arrays: None,
                        callable_stores: HashMap::new(),
                        sources: HashMap::new(),
                        templates: None,
                        bodies: Default::default(),
                        revision_enabled: false,
                        parsed: HashMap::new(),
                        expanded: HashMap::new(),
                        reconciled_bodies: HashMap::new(),
                        #[cfg(test)]
                        owner_mapping_visits: std::cell::Cell::new(0),
                        reconciled_initializers: Default::default(),
                        previous_expanded: None,
                        previous_parsed: None,
                        correspondence: Default::default(),
                        syntax_queries: None,
                        previous_modules: Vec::new(),
                        syntax_owners: Default::default(),
                        initializer_owners: Default::default(),
                    };
                    return Ok(artifacts);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(crate::diagnostics::storage::context(
                        &directory,
                        error.into(),
                    ));
                }
            }
        }
    }

    /// A copy of a default method has a body of its own, but no syntax: only
    /// the interface's body was recorded. The copy has the same solver input.
    pub(crate) fn share_array_methods(&mut self, program: &Program) {
        for item in &program.items {
            let Item::Class(class) = item else { continue };
            for method in class.methods.iter().filter(|m| m.is_interface_default) {
                let id = method.body.id;
                if !self.array_methods.contains_key(&id)
                    && let Some(raw) = self.array_methods.get(&self.bodies.source_body(id))
                {
                    self.array_methods.insert(id, raw.clone());
                }
            }
        }
    }

    /// Solver inputs of every body in this revision. A retained check keeps
    /// them because an edit solves the whole program again.
    pub(crate) fn take_array_methods(
        &mut self,
    ) -> HashMap<BodyId, crate::semantic::array_method_effects::Raw> {
        std::mem::take(&mut self.array_methods)
    }

    /// A resident revision hydrates executable syntax from the immutable
    /// block and initializer offsets. The source, declaration, store and
    /// field-write indexes have already been transferred to their readers.
    /// A structural edit creates a fresh pack instead of reconciling this one.
    pub(crate) fn freeze_body_inputs(&mut self) {
        self.callable_stores = HashMap::new();
        self.field_writes = HashMap::new();
        self.array_methods = HashMap::new();
        self.source_arrays = None;
        self.sources = HashMap::new();
        self.parsed = HashMap::new();
        self.expanded = HashMap::new();
        self.reconciled_bodies = HashMap::new();
        self.reconciled_initializers = Default::default();
        self.previous_expanded = None;
        self.previous_parsed = None;
        self.correspondence = Default::default();
        self.previous_modules = Vec::new();
        self.syntax_owners = HashMap::new();
        self.initializer_owners = Default::default();
    }

    pub(crate) fn live(&self, kind: UnitKind) -> UnitLease {
        let mut metrics = self.metrics.borrow_mut();
        let slot = kind as usize;
        metrics.live[slot] += 1;
        metrics.peak[slot] = metrics.peak[slot].max(metrics.live[slot]);
        UnitLease {
            metrics: Rc::clone(&self.metrics),
            kind,
        }
    }

    pub(crate) fn track<T>(&self, kind: UnitKind, value: T) -> LiveUnit<T> {
        LiveUnit {
            value,
            _lease: self.live(kind),
        }
    }

    #[cfg(test)]
    pub(crate) fn peaks(&self) -> [usize; 4] {
        self.metrics.borrow().peak
    }

    pub(crate) fn cached_parse(&self, file: FileId, source: &str) -> Result<Option<Program>> {
        use sha2::{Digest, Sha256};
        let Some((store, records)) = &self.previous_parsed else {
            return Ok(None);
        };
        let fingerprint = format!("{:x}", crate::hex::Hex(&Sha256::digest(source.as_bytes())));
        records
            .get(&file)
            .filter(|(hash, _)| hash == &fingerprint)
            .map(|(_, record)| store.read(*record))
            .transpose()
    }

    /// Preserve identities across generic expansion as well as parsed syntax.
    /// Each expanded unit is reconciled once, before its executable trees spool.
    pub(crate) fn retain_expanded(&mut self, file: FileId, program: &mut Program) -> Result<()> {
        if !self.revision_enabled {
            return Ok(());
        }
        if let Some((store, records)) = &self.previous_expanded
            && let Some(record) = records.get(&file)
        {
            let old = store.read(*record)?;
            let before = expanded_roots(program);
            self.correspondence.reconcile(&old, program);
            let after = expanded_roots(program);
            let mut seen = HashSet::new();
            for (source, target) in before.0.into_iter().zip(after.0) {
                #[cfg(test)]
                self.owner_mapping_visits
                    .set(self.owner_mapping_visits.get() + 1);
                if seen.insert((source, target)) {
                    self.reconciled_bodies
                        .entry(source)
                        .or_default()
                        .push(target);
                }
            }
            self.reconciled_initializers
                .extend(before.1.into_iter().zip(after.1));
        }
        self.expanded.insert(file, self.store.write(program)?);
        Ok(())
    }

    pub(crate) fn retain_parse(
        &mut self,
        file: FileId,
        path: &std::path::Path,
        source: &str,
        program: &mut Program,
    ) -> Result<()> {
        use sha2::{Digest, Sha256};
        if let Some((store, records)) = &self.previous_parsed
            && let Some((_, record)) = records.get(&file)
        {
            let old = store.read(*record)?;
            self.correspondence.reconcile(&old, program);
        }
        if let Some(queries) = &self.syntax_queries
            && let Some((old, new)) = queries.borrow_mut().take_token_pairs(path)
        {
            self.correspondence.map_tokens(&old, &new);
        }
        let fingerprint = format!("{:x}", crate::hex::Hex(&Sha256::digest(source.as_bytes())));
        for item in &program.items {
            match item {
                Item::Effect(_) => {}
                Item::Function(f) => {
                    self.syntax_owners
                        .insert(f.body.id, (file, format!("Function:{}", f.name)));
                }
                Item::Class(c) => {
                    for m in &c.methods {
                        self.syntax_owners.insert(
                            m.body.id,
                            (file, format!("Class:{}/methods:{}", c.name, m.name)),
                        );
                    }
                    for (i, constructor) in c.constructors.iter().enumerate() {
                        self.syntax_owners.insert(
                            constructor.body.id,
                            (file, format!("Class:{}/constructors:{i}", c.name)),
                        );
                    }
                    for field in &c.fields {
                        if let Some(expr) = &field.initializer {
                            self.initializer_owners.insert(
                                expr.id(),
                                (file, format!("Class:{}/fields:{}", c.name, field.name)),
                            );
                        }
                    }
                }
                Item::Interface(interface) => {
                    for method in &interface.methods {
                        if let Some(body) = &method.default_body {
                            self.syntax_owners.insert(
                                body.id,
                                (
                                    file,
                                    format!("Interface:{}/methods:{}", interface.name, method.name),
                                ),
                            );
                        }
                    }
                }
                Item::Enum(_) => {}
            }
        }
        let record = self.write(program)?;
        self.parsed.insert(file, (fingerprint, record));
        Ok(())
    }

    /// Generic expansion renumbers every body and expression, and instances
    /// copy their template's. Bind each fresh id to the source syntax its
    /// original (or its template's) id was parsed with. Linear in the owner
    /// tables plus the recorded instance origins.
    pub(crate) fn inherit_generated_owners(
        &mut self,
        fresh: &crate::semantic::type_checker::generics::FreshIds,
        origins: &crate::semantic::type_checker::generics::GeneratedOrigins,
    ) {
        if self.syntax_owners.is_empty() && self.initializer_owners.is_empty() {
            return;
        }
        let renumbered = fresh.bodies();
        let generated = origins
            .bodies
            .iter()
            .map(|(instance, template)| (template, instance));
        let bodies: Vec<_> = renumbered
            .iter()
            .chain(generated)
            .filter_map(|(source, fresh)| {
                #[cfg(test)]
                self.owner_mapping_visits
                    .set(self.owner_mapping_visits.get() + 1);
                // Expansion renumbers an instance once more after creation.
                let fresh = renumbered.get(fresh).unwrap_or(fresh);
                Some((
                    self.reconciled_bodies
                        .get(fresh)
                        .map_or(std::slice::from_ref(fresh), Vec::as_slice),
                    self.syntax_owners.get(source)?,
                ))
            })
            .flat_map(|(bodies, owner)| {
                bodies.iter().map(|body| {
                    #[cfg(test)]
                    self.owner_mapping_visits
                        .set(self.owner_mapping_visits.get() + 1);
                    (*body, owner.clone())
                })
            })
            .collect();
        self.syntax_owners.extend(bodies);
        // A renumbered initializer keeps its StaticId; only an instance's
        // initializer needs its template's owner.
        let renumbered = fresh.expressions();
        let initializers: Vec<_> = origins
            .initializers
            .iter()
            .filter_map(|(instance, template)| {
                let owner = self.initializer_owners.get(template)?;
                let fresh = renumbered.get(instance).unwrap_or(instance);
                Some((
                    *self.reconciled_initializers.get(fresh).unwrap_or(fresh),
                    owner.clone(),
                ))
            })
            .collect();
        self.initializer_owners.extend(initializers);
    }

    pub(crate) fn snapshot_source(&mut self, id: FileId, source: &str) -> Result<()> {
        if !self.sources.contains_key(&id) {
            let artifact = self.write(&source)?;
            self.sources.insert(id, artifact);
        }
        Ok(())
    }

    pub(crate) fn source(&self, id: FileId) -> Result<String> {
        let record = self
            .sources
            .get(&id)
            .context("missing source snapshot")
            .map_err(|error| crate::diagnostics::storage::context(&self.directory, error))?;
        self.read(*record)
    }

    fn offload_block(
        &mut self,
        block: &mut Block,
        context: WriteContext<'_>,
        params: &[crate::parser::ast::Param],
        type_params: &[String],
    ) -> Result<()> {
        if !self.blocks.contains_key(&block.id) {
            self.array_methods.insert(
                block.id,
                crate::semantic::array_method_effects::Raw::collect(block),
            );
            let id = self.write(block)?;
            self.blocks.insert(block.id, id);
            self.field_writes.insert(
                block.id,
                BodyRef::Block(block).collect_with_bindings(context, params, type_params),
            );
        }
        block.stmts = Vec::new();
        Ok(())
    }

    /// All body-bearing top-level slots, including default methods and static
    /// initializers. Nested syntax is serialized with its owning slot.
    pub(crate) fn offload(&mut self, program: &mut Program) -> Result<()> {
        let _live = self.live(UnitKind::Ast);
        self.body_index_mut().register_program(program);
        // Record stores of every body still resident, while its syntax is.
        crate::semantic::callable_slots::for_each_body(
            program,
            |body, context, params, type_params| {
                let key = match &body {
                    BodyRef::Block(block) if !self.blocks.contains_key(&block.id) => block.id,
                    BodyRef::Initializer(expr) if !self.initializers.contains_key(&expr.id()) => {
                        self.bodies
                            .initializer_body(expr.id())
                            .expect("indexed initializer")
                    }
                    _ => return,
                };
                self.callable_stores
                    .insert(key, body.collect_stores(context, params, type_params));
            },
        );
        for item in &mut program.items {
            match item {
                Item::Effect(_) => {}
                Item::Function(function) => self.offload_block(
                    &mut function.body,
                    WriteContext::Free,
                    &function.params,
                    &function.type_params,
                )?,
                Item::Class(class) => {
                    for method in &mut class.methods {
                        self.offload_block(
                            &mut method.body,
                            WriteContext::Method(&class.name),
                            &method.params,
                            &class.type_params,
                        )?;
                    }
                    for constructor in &mut class.constructors {
                        self.offload_block(
                            &mut constructor.body,
                            WriteContext::Constructor(&class.name),
                            &constructor.params,
                            &class.type_params,
                        )?;
                    }
                    for field in &mut class.fields {
                        // Declaration consumers must retain this fact after the
                        // initializer is replaced by its body-artifact placeholder.
                        field.static_constant = field.is_static_constant();
                        if let Some(expr) = &mut field.initializer {
                            let id = self
                                .bodies
                                .initializer_body(expr.id())
                                .expect("indexed initializer");
                            if !self.initializers.contains_key(&expr.id()) {
                                let artifact = self.write(expr)?;
                                self.initializers.insert(expr.id(), artifact);
                                self.field_writes.insert(
                                    id,
                                    BodyRef::Initializer(expr).collect_with_bindings(
                                        WriteContext::Free,
                                        &[],
                                        &class.type_params,
                                    ),
                                );
                            }
                            *expr = Expr {
                                kind: ExprKind::Bool { value: false },
                                span: expr.span(),
                                id: expr.id(),
                            };
                        }
                    }
                }
                Item::Interface(interface) => {
                    for method in &mut interface.methods {
                        if let Some(body) = &mut method.default_body {
                            self.offload_block(
                                body,
                                WriteContext::Free,
                                &method.params,
                                &interface.type_params,
                            )?;
                        }
                    }
                }
                Item::Enum(_) => {}
            }
        }
        Ok(())
    }

    /// Whole-program field-write summary of the live unit shells. Each body's
    /// writes were recorded once when it was offloaded, so this reads no body
    /// artifact. A body that was never offloaded is still resident and is
    /// walked directly.
    pub(crate) fn field_writes<'a>(
        &self,
        programs: impl IntoIterator<Item = (&'a str, &'a Program)> + Clone,
        dependencies: &'a crate::compiler_db::dependencies::ModuleDependencies,
        index: Option<&mut crate::semantic::field_writes::Resolution>,
    ) -> FieldWrites {
        let mut writes: Vec<&RawFieldWrite> = Vec::new();
        let mut resident = Vec::new();
        for (_, program) in programs.clone() {
            crate::semantic::field_writes::for_each_body(
                program,
                |body, context, params, type_params| {
                    let key = match &body {
                        BodyRef::Block(block) => Some(self.bodies.source_body(block.id)),
                        BodyRef::Initializer(expr) => self.bodies.initializer_body(expr.id()),
                    };
                    match key.and_then(|key| self.field_writes.get(&key)) {
                        Some(recorded) => writes.extend(recorded),
                        None => resident.extend(body.collect_with_bindings(
                            context,
                            params,
                            type_params,
                        )),
                    }
                },
            );
        }
        let inventory: Vec<_> = programs.clone().into_iter().collect();
        let result = FieldWrites::resolve_with_index(
            programs,
            Some(dependencies),
            writes.into_iter().chain(&resident),
            index,
        );
        result.set_arrays(Rc::new(
            crate::semantic::array_evidence::ArrayEvidence::new(
                crate::semantic::array_method_effects::solve_with_dependencies(
                    &inventory,
                    &self.array_methods,
                    Some(dependencies),
                ),
            ),
        ));
        result
    }

    /// Every function-value store of the live unit shells: recorded facts of
    /// offloaded bodies, and a direct walk of bodies that are still resident.
    pub(crate) fn callable_stores<'a>(
        &self,
        programs: impl IntoIterator<Item = &'a Program>,
    ) -> Vec<RawStore> {
        let mut stores = Vec::new();
        for program in programs {
            crate::semantic::callable_slots::for_each_body(
                program,
                |body, context, params, type_params| {
                    let key = match &body {
                        BodyRef::Block(block) => Some(self.bodies.source_body(block.id)),
                        BodyRef::Initializer(expr) => self.bodies.initializer_body(expr.id()),
                    };
                    match key.and_then(|key| self.callable_stores.get(&key)) {
                        Some(recorded) => stores.extend(recorded.iter().cloned()),
                        None => stores.extend(body.collect_stores(context, params, type_params)),
                    }
                },
            );
        }
        stores
    }

    fn block_record(&self, id: BodyId) -> Result<usize> {
        self.blocks
            .get(&self.bodies.source_body(id))
            .copied()
            .context("missing body artifact")
    }

    pub(crate) fn small_block(&self, id: BodyId) -> Result<Block> {
        let mut block: Block = self.read_small(self.block_record(id)?)?;
        block.id = id;
        Ok(block)
    }

    pub(crate) fn hydrate(&self, summary: &Program, file: FileId) -> Result<LiveUnit<Program>> {
        crate::query_stats::hydrate(file);
        let mut program = summary.clone();
        let hydrate_block = |block: &mut Block| -> Result<()> {
            let id = block.id;
            *block = self.read(self.block_record(id)?)?;
            block.id = id;
            Ok(())
        };
        for item in &mut program.items {
            match item {
                Item::Effect(_) => {}
                Item::Function(function) => hydrate_block(&mut function.body)?,
                Item::Class(class) => {
                    for method in &mut class.methods {
                        hydrate_block(&mut method.body)?;
                    }
                    for constructor in &mut class.constructors {
                        hydrate_block(&mut constructor.body)?;
                    }
                    for field in &mut class.fields {
                        if let Some(expr) = &mut field.initializer {
                            *expr = self.read(
                                *self
                                    .initializers
                                    .get(&expr.id())
                                    .context("missing initializer artifact")?,
                            )?;
                        }
                    }
                }
                Item::Interface(interface) => {
                    for method in &mut interface.methods {
                        if let Some(body) = &mut method.default_body {
                            hydrate_block(body)?;
                        }
                    }
                }
                Item::Enum(_) => {}
            }
        }
        Ok(self.track(UnitKind::Ast, program))
    }
}

impl Drop for UnitArtifacts {
    fn drop(&mut self) {
        crate::query_stats::peaks(self.metrics.borrow().peak);
        if *crate::diagnostic_settings::UNIT_MEMORY_LOG {
            let peak = self.metrics.borrow().peak;
            eprintln!(
                "[unit-memory] peak_ast={} peak_checker={} peak_declared={} peak_lir={}",
                peak[0], peak[1], peak[2], peak[3]
            );
        }
    }
}

fn expanded_roots(program: &Program) -> (Vec<BodyId>, Vec<crate::parser::ast::ExprId>) {
    let mut bodies = Vec::new();
    let mut initializers = Vec::new();
    for item in &program.items {
        match item {
            Item::Effect(_) => {}
            Item::Function(f) => bodies.push(f.body.id),
            Item::Class(c) => {
                bodies.extend(c.methods.iter().map(|m| m.body.id));
                bodies.extend(c.constructors.iter().map(|c| c.body.id));
                initializers.extend(
                    c.fields
                        .iter()
                        .filter_map(|f| f.initializer.as_ref().map(Expr::id)),
                );
            }
            Item::Interface(i) => bodies.extend(
                i.methods
                    .iter()
                    .filter_map(|m| m.default_body.as_ref().map(|b| b.id)),
            ),
            Item::Enum(_) => {}
        }
    }
    (bodies, initializers)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn record_copy_preserves_buffered_flushed_and_large_records() {
        for prefix in [0, WRITE_BUFFER_BYTES - 16] {
            for length in [0, 64, WRITE_BUFFER_BYTES, WRITE_BUFFER_BYTES * 2] {
                for flush in [false, true] {
                    let old = UnitArtifacts::new().unwrap();
                    let new = UnitArtifacts::new().unwrap();
                    old.store.write(&"p".repeat(prefix)).unwrap();
                    let value = format!("{}\"\\\n日本語", "x".repeat(length));
                    let id = old.store.write(&value).unwrap();
                    if flush {
                        old.store
                            .pack
                            .borrow_mut()
                            .as_mut()
                            .unwrap()
                            .writer
                            .flush()
                            .unwrap();
                    }
                    let before = new.store.written();
                    let copied = new.store.copy_record(&old.store, id).unwrap();
                    assert_eq!(
                        new.store.written() - before,
                        serde_json::to_vec(&value).unwrap().len() as u64
                    );
                    assert_eq!(new.store.read::<String>(copied).unwrap(), value);
                    assert_eq!(old.store.read::<String>(id).unwrap(), value);
                    // A reader seek must not move either writer's append position.
                    let later = old.store.write(&"later").unwrap();
                    assert_eq!(old.store.read::<String>(later).unwrap(), "later");
                    let later = new.store.write(&"new later").unwrap();
                    assert_eq!(new.store.read::<String>(later).unwrap(), "new later");
                    let bytes = new.store.written();
                    assert!(new.store.copy_record(&old.store, usize::MAX).is_err());
                    assert!(new.store.copy_record(&new.store, copied).is_err());
                    assert_eq!(new.store.written(), bytes);
                }
            }
        }
    }

    fn parse(source: &str, file: FileId) -> Program {
        let tokens = crate::lexer::Lexer::with_file_id(source, file)
            .tokenize()
            .unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}: {source}");
        program
    }

    #[test]
    fn body_artifact_roundtrips_twenty_four_syntax_perspectives() {
        // Explicit perspectives cover every owning top-level slot and the
        // expression/statement crossings relevant to checker-table identity.
        let cases = [
            ("empty function", "fn f() {}"),
            ("scalar return", "fn f() -> i64 { return 4; }"),
            ("binary and unary", "fn f() { let x = -(1 + 2) * 3; }"),
            ("local mutation", "fn f() { let mut x = 1; x = 2; }"),
            (
                "if else",
                "fn f() { if true { println(1); } else { println(2); } }",
            ),
            (
                "while break continue",
                "fn f() { while true { if false { break; } continue; } }",
            ),
            ("for range", "fn f() { for x in 0..3 { println(x); } }"),
            ("defer call", "fn f() { defer println(1); }"),
            ("defer block", "fn f() { defer { println(1); } }"),
            (
                "array literal index",
                "fn f() { let a = [1, 2]; println(a[0]); }",
            ),
            (
                "array assignment",
                "fn f() { let mut a = [1, 2]; a[0] = 3; }",
            ),
            ("lambda expression", "fn f() { let x = |n: i64| n + 1; }"),
            (
                "lambda block",
                "fn f() { let x = |n: i64| { return n + 1; }; }",
            ),
            (
                "nested lambda",
                "fn f() { let x = |n: i64| { let y = |m: i64| m + n; return y(2); }; }",
            ),
            (
                "method body",
                "class C { pub fn value(self) -> i64 { return 4; } }",
            ),
            (
                "constructor body",
                "class C { x: i64; pub init(self, x: i64) { self.x = x; } }",
            ),
            (
                "static initializer",
                "class C { pub static x: i64 = 1 + 2; }",
            ),
            (
                "static callable initializer",
                "class C { pub static x: i64 = add(1, 2); }",
            ),
            (
                "static method",
                "class C { pub static fn x() -> i64 { return 3; } }",
            ),
            (
                "interface default",
                "interface I { fn x(self) -> i64 { return 3; } }",
            ),
            ("required interface", "interface I { fn x(self) -> i64; }"),
            (
                "spawn and join",
                "fn f() { let task = spawn run(); task.join(); }",
            ),
            (
                "object and receiver call",
                "fn f() { let c = new C(3); println(c.value()); }",
            ),
            (
                "match expression",
                "fn f() { let x = match true { true => 1, false => 2 }; }",
            ),
        ];
        for (name, source) in cases {
            let mut program = parse(source, FileId(9));
            let expected = serde_json::to_vec(&program).unwrap();
            let mut artifacts = UnitArtifacts::new().unwrap();
            artifacts.offload(&mut program).unwrap();
            let restored = artifacts.hydrate(&program, FileId(9)).unwrap();
            assert_eq!(serde_json::to_vec(&*restored).unwrap(), expected, "{name}");
        }
    }

    #[test]
    fn source_snapshots_ignore_later_input_changes() {
        let mut artifacts = UnitArtifacts::new().unwrap();
        artifacts.snapshot_source(FileId(2), "original").unwrap();
        artifacts.snapshot_source(FileId(2), "changed").unwrap();
        assert_eq!(artifacts.source(FileId(2)).unwrap(), "original");
    }

    #[test]
    fn shared_store_survives_shells_and_cleans_up_after_last_owner() {
        let artifacts = UnitArtifacts::new().unwrap();
        let directory = artifacts.directory.clone();
        let payload = artifacts.write(&"retained source").unwrap();
        let store = Rc::clone(&artifacts.store);
        drop(artifacts);
        assert!(directory.exists());
        assert_eq!(store.read::<String>(payload).unwrap(), "retained source");
        let later = store.write(&vec![1, 2, 3]).unwrap();
        assert_eq!(store.read::<Vec<u32>>(later).unwrap(), [1, 2, 3]);
        let final_owner = Rc::clone(&store);
        drop(store);
        assert!(directory.exists());
        assert_eq!(
            final_owner.read::<String>(payload).unwrap(),
            "retained source"
        );
        drop(final_owner);
        assert!(!directory.exists());
    }

    #[test]
    fn artifact_directory_is_removed_on_success_and_error() {
        let directory;
        {
            let artifacts = UnitArtifacts::new().unwrap();
            directory = artifacts.directory.clone();
            artifacts.write(&"payload").unwrap();
            assert!(artifacts.read::<String>(999).is_err());
            assert!(directory.exists());
        }
        assert!(!directory.exists());
    }

    #[test]
    fn current_ast_peak_is_independent_of_module_count() {
        for count in [1, 16, 128] {
            let mut artifacts = UnitArtifacts::new().unwrap();
            let mut summaries = Vec::new();
            for index in 0..count {
                let mut program = parse("fn body() -> i64 { return 40 + 2; }", FileId(index));
                artifacts.offload(&mut program).unwrap();
                summaries.push(program);
            }
            for (index, summary) in summaries.iter().enumerate() {
                let restored = artifacts.hydrate(summary, FileId(index as u32)).unwrap();
                assert!(!restored.items.is_empty());
            }
            assert_eq!(artifacts.peaks(), [1, 0, 0, 0]);
        }
    }

    #[test]
    fn spooled_resolver_handles_a_thousand_imports_on_one_mib_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut artifacts = UnitArtifacts::new().unwrap();
                let root = artifacts.directory.clone();
                for index in 0..1024 {
                    let source = if index == 1023 {
                        "fn body() {}".to_string()
                    } else {
                        format!("import unit{}; fn body() {{}}", index + 1)
                    };
                    std::fs::write(root.join(format!("unit{index}.wi")), source).unwrap();
                }
                let mut entry = parse("import unit0; fn main() {}", FileId::ENTRY);
                artifacts.offload(&mut entry).unwrap();
                let resolution =
                    crate::module::resolver::resolve_imports_spooled(&entry, &root, artifacts);
                assert!(
                    resolution.diagnostics.is_empty(),
                    "{:?}",
                    resolution.diagnostics
                );
                // The imported units plus the bundled standard unit.
                assert_eq!(resolution.graph.files.len(), 1025);
                assert_eq!(
                    resolution.graph.artifacts.as_ref().unwrap().peaks(),
                    [1, 0, 0, 0]
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn expanded_aliases_keep_declaring_owners_with_linear_work() {
        for count in [1, 8, 64] {
            for depth in [0, 1, 8] {
                for reverse in [false, true] {
                    let mut body = "println(1);".to_string();
                    for _ in 0..depth {
                        body = format!("let f=|x:i64| {{ {body} }}; f(1);");
                    }
                    let mut old = parse(
                        &format!(
                            "interface I {{ fn f(self) {{ {body} }} }} class C {{ pub fn f(self) {{}} }} fn unrelated() {{}}"
                        ),
                        FileId::ENTRY,
                    );
                    let Item::Interface(i) = &old.items[0] else {
                        panic!()
                    };
                    let defining = i.methods[0].default_body.as_ref().unwrap().clone();
                    let Item::Class(template) = old.items.remove(1) else {
                        panic!()
                    };
                    for n in 0..count {
                        let mut c = template.clone();
                        c.name = format!("C{n}");
                        c.methods[0].body = defining.clone();
                        c.methods[0].body.id = BodyId::fresh();
                        c.methods[0].is_default_injected = true;
                        old.items.push(Item::Class(c));
                    }
                    let mut new = old.clone();
                    let fresh = crate::semantic::type_checker::generics::substitute_item(
                        &mut new.items[0],
                        &HashMap::new(),
                    );
                    let Item::Interface(i) = &new.items[0] else {
                        panic!()
                    };
                    let expanded = i.methods[0].default_body.as_ref().unwrap().clone();
                    for item in &mut new.items {
                        if let Item::Class(c) = item {
                            c.methods[0].body = expanded.clone();
                        }
                    }
                    let mut extra = template.clone();
                    extra.name = "E".into();
                    extra.methods[0].body = expanded;
                    extra.methods[0].is_default_injected = true;
                    new.items.push(Item::Class(extra));
                    if reverse {
                        old.items.reverse();
                        new.items.reverse();
                    }
                    let before = crate::compiler_db::syntax::semantic(&new);
                    let previous = UnitArtifacts::new().unwrap();
                    let record = previous.write(&old).unwrap();
                    let mut artifacts = UnitArtifacts::new().unwrap();
                    artifacts.revision_enabled = true;
                    artifacts.previous_expanded = Some((
                        previous.store.clone(),
                        HashMap::from([(FileId::ENTRY, record)]),
                    ));
                    let owner = (FileId::ENTRY, "Interface:I/methods:f".to_string());
                    artifacts.syntax_owners.insert(defining.id, owner.clone());
                    artifacts.retain_expanded(FileId::ENTRY, &mut new).unwrap();
                    artifacts.inherit_generated_owners(&fresh, &Default::default());
                    assert_eq!(crate::compiler_db::syntax::semantic(&new), before);
                    for item in &new.items {
                        let body = match item {
                            Item::Class(c) => Some(&c.methods[0].body),
                            Item::Interface(i) => i.methods[0].default_body.as_ref(),
                            _ => None,
                        };
                        if let Some(body) = body {
                            assert_eq!(artifacts.syntax_owners.get(&body.id), Some(&owner));
                        }
                    }
                    let retained: usize = artifacts.reconciled_bodies.values().map(Vec::len).sum();
                    assert_eq!(retained, count + 3);
                    let visits = artifacts.owner_mapping_visits.get();
                    assert!(visits <= 3 * (count + depth + 3), "{visits}");
                    eprintln!(
                        "owner-mapping copies={count} depth={depth} reverse={reverse} visits={visits} retained={retained}"
                    );
                }
            }
        }
    }

    #[test]
    fn default_injection_copies_body_reference_and_restores_original_identity() {
        let mut artifacts = UnitArtifacts::new().unwrap();
        let mut dependency = parse(
            "pub interface I { fn answer(self) -> i64 { return 42; } }",
            FileId(1),
        );
        let mut entry = parse(
            "import base; class C implements base::I {} fn main() {}",
            FileId::ENTRY,
        );
        artifacts.offload(&mut dependency).unwrap();
        artifacts.offload(&mut entry).unwrap();
        let mut modules = vec![crate::module::ResolvedModule {
            package: crate::package::PackageId(0),
            symbol_module: None,
            symbol_namespace: None,
            id: crate::module::ModuleId(0),
            name: "base".into(),
            canonical_path: "base".into(),
            path: PathBuf::from("base.wi"),
            source: String::new(),
            program: dependency,
        }];
        let result = crate::desugar::DesugarPass::run(&mut entry, &mut modules);
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let class = entry
            .items
            .iter()
            .find_map(|item| {
                if let Item::Class(c) = item {
                    Some(c)
                } else {
                    None
                }
            })
            .unwrap();
        assert!(class.methods[0].body.stmts.is_empty());
        let restored = artifacts.hydrate(&entry, FileId::ENTRY).unwrap();
        let class = restored
            .items
            .iter()
            .find_map(|item| {
                if let Item::Class(c) = item {
                    Some(c)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(class.methods[0].body.stmts.len(), 1);
        assert_eq!(class.methods[0].body.span.file_id, FileId(1));
    }
}
