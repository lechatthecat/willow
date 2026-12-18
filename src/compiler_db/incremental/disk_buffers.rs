//! A snapshot-local immutable byte pool. Parse owner projections, input values,
//! typed results and derived results reference the same bytes instead of each
//! serializing/compressing their own copy. References never cross generations.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(crate) struct Buffer(pub(super) Bytes);
impl Buffer {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}
#[derive(Default)]
pub(crate) struct Buffers {
    records: Vec<Buffer>,
    uses: usize,
    requested_bytes: usize,
    slots: HashMap<Bytes, usize>,
}
impl Buffers {
    pub(crate) fn finish(self) -> Vec<Buffer> {
        crate::query_stats::query_cache(|| {
            serde_json::json!({"cache_output": {
                "immutable_buffers": self.records.len(), "buffer_references": self.uses,
                "shared_buffer_bytes": self.records.iter().map(Buffer::len).sum::<usize>(),
                "logical_buffer_bytes": self.requested_bytes
            }})
            .to_string()
        });
        self.records
    }
    fn intern(&mut self, bytes: &Bytes) -> usize {
        self.uses += 1;
        self.requested_bytes += bytes.len();
        if let Some(&index) = self.slots.get(bytes) {
            return index;
        }
        let bytes = bytes.clone();
        let index = self.records.len();
        self.records.push(Buffer(bytes.clone()));
        self.slots.insert(bytes, index);
        index
    }
}
fn get(buffers: &[Buffer], index: usize) -> Result<Bytes> {
    buffers
        .get(index)
        .map(|b| b.0.clone())
        .ok_or_else(|| anyhow::anyhow!("invalid shared query buffer"))
}
#[derive(Serialize, Deserialize)]
struct Parsed {
    wire: usize,
    canonical: usize,
    tokens: usize,
    declarations: usize,
    imports: usize,
    owners: HashMap<SourceOwner, (usize, usize)>,
    owner_spans: HashMap<SourceOwner, Span>,
}
#[derive(Serialize, Deserialize)]
struct Typed {
    syntax_node: QueryNode,
    syntax_revision: super::super::tracked::Revision,
    result: usize,
}
#[derive(Serialize, Deserialize)]
struct Derived {
    wire: usize,
    canonical: usize,
    epoch: u64,
}
fn typed<T: 'static>(value: &QueryValue) -> Result<&T> {
    value
        .downcast()
        .ok_or_else(|| anyhow::anyhow!("disk payload type mismatch"))
}
pub(super) fn encode(
    kind: DiskKind,
    value: &QueryValue,
    buffers: &mut Buffers,
) -> Result<Option<Box<serde_json::value::RawValue>>> {
    use serde_json::value::to_raw_value;
    Ok(Some(match kind {
        DiskKind::Compact => to_raw_value(&buffers.intern(&typed::<CompactJson>(value)?.bytes))?,
        DiskKind::Scope => {
            let scope = typed::<ScopeValue>(value)?;
            to_raw_value(&(
                buffers.intern(&scope.declarations.bytes),
                buffers.intern(&scope.common.bytes),
            ))?
        }
        DiskKind::Parsed => {
            let p = typed::<ParsedValue>(value)?;
            to_raw_value(&Parsed {
                wire: buffers.intern(&p.wire),
                canonical: buffers.intern(&p.canonical),
                tokens: buffers.intern(&p.tokens),
                declarations: buffers.intern(&p.declarations.bytes),
                imports: buffers.intern(&p.imports.bytes),
                owners: p
                    .owners
                    .iter()
                    .map(|(owner, (signature, body))| {
                        (
                            owner.clone(),
                            (
                                buffers.intern(&signature.bytes),
                                buffers.intern(&body.bytes),
                            ),
                        )
                    })
                    .collect(),
                owner_spans: p.owner_spans.clone(),
            })?
        }
        DiskKind::Typed => {
            let p = typed::<TypedBodyValue>(value)?;
            to_raw_value(&Typed {
                syntax_node: p.syntax_node.clone(),
                syntax_revision: p.syntax_revision,
                result: buffers.intern(&p.result.bytes),
            })?
        }
        DiskKind::Derived => {
            let p = typed::<DerivedValue>(value)?;
            to_raw_value(&Derived {
                wire: buffers.intern(&p.wire),
                canonical: buffers.intern(&p.canonical),
                epoch: p.epoch,
            })?
        }
        _ => return Ok(None),
    }))
}
pub(super) fn decode(
    kind: DiskKind,
    payload: &str,
    fingerprint: ResultFingerprint,
    buffers: &[Buffer],
) -> Result<Option<QueryValue>> {
    let compact = |index| get(buffers, index).map(|bytes| CompactJson { bytes });
    Ok(Some(match kind {
        DiskKind::Compact => QueryValue::new(compact(serde_json::from_str(payload)?)?, fingerprint),
        DiskKind::Scope => {
            let (own, common) = serde_json::from_str(payload)?;
            QueryValue::new(
                ScopeValue {
                    declarations: compact(own)?,
                    common: compact(common)?,
                },
                fingerprint,
            )
        }
        DiskKind::Parsed => {
            let p: Parsed = serde_json::from_str(payload)?;
            QueryValue::new(
                ParsedValue {
                    wire: get(buffers, p.wire)?,
                    canonical: get(buffers, p.canonical)?,
                    tokens: get(buffers, p.tokens)?,
                    declarations: compact(p.declarations)?,
                    imports: compact(p.imports)?,
                    owners: p
                        .owners
                        .into_iter()
                        .map(|(owner, (signature, body))| {
                            Ok((owner, (compact(signature)?, compact(body)?)))
                        })
                        .collect::<Result<_>>()?,
                    owner_spans: p.owner_spans,
                },
                fingerprint,
            )
        }
        DiskKind::Typed => {
            let p: Typed = serde_json::from_str(payload)?;
            QueryValue::new(
                TypedBodyValue {
                    syntax_node: p.syntax_node,
                    syntax_revision: p.syntax_revision,
                    result: compact(p.result)?,
                },
                fingerprint,
            )
        }
        DiskKind::Derived => {
            let p: Derived = serde_json::from_str(payload)?;
            QueryValue::new(
                DerivedValue {
                    wire: get(buffers, p.wire)?,
                    canonical: get(buffers, p.canonical)?,
                    epoch: p.epoch,
                },
                fingerprint,
            )
        }
        _ => return Ok(None),
    }))
}
