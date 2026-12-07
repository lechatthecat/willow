#[cfg(feature = "double")]
pub fn double(value: i64) -> i64 {
    value * 2
}
#[cfg(feature = "double")]
pub use double as twice;
#[cfg(target_os = "windows")]
pub fn windows_only() -> bool { true }
