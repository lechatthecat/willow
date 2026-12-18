//! Immutable indexed summary records. Opening a store reads only its footer;
//! a lookup reads O(log records) fixed-size index entries and one checked value.
use super::*;
use std::io::{Read, Seek, SeekFrom, Write};

const MAGIC: &[u8; 8] = b"WLSUM002";
const ROW: u64 = 48;
const FOOTER: u64 = 24;
const RECORD_LIMIT: u64 = 16 * 1024 * 1024;

fn key(name: &str) -> [u8; 32] {
    Sha256::digest(name.as_bytes()).into()
}

pub(crate) struct Writer<'a> {
    file: &'a mut std::fs::File,
    rows: Vec<([u8; 32], u64, u64)>,
    position: u64,
}
/// The immutable, encoded representation is shared between the live
/// summary index and its optional restart checkpoint.
pub(crate) enum Packed {
    Single(Box<[u8]>),
    Page(std::sync::Arc<Vec<u8>>, std::ops::Range<usize>),
}
impl Packed {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Single(value) => value,
            Self::Page(page, range) => &page[range.clone()],
        }
    }
    /// Compact cold output as it is produced. Bounded pages keep unrelated
    /// edits from pinning the entire original payload or copying other records.
    pub(crate) fn compact<'a>(records: impl Iterator<Item = &'a mut Self>) {
        let mut page = Vec::new();
        let mut entries = Vec::new();
        for record in records {
            let start = page.len();
            page.extend_from_slice(record.bytes());
            entries.push((record, start..page.len()));
            if page.len() >= 64 * 1024 {
                Self::finish_page(&mut page, &mut entries);
            }
        }
        Self::finish_page(&mut page, &mut entries);
    }
    fn finish_page(page: &mut Vec<u8>, entries: &mut Vec<(&mut Self, std::ops::Range<usize>)>) {
        if entries.len() > 1 {
            page.shrink_to_fit();
            let bytes = std::sync::Arc::new(std::mem::take(page));
            for (entry, range) in entries.drain(..) {
                *entry = Self::Page(bytes.clone(), range);
            }
        } else {
            entries.clear();
            page.clear();
        }
    }

    pub(crate) fn encode(value: &impl Serialize) -> Result<Self> {
        let raw = serde_json::to_vec(value)?;
        anyhow::ensure!(
            raw.len() as u64 <= RECORD_LIMIT,
            "summary record size limit"
        );
        let packed = super::super::incremental::packed_buffer::compress_bytes(&raw, 256)?;
        let (expanded, data) = packed
            .as_deref()
            .map_or((0, raw.as_slice()), |bytes| (raw.len() as u64, bytes));
        let mut payload = Vec::with_capacity(8 + data.len());
        payload.extend_from_slice(&expanded.to_le_bytes());
        payload.extend_from_slice(data);
        Ok(Self::Single(payload.into_boxed_slice()))
    }
    pub(crate) fn expanded_len(&self) -> usize {
        let size = u64::from_le_bytes(self.bytes()[..8].try_into().expect("packed record prefix"))
            as usize;
        if size == 0 {
            self.bytes().len() - 8
        } else {
            size
        }
    }
    pub(crate) fn len(&self) -> usize {
        self.bytes().len()
    }
    pub(crate) fn decode<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        let bytes = self.bytes();
        let expanded = u64::from_le_bytes(bytes[..8].try_into()?);
        if expanded == 0 {
            return Ok(serde_json::from_slice(&bytes[8..])?);
        }
        let raw =
            super::super::incremental::packed_buffer::expand_bytes(expanded as usize, &bytes[8..])?;
        Ok(serde_json::from_slice(&raw)?)
    }
}
impl Writer<'_> {
    pub(crate) fn insert(&mut self, name: &str, value: &impl Serialize) -> Result<()> {
        self.insert_packed(name, &Packed::encode(value)?)
    }
    pub(crate) fn insert_packed(&mut self, name: &str, packed: &Packed) -> Result<()> {
        let payload = packed.bytes();
        let length = payload.len() as u64;
        anyhow::ensure!(
            self.position + 64 + length + (self.rows.len() as u64 + 1) * ROW + FOOTER <= MAX_BYTES,
            "summary store size limit"
        );
        let key = key(name);
        self.file.write_all(&key)?;
        self.file.write_all(&Sha256::digest(payload))?;
        self.file.write_all(payload)?;
        self.rows.push((key, self.position, length));
        self.position += 64 + length;
        Ok(())
    }
    fn finish(mut self) -> Result<()> {
        self.rows.sort_unstable_by_key(|row| row.0);
        anyhow::ensure!(
            self.rows.windows(2).all(|rows| rows[0].0 != rows[1].0),
            "duplicate summary key"
        );
        for (key, offset, length) in &self.rows {
            self.file.write_all(key)?;
            self.file.write_all(&offset.to_le_bytes())?;
            self.file.write_all(&length.to_le_bytes())?;
        }
        self.file.write_all(&self.position.to_le_bytes())?;
        self.file
            .write_all(&(self.rows.len() as u64).to_le_bytes())?;
        self.file.write_all(MAGIC)?;
        self.file.sync_all()?;
        crate::query_stats::query_cache(|| {
            serde_json::json!({"cache_output": {"summary_records": self.rows.len(), "summary_bytes": self.position + self.rows.len() as u64 * ROW + FOOTER}}).to_string()
        });
        Ok(())
    }
}
pub(crate) fn replace(
    path: &Path,
    populate: impl FnOnce(&mut Writer<'_>) -> Result<()>,
) -> Result<()> {
    replace_cache_with(path, |file| {
        let mut writer = Writer {
            file,
            rows: Vec::new(),
            position: 0,
        };
        populate(&mut writer)
            .and_then(|()| writer.finish())
            .map_err(std::io::Error::other)
    })
}
pub(crate) struct Store {
    file: std::fs::File,
    index: u64,
    count: u64,
    pub(crate) index_reads: usize,
    pub(crate) records: usize,
    pub(crate) bytes: usize,
    pub(crate) expanded_bytes: usize,
}
impl Store {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let (mut file, metadata) = crate::regular_file::open(path)?;
        let length = metadata.len();
        anyhow::ensure!(
            (FOOTER..=MAX_BYTES).contains(&length),
            "invalid summary store size"
        );
        file.seek(SeekFrom::End(-(FOOTER as i64)))?;
        let mut footer = [0; FOOTER as usize];
        file.read_exact(&mut footer)?;
        anyhow::ensure!(&footer[16..] == MAGIC, "invalid summary footer");
        let index = u64::from_le_bytes(footer[..8].try_into()?);
        let count = u64::from_le_bytes(footer[8..16].try_into()?);
        anyhow::ensure!(
            count <= MAX_BYTES / ROW && index <= length && index + count * ROW == length - FOOTER,
            "invalid summary index bounds"
        );
        Ok(Self {
            file,
            index,
            count,
            index_reads: 0,
            records: 0,
            bytes: 0,
            expanded_bytes: 0,
        })
    }
    pub(crate) fn read<T: serde::de::DeserializeOwned>(&mut self, name: &str) -> Result<T> {
        let expected = key(name);
        let (mut low, mut high) = (0, self.count);
        while low < high {
            let middle = low + (high - low) / 2;
            self.file.seek(SeekFrom::Start(self.index + middle * ROW))?;
            let mut row = [0; ROW as usize];
            self.file.read_exact(&mut row)?;
            self.index_reads += 1;
            match row[..32].cmp(expected.as_slice()) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => {
                    let offset = u64::from_le_bytes(row[32..40].try_into()?);
                    let length = u64::from_le_bytes(row[40..48].try_into()?);
                    anyhow::ensure!(
                        length <= RECORD_LIMIT + 8
                            && offset <= self.index
                            && 64 + length <= self.index - offset,
                        "invalid summary record bounds"
                    );
                    self.file.seek(SeekFrom::Start(offset))?;
                    let mut header = [0; 64];
                    self.file.read_exact(&mut header)?;
                    anyhow::ensure!(header[..32] == expected, "summary index key mismatch");
                    let mut bytes = vec![0; length as usize];
                    self.file.read_exact(&mut bytes)?;
                    anyhow::ensure!(
                        header[32..] == Sha256::digest(&bytes)[..],
                        "summary checksum mismatch"
                    );
                    self.records += 1;
                    self.bytes += bytes.len();
                    anyhow::ensure!(bytes.len() >= 8, "missing summary encoding");
                    let expanded = u64::from_le_bytes(bytes[..8].try_into()?);
                    anyhow::ensure!(expanded <= RECORD_LIMIT, "expanded summary size limit");
                    self.expanded_bytes += if expanded == 0 {
                        bytes.len() - 8
                    } else {
                        expanded as usize
                    };
                    return Packed::Single(bytes.into_boxed_slice()).decode();
                }
            }
        }
        anyhow::bail!("summary key absent")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn summary_store_selective_reads_and_corruption_are_bounded() {
        let root =
            std::env::temp_dir().join(format!("willow-summary-store-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("summaries");
        for size in [32, 256, 2000] {
            replace(&path, |writer| {
                for i in 0..size {
                    writer.insert(&format!("function/{i}"), &vec![i; 512])?;
                }
                Ok(())
            })
            .unwrap();
            let mut store = Store::open(&path).unwrap();
            for i in [0, size / 2, size - 1] {
                assert_eq!(
                    store.read::<Vec<usize>>(&format!("function/{i}")).unwrap(),
                    vec![i; 512]
                );
            }
            assert_eq!(store.records, 3);
            assert!(
                store.bytes < store.expanded_bytes,
                "records compress independently without reading unrelated summaries"
            );
            assert!(store.index_reads <= 3 * (usize::BITS - size.leading_zeros()) as usize);
            assert!(store.read::<Vec<usize>>("absent").is_err());
            let before = std::fs::read(&path).unwrap();
            assert!(
                replace(&path, |writer| {
                    writer.insert("same", &1)?;
                    writer.insert("same", &2)
                })
                .is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
            let mut damaged = before.clone();
            damaged[64] ^= 1;
            std::fs::write(&path, damaged).unwrap();
            assert!(
                Store::open(&path)
                    .unwrap()
                    .read::<Vec<usize>>("function/0")
                    .is_err()
            );
            let mut damaged = before;
            let end = damaged.len();
            damaged[end - 24..end - 16].fill(255);
            std::fs::write(&path, damaged).unwrap();
            assert!(Store::open(&path).is_err());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
