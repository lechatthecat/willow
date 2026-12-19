//! The invoking process owns both names and the content digest. A partial
//! stream has only a private scratch directory and cannot replace either file.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const SMT: &str = "verification.smt2";
const JSON: &str = "verification.json";
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        for file in [SMT, JSON] {
            let _ = fs::remove_file(self.0.join(file));
        }
        let _ = fs::remove_dir(&self.0);
    }
}
pub(super) struct Files {
    smt: File,
    json: File,
    scratch: Scratch,
    hash: Sha256,
}
fn not_a_directory() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotADirectory,
        "verification artifact path is not a directory",
    )
}
impl Files {
    pub(super) fn new(dir: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        match fs::metadata(dir) {
            Ok(metadata) if metadata.is_dir() => {}
            // Reported directly: the OS error for creating inside a file
            // differs per platform and names no cause.
            Ok(_) => return Err(not_a_directory()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(dir)?,
            Err(e) => return Err(e),
        }
        let scratch = loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".willow-proof-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => break Scratch(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        Ok(Self {
            smt: File::create_new(scratch.0.join(SMT))?,
            json: File::create_new(scratch.0.join(JSON))?,
            scratch,
            hash: Sha256::new(),
        })
    }
    pub(super) fn append(&mut self, kind: Kind, data: &[u8]) -> io::Result<()> {
        match kind {
            Kind::Smt => self.smt.write_all(data)?,
            Kind::Json => self.json.write_all(data)?,
            Kind::Command => return Err(io::ErrorKind::InvalidInput.into()),
        }
        self.hash.update(data);
        Ok(())
    }
    pub(super) fn publish(self, end: Instant) -> io::Result<Key> {
        let Self {
            smt,
            json,
            scratch,
            hash,
        } = self;
        drop((smt, json));
        let digest: Key = hash.finalize().into();
        let dest = scratch.0.with_file_name(name(&digest));
        if Instant::now() >= end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // An existing content address may need a missing or damaged file
        // restored. Do not expose a partial repair on failure.
        match fs::rename(&scratch.0, &dest) {
            Ok(()) => Ok(()),
            Err(_) if dest.symlink_metadata().is_ok_and(|m| m.is_dir()) => {
                repair(&scratch.0, &dest, end)
            }
            Err(e) => Err(e),
        }?;
        Ok(digest)
    }
}

fn present(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("verification file unavailable")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

// Publish both names at a single filesystem commit point where supported.
// Never exchange a directory containing unrelated entries.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange(staged: &Path, dest: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(dest)? {
        let file = entry?.file_name();
        if file != SMT && file != JSON {
            return Ok(false);
        }
    }
    let from = std::ffi::CString::new(staged.as_os_str().as_encoded_bytes())?;
    let to = std::ffi::CString::new(dest.as_os_str().as_encoded_bytes())?;
    // SAFETY: both names are live, NUL-terminated paths for this call.
    let rc = unsafe {
        #[cfg(target_os = "linux")]
        {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        }
        #[cfg(target_os = "macos")]
        {
            libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP)
        }
    };
    if rc == 0 {
        // Scratch now owns the old pair.
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
    ) {
        return Ok(false);
    }
    Err(error)
}

