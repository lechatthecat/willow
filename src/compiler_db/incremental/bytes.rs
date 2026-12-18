//! Immutable compact query payloads. Encode once, keep compressed bytes shared,
//! and expand only the individual value a query consumes.
use super::{ResultFingerprint, packed_buffer};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, sync::Arc};

#[derive(Clone, Debug)]
pub(crate) struct Bytes(Arc<Record>);
#[derive(Debug)]
struct Record {
    bytes: Box<[u8]>,
    expanded: usize,
    fingerprint: ResultFingerprint,
}
impl Bytes {
    #[cfg(test)]
    pub(super) fn ptr_eq(a: &Self, b: &Self) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }
    pub(crate) fn decode(&self) -> anyhow::Result<Cow<'_, [u8]>> {
        if self.0.expanded == 0 {
            return Ok(Cow::Borrowed(&self.0.bytes));
        }
        packed_buffer::expand_bytes(self.0.expanded, &self.0.bytes).map(Cow::Owned)
    }
    pub(in crate::compiler_db) fn retained(&self) -> usize {
        self.0.bytes.len()
    }
    pub(super) fn len(&self) -> usize {
        if self.0.expanded == 0 {
            self.0.bytes.len()
        } else {
            self.0.expanded
        }
    }
    pub(super) fn fingerprint(&self) -> ResultFingerprint {
        self.0.fingerprint
    }
}
impl From<Vec<u8>> for Bytes {
    fn from(bytes: Vec<u8>) -> Self {
        let fingerprint = ResultFingerprint::bytes(&bytes);
        let (bytes, expanded) = match packed_buffer::compress_bytes(&bytes, 512).ok().flatten() {
            Some(packed) if packed.len() < bytes.len() => (packed, bytes.len()),
            _ => (bytes, 0),
        };
        Self(Arc::new(Record {
            bytes: bytes.into_boxed_slice(),
            expanded,
            fingerprint,
        }))
    }
}
impl PartialEq for Bytes {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || (self.0.expanded == other.0.expanded && self.0.bytes == other.0.bytes)
    }
}
impl Eq for Bytes {}
impl std::hash::Hash for Bytes {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0.expanded, state);
        std::hash::Hash::hash(&self.0.bytes, state);
    }
}
impl Serialize for Bytes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (self.0.expanded, packed_buffer::encode_bytes(&self.0.bytes)).serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (expanded, encoded) = <(usize, String)>::deserialize(deserializer)?;
        let bytes = packed_buffer::decode_bytes(&encoded).map_err(serde::de::Error::custom)?;
        let fingerprint = if expanded == 0 {
            ResultFingerprint::bytes(&bytes)
        } else {
            ResultFingerprint::bytes(
                &packed_buffer::expand_bytes(expanded, &bytes).map_err(serde::de::Error::custom)?,
            )
        };
        Ok(Self(Arc::new(Record {
            bytes: bytes.into_boxed_slice(),
            expanded,
            fingerprint,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compact_query_bytes_share_storage_preserve_keys_and_reject_corruption() {
        for raw in [vec![0, 255, 128], vec![b'x'; 64 * 1024]] {
            let value = Bytes::from(raw.clone());
            let shared = value.clone();
            assert!(Bytes::ptr_eq(&value, &shared));
            assert_eq!(value.decode().unwrap().as_ref(), raw);
            assert_eq!(value.fingerprint(), ResultFingerprint::bytes(&raw));
            let wire = serde_json::to_vec(&value).unwrap();
            let restored: Bytes = serde_json::from_slice(&wire).unwrap();
            assert_eq!(restored, value);
            if raw.len() > 512 {
                assert!(value.retained() < raw.len() / 10);
            }
        }
        for bad in [
            serde_json::json!([usize::MAX, "AA=="]),
            serde_json::json!([8192, "AA=="]),
            serde_json::json!([0, "%%invalid%%"]),
        ] {
            assert!(serde_json::from_value::<Bytes>(bad).is_err());
        }
    }
}
