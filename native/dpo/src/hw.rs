//! Hardware-aware parallelism selection.
//!
//! Zero external crates: on Windows, physical memory is queried via the
//! Win32 `GlobalMemoryStatusEx` FFI; CPU parallelism comes from
//! `std::thread::available_parallelism()`. The selection logic is split
//! into pure helpers (`ram_worker_cap`, `select_worker_count_with`) so it
//! can be unit-tested without touching the OS.

pub const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryInfo {
    pub total_phys: u64,
    pub avail_phys: u64,
}

#[cfg(windows)]
#[repr(C)]
struct MemoryStatusEx {
    length: u32,
    memory_load: u32,
    total_phys: u64,
    avail_phys: u64,
    total_page_file: u64,
    avail_page_file: u64,
    total_virtual: u64,
    avail_virtual: u64,
    avail_extended_virtual: u64,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
}

pub fn query_memory() -> Option<MemoryInfo> {
    #[cfg(windows)]
    {
        unsafe {
            let mut status = MemoryStatusEx {
                length: std::mem::size_of::<MemoryStatusEx>() as u32,
                memory_load: 0,
                total_phys: 0,
                avail_phys: 0,
                total_page_file: 0,
                avail_page_file: 0,
                total_virtual: 0,
                avail_virtual: 0,
                avail_extended_virtual: 0,
            };
            let ok = GlobalMemoryStatusEx(&mut status);
            if ok != 0 {
                Some(MemoryInfo {
                    total_phys: status.total_phys,
                    avail_phys: status.avail_phys,
                })
            } else {
                None
            }
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn ram_worker_cap(mem: Option<MemoryInfo>) -> usize {
    let base = match mem {
        Some(m) if m.total_phys <= 10 * GIB => 2,
        Some(m) if m.total_phys <= 18 * GIB => 4,
        _ => 6,
    };
    match mem {
        Some(m) if m.avail_phys < 2 * GIB => 1,
        Some(m) if m.avail_phys < 4 * GIB => base.min(2),
        _ => base,
    }
}

pub fn select_worker_count_with(
    explicit_jobs: usize,
    env_jobs: Option<usize>,
    mem: Option<MemoryInfo>,
    cpu_threads: usize,
    task_count: usize,
) -> usize {
    if explicit_jobs > 0 {
        return explicit_jobs.min(task_count.max(1)).max(1);
    }
    if let Some(env) = env_jobs.filter(|&v| v > 0) {
        return env.min(task_count.max(1)).max(1);
    }
    ram_worker_cap(mem)
        .min(cpu_threads.max(1))
        .max(1)
        .min(task_count.max(1))
}

pub fn select_worker_count(explicit_jobs: usize, task_count: usize) -> usize {
    let env_jobs = std::env::var("DPO_JOBS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    let mem = query_memory();
    let cpu_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    select_worker_count_with(explicit_jobs, env_jobs, mem, cpu_threads, task_count)
}

/// Whether the CPU supports AVX-512F + AVX-512BW (the subset used by the
/// runtime-dispatched hot loops in `pipeline.rs`). The binary is built for
/// `x86-64-v3` (AVX2), so this must only be checked at runtime — never
/// assumed at compile time.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub fn has_avx512() -> bool {
    std::arch::is_x86_feature_detected!("avx512f")
        && std::arch::is_x86_feature_detected!("avx512bw")
}

#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
pub fn has_avx512() -> bool {
    false
}

/// Coarse SIMD level for reporting: `"avx512"` when AVX-512F/BW are
/// available, `"avx2"` on other x86 targets, `"scalar"` elsewhere.
pub fn simd_level() -> &'static str {
    if has_avx512() {
        "avx512"
    } else {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            "avx2"
        }
        #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
        {
            "scalar"
        }
    }
}

pub fn describe_hw(selected_threads: usize) -> String {
    let cpu = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    match query_memory() {
        Some(m) => format!(
            "hw: cpu={} simd={} total_ram={:.1}GiB avail_ram={:.1}GiB threads={}",
            cpu,
            simd_level(),
            m.total_phys as f64 / GIB as f64,
            m.avail_phys as f64 / GIB as f64,
            selected_threads
        ),
        None => format!(
            "hw: cpu={} simd={} total_ram=unknown avail_ram=unknown threads={}",
            cpu,
            simd_level(),
            selected_threads
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(total_gib: u64, avail_gib: u64) -> Option<MemoryInfo> {
        Some(MemoryInfo {
            total_phys: total_gib * GIB,
            avail_phys: avail_gib * GIB,
        })
    }

    #[test]
    fn ram_cap_maps_total_memory_tiers() {
        // Plenty of available memory so the safety valve does not interfere.
        assert_eq!(ram_worker_cap(mem(8, 8)), 2);
        assert_eq!(ram_worker_cap(mem(10, 10)), 2);
        assert_eq!(ram_worker_cap(mem(16, 16)), 4);
        assert_eq!(ram_worker_cap(mem(18, 18)), 4);
        assert_eq!(ram_worker_cap(mem(32, 32)), 6);
        assert_eq!(ram_worker_cap(None), 6);
    }

    #[test]
    fn ram_cap_throttles_when_available_memory_is_low() {
        // 32 GiB total + 1.5 GiB avail -> 1
        assert_eq!(
            ram_worker_cap(Some(MemoryInfo {
                total_phys: 32 * GIB,
                avail_phys: 3 * GIB / 2,
            })),
            1
        );
        // 32 GiB total + 3 GiB avail -> 2
        assert_eq!(ram_worker_cap(mem(32, 3)), 2);
        // Boundary: exactly 2 GiB avail is not < 2 GiB, so capped at 2 via < 4 GiB.
        assert_eq!(ram_worker_cap(mem(32, 2)), 2);
        // Exactly 4 GiB avail -> base.
        assert_eq!(ram_worker_cap(mem(32, 4)), 6);
        // Low avail on a small machine also throttles to 1.
        assert_eq!(ram_worker_cap(mem(8, 1)), 1);
        // 16 GiB machine with 3 GiB avail -> base.min(2) == 2.
        assert_eq!(ram_worker_cap(mem(16, 3)), 2);
    }

    #[test]
    fn select_worker_count_respects_precedence_and_task_count() {
        let big = mem(32, 32);
        // Explicit beats env and auto.
        assert_eq!(select_worker_count_with(3, Some(5), big, 8, 10), 3);
        // Env beats auto when explicit is 0.
        assert_eq!(select_worker_count_with(0, Some(5), big, 8, 10), 5);
        // Auto: ram cap (6) limited by cpu (4) and task count.
        assert_eq!(select_worker_count_with(0, None, big, 4, 10), 4);
        assert_eq!(select_worker_count_with(0, None, big, 8, 10), 6);
        // Never exceeds task_count.
        assert_eq!(select_worker_count_with(8, None, big, 8, 2), 2);
        assert_eq!(select_worker_count_with(0, Some(8), big, 8, 3), 3);
        assert_eq!(select_worker_count_with(0, None, big, 8, 1), 1);
        // Never returns 0, even with 0 tasks / 0 cpu threads.
        assert_eq!(select_worker_count_with(0, None, big, 0, 0), 1);
        assert_eq!(select_worker_count_with(0, Some(0), big, 0, 0), 1);
        // env_jobs == 0 is ignored (falls through to auto).
        assert_eq!(select_worker_count_with(0, Some(0), big, 4, 10), 4);
        // Small RAM machine auto-caps at 2.
        assert_eq!(select_worker_count_with(0, None, mem(8, 8), 16, 10), 2);
        // Unknown memory -> cap 6, limited by cpu.
        assert_eq!(select_worker_count_with(0, None, None, 3, 10), 3);
    }

    #[cfg(windows)]
    #[test]
    fn query_memory_succeeds_on_windows() {
        let info = query_memory().expect("GlobalMemoryStatusEx should succeed");
        assert!(info.total_phys > 0);
    }

    #[test]
    fn describe_hw_includes_simd() {
        let line = describe_hw(4);
        assert!(line.contains("simd="), "{line}");
        // The reported level must agree with the detection helpers.
        assert!(line.contains(&format!("simd={}", simd_level())), "{line}");
        assert_eq!(simd_level() == "avx512", has_avx512());
    }

    #[test]
    fn describe_hw_includes_threads() {
        let line = describe_hw(4);
        assert!(line.starts_with("hw: cpu="), "{line}");
        assert!(line.contains("threads=4"), "{line}");
        assert!(
            line.contains("total_ram=") && line.contains("avail_ram="),
            "{line}"
        );
    }
}