fn repair(staged: &Path, dest: &Path, end: Instant) -> io::Result<()> {
    writable(dest)?;
    let smt = dest.join(SMT);
    let json = dest.join(JSON);
    let existed = present(&smt)?;
    present(&json)?;
    if Instant::now() >= end {
        return Err(io::ErrorKind::TimedOut.into());
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if exchange(staged, dest)? {
        return Ok(());
    }

    // Portable fallback. Preserve the actual old inode without reading it
    // into memory. The last rename either commits the pair or leaves JSON
    // intact. A failed rollback must never discard the saved original.
    let backup = staged.join("previous.smt2");
    if existed {
        fs::hard_link(&smt, &backup)?;
    }
    if let Err(error) = fs::rename(staged.join(SMT), &smt) {
        if existed {
            let _ = fs::remove_file(backup);
        }
        return Err(error);
    }
    let result = if Instant::now() >= end {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        fs::rename(staged.join(JSON), json)
    };
    if let Err(error) = result {
        if existed {
            fs::rename(&backup, &smt)?;
        } else {
            fs::remove_file(&smt)?;
        }
        return Err(error);
    }
    if existed {
        let _ = fs::remove_file(backup);
    }
    Ok(())
}

fn name(digest: &Key) -> String {
    format!("{:x}", crate::hex::Hex(digest))
}

/// Publication either renames an entire directory or replaces both files
/// inside a real directory. A link, directory at a file slot, or unwritable
/// destination requires the ordinary writer to decide the result.
pub(super) fn validate(root: &Path, target: Destination, end: Option<Instant>) -> io::Result<()> {
    let dir = root.join(name(&target.digest));
    if !dir.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    writable(&dir)?;
    let mut hash = Sha256::new();
    let mut remaining = OUTPUT_LIMIT;
    let mut buf = [0u8; 8192];
    for file in [SMT, JSON] {
        let path = dir.join(file);
        let (mut stream, meta) = crate::regular_file::open(&path)?;
        if meta.permissions().readonly() {
            return Err(io::Error::other("verification file unavailable"));
        }
        loop {
            if end.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let n = stream.read(&mut buf)?;
            if n == 0 {
                break;
            }
            remaining = remaining.checked_sub(n).ok_or(io::ErrorKind::InvalidData)?;
            hash.update(&buf[..n]);
        }
        if file == SMT && OUTPUT_LIMIT - remaining != target.smt_len {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    if Key::from(hash.finalize()) != target.digest {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

struct Output {
    remote: Option<Rc<Remote>>,
    files: Option<Files>,
    deadline: Instant,
    offset: usize,
    smt_tail: Vec<u8>,
    id: u64,
    published: Option<Key>,
    confirm: Option<Sha256>,
}
impl Output {
    fn part(&mut self, kind: Kind, bytes: &[u8], last: bool) -> io::Result<()> {
        if bytes.len() > OUTPUT_LIMIT - self.offset {
            return Err(io::Error::other("verification output exceeds byte limit"));
        }
        if Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if let Some(h) = &mut self.confirm {
            h.update(bytes);
        } else if let Some(r) = &self.remote {
            let reply = r.part(self.id, kind, self.offset, bytes, last, self.deadline)?;
            if let Some(error) = reply.error {
                return Err(io::Error::other(error));
            }
            self.published = reply.key;
        } else {
            self.files
                .as_mut()
                .expect("local output")
                .append(kind, bytes)?;
        }
        self.offset += bytes.len();
        Ok(())
    }
}
impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for bytes in buf.chunks(CHUNK) {
            self.part(Kind::Json, bytes, false)?;
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn write(
    dir: &Path,
    v: &super::super::Verification,
    remote: Option<Rc<Remote>>,
) -> io::Result<Destination> {
    let mut output = Output::new(dir, remote, false)?;
    // Preserve the original transcript when the reports are in execution order.
    if v.reports
        .iter()
        .filter(|r| !r.commands.is_empty())
        .map(|r| r.commands.start)
        .is_sorted()
    {
        output.smt(v.smt.as_bytes())?;
    } else {
        for r in &v.reports {
            let group = v
                .smt
                .get(r.commands.clone())
                .ok_or(io::ErrorKind::InvalidData)?;
            output.proof(group.as_bytes())?;
        }
    }
    output.finish(&v.reports)
}

pub(super) fn compose(
    dir: &Path,
    parts: &[&super::output::Part],
    confirm: bool,
) -> io::Result<Destination> {
    let mut output = Output::new(dir, remote(), confirm)?;
    for part in parts {
        if let Some(bytes) = &part.commands {
            output.proof(&bytes.decode().map_err(io::Error::other)?)?;
        }
    }
    output.finish(&parts.iter().map(|part| &part.report).collect::<Vec<_>>())
}

impl Output {
    fn new(dir: &Path, remote: Option<Rc<Remote>>, confirm: bool) -> io::Result<Self> {
        Ok(Self {
            confirm: confirm.then(Sha256::new),
            published: None,
            id: remote.as_ref().map_or(0, |r| r.sequence.get() + 1),
            files: (remote.is_none() && !confirm)
                .then(|| Files::new(dir))
                .transpose()?,
            remote,
            deadline: Instant::now() + RPC,
            offset: 0,
            smt_tail: Vec::new(),
        })
    }
    fn smt(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        // Pack small proof headers and bodies into the same bounded frame.
        let mut tail = std::mem::take(&mut self.smt_tail);
        while !bytes.is_empty() {
            if tail.is_empty() && bytes.len() >= CHUNK {
                let (chunk, rest) = bytes.split_at(CHUNK);
                self.part(Kind::Smt, chunk, false)?;
                bytes = rest;
            } else {
                let (chunk, rest) = bytes.split_at(bytes.len().min(CHUNK - tail.len()));
                tail.extend_from_slice(chunk);
                bytes = rest;
                if tail.len() == CHUNK {
                    self.part(Kind::Smt, &tail, false)?;
                    tail.clear();
                }
            }
        }
        self.smt_tail = tail;
        Ok(())
    }
    // Each obligation group starts in a reset solver. File order is the
    // report order even when the live solver used dependency order.
    fn proof(&mut self, bytes: &[u8]) -> io::Result<()> {
        use super::super::solver::{RESET, VERSION_REQUEST};
        if bytes.is_empty() {
            return Ok(());
        }
        let rest = bytes
            .strip_prefix(VERSION_REQUEST.as_bytes())
            .or_else(|| bytes.strip_prefix(RESET.as_bytes()))
            .ok_or(io::ErrorKind::InvalidData)?;
        let header = if self.offset == 0 && self.smt_tail.is_empty() {
            VERSION_REQUEST
        } else {
            RESET
        };
        self.smt(header.as_bytes())?;
        self.smt(rest)
    }
    fn finish(mut self, reports: &impl Serialize) -> io::Result<Destination> {
        let tail = std::mem::take(&mut self.smt_tail);
        self.part(Kind::Smt, &tail, true)?;
        let smt_len = self.offset;
        let output = &mut self;
        let mut buf = io::BufWriter::with_capacity(CHUNK, &mut *output);
        let result = serde_json::to_writer_pretty(&mut buf, reports);
        // Never retry a failed frame in BufWriter::drop.
        let (_, tail) = buf.into_parts();
        result?;
        output.part(Kind::Json, &tail.map_err(io::Error::other)?, true)?;
        let digest = if let Some(hash) = self.confirm {
            hash.finalize().into()
        } else if let Some(files) = self.files {
            files.publish(self.deadline)?
        } else {
            self.published
                .ok_or_else(|| io::Error::other("unconfirmed verification output"))?
        };
        Ok(Destination { digest, smt_len })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_repair_rolls_back_after_first_replacement() {
        let root =
            std::env::temp_dir().join(format!("willow-pair-rollback-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let dest = root.join("existing");
        let staged = root.join("staged");
        fs::create_dir(&dest).unwrap();
        fs::create_dir(&staged).unwrap();
        // An unrelated entry must stay in place, exercising the portable
        // commit even on filesystems with atomic directory exchange.
        let marker = dest.join("keep");
        fs::write(&marker, "keep").unwrap();
        for old in [None, Some("old smt")] {
            let smt = dest.join(SMT);
            let json = dest.join(JSON);
            if let Some(bytes) = old {
                fs::write(&smt, bytes).unwrap();
            }
            fs::write(&json, "old json").unwrap();
            fs::write(staged.join(SMT), "new smt").unwrap();
            // Missing staged JSON makes the second rename fail after SMT moved.
            let end = Instant::now() + std::time::Duration::from_secs(60);
            assert_eq!(
                repair(&staged, &dest, end).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            assert!(!staged.join(SMT).exists());
            assert_eq!(smt.exists(), old.is_some());
            if let Some(bytes) = old {
                assert_eq!(fs::read_to_string(&smt).unwrap(), bytes);
            }
            assert_eq!(fs::read_to_string(&json).unwrap(), "old json");
            assert_eq!(fs::read_dir(&staged).unwrap().count(), 0);
            fs::write(staged.join(SMT), "new smt").unwrap();
            fs::write(staged.join(JSON), "new json").unwrap();
            repair(&staged, &dest, end).unwrap();
            assert_eq!(fs::read_to_string(&smt).unwrap(), "new smt");
            assert_eq!(fs::read_to_string(&json).unwrap(), "new json");
            assert_eq!(fs::read_to_string(&marker).unwrap(), "keep");
        }
        fs::remove_dir_all(root).unwrap();
    }
}
