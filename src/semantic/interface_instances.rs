//! Which instantiations of a generic interface can select an implementation.
//!
//! The checker has one dispatch node per interface method, `I::m`, uniting the
//! implementations of every instantiation of `I`. A receiver spelled `I<A>`
//! holds only objects of classes implementing `I<A>`, so its calls reach only
//! the bodies those classes select. Effect judgments and semantic queries both
//! narrow the node through this index.
use super::ids::{FunctionId, TypeId};
use super::symbols::{InterfaceInfo, SymbolTable};
use crate::diagnostics::Span;
use crate::parser::ast::Type;
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};

#[cfg(test)]
mod tests;

/// The instantiations whose receivers can select one implementation.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Selection {
    pub(crate) keys: BTreeSet<String>,
    /// Every instantiation is known. Otherwise a receiver of any
    /// instantiation may select the implementation.
    pub(crate) complete: bool,
}

impl Selection {
    /// Merge independent declaration producers. An unavailable membership is
    /// a wildcard even when another producer knows some concrete instances.
    pub(crate) fn record<K: Eq + std::hash::Hash>(
        &self,
        members: &mut HashMap<K, Option<BTreeSet<String>>>,
        target: K,
    ) {
        use std::collections::hash_map::Entry;
        match members.entry(target) {
            Entry::Vacant(entry) => {
                entry.insert(self.complete.then(|| self.keys.clone()));
            }
            Entry::Occupied(mut entry) => {
                if !self.complete {
                    *entry.get_mut() = None;
                } else if let Some(keys) = entry.get_mut() {
                    keys.extend(self.keys.iter().cloned());
                }
            }
        }
    }
}

/// One dispatch method's candidates, indexed for all receiver instantiations.
pub(crate) struct ImplementationIndex {
    all: Vec<FunctionId>,
    wildcard: Vec<FunctionId>,
    keyed: HashMap<String, Vec<FunctionId>>,
}

impl ImplementationIndex {
    fn new(
        targets: &BTreeSet<FunctionId>,
        mut selection: impl FnMut(FunctionId) -> Selection,
    ) -> Self {
        let mut index = Self {
            all: targets.iter().copied().collect(),
            wildcard: Vec::new(),
            keyed: HashMap::new(),
        };
        for &target in targets {
            selection_work(1);
            let selected = selection(target);
            if selected.complete {
                for key in selected.keys {
                    selection_work(1);
                    index.keyed.entry(key).or_default().push(target);
                }
            } else {
                index.wildcard.push(target);
            }
        }
        index
    }

    pub(crate) fn select(&self, key: &str) -> Vec<FunctionId> {
        let known = self.keyed.get(key).map(Vec::as_slice).unwrap_or_default();
        if known.is_empty() && self.wildcard.is_empty() {
            selection_work(self.all.len());
            return self.all.clone();
        }
        // The source target set orders both disjoint lists. Preserve that
        // order without sorting each query or visiting unrelated targets.
        let mut left = known.iter().copied().peekable();
        let mut right = self.wildcard.iter().copied().peekable();
        let mut result = Vec::with_capacity(known.len() + self.wildcard.len());
        while let (Some(a), Some(b)) = (left.peek().copied(), right.peek().copied()) {
            if a < b {
                result.push(a);
                let _ = left.next();
            } else {
                result.push(b);
                let _ = right.next();
            }
        }
        result.extend(left);
        result.extend(right);
        selection_work(result.len());
        result
    }
}

fn selection_work(count: usize) {
    #[cfg(test)]
    KEY_SELECTION_WORK.with(|work| work.set(work.get() + count));
    #[cfg(not(test))]
    let _ = count;
}

/// Inherited interface instances, indexed once per class across all methods
/// and interfaces. Persistent maps/sets share unchanged ancestors; a chain of
/// new instantiations does not copy every preceding prefix. None is an unknown
/// instantiation (inside the map) or unavailable/cyclic ancestry (in the cache).
type ClassInstances = im::HashMap<Span, Option<im::OrdSet<String>>>;

/// Inherited implementations: the class declaring the body, then the
/// interface, then the method.
type Heirs = HashMap<(String, Span), HashMap<String, Selection>>;

