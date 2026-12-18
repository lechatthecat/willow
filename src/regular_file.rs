//! Metadata and artifact reads must not wait for a FIFO writer or follow a
//! substituted final link. Inspect the same handle that supplies the bytes.
use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};

pub(crate) fn open(path: &Path) -> io::Result<(File, std::fs::Metadata)> {
    with_options(path, OpenOptions::new().read(true))
}

pub(crate) fn with_options(
    path: &Path,
    options: &mut OpenOptions,
) -> io::Result<(File, std::fs::Metadata)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("unexpected reparse point"));
        }
    }
    Ok((file, metadata))
}

/// Configuration files may be links to regular files. Resolve a link once,
/// then check the opened handle as well, including on concurrent replacement.
pub(crate) fn open_input(path: &Path) -> io::Result<(File, std::fs::Metadata)> {
    let meta = path.symlink_metadata()?;
    if meta.is_symlink() {
        return open(&path.canonicalize()?);
    }
    if !meta.is_file() {
        return Err(io::Error::other(format!(
            "expected a regular file at {}",
            path.display()
        )));
    }
    open(path)
}

pub(crate) fn read_input(path: &Path) -> io::Result<Vec<u8>> {
    use io::Read;
    let (mut file, meta) = open_input(path)?;
    let mut bytes = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn read_text(path: &Path) -> io::Result<String> {
    String::from_utf8(read_input(path)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Untrusted registry records are small. Bound growth on the opened file too.
pub(crate) fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    use io::Read;
    let (file, metadata) = open(path)?;
    if metadata.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}
