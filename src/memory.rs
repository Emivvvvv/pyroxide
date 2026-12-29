//! Private memory of the current process.

/// Returns the bytes that belong to this process alone, or `None` where they
/// cannot be measured. File-backed and shared pages do not count.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn private_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let mut pages = statm.split_whitespace().skip(1).map(str::parse::<u64>);
    let resident = pages.next()?.ok()?;
    let shared = pages.next()?.ok()?;
    // SAFETY: `sysconf` has no pointer arguments or caller preconditions.
    let page_size = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    Some(resident.saturating_sub(shared) * page_size)
}

#[cfg(target_os = "macos")]
pub(crate) fn private_bytes() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: the buffer has the size and alignment of the requested flavor,
    // and is only read after the call reports success.
    unsafe {
        let result = libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V2,
            usage.as_mut_ptr().cast(),
        );
        (result == 0).then(|| usage.assume_init().ri_phys_footprint)
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn private_bytes() -> Option<u64> {
    /// `PROCESS_MEMORY_COUNTERS_EX`.
    #[repr(C)]
    #[derive(Default)]
    struct MemoryCounters {
        size: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    // SAFETY: these declarations match the documented Win32 signatures.
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            counters: *mut MemoryCounters,
            size: u32,
        ) -> i32;
    }

    let size = std::mem::size_of::<MemoryCounters>() as u32;
    let mut counters = MemoryCounters {
        size,
        ..MemoryCounters::default()
    };
    // SAFETY: the pseudo handle is always valid, and `counters` is an
    // initialized buffer of the given size.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    (ok != 0).then_some(counters.private_usage as u64)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "windows"
)))]
pub(crate) fn private_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn private_bytes_follow_allocations() {
        const SIZE: usize = 64 * 1024 * 1024;

        let before = super::private_bytes().unwrap();
        let block = std::hint::black_box(vec![1u8; SIZE]);
        let after = super::private_bytes().unwrap();

        assert!(after - before > SIZE as u64 / 2, "{before} -> {after}");
        drop(block);
    }
}
