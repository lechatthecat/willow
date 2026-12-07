// Compiled once into each bridge alongside canonical c ABI types.
// Foreign allocator functions never unwind; no Willow allocation is freed here.
use super::c::{BORROWED, BYTES, Buffer, OWNED, UTF8};

pub struct OwnedBuffer(Buffer);
impl Drop for OwnedBuffer {
    fn drop(&mut self) {
        if let Some(release) = self.0.release.take() {
            // SAFETY: construction transfers this matching once-only callback.
            // It frees by context independently of untrusted lengths.
            unsafe { release(self.0.context) };
        }
    }
}
impl OwnedBuffer {
    /// Adopt an adapter response immediately, including error responses.
    ///
    /// # Safety
    /// Any release hook owns context, is callable once on this thread, and
    /// contains exceptions/panics. Data is readable for capacity bytes when
    /// lengths pass validation. Native code stays loaded through Drop.
    pub unsafe fn new(buffer: Buffer) -> Self {
        Self(buffer)
    }
    fn bytes(&self, limit: usize, encoding: u32) -> Result<&[u8], &'static str> {
        let b = &self.0;
        match b.ownership {
            BORROWED if b.release.is_none() && b.context.is_null() => {}
            OWNED if b.release.is_some() => {}
            _ => return Err("native_ownership_invalid"),
        }
        if b.encoding != encoding {
            return Err("native_encoding_invalid");
        }
        if b.len > b.capacity
            || b.capacity > isize::MAX as u64
            || b.len > limit as u64
            || (b.len != 0 && b.data.is_null())
        {
            return Err("native_length_invalid");
        }
        if b.len == 0 {
            return Ok(&[]);
        }
        // SAFETY: construction supplies readable data; the checks above
        // establish representable bounds and a non-null pointer.
        Ok(unsafe { std::slice::from_raw_parts(b.data, b.len as usize) })
    }
    pub fn copy_bytes(self, limit: usize) -> Result<Vec<u8>, &'static str> {
        Ok(self.bytes(limit, BYTES)?.to_vec())
    }
    pub fn copy_utf8(self, limit: usize) -> Result<String, &'static str> {
        std::str::from_utf8(self.bytes(limit, UTF8)?)
            .map(str::to_owned)
            .map_err(|_| "native_utf8_invalid")
    }
}
