pub fn parse<'a>(
    args: &'a [String],
    workers: Option<&str>,
) -> Result<(&'a str, u64), &'static str> {
    if workers != Some("1") {
        return Err("WILLOW_WORKERS must be 1");
    }
    if args.len() != 3 {
        return Err("expected MODE ITERATIONS");
    }
    let mode = args[1].as_str();
    if !matches!(
        mode,
        "control" | "never" | "task-control" | "task-helper" | "wake" | "async"
    ) {
        return Err("unknown mode");
    }
    let iterations = args[2]
        .parse::<u64>()
        .ok()
        .filter(|count| *count > 0)
        .ok_or("iterations must be a positive u64")?;
    if mode == "async" && iterations > u64::MAX / 2 - 1 {
        return Err("async operation count exceeds u64");
    }
    Ok((mode, iterations))
}
