//! Bounded source structure projected from a single compiler query session.
use super::{direct::DirectSession, symbols::Symbol};
use crate::ai::SymbolKind;
use crate::qualified_name::QualifiedName;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, Write},
    path::Path,
};

pub const HARD_LIMIT: usize = 1024 * 1024;
pub const KINDS: &[&str] = &[
    "function",
    "const",
    "class",
    "interface",
    "enum",
    "field",
    "static-field",
    "method",
    "constructor",
    "variant",
];
#[derive(Clone, Serialize)]
pub struct Entry {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_default: bool,
    pub name: String,
    pub kind: SymbolKind,
    pub selector: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_async: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<String>,
    /// Interface bounds of `type_params`, one `T: A + B` entry per bounded
    /// parameter.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bounds: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extends: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub implements: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_display: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_count: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<Entry>,
}
#[derive(Default, Clone, Serialize)]
pub struct Counts {
    pub files: usize,
    pub top_level_symbols: usize,
    pub members: usize,
    pub hidden_members: usize,
    pub kinds: BTreeMap<SymbolKind, usize>,
}
#[derive(Clone, Serialize)]
pub struct File {
    pub path: String,
    pub module: String,
    pub symbols: Vec<Entry>,
    pub counts: Counts,
}
#[derive(Serialize)]
pub struct Overview {
    pub schema: u32,
    pub kind: &'static str,
    pub status: &'static str,
    pub target: String,
    pub requested_depth: u8,
    pub effective_depth: Option<u8>,
    pub truncated: bool,
    pub fallback: &'static str,
    pub max_chars: usize,
    pub files: Vec<File>,
    pub counts: Counts,
    pub root_errors: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'static str>,
    #[serde(skip)]
    pub symbol_visits: usize,
}
/// One immutable declaration projection per checked revision. It contains no
/// request options, truncated results, serialized output, or query history.
pub(super) struct Index {
    files: Vec<File>,
    symbol_visits: usize,
}
fn project_source_paths(session: &DirectSession) -> impl Iterator<Item = &String> {
    let snapshot = session.snapshot();
    let root_package = snapshot
        .semantic
        .modules
        .first()
        .map(|module| &module.identity.package);
    let project_paths: HashSet<_> = snapshot
        .semantic
        .modules
        .iter()
        .filter(|module| Some(&module.identity.package) == root_package)
        .map(|module| module.path.as_str())
        .collect();
    snapshot
        .sources
        .keys()
        .filter(move |path| root_package.is_none() || project_paths.contains(path.as_str()))
}
impl Index {
    fn build(session: &DirectSession) -> Self {
        let mut full = Overview::project_uncached(
            session,
            Path::new(session.workspace()),
            1,
            HARD_LIMIT,
            None,
            true,
            true,
        );
        // Keep filesystem identity separate from display spelling, including
        // Windows verbatim paths and literal backslashes in Unix filenames.
        // Cached File.path is raw; only request projection renders its spelling.
        for (file, path) in full.files.iter_mut().zip(project_source_paths(session)) {
            file.path.clone_from(path);
        }
        Self {
            files: full.files,
            symbol_visits: full.symbol_visits,
        }
    }
}
impl Entry {
    fn header(&self) -> Self {
        Self {
            is_default: self.is_default,
            name: self.name.clone(),
            kind: self.kind.clone(),
            selector: self.selector.clone(),
            is_async: self.is_async,
            type_params: self.type_params.clone(),
            bounds: self.bounds.clone(),
            extends: self.extends.clone(),
            implements: self.implements.clone(),
            type_display: self.type_display.clone(),
            member_count: self.member_count,
            members: Vec::new(),
        }
    }
}
impl Overview {
    pub fn empty(target: String, depth: u8, max_chars: usize, errors: usize) -> Self {
        Self {
            schema: 1,
            kind: "overview",
            status: if errors == 0 { "ok" } else { "incomplete" },
            target,
            requested_depth: depth,
            effective_depth: Some(depth),
            truncated: false,
            fallback: "none",
            max_chars,
            files: Vec::new(),
            counts: Counts::default(),
            root_errors: errors,
            hint: (errors > 0).then_some("Run willow check for diagnostics."),
            symbol_visits: 0,
        }
    }
    pub fn project(
        session: &DirectSession,
        target: &Path,
        depth: u8,
        max_chars: usize,
        kind: Option<&str>,
        absolute: bool,
    ) -> Self {
        let fresh = session.overview.get().is_none();
        let index = session.overview.get_or_init(|| Index::build(session));
        let display = |path: &Path| {
            let path = if absolute {
                path
            } else {
                path.strip_prefix(session.workspace()).unwrap_or(path)
            };
            if path.as_os_str().is_empty() {
                ".".into()
            } else {
                path.to_string_lossy().replace('\\', "/")
            }
        };
        let mut output = Self::empty(display(target), depth, max_chars, 0);
        if fresh {
            output.symbol_visits = index.symbol_visits;
        }
        let directory = target.is_dir();
        let kind = kind.map(SymbolKind::from);
        for source in &index.files {
            let path = Path::new(&source.path);
            if if directory {
                !path.starts_with(target)
            } else {
                path != target
            } {
                continue;
            }
            let mut file = File {
                path: display(path),
                module: source.module.clone(),
                symbols: Vec::new(),
                counts: Counts::default(),
            };
            if kind.is_none() {
                file.counts = source.counts.clone();
                output.symbol_visits += source.counts.top_level_symbols;
                file.symbols = if depth == 1 {
                    output.symbol_visits += source.counts.members;
                    source.symbols.clone()
                } else {
                    source.symbols.iter().map(Entry::header).collect()
                };
            } else {
                for symbol in &source.symbols {
                    output.symbol_visits += 1;
                    let members: Vec<_> = symbol
                        .members
                        .iter()
                        .filter(|member| kind.as_ref().is_none_or(|kind| member.kind == *kind))
                        .collect();
                    output.symbol_visits += symbol.members.len();
                    if kind
                        .as_ref()
                        .is_some_and(|kind| symbol.kind != *kind && members.is_empty())
                    {
                        continue;
                    }
                    let mut projected = symbol.header();
                    if projected.member_count.is_some() {
                        projected.member_count = Some(members.len());
                    }
                    file.counts.top_level_symbols += 1;
                    *file.counts.kinds.entry(symbol.kind.clone()).or_default() += 1;
                    file.counts.members += members.len();
                    for member in members {
                        *file.counts.kinds.entry(member.kind.clone()).or_default() += 1;
                        if depth == 1 {
                            projected.members.push(member.clone());
                        }
                    }
                    file.symbols.push(projected);
                }
            }
            file.counts.files = 1;
            file.counts.hidden_members = if depth == 0 { file.counts.members } else { 0 };
            output.counts.files += 1;
            output.counts.top_level_symbols += file.counts.top_level_symbols;
            output.counts.members += file.counts.members;
            output.counts.hidden_members += file.counts.hidden_members;
            for (kind, count) in &file.counts.kinds {
                *output.counts.kinds.entry(kind.clone()).or_default() += count;
            }
            output.files.push(file);
        }
        output
    }
    /// Single-use projection for an invoking-process query. Resident callers
    /// use `project` to retain declaration preparation across requests.
    pub fn project_once(
        session: &DirectSession,
        target: &Path,
        depth: u8,
        max_chars: usize,
        kind: Option<&str>,
        absolute: bool,
    ) -> Self {
        Self::project_uncached(session, target, depth, max_chars, kind, absolute, false)
    }
    fn project_uncached(
        session: &DirectSession,
        target: &Path,
        depth: u8,
        max_chars: usize,
        kind: Option<&str>,
        absolute: bool,
        all_sources: bool,
    ) -> Self {
        let kind = kind.map(SymbolKind::from);
        let snapshot = session.snapshot();
        let display = |path: &Path| {
            let path = if absolute {
                path
            } else {
                path.strip_prefix(session.workspace()).unwrap_or(path)
            };
            if path.as_os_str().is_empty() {
                ".".into()
            } else {
                path.to_string_lossy().replace('\\', "/")
            }
        };
        let mut output = Self::empty(display(target), depth, max_chars, 0);
        let directory = target.is_dir();
        let paths = project_source_paths(session).filter(|path| {
            let path = Path::new(path);
            all_sources
                || if directory {
                    path.starts_with(target)
                } else {
                    path == target
                }
        });
        let mut files = HashMap::new();
        for path in paths {
            files.insert(path.as_str(), output.files.len());
            let module = Path::new(path)
                .strip_prefix(session.workspace())
                .unwrap_or(Path::new(path))
                .with_extension("");
            output.files.push(File {
                path: display(Path::new(path)),
                module: QualifiedName::from_segments(module.to_string_lossy().split(['/', '\\'])),
                symbols: Vec::new(),
                counts: Counts::default(),
            });
        }
        for module in &snapshot.semantic.modules {
            if let Some(&file) = files.get(module.path.as_str()) {
                output.files[file].module = module.identity.module.clone();
            }
        }
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for symbol in &snapshot.semantic.symbols {
            output.symbol_visits += 1;
            let Some(loc) = &symbol.location else {
                continue;
            };
            let Some(&file) = files.get(loc.path.as_str()) else {
                continue;
            };
            if symbol.kind == SymbolKind::Module {
                output.files[file].module = symbol.name.clone();
            }
            if !matches!(
                symbol.kind,
                SymbolKind::Function
                    | SymbolKind::Const
                    | SymbolKind::Class
                    | SymbolKind::Interface
                    | SymbolKind::Enum
                    | SymbolKind::Field
                    | SymbolKind::StaticField
                    | SymbolKind::Method
                    | SymbolKind::Constructor
                    | SymbolKind::Variant
            ) || symbol.name.contains('$')
            {
                continue;
            }
            if !seen.insert((loc.path.as_str(), loc.start, loc.end, &symbol.kind)) {
                continue;
            }
            candidates.push((file, symbol));
        }
        // Fixed-width radix ordering is linear even for generated files with many declarations.
        output.symbol_visits += radix_source_order(&mut candidates);
        let mut owners = HashMap::new();
        let mut top = Vec::new();
        let mut children: Vec<Vec<&Symbol>> = Vec::new();
        for &(file, symbol) in &candidates {
            output.symbol_visits += 1;
            if is_top(symbol) {
                let name = symbol.source_name.as_deref().unwrap_or(&symbol.name);
                owners.insert((file, name), top.len());
                top.push((file, symbol));
                children.push(Vec::new());
            }
        }
        for &(file, symbol) in &candidates {
            output.symbol_visits += 1;
            if is_top(symbol) {
                continue;
            }
            let owner = symbol
                .source_name
                .as_deref()
                .and_then(|s| QualifiedName::new(s).split_last())
                .map(|(o, _)| o);
            if let Some(&index) = owner.and_then(|o| owners.get(&(file, o))) {
                children[index].push(symbol);
            }
        }
        for ((file, symbol), mut members) in top.into_iter().zip(children) {
            output.symbol_visits += 1;
            if let Some(kind) = &kind {
                members.retain(|m| m.kind == *kind);
                if symbol.kind != *kind && members.is_empty() {
                    continue;
                }
            }
            let file = &mut output.files[file];
            let mut projected = entry(session, symbol);
            if matches!(
                symbol.kind,
                SymbolKind::Class | SymbolKind::Interface | SymbolKind::Enum
            ) {
                projected.member_count = Some(members.len());
            }
            file.counts.top_level_symbols += 1;
            *file.counts.kinds.entry(symbol.kind.clone()).or_default() += 1;
            file.counts.members += members.len();
            for member in members {
                output.symbol_visits += 1;
                *file.counts.kinds.entry(member.kind.clone()).or_default() += 1;
                if depth == 1 {
                    projected.members.push(entry(session, member));
                }
            }
            file.symbols.push(projected);
        }
        for file in &mut output.files {
            file.counts.files = 1;
            file.counts.hidden_members = if depth == 0 { file.counts.members } else { 0 };
            output.counts.files += 1;
            output.counts.top_level_symbols += file.counts.top_level_symbols;
            output.counts.members += file.counts.members;
            output.counts.hidden_members += file.counts.hidden_members;
            for (kind, count) in &file.counts.kinds {
                *output.counts.kinds.entry(kind.clone()).or_default() += count;
            }
        }
        output
    }
    /// Each failed attempt owns only a bounded buffer, dropped before retrying.
    pub fn write(mut self, format: &str, all: bool, output: &mut impl Write) -> anyhow::Result<()> {
        anyhow::ensure!(
            matches!(format, "human" | "json" | "ndjson"),
            "invalid overview format"
        );
        let limit = if all {
            HARD_LIMIT
        } else {
            self.max_chars.min(HARD_LIMIT)
        };
        loop {
            if self.fits(format, limit) {
                return self.emit(format, output).map_err(Into::into);
            }
            self.truncated = true;
            self.hint = Some(if self.root_errors > 0 {
                "Narrow the path or use --depth 0. Run willow check for diagnostics."
            } else {
                "Narrow the path or use --depth 0."
            });
            match self.effective_depth {
                Some(1) => {
                    self.effective_depth = Some(0);
                    self.fallback = "depth0";
                    for file in &mut self.files {
                        for symbol in &mut file.symbols {
                            symbol.members.clear();
                        }
                        file.counts.hidden_members = file.counts.members;
                    }
                    self.counts.hidden_members = self.counts.members;
                }
                Some(_) => {
                    self.effective_depth = None;
                    self.fallback = "counts-only";
                    for file in &mut self.files {
                        file.symbols.clear();
                    }
                }
                None => {
                    // Whole-project totals remain when even per-file counts cannot fit.
                    // This indivisible metadata may exceed an impossibly small soft budget.
                    self.files.clear();
                    self.fallback = "counts-only";
                    return self.emit(format, output).map_err(Into::into);
                }
            }
        }
    }
    pub fn render(self, format: &str, all: bool) -> anyhow::Result<String> {
        let mut bytes = Vec::new();
        self.write(format, all, &mut bytes)?;
        Ok(String::from_utf8(bytes)?)
    }
    fn fits(&self, format: &str, limit: usize) -> bool {
        self.emit(
            format,
            &mut Budget {
                chars: 0,
                bytes: 0,
                limit,
            },
        )
        .is_ok()
    }
    fn emit(&self, format: &str, writer: &mut impl Write) -> io::Result<()> {
        if format == "human" {
            self.human(writer)
        } else {
            serde_json::to_writer(&mut *writer, self).map_err(io::Error::other)?;
            writer.write_all(b"\n")
        }
    }
    fn human(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(out, "overview {}: {}", self.target, self.status)?;
        for file in &self.files {
            writeln!(out, "{} ({})", file.path, file.module)?;
            for symbol in &file.symbols {
                human_entry(out, symbol, "  ")?;
                for member in &symbol.members {
                    human_entry(out, member, "    ")?;
                }
            }
            if self.effective_depth.is_none() {
                writeln!(out, "  {:?}", file.counts.kinds)?;
            }
        }
        writeln!(
            out,
            "{} files, {} top-level symbols, {} hidden members",
            self.counts.files, self.counts.top_level_symbols, self.counts.hidden_members
        )?;
        writeln!(
            out,
            "requested_depth={} effective_depth={} truncated={} fallback={} max_chars={} root_errors={}",
            self.requested_depth,
            self.effective_depth
                .map_or("counts".into(), |d| d.to_string()),
            self.truncated,
            self.fallback,
            self.max_chars,
            self.root_errors
        )?;
        if let Some(hint) = self.hint {
            writeln!(out, "{hint}")?;
        }
        Ok(())
    }
}
fn is_top(s: &Symbol) -> bool {
    matches!(
        s.kind,
        SymbolKind::Function
            | SymbolKind::Const
            | SymbolKind::Class
            | SymbolKind::Enum
            | SymbolKind::Interface
    )
}
#[cfg(test)]
thread_local! {
    static ENTRY_RENDERINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
fn entry(session: &DirectSession, symbol: &Symbol) -> Entry {
    #[cfg(test)]
    ENTRY_RENDERINGS.set(ENTRY_RENDERINGS.get() + 1);
    let render = |ty: &crate::parser::ast::Type| {
        session
            .session
            .names
            .render(ty, symbol.identity.as_ref().map(|i| i.module.as_str()))
    };
    Entry {
        is_default: session.is_default_method(&symbol.id),
        name: QualifiedName::new(&symbol.name).last_segment().into(),
        kind: symbol.kind.clone(),
        selector: session.selector(symbol),
        is_async: symbol.details.is_async,
        type_params: symbol.details.type_params.clone(),
        bounds: symbol
            .details
            .bounds
            .iter()
            .map(|(parameter, interfaces)| {
                let interfaces: Vec<String> = interfaces.iter().map(render).collect();
                format!("{parameter}: {}", interfaces.join(" + "))
            })
            .collect(),
        extends: symbol.details.extends.iter().map(render).collect(),
        implements: symbol.details.implements.iter().map(render).collect(),
        type_display: symbol.ty.as_ref().map(|ty| {
            session
                .session
                .names
                .render(ty, symbol.identity.as_ref().map(|i| i.module.as_str()))
        }),
        member_count: None,
        members: Vec::new(),
    }
}
fn human_entry(out: &mut impl Write, s: &Entry, indent: &str) -> io::Result<()> {
    write!(out, "{indent}")?;
    if s.is_async {
        write!(out, "async ")?;
    }
    write!(out, "{} {}", s.kind, s.name)?;
    if !s.type_params.is_empty() {
        let params: Vec<&str> = s
            .type_params
            .iter()
            .map(|param| {
                s.bounds
                    .iter()
                    .find(|bound| {
                        bound
                            .strip_prefix(param.as_str())
                            .is_some_and(|rest| rest.starts_with(": "))
                    })
                    .map_or(param.as_str(), String::as_str)
            })
            .collect();
        write!(out, "<{}>", params.join(", "))?;
    }
    for (keyword, types) in [("extends", &s.extends), ("implements", &s.implements)] {
        if !types.is_empty() {
            write!(out, " {keyword} {}", types.join(", "))?;
        }
    }
    write!(out, " [{}]", s.selector)?;
    if s.is_default {
        write!(out, " (default) [inherited copies use this declaration]")?;
    }
    if let Some(ty) = &s.type_display {
        write!(out, ": {ty}")?;
    }
    if let Some(n) = s.member_count {
        write!(out, " ({n} members)")?;
    }
    writeln!(out)
}
fn radix_source_order(items: &mut Vec<(usize, &Symbol)>) -> usize {
    let mut visits = 0;
    let mut buffer = items.clone();
    for byte in 0..std::mem::size_of::<usize>() {
        let mut counts = [0; 256];
        let key = |s: &Symbol| {
            (s.location
                .as_ref()
                .expect("source ordering receives only symbols with source locations")
                .start
                >> (byte * 8))
                & 255
        };
        for &(_, s) in items.iter() {
            visits += 1;
            counts[key(s)] += 1;
        }
        let mut start = 0;
        for count in &mut counts {
            let n = *count;
            *count = start;
            start += n;
        }
        for &item in items.iter() {
            visits += 1;
            let k = key(item.1);
            buffer[counts[k]] = item;
            counts[k] += 1;
        }
        std::mem::swap(items, &mut buffer);
    }
    visits
}
struct Budget {
    chars: usize,
    bytes: usize,
    limit: usize,
}
impl Write for Budget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let chars = bytes.iter().filter(|b| (**b & 0xc0) != 0x80).count();
        if self.bytes.saturating_add(bytes.len()) > HARD_LIMIT
            || self.chars.saturating_add(chars) > self.limit
        {
            return Err(io::Error::other("overview budget exceeded"));
        }
        self.bytes += bytes.len();
        self.chars += chars;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{Location, SemanticFacts, Snapshot};
    use crate::parser::ast::Type;
    fn session(n: usize, file_count: usize) -> DirectSession {
        let root = std::env::temp_dir();
        let mut snapshot = Snapshot {
            edit_context: None,
            version: 1,
            compiler: crate::ai::storage::compiler_stamp(),
            compatibility: String::new(),
            workspace: root.to_string_lossy().into(),
            revision: String::new(),
            sources: BTreeMap::new(),
            functions: vec![],
            semantic: SemanticFacts::default(),
        };
        for i in 0..file_count {
            snapshot.sources.insert(
                root.join(format!("overview-{i}.wi"))
                    .to_string_lossy()
                    .into(),
                String::new(),
            );
        }
        for i in (0..n).rev() {
            snapshot.semantic.symbols.push(Symbol {
                origin: Default::default(),
                identity: None,
                id: format!("symbol:{i}"),
                name: format!("f{i}"),
                source_name: Some(format!("f{i}")),
                details: Default::default(),
                kind: "function".into(),
                location: Some(Location {
                    display: None,
                    path: root
                        .join(format!("overview-{}.wi", i % file_count))
                        .to_string_lossy()
                        .into(),
                    start: i * 10,
                    end: i * 10 + 1,
                }),
                ty: Some(Type::Fn(vec![], Box::new(Type::Void), None)),
            });
        }
        snapshot.revision = snapshot.digest().unwrap();
        DirectSession::new(snapshot).unwrap()
    }
    #[test]
    fn resident_overview_reuses_declaration_projection_across_options() {
        for n in [8, 32, 128] {
            for members in [false, true] {
                let mut session = session(n, 1);
                if members {
                    for (i, symbol) in session
                        .session
                        .snapshot
                        .semantic
                        .symbols
                        .iter_mut()
                        .enumerate()
                    {
                        symbol.kind = if i % 4 == 0 { "class" } else { "field" }.into();
                        symbol.name = if i % 4 == 0 {
                            format!("Owner{}", i / 4)
                        } else {
                            format!("field{}", i % 4)
                        };
                        symbol.source_name = Some(if i % 4 == 0 {
                            symbol.name.clone()
                        } else {
                            format!("Owner{}::{}", i / 4, symbol.name)
                        });
                        symbol.location.as_mut().unwrap().start = i * 10;
                        symbol.location.as_mut().unwrap().end = i * 10 + 1;
                    }
                }
                let target = std::env::temp_dir().join("overview-0.wi");
                ENTRY_RENDERINGS.set(0);
                let first = Overview::project(&session, &target, 1, 12000, None, false);
                assert_eq!(ENTRY_RENDERINGS.get(), n);
                assert!(first.symbol_visits >= n);
                let original = session.overview.get().unwrap() as *const Index;
                for depth in [0, 1] {
                    for kind in [None, Some("function"), Some("class"), Some("field")] {
                        for absolute in [false, true] {
                            for cap in [1, 120, 12000] {
                                for format in ["human", "json", "ndjson"] {
                                    for all in [false, true] {
                                        let expected = Overview::project_once(
                                            &session, &target, depth, cap, kind, absolute,
                                        )
                                        .render(format, all)
                                        .unwrap();
                                        ENTRY_RENDERINGS.set(0);
                                        let warm = Overview::project(
                                            &session, &target, depth, cap, kind, absolute,
                                        );
                                        assert_eq!(
                                            ENTRY_RENDERINGS.get(),
                                            0,
                                            "resident queries do not re-render declaration types"
                                        );
                                        assert_eq!(
                                            warm.symbol_visits,
                                            if members && depth == 0 && kind.is_none() {
                                                n / 4
                                            } else {
                                                n
                                            }
                                        );
                                        assert_eq!(
                                            warm.render(format, all).unwrap(),
                                            expected,
                                            "n={n} members={members} depth={depth} kind={kind:?} absolute={absolute} cap={cap} format={format} all={all}"
                                        );
                                        assert_eq!(
                                            session.overview.get().unwrap() as *const Index,
                                            original
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn resident_overview_matches_native_paths_before_display_normalization() {
        let mut session = session(1, 1);
        let root = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        // On Windows canonicalize supplies its native verbatim prefix; on
        // Unix the literal backslash is a valid filename character.
        let target = root.join(if cfg!(windows) {
            "overview-native.wi"
        } else {
            "overview\\native.wi"
        });
        let raw = target.to_string_lossy().into_owned();
        let snapshot = &mut session.session.snapshot;
        snapshot.workspace = root.to_string_lossy().into_owned();
        snapshot.sources.clear();
        snapshot.sources.insert(raw.clone(), String::new());
        snapshot.semantic.symbols[0].location.as_mut().unwrap().path = raw.clone();
        for selected in [&target, &root] {
            for absolute in [false, true] {
                for format in ["human", "json", "ndjson"] {
                    let cached = Overview::project(&session, selected, 1, 12000, None, absolute);
                    assert_eq!(cached.counts.files, 1);
                    assert_eq!(cached.counts.top_level_symbols, 1);
                    assert_eq!(
                        cached.render(format, false).unwrap(),
                        Overview::project_once(&session, selected, 1, 12000, None, absolute)
                            .render(format, false)
                            .unwrap()
                    );
                }
            }
        }
        assert_eq!(session.overview.get().unwrap().files[0].path, raw);
    }

    #[test]
    fn projection_scales_linearly_across_files_and_declarations() {
        for n in [100, 1000, 10000] {
            for files in [1, 10, 100] {
                let session = session(n, files);
                let target = if files == 1 {
                    std::env::temp_dir().join("overview-0.wi")
                } else {
                    std::env::temp_dir()
                };
                let result = Overview::project_once(&session, &target, 1, 12000, None, false);
                assert_eq!(result.counts.top_level_symbols, n);
                assert_eq!(
                    result.symbol_visits,
                    n * (4 + 2 * std::mem::size_of::<usize>())
                );
                assert_eq!(result.counts.files, files);
                for file in &result.files {
                    let indices: Vec<usize> = file
                        .symbols
                        .iter()
                        .map(|s| s.name[1..].parse().unwrap())
                        .collect();
                    assert!(indices.windows(2).all(|w| w[0] < w[1]));
                }
                let visits = result.symbol_visits;
                let text = result.render("json", false).unwrap();
                assert!(text.chars().count() <= 12000);
                println!(
                    "symbols={n} files={files} projection_visits={visits} output_chars={}",
                    text.chars().count()
                );
                assert_eq!(session.session.queries, 0);
            }
        }
    }
    #[test]
    fn owner_fanout_and_many_owners_keep_linear_visits() {
        for n in [100, 1000, 10000] {
            for fanout in [10, n] {
                let mut s = session(n + n / fanout, 1);
                let mut ordinal = 0;
                for owner in 0..n / fanout {
                    for child in 0..=fanout {
                        let symbol = &mut s.session.snapshot.semantic.symbols[ordinal];
                        symbol.kind = if child == 0 { "class" } else { "field" }.into();
                        symbol.name = if child == 0 {
                            format!("Owner{owner}")
                        } else {
                            format!("field{child}")
                        };
                        symbol.source_name = Some(if child == 0 {
                            symbol.name.clone()
                        } else {
                            format!("Owner{owner}::{}", symbol.name)
                        });
                        symbol.location.as_mut().unwrap().start = ordinal * 10;
                        symbol.location.as_mut().unwrap().end = ordinal * 10 + 1;
                        ordinal += 1;
                    }
                }
                let result = Overview::project_once(
                    &s,
                    &std::env::temp_dir().join("overview-0.wi"),
                    1,
                    12000,
                    None,
                    false,
                );
                assert_eq!(result.counts.members, n);
                assert_eq!(result.counts.top_level_symbols, n / fanout);
                assert_eq!(
                    result.symbol_visits,
                    ordinal * (4 + 2 * std::mem::size_of::<usize>())
                );
                assert!(
                    result.files[0]
                        .symbols
                        .iter()
                        .all(|s| s.members.len() == fanout)
                );
            }
        }
    }
    #[test]
    fn bounded_writer_counts_unicode_and_includes_final_newline() {
        let mut writer = Budget {
            bytes: 0,
            chars: 0,
            limit: 3,
        };
        writer.write_all("日本".as_bytes()).unwrap();
        writer.write_all(b"\n").unwrap();
        assert!(writer.write_all(b"x").is_err());
        assert_eq!(writer.bytes, 7);
    }
    #[test]
    fn all_obeys_hard_limit_and_keeps_complete_json() {
        let mut s = session(10000, 1);
        for sym in &mut s.session.snapshot.semantic.symbols {
            sym.name.push_str(&"long".repeat(100));
        }
        for format in ["json", "ndjson", "human"] {
            let result = Overview::project_once(
                &s,
                &std::env::temp_dir().join("overview-0.wi"),
                1,
                1,
                None,
                false,
            );
            let text = result.render(format, true).unwrap();
            assert!(text.len() <= HARD_LIMIT);
            if format != "human" {
                let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(v["truncated"], true);
                assert!(v["effective_depth"].is_null());
            } else {
                assert!(text.contains("truncated=true"));
            }
        }
    }
    #[test]
    fn absent_types_duplicates_and_non_source_symbols() {
        let mut s = session(1, 1);
        s.session.snapshot.semantic.symbols[0].ty = None;
        let mut duplicate = s.session.snapshot.semantic.symbols[0].clone();
        duplicate.id = "duplicate".into();
        s.session.snapshot.semantic.symbols.push(duplicate);
        let mut builtin = s.session.snapshot.semantic.symbols[0].clone();
        builtin.location = None;
        s.session.snapshot.semantic.symbols.push(builtin);
        let result = Overview::project_once(
            &s,
            &std::env::temp_dir().join("overview-0.wi"),
            1,
            12000,
            None,
            false,
        );
        assert_eq!(result.counts.top_level_symbols, 1);
        assert!(result.files[0].symbols[0].type_display.is_none());
    }
    #[test]
    fn semantic_container_types_use_existing_display() {
        let mut s = session(1, 1);
        for ty in [
            Type::Array(Box::new(Type::I64)),
            Type::Generic("Option".into(), vec![Type::String]),
            Type::Generic("Result".into(), vec![Type::I64, Type::String]),
            Type::Generic("Map".into(), vec![Type::String, Type::I64]),
            Type::Generic("Channel".into(), vec![Type::I64]),
        ] {
            s.session.snapshot.semantic.symbols[0].ty = Some(ty);
            let result = Overview::project_once(
                &s,
                &std::env::temp_dir().join("overview-0.wi"),
                1,
                12000,
                None,
                false,
            );
            let display = result.files[0].symbols[0].type_display.as_ref().unwrap();
            assert!(display.contains('<'));
            assert!(!display.contains('$'));
        }
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;
    #[test]
    fn unicode_and_windows_source_metadata_survives_projection() {
        for path in [r"C:\project\日本語.wi", r"\\server\share\日本語.wi"] {
            let mut snapshot = crate::ai::Snapshot {
                edit_context: None,
                version: 1,
                compiler: crate::ai::storage::compiler_stamp(),
                compatibility: String::new(),
                workspace: String::new(),
                revision: String::new(),
                sources: BTreeMap::from([(path.into(), String::new())]),
                functions: vec![],
                semantic: crate::ai::SemanticFacts::default(),
            };
            snapshot.semantic.symbols.push(Symbol {
                origin: Default::default(),
                identity: None,
                id: "unicode".into(),
                name: "計算".into(),
                source_name: Some("計算".into()),
                details: Default::default(),
                kind: "function".into(),
                location: Some(crate::ai::Location {
                    display: None,
                    path: path.into(),
                    start: 0,
                    end: 6,
                }),
                ty: None,
            });
            snapshot.revision = snapshot.digest().unwrap();
            let session = DirectSession::new(snapshot).unwrap();
            let overview = Overview::project_once(&session, Path::new(path), 1, 12000, None, false);
            assert_eq!(overview.files[0].symbols[0].name, "計算");
            assert_eq!(overview.files[0].path, path.replace('\\', "/"));
            let text = overview.render("json", false).unwrap();
            assert!(text.contains("計算"));
        }
    }
}
