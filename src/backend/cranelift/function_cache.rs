//! Compiler-owned, best-effort machine-code reuse. Each instruction stencil has one
//! bounded slot; Cranelift validates its full instruction/ISA stencil and fixes
//! up current symbol identities and source locations on a hit. Never cache a
//! final object, link result, or an unchecked source-level dependency summary.
use cranelift_codegen::incremental_cache::CacheKvStore;
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    cell::Cell,
    collections::HashSet,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
};
use willow_abi::environment::Setting;

const MAX_ENTRY: u64 = 16 * 1024 * 1024;
const KEY_LEN: usize = 32;
const HEADER_LEN: usize = KEY_LEN * 3;

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", crate::hex::Hex(&Sha256::digest(bytes)))
}

pub(crate) fn cache_path(root: &Path, entry: &Path) -> Option<PathBuf> {
    // The call-site audit inspects optimized CLIF, which a compiled-code hit
    // deliberately does not reconstruct. Honor that explicit diagnostic by
    // taking the normal optimization path, without touching persistent slots.
    if *crate::diagnostic_settings::PANIC_DEPTH_LOAD_LOG
        || Setting::CodegenCache.os().is_some_and(|value| value == "0")
    {
        return None;
    }
    let entry = fs::canonicalize(entry).ok()?;
    Some(
        Setting::CodegenCacheDir
            .os()
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target/willow-codegen-cache"))
            .join(digest(entry.as_os_str().as_encoded_bytes())),
    )
}

#[derive(Default)]
pub(super) struct FunctionCache {
    root: Option<PathBuf>,
    writer: Option<Rc<fs::File>>,
    live: HashSet<String>,
    regenerated: usize,
    reused: usize,
    read_bytes: u64,
    written_bytes: u64,
}

impl FunctionCache {
    pub(super) fn new(root: Option<PathBuf>) -> Self {
        let writer = root.as_deref().and_then(|root| {
            fs::create_dir_all(root).ok()?;
            let mut options = private_file_options();
            options.read(true).create(true).truncate(false);
            let (file, _) =
                crate::regular_file::with_options(&root.join(".lock"), &mut options).ok()?;
            file.try_lock().ok()?;
            Some(Rc::new(file))
        });
        Self {
            root,
            writer,
            ..Self::default()
        }
    }

    pub(super) fn slot(&self) -> Option<Slot> {
        Some(Slot {
            root: self.root.clone()?,
            key: Cell::new(None),
            writer: self.writer.clone(),
            read_bytes: Cell::new(0),
            written_bytes: 0,
        })
    }

    pub(super) fn record(&mut self, reused: bool, slot: &Slot) {
        if let Some(key) = slot.key.get() {
            self.live.insert(slot_name(&key));
        }
        self.reused += usize::from(reused);
        self.regenerated += usize::from(!reused);
        self.read_bytes += slot.read_bytes.get();
        self.written_bytes += slot.written_bytes;
    }

    pub(super) fn record_uncached(&mut self) {
        self.regenerated += 1;
    }

    pub(super) fn finish(self) {
        // The nonblocking writer lease serializes replacement and pruning.
        // Concurrent builds still read complete entries but skip writes. The OS
        // releases the lease on a crash; the next writer retires scratch files.
        // One directory scan, no recursive walk or retained machine-code blobs.
        if self.writer.is_some()
            && let Some(root) = &self.root
            && let Ok(entries) = fs::read_dir(root)
        {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if ((name.ends_with(".cache") && !self.live.contains(name))
                    || name.ends_with(".partial"))
                    && entry.file_type().is_ok_and(|kind| kind.is_file())
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        if *crate::diagnostic_settings::QUERY_STATS
            || *crate::diagnostic_settings::QUERY_CACHE_STATS
        {
            eprintln!(
                "[codegen-cache] functions={} regenerated={} reused={} read_bytes={} written_bytes={}",
                self.regenerated + self.reused,
                self.regenerated,
                self.reused,
                self.read_bytes,
                self.written_bytes,
            );
        }
    }
}

pub(super) struct Slot {
    root: PathBuf,
    key: Cell<Option<[u8; KEY_LEN]>>,
    writer: Option<Rc<fs::File>>,
    read_bytes: Cell<u64>,
    written_bytes: u64,
}

fn slot_name(key: &[u8]) -> String {
    format!("{:x}.cache", crate::hex::Hex(key))
}

impl Slot {
    fn path(&self, key: &[u8]) -> PathBuf {
        self.root.join(slot_name(key))
    }
}

fn private_file_options() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn compiler_key() -> &'static [u8; 32] {
    // Includes compiler sources, ABI and the dependency lockfile. Cranelift's
    // stencil key separately covers target features and code-generation flags.
    static KEY: std::sync::LazyLock<[u8; 32]> = std::sync::LazyLock::new(|| {
        Sha256::digest(env!("WILLOW_COMPILER_SCHEMA_HASH").as_bytes()).into()
    });
    &KEY
}

