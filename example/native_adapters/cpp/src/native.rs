use crate::bridge::c::Layout;
use std::ffi::c_void;
unsafe extern "C" {
    fn adapter_layout(out: *mut Layout);
    fn counter_new(value: i64, out: *mut *mut c_void) -> u32;
    fn counter_read(object: *mut c_void, out: *mut i64) -> u32;
    fn counter_close(object: *mut c_void) -> u32;
    fn counter_balance() -> i64;
}
pub struct Counter(*mut c_void);
// C++ owns a mutex-protected object. Bridge leases prevent concurrent deletion.
unsafe impl Send for Counter {}
unsafe impl Sync for Counter {}
impl Counter {
    pub fn new(value: i64) -> Result<Box<Self>, String> {
        let mut layout = Layout::CURRENT;
        unsafe { adapter_layout(&mut layout); }
        layout.validate().map_err(str::to_owned)?;
        let mut pointer = std::ptr::null_mut();
        if unsafe { counter_new(value, &mut pointer) } != 0 { return Err("C++ construction failed".into()); }
        if pointer.is_null() { return Err("null C++ object".into()); }
        Ok(Box::new(Self(pointer)))
    }
    pub fn read(&self) -> Result<i64, String> {
        let mut value = 0;
        if unsafe { counter_read(self.0, &mut value) } == 0 { Ok(value) } else { Err("C++ exception contained".into()) }
    }
}
impl Drop for Counter {
    fn drop(&mut self) { assert_eq!(unsafe { counter_close(self.0) }, 0, "C++ close failed"); }
}
pub fn balance() -> i64 { unsafe { counter_balance() } }
