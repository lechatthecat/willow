//! Producer-owned dispatch metadata; final assembly never guesses call kinds.
use super::*;
use crate::semantic::interface_instances::{InterfaceInstances, Selection};
use crate::semantic::wait_summary::dispatch::{Class, Inventory, Kind};

impl TypeChecker {
    pub(super) fn capture_wait_declarations(&mut self, program: &Program) {
        let Some((queries, unit)) = &self.effect_queries else {
            return;
        };
        if queries.is_fragment() {
            if let Err(error) =
                queries.validate_wait_inventory(*unit, &self.wait_fragment_declarations(program))
            {
                self.body_query_error = Some(error);
            }
        } else {
            queries
                .wait_declarations
                .borrow_mut()
                .insert(*unit, std::sync::Arc::new(self.wait_declarations(program)));
            queries.invalidate_contract_projection();
        }
    }

    fn wait_class_declarations(&self, program: &Program) -> Inventory {
        let mut inventory = Inventory {
            imports: self.effect_index.imports.clone(),
            ..Default::default()
        };
        for item in &program.items {
            let Item::Class(class) = item else {
                continue;
            };
            // A sealed root with no interface conformance cannot contribute
            // a target to another receiver. Use checked nominal metadata: a
            // body fragment alone does not contain the complete declaration.
            if self.symbols.lookup_class(&class.name).is_some_and(|info| {
                !info.is_open && info.base_class.is_none() && info.implements.is_empty()
            }) {
                continue;
            }
            inventory.classes.insert(
                TypeId::local(&class.name),
                Class {
                    name: TypeId::local(&class.name),
                    base: class.base_class.as_ref().map(|base| {
                        let spelling = base.spelling();
                        TypeId::from_source_name(
                            self.symbols
                                .lookup_class(&spelling)
                                .map_or(spelling.as_str(), |class| class.name.as_str()),
                        )
                    }),
                    methods: class
                        .methods
                        .iter()
                        .filter(|method| !method.is_static())
                        .map(|method| FunctionId::method(TypeId::local(&class.name), &method.name))
                        .collect(),
                },
            );
        }
        inventory
    }

    pub(super) fn wait_fragment_declarations(&self, program: &Program) -> Inventory {
        let mut inventory = self.wait_class_declarations(program);
        for item in &program.items {
            if let Item::Interface(interface) = item {
                for method in &interface.methods {
                    inventory.interfaces.insert(
                        FunctionId::method(TypeId::local(&interface.name), &method.name),
                        Vec::new(),
                    );
                }
            }
        }
        inventory
    }

    pub(super) fn wait_declarations(&self, program: &Program) -> Inventory {
        let mut inventory = self.wait_class_declarations(program);
        let instances = InterfaceInstances::new(&self.symbols);
        for interface in self.symbols.interfaces.values() {
            for name in &interface.method_order {
                let id =
                    FunctionId::method(TypeId::from_source_name(&interface.name), name.as_str());
                inventory.interfaces.entry(id).or_insert_with(|| {
                    self.effect_inputs
                        .edges
                        .get(&id)
                        .into_iter()
                        .flatten()
                        .map(|&target| {
                            let selection = if interface.type_params.is_empty() {
                                Selection::default()
                            } else {
                                instances.selection(interface, target)
                            };
                            (target, selection)
                        })
                        .collect()
                });
            }
        }
        inventory
    }

    pub(super) fn wait_dispatch_kind(&self, expression: &Expr, is_super: bool) -> Option<Kind> {
        if is_super {
            return Some(Kind::Static);
        }
        let ExprKind::MethodCall { data } = &expression.kind else {
            return Some(Kind::Static);
        };
        let receiver = self.expr_types.get(&data.object.id())?;
        let receiver_name = match receiver {
            Type::Array(_) | Type::FixedArray(..) => {
                self.array_storage_method_class(receiver)?.to_owned()
            }
            Type::Named(name) | Type::Generic(name, _)
                if crate::semantic::ids::is_self_type_name(name) =>
            {
                self.analysis_calls
                    .get(&expression.id())
                    .and_then(|id| *id)?
                    .owner_type()?
                    .to_string()
            }
            Type::Named(name) | Type::Generic(name, _) => name.clone(),
            _ => return None,
        };
        let name = &receiver_name;
        if let Some(interface) = self.symbols.lookup_interface(name) {
            let method = FunctionId::method(
                TypeId::from_source_name(&interface.name),
                data.method.as_str(),
            );
            return Some(Kind::Interface {
                method,
                key: InterfaceInstances::new(&self.symbols).key(interface, receiver),
            });
        }
        let class = self.symbols.lookup_class(name)?;
        if !class.is_open {
            return Some(Kind::Static);
        }
        Some(Kind::Class {
            receiver: TypeId::from_source_name(&class.name),
            method: data.method.to_string(),
            open: class.is_open
                && self
                    .resolved_method_class(&class.name, data.method.as_str())
                    .and_then(|owner| self.symbols.lookup_class(&owner))
                    .and_then(|owner| owner.methods.get(data.method.as_str()))
                    .is_none_or(|method| method.is_open),
        })
    }
}
