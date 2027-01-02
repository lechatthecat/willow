//! Declaration storage and future callable domains cannot retain value snapshots.
use super::*;
use crate::semantic::builtin_types::BuiltinTypeId as B;

#[cfg(test)]
thread_local! {
    pub(in crate::semantic::type_checker) static STORAGE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn mutable_builtin(kind: Option<B>) -> bool {
    matches!(
        kind,
        Some(
            B::Array
                | B::Map
                | B::Channel
                | B::Mutex
                | B::RwLock
                | B::BlockingCell
                | B::BlockingRwCell
        )
    )
}

impl TypeChecker {
    fn interaction_storage_head(&mut self, name: &str, span: Span) -> bool {
        if let Some(class) = self.generics.classes.get(name) {
            return match &class.abi_storage {
                None => true,
                Some(Type::Array(_) | Type::FixedArray(..)) => true,
                Some(Type::Generic(name, _)) => mutable_builtin(B::from_name(name)),
                Some(_) => false,
            };
        }
        if self.symbols.lookup_enum(name).is_some() {
            return false;
        }
        if let Some(item) = self.imported_collection_aliases.get(name) {
            return mutable_builtin(B::from_name(item));
        }
        if let Some((module, item)) = self
            .resolve_fully_qualified_std_item(name, span)
            .or_else(|| self.resolve_imported_std_module_item(name, span))
        {
            return stdlib_schema::type_item(&module, &item)
                .is_some_and(|(_, canonical)| mutable_builtin(B::from_name(canonical)));
        }
        mutable_builtin(B::from_name(name))
    }

    pub(in crate::semantic::type_checker) fn interaction_storage_type(
        &mut self,
        mut ty: Type,
        force: bool,
        span: Span,
    ) -> Type {
        if !self.symbols.interactions_enabled {
            return ty;
        }
        let mut pending = vec![(&mut ty, force)];
        while let Some((ty, storage)) = pending.pop() {
            #[cfg(test)]
            STORAGE_VISITS.with(|n| n.set(n.get() + 1));
            match ty {
                Type::Fn(params, result, bound) | Type::Closure(params, result, bound) => {
                    if storage && bound.as_ref().is_some_and(|b| b.inferred.is_some()) {
                        *bound = None;
                    }
                    pending.push((result, storage));
                    pending.extend(params.iter_mut().map(|p| (p, storage)));
                }
                Type::Array(element) | Type::FixedArray(element, _) => {
                    pending.push((element, true))
                }
                Type::Reference(element, _) => pending.push((element, storage)),
                Type::Generic(name, args) => {
                    let storage = storage || self.interaction_storage_head(name, span);
                    pending.extend(args.iter_mut().map(|arg| (arg, storage)));
                }
                _ => {}
            }
        }
        ty
    }

    pub(in crate::semantic::type_checker) fn generalize_future_domains(
        &mut self,
        result: &Type,
        bindings: &mut HashMap<String, Type>,
        span: Span,
    ) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let mut names = HashSet::new();
        let mut pending = vec![(result, false)];
        while let Some((ty, domain)) = pending.pop() {
            #[cfg(test)]
            STORAGE_VISITS.with(|n| n.set(n.get() + 1));
            match ty {
                Type::Named(name) if domain && bindings.contains_key(name) => {
                    names.insert(name.clone());
                }
                Type::Fn(params, result, _) | Type::Closure(params, result, _) => {
                    pending.push((result, domain));
                    pending.extend(params.iter().map(|p| (p, true)));
                }
                Type::Generic(_, args) => pending.extend(args.iter().map(|arg| (arg, domain))),
                Type::Array(element)
                | Type::FixedArray(element, _)
                | Type::Reference(element, _) => pending.push((element, domain)),
                _ => {}
            }
        }
        for name in names {
            let ty = bindings.remove(&name).expect("inferred domain parameter");
            bindings.insert(name, self.interaction_storage_type(ty, true, span));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positive_effect_storage_normalization_scales_by_type_nodes() {
        for fanout in [false, true] {
            for size in [1, 4, 16, 64] {
                let mut checker = TypeChecker::new();
                checker.symbols.interactions_enabled = true;
                let callback = Type::Closure(
                    Vec::new(),
                    Box::new(Type::Void),
                    Some(Arc::new(EffectClause {
                        inferred: Some(std::collections::BTreeSet::from([FunctionId::free(
                            "quiet",
                        )])),
                        names: Vec::new(),
                        callbacks: Vec::new(),
                        span: Span::dummy(),
                        resolved: None,
                    })),
                );
                let ty = if fanout {
                    Type::Array(Box::new(Type::Closure(
                        vec![callback.clone(); size],
                        Box::new(Type::Void),
                        None,
                    )))
                } else {
                    (0..size).fold(callback, |element, _| Type::Array(Box::new(element)))
                };
                STORAGE_VISITS.with(|n| n.set(0));
                let normalized = checker.normalize_type(&ty, Span::dummy());
                let visits = STORAGE_VISITS.with(|n| n.get());
                assert!(!TypeChecker::has_inferred_interactions(&normalized));
                assert!(
                    visits <= 4 * size + 8,
                    "fanout={fanout} size={size} visits={visits}"
                );
                eprintln!("storage normalization fanout={fanout} size={size} visits={visits}");
                checker.symbols.interactions_enabled = false;
                STORAGE_VISITS.with(|n| n.set(0));
                checker.normalize_type(&ty, Span::dummy());
                assert_eq!(STORAGE_VISITS.with(|n| n.get()), 0);
            }
        }
    }
}
