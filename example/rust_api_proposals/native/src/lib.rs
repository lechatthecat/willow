pub type Number = i64;
pub fn scalar(a: Number, b: f64, c: bool) -> i64 { a + b as i64 + i64::from(c) }
pub fn text(value: String) -> String { value + "!" }
pub fn bytes(mut value: Vec<u8>) -> Vec<u8> { value.push(42); value }
pub fn borrowed(text: &str, bytes: &[u8]) -> i64 { (text.len() + bytes.len()) as i64 }
pub fn nested(value: Option<Result<String, Vec<u8>>>) -> Option<Result<String, Vec<u8>>> { value }
pub fn borrowed_nested(value: Option<&str>) -> String { value.unwrap_or("empty").to_owned() }
pub fn unit() {}
pub fn unit_result() -> Result<(), String> { Ok(()) }
pub fn panics() -> i64 { panic!("proposal panic boundary") }
mod hidden { pub fn exported(value: i64) -> i64 { value + 1 } }
pub use hidden::exported;
#[cfg(feature = "extra")]
pub fn extra(value: i64) -> i64 { value + 100 }
pub mod other { pub fn scalar(value: i64) -> i64 { value * 2 } }

mod glob_hidden { pub fn globbed() -> i64 { 43 } }
pub use glob_hidden::*;
