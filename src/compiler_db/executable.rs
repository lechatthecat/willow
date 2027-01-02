//! Post-checking projection from semantic instances to executable families.
//! Body identities and provider scopes remain those of the selected instance.
use crate::parser::ast::{Item, Program};
use crate::semantic::ids::{executable_name, has_executable_aliases};
use std::collections::HashMap;

pub(crate) fn project_program(mut program: Program) -> Program {
    if !has_executable_aliases() {
        return program;
    }
    let mut representatives: HashMap<(u8, String), usize> = HashMap::new();
    fn identity(item: &Item) -> Option<(u8, &str)> {
        match item {
            Item::Function(f) => Some((0, f.name.as_str())),
            Item::Class(c) => Some((1, c.name.as_str())),
            Item::Interface(i) => Some((2, i.name.as_str())),
            Item::Enum(e) => Some((3, e.name.as_str())),
            Item::Effect(_) => None,
        }
    }
    for (index, item) in program.items.iter().enumerate() {
        let Some((kind, name)) = identity(item) else {
            continue;
        };
        let key = (kind, executable_name(name));
        representatives
            .entry(key)
            .and_modify(|selected| {
                if name < identity(&program.items[*selected]).expect("declaration").1 {
                    *selected = index;
                }
            })
            .or_insert(index);
    }
    // Deferred method requests can populate different members on equivalent
    // class instances. Retain their union, each with its checked body identity.
    let mut methods: HashMap<usize, HashMap<String, (String, &crate::parser::ast::MethodDecl)>> =
        HashMap::new();
    for item in &program.items {
        let Item::Class(class) = item else {
            continue;
        };
        let selected = representatives[&(1, executable_name(&class.name))];
        let target = methods.entry(selected).or_default();
        for method in &class.methods {
            let key = executable_name(&method.name);
            let source = format!("{}::{}", class.name, method.name);
            match target.entry(key) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert((source, method));
                }
                std::collections::hash_map::Entry::Occupied(mut entry)
                    if source < entry.get().0 =>
                {
                    entry.insert((source, method));
                }
                _ => {}
            }
        }
    }
    let mut methods: HashMap<_, HashMap<_, _>> = methods
        .into_iter()
        .map(|(index, selected)| {
            (
                index,
                selected
                    .into_iter()
                    .map(|(key, (source, method))| (key, (source, method.clone())))
                    .collect(),
            )
        })
        .collect();
    let mut items = Vec::with_capacity(representatives.len());
    for (index, mut item) in program.items.into_iter().enumerate() {
        if let Some((kind, name)) = identity(&item)
            && representatives[&(kind, executable_name(name))] != index
        {
            continue;
        }
        if let Item::Class(class) = &mut item {
            let mut selected = methods.remove(&index).unwrap_or_default();
            let mut ordered = Vec::with_capacity(selected.len());
            for method in &class.methods {
                if let Some((_, method)) = selected.remove(&executable_name(&method.name)) {
                    ordered.push(method);
                }
            }
            let mut remainder: Vec<_> = selected.into_iter().collect();
            remainder.sort_by(|a, b| a.0.cmp(&b.0));
            ordered.extend(remainder.into_iter().map(|(_, (_, method))| method));
            class.methods = ordered;
        }
        items.push(item);
    }
    program.items = items;
    program
}
