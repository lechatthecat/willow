pub enum Failure {
    Missing,
    Message(String),
    Detail { code: i32, text: String },
    Marker(()),
    NamedUnit { unit: () },
}
pub enum Direction { North, South }
pub fn echo(value: Failure) -> Failure { value }
pub fn direction(value: Direction) -> Direction { value }
pub fn result(value: Result<i64, Failure>) -> Result<i64, Failure> { value }
pub fn lookup(found: bool) -> Result<i64, Failure> {
    if found { Ok(42) } else { Err(Failure::Detail { code: 404, text: "missing".into() }) }
}
pub async fn async_echo(value: Failure) -> Failure { value }
