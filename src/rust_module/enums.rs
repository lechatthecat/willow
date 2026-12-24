//! Syntax-only enum interfaces and exhaustive, name-based native conversions.
use super::*;

pub(super) fn collect<'a>(d: &mut Deriver<'a>, syntax: &'a syn::File) -> Result<(), Diagnostic> {
    for item in &syntax.items {
        if let syn::Item::Enum(e) = item
            && matches!(e.vis, syn::Visibility::Public(_))
        {
            let name = d.export_name(&e.ident)?;
            if d.enums.insert(name.clone(), e).is_some() {
                return Err(d.error(e.ident.span(), format!("duplicate exported enum `{name}`")));
            }
            for field in e.variants.iter().flat_map(|v| &v.fields) {
                HandleUses(&mut d.opaque).visit_type(&field.ty);
            }
            if e.variants.iter().flat_map(|v| &v.fields).any(
                |field| !matches!(&field.ty, syn::Type::Tuple(tuple) if tuple.elems.is_empty()),
            ) {
                d.payload_enums.insert(name);
            }
        }
    }
    Ok(())
}

impl RecordInterfaces {
    pub(super) fn add_enum(
        &mut self,
        d: &Deriver<'_>,
        e: &syn::ItemEnum,
        program: &mut Program,
    ) -> Result<(), Diagnostic> {
        d.generics(&e.generics)?;
        d.attributes(&e.attrs)?;
        if let Some(attr) = e.attrs.iter().find(|a| a.path().is_ident("repr")) {
            return Err(d.error(attr.span(), "repr-dependent enums are unsupported"));
        }
        let name = d.export_name(&e.ident)?;
        if d.structs.contains_key(&name) {
            return Err(d.error(e.ident.span(), "duplicate exported type"));
        }
        let unique = format!("{}_{name}", d.module);
        let mut variants = Vec::new();
        let mut wire_variants = Vec::new();
        let mut names = HashSet::new();
        let mut input = String::new();
        let mut output = String::new();
        let mut owned = String::new();
        let mut supports_input = true;
        for variant in &e.variants {
            d.attributes(&variant.attrs)?;
            if let Some((_, expr)) = &variant.discriminant {
                return Err(d.error(expr.span(), "explicit enum discriminants are unsupported"));
            }
            let vn = d.export_name(&variant.ident)?;
            if !names.insert(vn.clone()) {
                return Err(d.error(variant.span(), "duplicate enum variant"));
            }
            let mut types = Vec::new();
            let mut field_names = HashSet::new();
            for field in &variant.fields {
                d.attributes(&field.attrs)?;
                if let Some(id) = &field.ident {
                    let n = d.export_name(id)?;
                    if !field_names.insert(n) {
                        return Err(d.error(field.span(), "duplicate enum field"));
                    }
                }
                let ty = d.ty(&field.ty, false)?;
                supports_input &= !ty.contains_owned_handle();
                types.push(ty);
            }
            variants.push(EnumVariant {
                name: vn.clone(),
                payload: types
                    .iter()
                    .filter(|t| !unit(t))
                    .map(NativeType::willow)
                    .collect(),
                span: d.span(variant.span()),
            });
            wire_variants.push((
                vn.clone(),
                types
                    .iter()
                    .filter(|t| !unit(t))
                    .map(|t| t.scalar(&d.module))
                    .collect(),
            ));
            let native = format!("crate::{}::r#{name}::r#{vn}", d.module);
            let wire = format!("crate::enums::r#{unique}::r#{vn}");
            let bindings: Vec<_> = (0..types.len()).map(|i| format!("f{i}")).collect();
            let native_pattern = construct(&native, &variant.fields, &bindings);
            // Willow has void, not a unit value. Erase zero-sized Rust unit
            // fields from the wire and restore () only in native constructors.
            let wire_bindings: Vec<_> = bindings
                .iter()
                .zip(&types)
                .filter(|(_, t)| !unit(t))
                .map(|(v, _)| v.clone())
                .collect();
            let wire_pattern = tuple(&wire, &wire_bindings);
            let to_native: Vec<_> = types
                .iter()
                .zip(&bindings)
                .map(|(t, v)| {
                    if unit(t) {
                        "()".into()
                    } else {
                        t.convert(v, &d.module, true)
                    }
                })
                .collect();
            let from_native: Vec<_> = types
                .iter()
                .zip(&bindings)
                .filter(|(t, _)| !unit(t))
                .map(|(t, v)| t.convert(v, &d.module, false))
                .collect();
            writeln!(
                input,
                "{wire_pattern} => {},",
                construct(&native, &variant.fields, &to_native)
            )
            .expect("String write");
            writeln!(
                output,
                "{native_pattern} => {},",
                tuple(&wire, &from_native)
            )
            .expect("String write");
            if supports_input {
                let converted: Vec<_> = types
                    .iter()
                    .zip(&bindings)
                    .map(|(t, v)| {
                        let mut out = String::new();
                        if unit(t) {
                            out.push_str("()");
                        } else {
                            t.append_owned_conversion(&mut out, v, &d.module);
                        }
                        out
                    })
                    .collect();
                writeln!(
                    owned,
                    "{wire_pattern} => {},",
                    construct(&native, &variant.fields, &converted)
                )
                .expect("String write");
            }
        }
        // No wildcard: added/removed variants in stale Rust source must fail to compile.
        // Reordering is safe because each arm names the native variant explicitly.
        writeln!(self.helpers, "fn from_native_{unique}(v: crate::{}::r#{name}) -> crate::enum_outputs::{unique} {{ match v {{ {output} }} }}", d.module).expect("String write");
        self.input_helpers.insert(unique.clone(), format!("fn to_native_{unique}(v: crate::enum_inputs::{unique}<'_>) -> crate::{}::r#{name} {{ match v {{ {input} }} }}\n", d.module));
        if supports_input {
            // Empty enums cannot be matched by reference exhaustively.
            let owned_match = if variants.is_empty() {
                "match *v {}".into()
            } else {
                format!("match v {{ {owned} }}")
            };
            self.owned_input_helpers.insert(unique.clone(), format!("fn to_native_owned_{unique}(v: &mut crate::enum_owned::{unique}) -> crate::{}::r#{name} {{ {owned_match} }}\n", d.module));
        }
        self.enums.insert(
            unique.clone(),
            BridgeEnum {
                name: unique,
                variants: wire_variants,
            },
        );
        program.items.push(Item::Enum(EnumDecl {
            name,
            public: true,
            type_params: vec![],
            bounds: Vec::new(),
            variants,
            span: d.span(e.span()),
        }));
        Ok(())
    }
}

