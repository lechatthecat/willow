//! Source classification shared by repository guards. Reachability through a
//! production path wins over test-only reachability; orphans stay conservative.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(crate) fn requires_test(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::List(list) => {
            let parts = list
                .parse_args_with(
                    syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                )
                .expect("valid cfg predicate");
            if list.path.is_ident("all") {
                parts.iter().any(requires_test)
            } else if list.path.is_ident("any") {
                !parts.is_empty() && parts.iter().all(requires_test)
            } else {
                false
            }
        }
        syn::Meta::NameValue(_) => false,
    }
}

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && requires_test(&attr.parse_args::<syn::Meta>().expect("valid cfg"))
    })
}

pub(crate) fn collect_rs(directory: &Path, files: &mut HashSet<PathBuf>) {
    for entry in std::fs::read_dir(directory).expect("read source directory") {
        let path = entry.expect("source entry").path();
        if path.is_dir() {
            collect_rs(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.insert(path.canonicalize().expect("source path"));
        }
    }
}

pub(crate) type Edges = Vec<(PathBuf, bool)>;

pub(crate) fn module_edges(
    items: &[syn::Item],
    directory: &Path,
    path_directory: &Path,
    gated: bool,
    edges: &mut Edges,
) {
    for item in items {
        let syn::Item::Mod(module) = item else {
            continue;
        };
        let gated = gated || test_only(&module.attrs);
        let explicit = module.attrs.iter().find_map(|attr| {
            if !attr.path().is_ident("path") {
                return None;
            }
            let syn::Meta::NameValue(value) = &attr.meta else {
                panic!("path must name a file")
            };
            let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(path),
                ..
            }) = &value.value
            else {
                panic!("path must be a string")
            };
            Some(path_directory.join(path.value()))
        });
        let base = explicit.unwrap_or_else(|| directory.join(module.ident.to_string()));
        if let Some((_, children)) = &module.content {
            module_edges(children, &base, &base, gated, edges);
        } else {
            let path = if base.extension().is_some() {
                base
            } else if base.with_extension("rs").is_file() {
                base.with_extension("rs")
            } else {
                base.join("mod.rs")
            };
            edges.push((path.canonicalize().expect("declared module exists"), gated));
        }
    }
}

pub(crate) fn production_files(
    graph: &HashMap<PathBuf, Edges>,
    roots: &HashSet<PathBuf>,
) -> (HashSet<PathBuf>, usize) {
    // First find test-only subtrees, including their ordinary child modules.
    let mut tests = HashSet::new();
    let mut edge_visits = 0;
    let mut pending: Vec<_> = graph
        .values()
        .flatten()
        .inspect(|_| edge_visits += 1)
        .filter(|(_, gated)| *gated)
        .map(|(path, _)| path.clone())
        .collect();
    while let Some(path) = pending.pop() {
        if tests.insert(path.clone()) {
            pending.extend(
                graph
                    .get(&path)
                    .into_iter()
                    .flatten()
                    .inspect(|_| edge_visits += 1)
                    .map(|(p, _)| p.clone()),
            );
        }
    }
    // Shared files also reachable from production remain production. Unreferenced
    // files are checked conservatively rather than silently escaping the limit.
    let mut production = HashSet::new();
    pending.extend(roots.iter().cloned());
    pending.extend(graph.keys().filter(|path| !tests.contains(*path)).cloned());
    while let Some(path) = pending.pop() {
        if production.insert(path.clone()) {
            pending.extend(
                graph
                    .get(&path)
                    .into_iter()
                    .flatten()
                    .inspect(|_| edge_visits += 1)
                    .filter(|(_, gated)| !*gated)
                    .map(|(path, _)| path.clone()),
            );
        }
    }
    (production, edge_visits)
}

/// Parse each source once, including explicit paths outside the initial tree.
/// Callers retain only the source information their guard needs.
pub(crate) fn module_graph(
    mut files: HashSet<PathBuf>,
    roots: &HashSet<PathBuf>,
    mut inspect: impl FnMut(&Path, &str),
) -> HashMap<PathBuf, Edges> {
    files.extend(roots.iter().cloned());
    let mut graph = HashMap::new();
    let mut pending: Vec<_> = files.iter().cloned().collect();
    while let Some(file) = pending.pop() {
        let source = std::fs::read_to_string(&file).unwrap();
        inspect(&file, &source);
        let syntax = syn::parse_file(&source).unwrap_or_else(|error| {
            panic!("{}: {error}", file.display());
        });
        let parent = file.parent().unwrap();
        let directory = if roots.contains(&file) || file.ends_with("mod.rs") {
            parent.to_path_buf()
        } else {
            file.with_extension("")
        };
        let mut edges = Vec::new();
        module_edges(&syntax.items, &directory, parent, false, &mut edges);
        for (path, _) in &edges {
            if files.insert(path.clone()) {
                pending.push(path.clone());
            }
        }
        graph.insert(file, edges);
    }
    graph
}
