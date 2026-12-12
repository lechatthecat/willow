//! Explicit adapter metadata; existing async/synchronous bridge revisions are unchanged.
pub const REVISION: u32 = 1;
pub const SEND: u32 = 1;
pub const LOCAL: u32 = 2;
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub revision: u32,
    pub affinity: u32,
}
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pending = 0,
    Ready = 1,
    Failed = 2,
    Cancelled = 3,
    InvalidState = 4,
    InvalidHandle = 5,
    InvalidMetadata = 6,
}

/// Native callback identity with explicit ownership. retain/release balance
/// every installed subscription Waker; all callbacks are thread-safe and must
/// contain their own panics. No managed pointer may be encoded in context.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Notification {
    pub context: u64,
    pub retain: extern "C" fn(u64),
    pub wake: extern "C" fn(u64),
    pub release: extern "C" fn(u64),
}
