// Included into generated bridge crates, not compiled as a compiler module.
use willow_bridge_abi::{WillowBridgeValue as BridgeValue, WillowSliceU8};
unsafe extern "C" {
    fn willow_rust_bridge_frame_new() -> *mut u8;
    fn willow_rust_bridge_frame_drop(frame: *mut u8);
    fn willow_rust_bridge_root(frame: *mut u8, object: u64);
    fn willow_rust_bridge_string_data(object: u64, out: *mut WillowSliceU8);
    fn willow_rust_bridge_bytes_len(object: u64) -> usize;
    fn willow_rust_bridge_bytes_copy(object: u64, out: *mut u8, len: usize);
    fn willow_rust_bridge_buffer(frame: *mut u8, bytes: *const u8, len: usize, string: u32) -> u64;
    fn willow_rust_bridge_array_new(frame: *mut u8, len: usize, reference: u32) -> u64;
    fn willow_rust_bridge_array_get(object: u64, index: usize) -> u64;
    fn willow_rust_bridge_array_set(object: u64, index: usize, value: u64);
    fn willow_rust_bridge_enum_new(frame: *mut u8, tag: u64, words: usize, bitmap: *const u64, digest: u64) -> u64;
    fn willow_rust_bridge_record_new(frame: *mut u8, descriptor: *const u64, words: usize, bitmap: *const u64, digest: u64) -> u64;
    fn willow_rust_bridge_record_get(object: u64, offset: usize, pair: u32, out: *mut BridgeValue);
    fn willow_rust_bridge_record_set(object: u64, offset: usize, value: *const BridgeValue, pair: u32, reference: u32);
    fn willow_rust_bridge_tag(object: u64) -> u64;
    fn willow_rust_bridge_payload(object: u64, pair: u32, out: *mut BridgeValue);
    fn willow_rust_bridge_enum(
        frame: *mut u8,
        tag: u64,
        value: *const BridgeValue,
        pair: u32,
        reference: u32,
    ) -> u64;
}
struct BridgeFrame {
    raw: *mut u8,
    native_descriptors: *const *const u64,
    descriptors: std::collections::HashMap<&'static str, *const u64>,
    handles: std::cell::RefCell<Vec<handles::Lease>>,
    // Each inner allocation remains stable when the outer vector grows.
    bytes: std::cell::RefCell<Vec<Vec<u8>>>,
}
impl BridgeFrame {
    fn new() -> Self {
        Self {
            raw: unsafe { willow_rust_bridge_frame_new() },
            native_descriptors: std::ptr::null(),
            descriptors: Default::default(),
            bytes: Default::default(),
            handles: Default::default(),
        }
    }
    fn handle<T: std::any::Any + Send + Sync>(&self, id: u64, name: std::any::TypeId) -> &T {
        let lease = handles::get(id, name).unwrap_or_else(|error| std::panic::panic_any((error, id)));
        let value = lease.downcast_ref::<T>().expect("opaque adapter type invariant") as *const T;
        self.handles.borrow_mut().push(lease);
        // The Arc keeps the boxed object stable until this frame is dropped,
        // even if another call closes the ID. No mutable references escape.
        unsafe { &*value }
    }
    fn release_handles(&mut self) {
        // Release native borrows before allocating Willow output objects. The
        // last lease runs a user destructor, which can block like any body.
        let leases = std::mem::take(self.handles.get_mut());
        if !leases.is_empty() {
            let _region = BridgeRegion::enter();
            drop(leases);
        }
    }
    fn root(&self, object: u64) {
        unsafe { willow_rust_bridge_root(self.raw, object) }
    }
    fn string(&self, object: u64) -> &str {
        // A nested enum's String child has its own loan lifetime. Pinning the
        // outer enum does not prevent its traced children from moving.
        self.root(object);
        let mut slice = WillowSliceU8 {
            ptr: std::ptr::null(),
            len: 0,
        };
        unsafe {
            willow_rust_bridge_string_data(object, &mut slice);
            std::str::from_utf8(std::slice::from_raw_parts(slice.ptr, slice.len))
                .expect("Willow UTF-8 invariant")
        }
    }
    fn owned_bytes(&self, object: u64) -> Vec<u8> {
        let len = unsafe { willow_rust_bridge_bytes_len(object) };
        let mut bytes = Vec::with_capacity(len);
        // The runtime fills the entire native allocation in one bulk copy.
        unsafe {
            willow_rust_bridge_bytes_copy(object, bytes.as_mut_ptr(), len);
            bytes.set_len(len);
        }
        bytes
    }
    fn bytes(&self, object: u64) -> &[u8] {
        let bytes = self.owned_bytes(object);
        let len = bytes.len();
        let ptr = bytes.as_ptr();
        self.bytes.borrow_mut().push(bytes);
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
    fn output_string(&self, value: &str) -> BridgeValue {
        self.buffer(value.as_bytes(), true)
    }
    fn output_bytes(&self, value: &[u8]) -> BridgeValue {
        self.buffer(value, false)
    }
    fn buffer(&self, value: &[u8], string: bool) -> BridgeValue {
        BridgeValue {
            low: unsafe {
                willow_rust_bridge_buffer(self.raw, value.as_ptr(), value.len(), u32::from(string))
            },
            high: 0,
        }
    }
    fn array_len(&self, object: u64) -> usize {
        unsafe { willow_rust_bridge_bytes_len(object) }
    }
    fn array_get(&self, object: u64, index: usize) -> BridgeValue {
        BridgeValue { low: unsafe { willow_rust_bridge_array_get(object, index) }, high: 0 }
    }
    fn array_new(&self, len: usize, flags: i64) -> BridgeValue {
        BridgeValue { low: unsafe { willow_rust_bridge_array_new(self.raw, len, flags as u32) }, high: 0 }
    }
    fn array_set(&self, object: BridgeValue, index: usize, value: BridgeValue) {
        unsafe { willow_rust_bridge_array_set(object.low, index, value.low) }
    }
    fn enum_new(&self, tag: u64, words: usize, bitmap: &'static [u64], digest: u64) -> BridgeValue {
        BridgeValue { low: unsafe { willow_rust_bridge_enum_new(self.raw, tag, words, bitmap.as_ptr(), digest) }, high: 0 }
    }
    fn native_descriptor(&self, index: usize) -> *const u64 {
        unsafe { *self.native_descriptors.add(index) }
    }
    fn record_new(&self, descriptor: *const u64, words: usize, bitmap: &'static [u64], digest: u64) -> BridgeValue {
        BridgeValue { low: unsafe { willow_rust_bridge_record_new(self.raw, descriptor, words, bitmap.as_ptr(), digest) }, high: 0 }
    }
    fn record_get(&self, object: u64, offset: usize, pair: bool) -> BridgeValue {
        let mut value = BridgeValue::default();
        unsafe { willow_rust_bridge_record_get(object, offset, u32::from(pair), &mut value) };
        value
    }
    fn record_set(&self, object: BridgeValue, offset: usize, value: BridgeValue, pair: bool, reference: bool) {
        unsafe { willow_rust_bridge_record_set(object.low, offset, &value, u32::from(pair), u32::from(reference)) }
    }
    fn tag(&self, value: BridgeValue) -> u64 {
        unsafe { willow_rust_bridge_tag(value.low) }
    }
    fn payload(&self, value: BridgeValue, pair: bool) -> BridgeValue {
        let mut output = BridgeValue::default();
        unsafe { willow_rust_bridge_payload(value.low, u32::from(pair), &mut output) };
        output
    }
    fn enum_value(&self, tag: u64, value: BridgeValue, pair: bool, reference: bool) -> BridgeValue {
        BridgeValue {
            low: unsafe {
                willow_rust_bridge_enum(
                    self.raw,
                    tag,
                    &value,
                    u32::from(pair),
                    u32::from(reference),
                )
            },
            high: 0,
        }
    }
}
impl Drop for BridgeFrame {
    fn drop(&mut self) {
        // User destructors run while outputs remain rooted and inside the
        // generated catch_unwind boundary.
        self.release_handles();
        unsafe { willow_rust_bridge_frame_drop(self.raw) }
    }
}

/// Only consuming calls need this guard: a later decode may panic before the
/// adapter is entered. Drop arbitrary Rust values inside the foreign region.
struct ConsumedHandle<T>(Option<Box<T>>);
impl<T> ConsumedHandle<T> {
    fn take(&mut self) -> Box<T> { self.0.take().expect("consuming adapters take each handle exactly once") }
}
impl<T> Drop for ConsumedHandle<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            let _region = BridgeRegion::enter();
            drop(value);
        }
    }
}
