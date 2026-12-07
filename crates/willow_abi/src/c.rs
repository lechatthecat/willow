// Canonical C adapter wire types; keep include/willow_native.h in agreement.
use std::ffi::c_void;
pub const REVISION: u32 = 1;
pub const BORROWED: u32 = 0;
pub const OWNED: u32 = 1;
pub const BYTES: u32 = 0;
pub const UTF8: u32 = 1;
#[repr(C)]
pub struct Buffer {
    pub data: *const u8,
    pub len: u64,
    pub capacity: u64,
    pub context: *mut c_void,
    pub release: Option<unsafe extern "C" fn(*mut c_void)>,
    pub ownership: u32,
    pub encoding: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub revision: u32,
    pub little_endian: u32,
    pub pointer_bits: u32,
    pub buffer_size: u32,
    pub buffer_align: u32,
    pub length_offset: u32,
    pub release_offset: u32,
    pub ownership_offset: u32,
    pub value_size: u32,
    pub value_align: u32,
    pub slice_size: u32,
    pub slice_align: u32,
}
impl Layout {
    pub const CURRENT: Self = Self {
        revision: REVISION,
        little_endian: cfg!(target_endian = "little") as u32,
        pointer_bits: usize::BITS,
        buffer_size: std::mem::size_of::<Buffer>() as u32,
        buffer_align: std::mem::align_of::<Buffer>() as u32,
        length_offset: std::mem::offset_of!(Buffer, len) as u32,
        release_offset: std::mem::offset_of!(Buffer, release) as u32,
        ownership_offset: std::mem::offset_of!(Buffer, ownership) as u32,
        value_size: 16,
        value_align: std::mem::align_of::<u64>() as u32,
        slice_size: (2 * std::mem::size_of::<usize>()) as u32,
        slice_align: std::mem::align_of::<usize>() as u32,
    };
    pub fn validate(&self) -> Result<(), &'static str> {
        if *self == Self::CURRENT {
            Ok(())
        } else {
            Err("native_abi_mismatch")
        }
    }
}