pub(crate) struct InterfaceInstances<'a> {
    symbols: &'a SymbolTable,
    classes: RefCell<HashMap<TypeId, Option<ClassInstances>>>,
    heirs: OnceCell<Heirs>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static KEY_ANCESTOR_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static KEY_ANCESTOR_INDEXES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static KEY_SELECTION_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<'a> InterfaceInstances<'a> {
    pub(crate) fn new(symbols: &'a SymbolTable) -> Self {
        Self {
            symbols,
            classes: RefCell::default(),
            heirs: OnceCell::new(),
        }
    }

    /// The generic interface whose dispatch node is `method`; a default body
    /// is an implementation, not a node.
    pub(crate) fn interface(&self, method: FunctionId) -> Option<&'a InterfaceInfo> {
        if method.synthetic_kind() == crate::qualified_name::SyntheticKind::InterfaceDefault {
            return None;
        }
        self.symbols
            .lookup_interface(&method.owner_type()?.to_string())
            .filter(|interface| !interface.type_params.is_empty())
    }

    /// The instantiation of `interface` a receiver of type `receiver` holds.
    /// Another spelling, for example a `Self` receiver in a default body, has
    /// no key and stays on the whole union.
    pub(crate) fn key(&self, interface: &InterfaceInfo, receiver: &Type) -> Option<String> {
        let Type::Generic(name, _) = receiver else {
            return None;
        };
        let declaration = self.symbols.lookup_interface(name)?;
        (declaration.declaration_span == interface.declaration_span)
            .then(|| self.symbols.interface_instance_key(receiver))?
    }

    /// Instantiations of `interface` that can select `implementation`: those
    /// its own class implements, and those a subclass adds while it inherits
    /// this body.
    pub(crate) fn selection(
        &self,
        interface: &InterfaceInfo,
        implementation: FunctionId,
    ) -> Selection {
        let Some((id, info)) = implementation
            .owner_type()
            .and_then(|id| Some((id, self.symbols.lookup_class(&id.to_string())?)))
        else {
            return Selection::default();
        };
        if !self.classes.borrow().contains_key(&id) {
            self.index(id);
        }
        let declaration = interface.declaration_span;
        let classes = self.classes.borrow();
        let Some(instances) = classes.get(&id).and_then(Option::as_ref) else {
            return Selection::default();
        };
        let own = instances.get(&declaration);
        let inherited = self
            .heirs
            .get_or_init(|| self.heirs())
            .get(&(info.name.clone(), declaration))
            .and_then(|methods| methods.get(&*implementation.name()));
        let mut selection = Selection {
            keys: BTreeSet::new(),
            complete: own.is_some() || inherited.is_some(),
        };
        match own {
            Some(Some(keys)) => selection.keys.extend(keys.iter().cloned()),
            Some(None) => selection.complete = false,
            None => {}
        }
        if let Some(inherited) = inherited {
            selection.keys.extend(inherited.keys.iter().cloned());
            selection.complete &= inherited.complete;
        }
        selection
    }

    /// Classify each implementation once for every receiver-key query of a
    /// dispatch method. Unknown selections remain wildcard candidates.
    pub(crate) fn implementation_index(
        &self,
        interface: &InterfaceInfo,
        targets: &BTreeSet<FunctionId>,
    ) -> ImplementationIndex {
        ImplementationIndex::new(targets, |target| self.selection(interface, target))
    }

    /// The generic interfaces a class declares itself, with each key.
    fn declared<'t>(
        &'t self,
        implements: &'t [Type],
    ) -> impl Iterator<Item = (&'a InterfaceInfo, Option<String>)> + 't {
        implements.iter().filter_map(|ty| {
            let (Type::Named(name) | Type::Generic(name, _)) = ty else {
                return None;
            };
            let interface = self.symbols.lookup_interface(name)?;
            (!interface.type_params.is_empty())
                .then(|| (interface, self.symbols.interface_instance_key(ty)))
        })
    }

    /// Methods a class uses for an interface it declares while an ancestor
    /// declares their body. Linear in declared (interface, method) pairs: the
    /// symbol table caches the declaring class of each lookup.
    fn heirs(&self) -> Heirs {
        let mut heirs = Heirs::new();
        for class in self.symbols.classes.values() {
            if class.base_class.is_none() {
                continue;
            }
            for (interface, key) in self.declared(&class.implements) {
                for method in &interface.method_order {
                    let method = method.as_str();
                    if class.methods.contains_key(method) {
                        continue;
                    }
                    let Some(owner) = self
                        .symbols
                        .resolved_method_class(&class.name, method)
                        .and_then(|owner| self.symbols.lookup_class(&owner))
                    else {
                        continue;
                    };
                    let selection = heirs
                        .entry((owner.name.clone(), interface.declaration_span))
                        .or_default()
                        .entry(method.to_owned())
                        .or_insert_with(|| Selection {
                            keys: BTreeSet::new(),
                            complete: true,
                        });
                    match &key {
                        Some(key) => {
                            selection.keys.insert(key.clone());
                        }
                        None => selection.complete = false,
                    }
                }
            }
        }
        heirs
    }

    fn index(&self, class: TypeId) {
        let mut classes = self.classes.borrow_mut();
        #[cfg(test)]
        if classes.is_empty() {
            KEY_ANCESTOR_INDEXES.with(|count| count.set(count.get() + 1));
        }
        let mut pending = Vec::new();
        let mut seen = HashSet::new();
        let mut current = Some(class);
        let mut instances = Some(ClassInstances::new());
        while let Some(id) = current {
            if let Some(cached) = classes.get(&id) {
                instances = cached.clone();
                break;
            }
            if !seen.insert(id) {
                instances = None;
                break;
            }
            #[cfg(test)]
            KEY_ANCESTOR_VISITS.with(|n| n.set(n.get() + 1));
            let Some(info) = self.symbols.lookup_class(&id.to_string()) else {
                classes.insert(id, None);
                instances = None;
                break;
            };
            pending.push((id, info));
            current = info.base_class.as_deref().map(TypeId::from_source_name);
        }
        for (id, info) in pending.into_iter().rev() {
            if let Some(instances) = &mut instances {
                for (interface, key) in self.declared(&info.implements) {
                    let keys = instances
                        .entry(interface.declaration_span)
                        .or_insert_with(|| Some(im::OrdSet::new()));
                    match key {
                        Some(key) => {
                            if let Some(keys) = keys {
                                keys.insert(key);
                            }
                        }
                        None => *keys = None,
                    }
                }
            }
            classes.insert(id, instances.clone());
        }
    }
}
