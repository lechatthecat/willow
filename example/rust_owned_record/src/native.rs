pub struct Handle {
    value: i64,
}

pub struct Output {
    pub direct: Handle,
    pub optional: Option<Handle>,
    pub result: Result<i64, Handle>,
}

pub fn make() -> Output {
    Output {
        direct: Handle { value: 40 },
        optional: Some(Handle { value: 41 }),
        result: Err(Handle { value: 42 }),
    }
}

pub async fn later() -> Output {
    make()
}

pub fn value(handle: &Handle) -> i64 {
    handle.value
}