impl CacheKvStore for Slot {
    fn get(&self, key: &[u8]) -> Option<Cow<'_, [u8]>> {
        self.key.set(Some(key.try_into().ok()?));
        let (file, metadata) = crate::regular_file::open(&self.path(key)).ok()?;
        if metadata.len() > MAX_ENTRY {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_ENTRY + 1).read_to_end(&mut bytes).ok()?;
        self.read_bytes.set(bytes.len() as u64);
        if bytes.len() < HEADER_LEN
            || bytes.len() as u64 > MAX_ENTRY
            || bytes[..KEY_LEN] != *compiler_key()
            || bytes[KEY_LEN..KEY_LEN * 2] != *key
            || bytes[KEY_LEN * 2..HEADER_LEN] != Sha256::digest(&bytes[HEADER_LEN..])[..]
        {
            return None;
        }
        // Move out the blob without a second full-size allocation.
        bytes.drain(..HEADER_LEN);
        Some(Cow::Owned(bytes))
    }

    fn insert(&mut self, key: &[u8], val: Vec<u8>) {
        if self.writer.is_none()
            || key.len() != KEY_LEN
            || val.len() as u64 + HEADER_LEN as u64 > MAX_ENTRY
        {
            return;
        }
        self.key
            .set(Some(key.try_into().expect("checked key length")));
        let path = self.path(key);
        let scratch = path.with_extension("partial");
        let Ok(mut file) = private_file_options().create_new(true).open(&scratch) else {
            return;
        };
        let result = (|| -> std::io::Result<()> {
            file.write_all(compiler_key())?;
            file.write_all(key)?;
            file.write_all(&Sha256::digest(&val))?;
            file.write_all(&val)?;
            drop(file);
            fs::rename(&scratch, &path)
        })();
        if result.is_ok() {
            self.written_bytes += val.len() as u64 + HEADER_LEN as u64;
        } else {
            let _ = fs::remove_file(scratch);
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "cache tests fail loudly on invalid fixtures"
)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "willow-function-slot-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
        fn cache(&self) -> FunctionCache {
            FunctionCache::new(Some(self.0.clone()))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn function_cache_rejects_substituted_slot_and_restores_local_data() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let mut slot = cache.slot().unwrap();
        let key = [11; KEY_LEN];
        slot.insert(&key, b"original".to_vec());
        let saved = fixture.0.join("saved");
        fs::rename(slot.path(&key), &saved).unwrap();
        std::os::unix::fs::symlink(&saved, slot.path(&key)).unwrap();
        assert!(slot.get(&key).is_none());
        slot.insert(&key, b"local".to_vec());
        assert_eq!(slot.get(&key).unwrap().as_ref(), b"local");
        assert!(fs::read(saved).unwrap().ends_with(b"original"));
    }

    #[test]
    fn function_cache_validates_every_header_and_payload() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let mut slot = cache.slot().unwrap();
        let key = [7; KEY_LEN];
        assert!(slot.get(&key).is_none());
        slot.insert(&key, b"compiled".to_vec());
        assert_eq!(slot.get(&key).unwrap().as_ref(), b"compiled");
        assert!(slot.get(&[8; KEY_LEN]).is_none());
        let valid = fs::read(slot.path(&key)).unwrap();
        for offset in [0, KEY_LEN, KEY_LEN * 2, HEADER_LEN] {
            let mut bad = valid.clone();
            bad[offset] ^= 1;
            fs::write(slot.path(&key), bad).unwrap();
            assert!(slot.get(&key).is_none(), "accepted corruption at {offset}");
        }
        for len in [0, 1, HEADER_LEN - 1, valid.len() - 1] {
            fs::write(slot.path(&key), &valid[..len]).unwrap();
            assert!(slot.get(&key).is_none(), "accepted truncation to {len}");
        }
        fs::File::create(slot.path(&key))
            .unwrap()
            .set_len(MAX_ENTRY + 1)
            .unwrap();
        assert!(slot.get(&key).is_none());
        slot.insert(&key, b"recovered".to_vec());
        assert_eq!(slot.get(&key).unwrap().as_ref(), b"recovered");
    }

    #[test]
    fn function_cache_concurrent_reader_never_overwrites_writer() {
        let fixture = Fixture::new();
        let writer = fixture.cache();
        let mut slot = writer.slot().unwrap();
        slot.insert(&[1; KEY_LEN], b"first".to_vec());
        let reader = fixture.cache();
        let mut read_slot = reader.slot().unwrap();
        assert!(read_slot.writer.is_none());
        assert_eq!(read_slot.get(&[1; KEY_LEN]).unwrap().as_ref(), b"first");
        read_slot.insert(&[2; KEY_LEN], b"ignored".to_vec());
        assert_eq!(read_slot.written_bytes, 0);
        reader.finish();
        assert!(slot.path(&[1; KEY_LEN]).exists());
        slot.insert(&[2; KEY_LEN], b"second".to_vec());
        assert_eq!(read_slot.get(&[1; KEY_LEN]).unwrap().as_ref(), b"first");
        assert_eq!(read_slot.get(&[2; KEY_LEN]).unwrap().as_ref(), b"second");
        drop(slot);
        writer.finish();
        assert!(fixture.cache().writer.is_some());
    }

    #[test]
    fn function_cache_replacement_cleanup_and_unavailable_storage() {
        let fixture = Fixture::new();
        let mut first = fixture.cache();
        let mut removed = first.slot().unwrap();
        removed.insert(&[1; KEY_LEN], b"old".to_vec());
        first.record(false, &removed);
        let mut retained = first.slot().unwrap();
        retained.insert(&[2; KEY_LEN], b"retained".to_vec());
        first.record(false, &retained);
        let removed_path = removed.path(&[1; KEY_LEN]);
        let retained_path = retained.path(&[2; KEY_LEN]);
        drop(removed);
        drop(retained);
        first.finish();
        let mut next = fixture.cache();
        let retained = next.slot().unwrap();
        assert_eq!(retained.get(&[2; KEY_LEN]).unwrap().as_ref(), b"retained");
        next.record(true, &retained);
        drop(retained);
        next.finish();
        assert!(!removed_path.exists());
        assert!(retained_path.exists());
        let third = fixture.cache();
        let mut removed = third.slot().unwrap();
        // An occupied scratch slot cannot publish a partial cache entry.
        let scratch = removed.path(&[3; KEY_LEN]).with_extension("partial");
        fs::write(&scratch, b"abandoned").unwrap();
        removed.insert(&[3; KEY_LEN], b"new".to_vec());
        assert!(removed.get(&[3; KEY_LEN]).is_none());
        drop(removed);
        third.finish();
        let fourth = fixture.cache();
        let mut removed = fourth.slot().unwrap();
        removed.insert(&[3; KEY_LEN], b"new".to_vec());
        assert_eq!(removed.get(&[3; KEY_LEN]).unwrap().as_ref(), b"new");
        // A file in place of the cache directory disables writes, not builds.
        let blocked = fixture.0.join("blocked");
        fs::write(&blocked, b"file").unwrap();
        let cache = FunctionCache::new(Some(blocked));
        let mut slot = cache.slot().unwrap();
        slot.insert(&[0; KEY_LEN], b"code".to_vec());
        assert_eq!(slot.written_bytes, 0);
        assert!(slot.get(&[0; KEY_LEN]).is_none());
    }
}
