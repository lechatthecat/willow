//! Process samples are taken by the process itself. A recycled PID in an old
//! endpoint never identifies a process to inspect or signal.
#[cfg(target_os = "linux")]
pub(super) fn resident() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    kib(&status, "VmRSS:")
}

#[cfg(target_os = "linux")]
fn kib(text: &str, field: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(field))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

#[cfg(target_os = "macos")]
pub(super) fn resident() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as i32;
    // SAFETY: proc_pidinfo writes exactly the indicated structure on success.
    unsafe {
        let n = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        (n == size).then(|| info.assume_init().pti_resident_size)
    }
}

#[cfg(windows)]
pub(super) fn resident() -> Option<u64> {
    use windows_sys::Win32::System::{ProcessStatus::*, Threading::GetCurrentProcess};
    let mut info = PROCESS_MEMORY_COUNTERS::default();
    info.cb = std::mem::size_of_val(&info) as u32;
    // SAFETY: the pseudo-handle refers to this process and cb matches info.
    unsafe {
        (GetProcessMemoryInfo(GetCurrentProcess(), &mut info, info.cb) != 0)
            .then_some(info.WorkingSetSize as u64)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn resident() -> Option<u64> {
    None
}

#[cfg(any(target_os = "linux", windows))]
fn shortfall(total: u64, available: u64) -> u64 {
    (total / 20).min(512 << 20).saturating_sub(available)
}

#[cfg(target_os = "linux")]
pub(super) fn pressure() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let host = shortfall(kib(&info, "MemTotal:")?, kib(&info, "MemAvailable:")?);
    // The unified hierarchy may constrain the process below host RAM.
    let container = || -> Option<u64> {
        let groups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let suffix = groups.lines().find_map(|line| line.strip_prefix("0::/"))?;
        let root = std::path::Path::new("/sys/fs/cgroup");
        let path = root.join(suffix);
        let path = if path.starts_with(root) && path.join("memory.current").exists() {
            &path
        } else {
            root
        };
        let read = |name: &str| {
            std::fs::read_to_string(path.join(name))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        };
        let limit = read("memory.max")?;
        Some(shortfall(
            limit,
            limit.saturating_sub(read("memory.current")?),
        ))
    };
    Some(host.max(container().unwrap_or(0)))
}

#[cfg(windows)]
pub(super) fn pressure() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::*;
    let mut info = MEMORYSTATUSEX::default();
    info.dwLength = std::mem::size_of_val(&info) as u32;
    // SAFETY: initialized length and writable buffer matching MEMORYSTATUSEX.
    unsafe {
        (GlobalMemoryStatusEx(&mut info) != 0)
            .then(|| shortfall(info.ullTotalPhys, info.ullAvailPhys))
    }
}

#[cfg(target_os = "macos")]
pub(super) fn pressure() -> Option<u64> {
    let mut level = 0i32;
    let mut length = std::mem::size_of_val(&level);
    // SAFETY: read-only query with a terminated name and matching output size.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&raw mut level).cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    // Warning/critical: release one oldest idle owner, then sample again.
    (result == 0).then_some(u64::from(level >= 2))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn pressure() -> Option<u64> {
    None
}