fn unit(ty: &NativeType) -> bool {
    matches!(ty, NativeType::Value(Scalar::Void))
}

fn tuple(path: &str, fields: &[String]) -> String {
    if fields.is_empty() {
        path.into()
    } else {
        format!("{path}({})", fields.join(","))
    }
}
fn construct(path: &str, fields: &syn::Fields, values: &[String]) -> String {
    match fields {
        syn::Fields::Unit => path.into(),
        syn::Fields::Unnamed(_) => format!("{path}({})", values.join(",")),
        syn::Fields::Named(fields) => format!(
            "{path} {{ {} }}",
            fields
                .named
                .iter()
                .zip(values)
                .map(|(f, v)| format!("r#{}: {v}", ident(f.ident.as_ref().expect("named field"))))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

pub(super) fn resolve_definitions(
    symbol: &mut RustBridgeSymbol,
    records: &HashMap<String, Record>,
    enums: &HashMap<String, BridgeEnum>,
) {
    let mut seen = HashSet::new();
    let mut pending: Vec<_> = symbol
        .input_types
        .iter()
        .chain([&symbol.output_type])
        .collect();
    let mut used_records = Vec::new();
    let mut used_enums = Vec::new();
    while let Some(ty) = pending.pop() {
        match ty {
            Scalar::Record(name) if seen.insert(name) => {
                let record = &records[name];
                used_records.push(record.clone());
                pending.extend(record.fields.iter().map(|(_, t)| t));
            }
            Scalar::Enum(name, _) if seen.insert(name) => {
                let e = &enums[name];
                used_enums.push(e.clone());
                pending.extend(e.variants.iter().flat_map(|(_, f)| f));
            }
            Scalar::Option(t) | Scalar::Array(t) => pending.push(t),
            Scalar::Result(a, b) => {
                pending.push(a);
                pending.push(b);
            }
            _ => {}
        }
    }
    symbol.records = used_records.into();
    symbol.enums = std::sync::Arc::new(used_enums);
}
