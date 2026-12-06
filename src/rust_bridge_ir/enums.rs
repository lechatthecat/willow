//! Shared enum wire declarations and constant-tag dispatch, independent of Rust layout.
use super::{BridgeEnum, RustBridgeSymbol};
use std::fmt::Write;

pub(super) fn enum_support(source: &mut String, symbols: &[RustBridgeSymbol]) {
    let owned_support = symbols.iter().any(|s| s.is_async || s.uses_blocking_pool());
    let mut seen = std::collections::HashMap::new();
    let mut enums = Vec::new();
    let mut groups = std::collections::HashSet::new();
    for e in symbols.iter().flat_map(|s| {
        let fresh = groups.insert(std::sync::Arc::as_ptr(&s.enums));
        s.enums
            .iter()
            .take(if fresh { s.enums.len() } else { 0 })
            .chain(s.native.iter().flat_map(|n| n.enum_definitions.iter()))
    }) {
        if let Some(previous) = seen.insert(&e.name, e) {
            if previous != e {
                writeln!(
                    source,
                    "compile_error!({:?});",
                    format!(
                        "rust_bridge_signature_mismatch: conflicting enum {}",
                        e.name
                    )
                )
                .expect("String write");
            }
        } else {
            enums.push(e);
        }
    }
    if enums.is_empty() {
        return;
    }
    source.push_str("#[allow(dead_code, reason = \"Shared enum support\")] pub mod enums {\n");
    for e in &enums {
        write!(source, "pub enum r#{}", e.name).expect("String write");
        let count = e.variants.iter().map(|(_, f)| f.len()).sum::<usize>();
        if count != 0 {
            write!(
                source,
                "<{}>",
                (0..count)
                    .map(|i| format!("T{i}"))
                    .collect::<Vec<_>>()
                    .join(",")
            )
            .expect("String write");
        }
        source.push_str(" {\n");
        let mut index = 0;
        for (name, fields) in &e.variants {
            write!(source, "r#{name}").expect("String write");
            if !fields.is_empty() {
                source.push('(');
                for _ in fields {
                    write!(source, "T{index},").expect("String write");
                    index += 1;
                }
                source.push(')');
            }
            source.push_str(",\n");
        }
        source.push_str("}\n");
    }
    source.push_str("}\n");
    // Generate all aliases; owned helpers are needed by the pool as well as async calls.
    for mode in ["inputs", "outputs", "owned"] {
        if mode == "owned" && !owned_support {
            continue;
        }
        writeln!(
            source,
            "#[allow(dead_code, reason = \"Shared enum support\")] pub mod enum_{mode} {{"
        )
        .expect("String write");
        for e in &enums {
            write!(
                source,
                "pub type r#{}{} = crate::enums::r#{}",
                e.name,
                if mode == "inputs" { "<'a>" } else { "" },
                e.name
            )
            .expect("String write");
            if e.variants.iter().any(|(_, f)| !f.is_empty()) {
                source.push('<');
                for ty in e.variants.iter().flat_map(|(_, f)| f) {
                    if mode == "owned" {
                        ty.append_owned_type(source);
                    } else {
                        ty.append_rust_type(source, mode == "inputs", Some("'a"));
                    }
                    source.push(',');
                }
                source.push('>');
            }
            source.push_str(";\n");
        }
        source.push_str("}\n");
    }
    for e in enums {
        decode(source, e, false);
        // Only emit owned conversion support if its transitive record aliases also exist.
        if owned_support {
            decode(source, e, true);
            borrow(source, e);
        }
        encode(source, e);
    }
}
fn header(source: &mut String) {
    source.push_str("#[allow(non_snake_case, dead_code, unused_variables, reason = \"Generated enum conversion preserves source names\")] ");
}
fn constructor(e: &BridgeEnum, variant: &str, fields: &[String]) -> String {
    let path = format!("enums::r#{}::r#{variant}", e.name);
    if fields.is_empty() {
        path
    } else {
        format!("{path}({})", fields.join(","))
    }
}
fn decode(source: &mut String, e: &BridgeEnum, owned: bool) {
    header(source);
    let (prefix, module, life) = if owned {
        ("owned_", "owned", "")
    } else {
        ("", "inputs", "<'_>")
    };
    writeln!(source, "fn decode_{prefix}enum_{}(frame: &BridgeFrame, value: BridgeValue) -> enum_{module}::r#{}{life} {{", e.name, e.name).expect("String write");
    let tag = if e.fieldless() {
        "value.low"
    } else {
        source.push_str("frame.root(value.low);\n");
        "frame.tag(value)"
    };
    writeln!(source, "match {tag} {{").expect("String write");
    let mut serial = 0;
    for (tag, (name, fields)) in e.variants.iter().enumerate() {
        writeln!(source, "{tag} => {{").expect("String write");
        let mut offset = 1;
        let mut values = Vec::new();
        for ty in fields {
            writeln!(
                source,
                "let p{offset} = frame.record_get(value.low, {offset}, {});",
                ty.pair()
            )
            .expect("String write");
            values.push(ty.decode_mode(source, &format!("p{offset}"), &mut serial, owned));
            offset += 1 + usize::from(ty.pair());
        }
        writeln!(source, "{} }},", constructor(e, name, &values)).expect("String write");
    }
    source.push_str("_ => panic!(\"invalid enum tag at Rust boundary\"), } }\n");
}
fn borrow(source: &mut String, e: &BridgeEnum) {
    header(source);
    writeln!(
        source,
        "fn borrow_enum_{}(value: &mut enum_owned::r#{}) -> enum_inputs::r#{}<'_> {{",
        e.name, e.name, e.name
    )
    .expect("String write");
    if e.variants.is_empty() {
        source.push_str("match *value {} }\n");
        return;
    }
    source.push_str("match value {\n");
    let mut serial = 0;
    for (name, fields) in &e.variants {
        let bindings: Vec<_> = (0..fields.len()).map(|i| format!("f{i}")).collect();
        writeln!(source, "{} => {{", constructor(e, name, &bindings)).expect("String write");
        let values: Vec<_> = fields
            .iter()
            .zip(bindings)
            .map(|(t, v)| t.borrow_owned(source, &v, &mut serial))
            .collect();
        writeln!(source, "{} }},", constructor(e, name, &values)).expect("String write");
    }
    source.push_str("} }\n");
}
fn encode(source: &mut String, e: &BridgeEnum) {
    header(source);
    writeln!(source, "fn encode_enum_{}(frame: &BridgeFrame, value: enum_outputs::r#{}) -> BridgeValue {{ match value {{", e.name, e.name).expect("String write");
    let mut serial = 0;
    let fieldless = e.fieldless();
    for (tag, (name, fields)) in e.variants.iter().enumerate() {
        let bindings: Vec<_> = (0..fields.len()).map(|i| format!("f{i}")).collect();
        writeln!(source, "{} => {{", constructor(e, name, &bindings)).expect("String write");
        if fieldless {
            writeln!(source, "BridgeValue {{ low: {tag}, high: 0 }} }},").expect("String write");
            continue;
        }
        let words = 1 + fields
            .iter()
            .map(|t| 1 + usize::from(t.pair()))
            .sum::<usize>();
        let mut bitmap = vec![0u64; words.div_ceil(64) + 1];
        bitmap[0] = (bitmap.len() - 1) as u64;
        let mut offset = 1;
        for ty in fields {
            if ty.reference() {
                bitmap[1 + offset / 64] |= 1 << (offset % 64);
            }
            offset += 1 + usize::from(ty.pair());
        }
        let digest = willow_abi::gc_bitmap_fingerprint(&bitmap[1..]);
        writeln!(
            source,
            "let object = frame.enum_new({tag}, {words}, &{bitmap:?}, {digest});"
        )
        .expect("String write");
        offset = 1;
        for (ty, value) in fields.iter().zip(bindings) {
            let child = ty.encode(source, &value, &mut serial);
            writeln!(
                source,
                "frame.record_set(object, {offset}, {child}, {}, {});",
                ty.pair(),
                ty.reference()
            )
            .expect("String write");
            offset += 1 + usize::from(ty.pair());
        }
        source.push_str("object },\n");
    }
    source.push_str("} }\n");
}
