//! Versioned retained-callback wire identities. These contain no managed addresses.
pub const REVISION: u32 = 1;
pub const UNIT: u32 = 0;
pub const I64: u32 = 1;
pub const STRING: u32 = 2;
pub const BYTES: u32 = 3;
pub const NOTIFY: u32 = 0;
pub const REQUEST: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Token {
    pub slot: u32,
    pub generation: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub revision: u32,
    pub argument: u32,
    pub result: u32,
    pub capability: u32,
    pub scheduler: u64,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Accepted = 0,
    QueueFull = 1,
    Closed = 2,
    InvalidCallback = 3,
    RuntimeStopped = 4,
    Cancelled = 5,
    CallbackFailed = 6,
    SchemaMismatch = 7,
    Pending = 8,
    WouldBlock = 9,
    ResourceExhausted = 10,
    InvalidContext = 11,
    Consumed = 12,
}

/// Borrowed native bytes copied by admission. No managed pointer is permitted.
/// `data` may be null only when `len` is zero. Scalar schemas ignore both.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct View {
    pub schema: u32,
    pub scalar: i64,
    pub data: *const u8,
    pub len: usize,
}
