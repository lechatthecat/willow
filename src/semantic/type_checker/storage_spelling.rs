use super::*;

/// A signature registered from another module keeps its source spelling, so a
/// bundled storage class (`Array<T>`) must become its storage type there, as
/// `normalize_type` does for a module's own annotations. `templates` holds only
/// the storage-backed class templates. A unit that never names `Array` itself
/// has no template for it, yet still meets it in an importer's signature;
/// that spelling is the bundled class, whose storage is the array type.
pub(crate) fn bundled_storage_spelling(
    templates: &HashMap<String, std::rc::Rc<ClassDecl>>,
    ty: &Type,
) -> Type {
    ty.rewrite_generics(|name, mut args| {
        let template = templates.get(&name).or_else(|| {
            (name == "Array")
                .then(|| templates.get("$std::collections::Array"))
                .flatten()
        });
        match template {
            Some(template)
                if args.len() == template.type_params.len()
                    && let Some(storage) = &template.abi_storage =>
            {
                let bindings = template.type_params.iter().cloned().zip(args).collect();
                crate::semantic::generic_inference::substitute(storage, &bindings)
            }
            None if args.len() == 1
                && matches!(name.as_str(), "Array" | "$std::collections::Array") =>
            {
                Type::Array(Box::new(args.pop().expect("one argument")))
            }
            _ => Type::Generic(name, args),
        }
    })
}
