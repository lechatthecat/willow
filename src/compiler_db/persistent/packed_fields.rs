//! Bound each compressed record group and stream its encoding. Repeated
//! syntax/typed records no longer multiply the outer JSON token scan and hash.
use super::*;
use std::io::{Read, Write};
pub(super) struct Limited<W> {
    pub(super) inner: W,
    pub(super) bytes: usize,
}
impl<W: Write> Write for Limited<W> {
    fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
        if input.len() as u64 > MAX_BYTES.saturating_sub(self.bytes as u64) {
            return Err(std::io::Error::other("expanded cache group size limit"));
        }
        let n = self.inner.write(input)?;
        self.bytes += n;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
pub(super) fn encode(value: &impl Serialize) -> Result<(usize, String)> {
    let encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut writer = std::io::BufWriter::with_capacity(
        64 * 1024,
        Limited {
            inner: encoder,
            bytes: 0,
        },
    );
    serde_json::to_writer(&mut writer, value)?;
    let writer = writer.into_inner().map_err(|error| error.into_error())?;
    Ok((
        writer.bytes,
        super::super::incremental::packed_buffer::encode_bytes(&writer.inner.finish()?),
    ))
}
pub(super) fn decode<T: serde::de::DeserializeOwned>((length, text): (usize, String)) -> Result<T> {
    anyhow::ensure!(
        length as u64 <= MAX_BYTES,
        "expanded cache group size limit"
    );
    let packed = super::super::incremental::packed_buffer::decode_bytes(&text)?;
    let mut decoder = flate2::read::ZlibDecoder::new(packed.as_slice());
    let mut bytes = Vec::new();
    decoder
        .by_ref()
        .take(length as u64 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() == length && decoder.total_in() == packed.len() as u64,
        "invalid compressed cache group"
    );
    crate::query_stats::query_cache(|| {
        serde_json::json!({"cache_restoration": {"group_expanded_bytes": length, "group_compressed_bytes": packed.len()}}).to_string()
    });
    Ok(serde_json::from_slice(&bytes)?)
}
pub(super) fn serialize<S: serde::Serializer, T: Serialize>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    encode(value)
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}
pub(super) fn deserialize<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    deserializer: D,
) -> Result<T, D::Error> {
    decode(<(usize, String)>::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packed_snapshot_groups_preserve_values_and_bound_corruption() {
        for value in [
            serde_json::json!(null),
            serde_json::json!({"unicode":"日本語","payload":vec!["repeated"; 4096]}),
        ] {
            let wire = encode(&value).unwrap();
            assert_eq!(decode::<serde_json::Value>(wire.clone()).unwrap(), value);
            assert!(decode::<serde_json::Value>((wire.0 + 1, wire.1.clone())).is_err());
            assert!(decode::<serde_json::Value>((usize::MAX, wire.1.clone())).is_err());
            assert!(
                decode::<serde_json::Value>((wire.0, wire.1[..wire.1.len() - 2].to_owned()))
                    .is_err()
            );
            assert!(decode::<serde_json::Value>((wire.0, wire.1 + "00")).is_err());
        }
    }
}
