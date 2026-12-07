pub fn scalar(a0: i64, a1: f64, a2: bool) -> i64 { r#proposal_api::r#scalar(a0, a1, a2) }
pub fn text(a0: String) -> String { r#proposal_api::r#text(a0) }
pub fn bytes(a0: Vec<u8>) -> Vec<u8> { r#proposal_api::r#bytes(a0) }
pub fn borrowed(a0: &str, a1: &[u8]) -> i64 { r#proposal_api::r#borrowed(a0, a1) }
pub fn nested(a0: Option<Result<String, Vec<u8>>>) -> Option<Result<String, Vec<u8>>> { r#proposal_api::r#nested(a0) }
pub fn borrowed_nested(a0: Option<&str>) -> String { r#proposal_api::r#borrowed_nested(a0) }
pub fn unit() -> () { r#proposal_api::r#unit() }
pub fn unit_result() -> Result<(), String> { r#proposal_api::r#unit_result() }
pub fn exported(a0: i64) -> i64 { r#proposal_api::r#exported(a0) }
