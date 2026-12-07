use crate::bridge::{c::{Buffer, Layout, UTF8, BYTES}, native::OwnedBuffer};
#[repr(C)]
struct Slice { ptr: *const u8, len: usize }
unsafe extern "C" {
    fn adapter_layout(out: *mut Layout);
    fn adapter_add(a: i64, b: i64) -> i64;
    fn adapter_echo(input: Slice, encoding: u32, mode: u32, out: *mut Buffer) -> u32;
    fn adapter_allocations() -> i64;
    fn adapter_releases() -> i64;
}
fn verify() {
    let mut layout = Layout::CURRENT;
    unsafe { adapter_layout(&mut layout); }
    layout.validate().expect("native ABI");
}
fn response(input: &[u8], encoding: u32, mode: u32) -> Result<OwnedBuffer, String> {
    verify();
    let mut out = std::mem::MaybeUninit::uninit();
    // Adapter initializes the response on every status, and its free function
    // owns the allocation; Rust never reconstructs a Vec from foreign storage.
    let status = unsafe { adapter_echo(Slice { ptr: input.as_ptr(), len: input.len() }, encoding, mode, out.as_mut_ptr()) };
    let buffer = unsafe { OwnedBuffer::new(out.assume_init()) };
    if status == 0 { Ok(buffer) } else { Err("native call failed".into()) }
}
pub fn add(a: i64, b: i64) -> i64 { verify(); unsafe { adapter_add(a, b) } }
pub fn text(input: &str, mode: i64) -> Result<String, String> {
    response(input.as_bytes(), UTF8, u32::try_from(mode).map_err(|_| "invalid mode".to_owned())?)?.copy_utf8(1048576).map_err(str::to_owned)
}
pub fn bytes(input: &[u8]) -> Result<Vec<u8>, String> {
    response(input, BYTES, 0)?.copy_bytes(1048576).map_err(str::to_owned)
}
pub fn allocations() -> i64 { unsafe { adapter_allocations() } }
pub fn releases() -> i64 { unsafe { adapter_releases() } }
