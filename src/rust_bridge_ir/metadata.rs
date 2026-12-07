//! Persistent bridge metadata with shared definition tables. Compiler IR keeps
//! Arc references; the cache artifact uses deterministic first-use indices.
use super::{BridgeEnum, RecordDefinitions, RustBridgeSymbol};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Serialize)]
struct Metadata<'a> {
    record_tables: Vec<&'a RecordDefinitions>,
    enum_tables: Vec<&'a Vec<BridgeEnum>>,
    functions: Vec<Function>,
}

#[derive(Serialize, Deserialize)]
struct Function {
    records: Option<usize>,
    enums: Option<usize>,
    native_records: Option<usize>,
    symbol: RustBridgeSymbol,
}

fn intern<'a, T>(
    value: &'a T,
    identity: *const (),
    empty: bool,
    indices: &mut HashMap<*const (), usize>,
    tables: &mut Vec<&'a T>,
) -> Option<usize> {
    if empty {
        return None;
    }
    Some(*indices.entry(identity).or_insert_with(|| {
        let index = tables.len();
        tables.push(value);
        index
    }))
}

/// Both the persisted diagnostic artifact and build key use these bytes. No
/// pointer value is serialized; table order follows symbol order, not hash order.
fn shared_metadata(symbols: &[RustBridgeSymbol]) -> Metadata<'_> {
    let mut metadata = Metadata {
        record_tables: Vec::new(),
        enum_tables: Vec::new(),
        functions: Vec::with_capacity(symbols.len()),
    };
    let mut records = HashMap::new();
    let mut enums = HashMap::new();
    for symbol in symbols {
        let [record_table, native_table] = [&symbol.records, &symbol.native_records].map(|value| {
            intern(
                value,
                Arc::as_ptr(&value.0).cast(),
                value.is_empty(),
                &mut records,
                &mut metadata.record_tables,
            )
        });
        let enum_table = intern(
            symbol.enums.as_ref(),
            Arc::as_ptr(&symbol.enums).cast(),
            symbol.enums.is_empty(),
            &mut enums,
            &mut metadata.enum_tables,
        );
        // Cloning the IR retains shared arrays; clearing them before serialization
        // avoids visiting their contents for each function. All remaining fields
        // are serialized normally, including future additions to the symbol IR.
        let mut symbol = symbol.clone();
        symbol.records = Default::default();
        symbol.enums = Default::default();
        symbol.native_records = Default::default();
        metadata.functions.push(Function {
            records: record_table,
            enums: enum_table,
            native_records: native_table,
            symbol,
        });
    }
    metadata
}

pub(crate) fn encode(symbols: &[RustBridgeSymbol]) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec_pretty(&shared_metadata(symbols))
}

pub(crate) fn serialize<S: serde::Serializer>(
    symbols: &[RustBridgeSymbol],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    shared_metadata(symbols).serialize(serializer)
}

pub(crate) fn deserialize<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<RustBridgeSymbol>, D::Error> {
    #[derive(Deserialize)]
    struct Owned {
        record_tables: Vec<RecordDefinitions>,
        enum_tables: Vec<Arc<Vec<BridgeEnum>>>,
        functions: Vec<Function>,
    }
    use serde::de::Error;
    let metadata = Owned::deserialize(deserializer)?;
    let mut symbols = Vec::with_capacity(metadata.functions.len());
    for mut function in metadata.functions {
        for (index, slot) in [
            (function.records, &mut function.symbol.records),
            (function.native_records, &mut function.symbol.native_records),
        ] {
            if let Some(index) = index {
                *slot = metadata
                    .record_tables
                    .get(index)
                    .ok_or_else(|| D::Error::custom("invalid bridge record table index"))?
                    .clone();
            }
        }
        if let Some(index) = function.enums {
            function.symbol.enums = metadata
                .enum_tables
                .get(index)
                .ok_or_else(|| D::Error::custom("invalid bridge enum table index"))?
                .clone();
        }
        symbols.push(function.symbol);
    }
    Ok(symbols)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_bridge_ir::{Record, Scalar};

    #[test]
    fn metadata_preserves_scalar_symbols_without_tables() {
        let symbol = RustBridgeSymbol::new("echo".into(), vec![Scalar::I64], Scalar::I64);
        let encoded = encode(std::slice::from_ref(&symbol)).unwrap();
        let metadata: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(metadata["record_tables"], serde_json::json!([]));
        assert_eq!(metadata["enum_tables"], serde_json::json!([]));
        let function = &metadata["functions"][0];
        assert!(function["records"].is_null());
        assert!(function["enums"].is_null());
        assert!(function["native_records"].is_null());
        assert_eq!(function["symbol"], serde_json::to_value(symbol).unwrap());
        let empty: serde_json::Value = serde_json::from_slice(&encode(&[]).unwrap()).unwrap();
        assert_eq!(empty["functions"], serde_json::json!([]));
    }

    #[test]
    fn metadata_includes_descriptor_changes_and_keeps_distinct_tables() {
        let mut symbol = RustBridgeSymbol::new("echo".into(), vec![], Scalar::Void);
        symbol.native_records = vec![Record {
            name: "R".into(),
            fields: vec![("value".into(), Scalar::I64)],
        }]
        .into();
        let before = encode(std::slice::from_ref(&symbol)).unwrap();
        let mut changed = symbol.clone();
        changed.native_records[0].fields[0].1 = Scalar::String;
        assert_ne!(before, encode(std::slice::from_ref(&changed)).unwrap());
        let metadata: serde_json::Value =
            serde_json::from_slice(&encode(&[symbol, changed]).unwrap()).unwrap();
        assert_eq!(metadata["record_tables"].as_array().unwrap().len(), 2);
        assert_ne!(
            metadata["functions"][0]["native_records"],
            metadata["functions"][1]["native_records"]
        );
    }
}
