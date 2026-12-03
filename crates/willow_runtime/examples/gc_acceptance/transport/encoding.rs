use std::io::{self, Write};

pub fn words(out: &mut impl Write, tag: u8, values: &[u64]) -> io::Result<()> {
    out.write_all(&[tag])?;
    // Explicit encoding avoids padding, host endian and unsafe struct casts.
    for value in values {
        out.write_all(&value.to_le_bytes())?;
    }
    Ok(())
}
