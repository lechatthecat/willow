pub struct Input<'a> {
    pub shape: &'a str,
    pub bytes: usize,
    pub roots: usize,
    pub warmup: usize,
    pub cycles: usize,
    pub workers: usize,
    pub work: usize,
}

pub struct Plan {
    pub payload: usize,
    pub count: usize,
    pub allocations: usize,
    pub operations: usize,
}

impl Input<'_> {
    /// Check metric arithmetic and ABI widths once, before allocating or
    /// launching workers. The execution loop consumes these same totals.
    pub fn plan(&self) -> Result<Plan, &'static str> {
        let payload = match self.shape {
            "array" => 65536,
            "overload" => 1024,
            _ => 256,
        };
        let count = self.bytes.div_ceil(payload).max(self.roots);
        let triangle_fits = |n: usize, workers: usize| {
            (workers as u64)
                .checked_mul(n as u64)
                .and_then(|product| product.checked_mul(n as u64 - 1))
                .is_some()
        };
        if !triangle_fits(count, 1) {
            return Err("retained graph checksum exceeds u64");
        }
        let work = match self.shape {
            "workers" | "overload" | "sweep_overlap" => {
                if !triangle_fits(self.work, self.workers) {
                    return Err("workload checksum exceeds u64");
                }
                self.workers
                    .checked_mul(self.work)
                    .ok_or("worker operations exceed usize")?
            }
            "tasks" | "cancellation" | "pingpong" | "fanin" | "producer_consumer" | "young"
            | "ffi_pins" | "catalog" | "fragmented" | "young_overlap" => {
                if !triangle_fits(self.work, 1) {
                    return Err("workload checksum exceeds u64");
                }
                if self.shape == "fragmented" && self.work > i32::MAX as usize {
                    return Err("fragmented root count exceeds i32::MAX");
                }
                // The checksum bound also proves catalog's 4*n orders, 17*order
                // product indices and <=679-unit invoices fit on 64-bit hosts.
                self.work
            }
            _ => 0,
        };
        let allocations = match self.shape {
            "churn" => self.work,
            "burst" => count / 2 + 1,
            _ => 256,
        };
        let operations = allocations
            .checked_add(count)
            .and_then(|sum| sum.checked_add(work))
            .ok_or("sample operation count exceeds usize")?;
        Ok(Plan {
            payload,
            count,
            allocations,
            operations,
        })
    }
}

/// `allocate` stores a u64 in each payload. Validate once before starting any
/// runtime work; a present but non-Unicode/invalid value is never a default.
pub fn overload_payload(value: Option<&std::ffi::OsStr>) -> Result<i64, &'static str> {
    let Some(value) = value else { return Ok(128) };
    let payload = value
        .to_str()
        .and_then(|text| text.parse::<i64>().ok())
        .filter(|&size| size >= std::mem::size_of::<u64>() as i64)
        .ok_or("GC_ACCEPTANCE_OVERLOAD_PAYLOAD must be an integer in 8..=i64::MAX")?;
    Ok(payload)
}

pub fn parse<'a>(args: &'a [String], workers: &str, work: &str) -> Result<Input<'a>, &'static str> {
    if args.len() != 6 {
        return Err("expected shape live-bytes roots warmup measured-cycles");
    }
    let shape = args[1].as_str();
    if ![
        "linked",
        "array",
        "fanout",
        "burst",
        "fragmented",
        "tasks",
        "cancellation",
        "pingpong",
        "fanin",
        "producer_consumer",
        "young",
        "young_overlap",
        "sweep_overlap",
        "ffi_pins",
        "catalog",
        "workers",
        "overload",
        "cyclic",
        "churn",
    ]
    .contains(&shape)
    {
        return Err("unknown shape");
    }
    let number = |value: &str| {
        value
            .parse::<usize>()
            .map_err(|_| "counts must be non-negative usize values")
    };
    let input = Input {
        shape,
        bytes: number(&args[2])?,
        roots: number(&args[3])?,
        warmup: number(&args[4])?,
        cycles: number(&args[5])?,
        workers: number(workers)?,
        work: number(work)?,
    };
    if input.roots == 0
        || input.roots > i32::MAX as usize
        || input.cycles == 0
        || input.workers == 0
        || input.work == 0
    {
        return Err("roots must be in 1..=i32::MAX; cycles, workers and work must be positive");
    }
    if input.warmup.checked_add(input.cycles).is_none() {
        return Err("warmup plus measured cycles exceeds usize");
    }
    Ok(input)
}
