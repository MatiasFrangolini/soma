use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::{JobObjects::*, ProcessStatus::*, Threading::*},
};

pub const DEFAULT_RAM_RESERVE_MB: u64 = 3584; // 3.5 GiB
pub const DEFAULT_RAM_PER_FORK_MB: u64 = 1536; // 1.5 GiB conservative fallback
pub const MIN_RAM_PER_FORK_MB: u64 = 512;

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct TreeUsage {
    pub phase: String,
    pub cpu_ms: Option<u64>,
    pub read_bytes: Option<u64>,
    pub peak_commit_bytes: Option<u64>,
    pub sampled_peak_private_working_set_bytes: Option<u64>,
    pub working_set_samples: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_peak_docker_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub docker_samples: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub docker_shared: bool,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostResources {
    pub total_ram_mb: u64,
    pub free_ram_mb: u64,
    pub logical_cores: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceBudget {
    pub slots: u32,
    pub threads: u32,
    pub forks: u32,
    pub effective_threads: u32,
    pub effective_forks: u32,
    pub effective_slots: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_threads: Option<String>,
    pub serial: bool,
    pub parallel_safe: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_forks: Option<u32>,
    pub free_ram_mb: u64,
    #[serde(default)]
    pub active_reserved_ram_mb: u64,
    pub reserve_ram_mb: u64,
    pub ram_per_fork_mb: u64,
    pub ram_per_fork_source: String,
    pub free_cores: u32,
    pub priority: String,
}

#[repr(C)]
#[allow(non_snake_case)]
struct MemoryStatusEx {
    dwLength: u32,
    dwMemoryLoad: u32,
    ullTotalPhys: u64,
    ullAvailPhys: u64,
    ullTotalPageFile: u64,
    ullAvailPageFile: u64,
    ullTotalVirtual: u64,
    ullAvailVirtual: u64,
    ullAvailExtendedVirtual: u64,
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalMemoryStatusEx(lpBuffer: *mut MemoryStatusEx) -> i32;
}

pub fn host_resources() -> HostResources {
    let logical_cores = std::thread::available_parallelism()
        .map(|n| n.get().min(u32::MAX as usize) as u32)
        .unwrap_or(1)
        .max(1);
    let mut status = MemoryStatusEx {
        dwLength: std::mem::size_of::<MemoryStatusEx>() as u32,
        dwMemoryLoad: 0,
        ullTotalPhys: 0,
        ullAvailPhys: 0,
        ullTotalPageFile: 0,
        ullAvailPageFile: 0,
        ullTotalVirtual: 0,
        ullAvailVirtual: 0,
        ullAvailExtendedVirtual: 0,
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) != 0 };
    let (total_ram_mb, free_ram_mb) = if ok {
        (status.ullTotalPhys / (1024 * 1024), status.ullAvailPhys / (1024 * 1024))
    } else {
        (0, 0)
    };
    HostResources {
        total_ram_mb,
        free_ram_mb,
        logical_cores,
    }
}

// GetSystemTimes includes idle time in kernel time. Share one sample across workers.
#[derive(Default)]
pub(crate) struct CpuLoad {
    last: Option<(Instant, u64, u64)>,
    idle: Option<u32>,
}
impl CpuLoad {
    pub fn idle_cores(&mut self, cores: u32) -> u32 {
        use windows_sys::Win32::Foundation::FILETIME;
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        let now = Instant::now();
        if self.last.is_some_and(|(at, _, _)| at.elapsed() < Duration::from_millis(500)) {
            return self.idle.unwrap_or(cores);
        }
        let (mut i, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
        if unsafe { GetSystemTimes(&mut i, &mut k, &mut u) } == 0 { return cores; }
        let (idle, total) = (ticks(i), ticks(k) + ticks(u));
        if let Some((_, prev_idle, prev_total)) = self.last.replace((now, idle, total)) {
            let fraction = idle.saturating_sub(prev_idle) as f64 / total.saturating_sub(prev_total).max(1) as f64;
            self.idle = Some((fraction.min(1.0) * cores as f64) as u32);
        }
        self.idle.unwrap_or(cores)
    }
}

pub struct BudgetInput {
    pub kind: String,
    pub host: HostResources,
    pub active_cores: u32,
    pub active_reserved_ram_mb: u64,
    pub reserve_ram_mb: u64,
    pub historical_ram_per_fork_mb: Option<u64>,
    pub parallel_safe: Option<bool>,
    pub max_forks: Option<u32>,
    pub module_count: u32,
    pub explicit_threads: Option<u32>,
    pub explicit_forks: Option<u32>,
    pub serial: bool,
}

pub fn parse_maven_count(raw: &str, logical_cores: u32) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(prefix) = trimmed.strip_suffix('C').or_else(|| trimmed.strip_suffix('c')) {
        let factor: f64 = prefix.trim().parse().ok()?;
        if !factor.is_finite() || factor <= 0.0 {
            return None;
        }
        return Some(((factor * logical_cores.max(1) as f64).floor() as u32).max(1));
    }
    let count: u32 = trimmed.parse().ok()?;
    (count >= 1).then_some(count)
}

pub fn calculate_budget(input: &BudgetInput) -> ResourceBudget {
    budget_for(input, input.host.logical_cores)
}

// Keep explicit Maven arguments intact. A lone job can always make progress,
// even on undersized hosts or when Windows memory telemetry is unavailable.
pub(crate) fn admit(input: &BudgetInput, idle: u32) -> Option<ResourceBudget> {
    let budget = budget_for(input, idle);
    let (cores, ram) = budget.claim();
    let available = input.host.logical_cores.saturating_sub(input.active_cores).min(idle);
    let usable = input.host.free_ram_mb.saturating_sub(input.active_reserved_ram_mb)
        .saturating_sub(budget.reserve_ram_mb);
    (input.active_cores == 0 || (cores <= available && ram <= usable)).then_some(budget)
}

impl ResourceBudget {
    pub fn claim(&self) -> (u32, u64) {
        let slots = if self.build_threads.is_some() { 1 } else { self.effective_slots };
        (self.effective_slots, u64::from(slots).saturating_mul(self.ram_per_fork_mb))
    }
}

// Free RAM already excludes what a running job holds, so reserve only the rest
// of its claim. Unknown usage (0) keeps the whole claim reserved.
pub(crate) fn pending_claim_mb(claim_mb: u64, used_bytes: u64) -> u64 {
    claim_mb.saturating_sub(used_bytes / (1024 * 1024))
}

pub(crate) fn reserve_mb(host: &HostResources, configured_mb: u64) -> u64 {
    if host.total_ram_mb > 0 && host.total_ram_mb < 8192 {
        configured_mb.min(host.total_ram_mb / 4)
    } else {
        configured_mb
    }
}

fn budget_for(input: &BudgetInput, idle: u32) -> ResourceBudget {
    let free_cores = input.host.logical_cores.saturating_sub(input.active_cores).max(1);
    let effective_reserve = reserve_mb(&input.host, input.reserve_ram_mb);
    let (ram_per_fork_mb, source) = match input.historical_ram_per_fork_mb {
        Some(mb) if mb > 0 => (mb.max(MIN_RAM_PER_FORK_MB), "history".to_owned()),
        _ => (DEFAULT_RAM_PER_FORK_MB, "default".to_owned()),
    };
    let effective_parallel_safe = match input.parallel_safe {
        Some(value) => value,
        None => input.max_forks.is_some_and(|max| max > 1),
    };
    let effective_free_ram_mb = input
        .host
        .free_ram_mb
        .saturating_sub(input.active_reserved_ram_mb);
    let usable_ram_mb = effective_free_ram_mb.saturating_sub(effective_reserve);
    let ram_slots = (usable_ram_mb / ram_per_fork_mb).min(u32::MAX as u64) as u32;
    // Leave room for the next independent checkout, even if it arrives later.
    let raw_slots = free_cores.min(idle).min(ram_slots).div_ceil(2).max(1);

    let (slots, threads, forks, effective_threads, effective_forks, build_threads) =
        if input.kind == "build" {
            let threads = if input.serial { 1 } else { raw_slots };
            let eff_t = input.explicit_threads.unwrap_or(threads).max(1);
            (eff_t, eff_t, 1, eff_t, 1, Some(threads.to_string()))
        } else if input.serial || !effective_parallel_safe {
            let eff_t = if input.serial {
                1
            } else {
                input.explicit_threads.unwrap_or(1).max(1)
            };
            let eff_f = if input.serial {
                1
            } else {
                input.explicit_forks.unwrap_or(1).max(1)
            };
            (1, 1, 1, eff_t, eff_f, None)
        } else {
            let max_t = if input.module_count <= 1 {
                1
            } else {
                3u32.min(input.module_count)
            };
            let (t, mut f) = match (input.explicit_threads, input.explicit_forks) {
                (Some(et), Some(ef)) => (et.max(1), ef.max(1)),
                (Some(et), None) => {
                    let et = et.max(1);
                    let f = (raw_slots / et).max(1);
                    (et, f)
                }
                (None, Some(ef)) => {
                    let ef = ef.max(1);
                    let t = (raw_slots / ef).max(1).min(max_t);
                    (t, ef)
                }
                (None, None) => {
                    let fork_cap = input.max_forks.map(|cap| cap.max(1)).unwrap_or(u32::MAX);
                    let mut best = (1u32, raw_slots.min(fork_cap).max(1));
                    for t in 1..=max_t.min(raw_slots) {
                        let f = (raw_slots / t).min(fork_cap).max(1);
                        if t > 1 && f < 2 {
                            continue;
                        }
                        let used = t.saturating_mul(f);
                        let best_used = best.0.saturating_mul(best.1);
                        if used > best_used || (used == best_used && t > best.0 && f >= t) {
                            best = (t, f);
                        }
                    }
                    best
                }
            };
            if input.explicit_forks.is_none() {
                if let Some(cap) = input.max_forks {
                    f = f.min(cap.max(1));
                }
            }
            (raw_slots, t, f, t, f, None)
        };
    let effective_slots = effective_threads.saturating_mul(effective_forks).max(1);
    ResourceBudget {
        slots,
        threads,
        forks,
        effective_threads,
        effective_forks,
        effective_slots,
        build_threads,
        serial: input.serial,
        parallel_safe: effective_parallel_safe,
        max_forks: input.max_forks,
        free_ram_mb: input.host.free_ram_mb,
        active_reserved_ram_mb: input.active_reserved_ram_mb,
        reserve_ram_mb: effective_reserve,
        ram_per_fork_mb,
        ram_per_fork_source: source,
        free_cores,
        priority: "below_normal".into(),
    }
}

pub fn estimate_ram_per_fork_mb(samples: &[(u64, u32)]) -> Option<u64> {
    let mut per_fork: Vec<u64> = samples
        .iter()
        .filter(|(bytes, _)| *bytes > 0)
        .map(|(bytes, forks)| {
            let forks = (*forks).max(1) as u64;
            let mb = (*bytes).div_ceil(1024 * 1024);
            mb.div_ceil(forks).max(MIN_RAM_PER_FORK_MB)
        })
        .collect();
    if per_fork.is_empty() {
        return None;
    }
    per_fork.sort_unstable();
    // 75th percentile of recent runs gives a realistic conservative estimate without letting a single outlier dominate forever.
    let index = ((per_fork.len() * 3).saturating_sub(1)) / 4;
    Some(per_fork[index.min(per_fork.len() - 1)])
}

pub fn parse_docker_mem_bytes(usage: &str) -> Option<u64> {
    let left = usage.split('/').next()?.trim();
    if left.is_empty() {
        return None;
    }
    let split = left
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(left.len());
    let number: f64 = left[..split].trim().parse().ok()?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    let unit = left[split..].trim();
    let multiplier: f64 = match unit {
        "" | "B" | "b" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "kB" | "KB" => 1000.0,
        "MB" => 1000.0 * 1000.0,
        "GB" => 1000.0 * 1000.0 * 1000.0,
        "TB" => 1000.0 * 1000.0 * 1000.0 * 1000.0,
        _ => return None,
    };
    Some((number * multiplier).round() as u64)
}

fn run_docker_bounded(args: &[&str], env: &BTreeMap<String, String>, timeout: Duration) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let mut child = Command::new("docker.exe")
        .args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(0x08000000)
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let output = child.wait_with_output().ok()?;
                return String::from_utf8(output.stdout).ok();
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

pub fn sample_testcontainers_memory(env: &BTreeMap<String, String>) -> Option<u64> {
    let ids_raw = run_docker_bounded(
        &["ps", "-q", "--filter", "label=org.testcontainers=true"],
        env,
        Duration::from_secs(2),
    )?;
    let ids: Vec<&str> = ids_raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if ids.is_empty() {
        return Some(0);
    }
    let mut args = vec!["stats", "--no-stream", "--format", "{{.MemUsage}}"];
    args.extend(ids);
    let stats_raw = run_docker_bounded(&args, env, Duration::from_secs(3))?;
    let mut total = 0u64;
    for line in stats_raw.lines() {
        if let Some(bytes) = parse_docker_mem_bytes(line) {
            total = total.saturating_add(bytes);
        }
    }
    Some(total)
}

fn query<T>(job: HANDLE, class: JOBOBJECTINFOCLASS, out: &mut T) -> bool {
    unsafe {
        QueryInformationJobObject(
            job,
            class,
            out as *mut T as _,
            std::mem::size_of::<T>() as _,
            std::ptr::null_mut(),
        ) != 0
    }
}

#[repr(C)]
struct Pids {
    assigned: u32,
    count: u32,
    ids: [usize; 256],
}

/// Lowercase image names of every process in the job, or `None` if it changed meanwhile.
pub(crate) fn process_names(job: HANDLE) -> Option<Vec<String>> {
    use windows_sys::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    let mut pids = Pids { assigned: 0, count: 0, ids: [0; 256] };
    if !query(job, JobObjectBasicProcessIdList, &mut pids) || pids.count != pids.assigned {
        return None;
    }
    pids.ids[..pids.count as usize].iter().map(|&pid| unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
        if process.is_null() {
            return None;
        }
        let mut path = [0u16; 1024];
        let mut length = path.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut length) != 0;
        CloseHandle(process);
        ok.then(|| String::from_utf16_lossy(&path[..length as usize]).rsplit('\\').next().unwrap_or_default().to_lowercase())
    }).collect()
}

impl TreeUsage {
    /// Leaves only what this job consumed in a tree that already ran others.
    /// Windows cannot reset a Job Object's peak, so a reused tree reports none.
    pub(crate) fn since(&mut self, before: &Self) {
        let minus = |now: Option<u64>, then: Option<u64>| now.map(|value| value.saturating_sub(then.unwrap_or(0)));
        self.cpu_ms = minus(self.cpu_ms, before.cpu_ms);
        self.read_bytes = minus(self.read_bytes, before.read_bytes);
        if before.peak_commit_bytes.is_some_and(|peak| peak > 0) {
            self.peak_commit_bytes = None;
        }
    }
    /// Updates the peak and returns the current private working set.
    pub(crate) fn sample_memory(&mut self, job: HANDLE) -> Option<u64> {
        let mut pids = Pids {
            assigned: 0,
            count: 0,
            ids: [0; 256],
        };
        if !query(job, JobObjectBasicProcessIdList, &mut pids)
            || pids.count == 0
            || pids.count != pids.assigned
        {
            return None;
        }
        let mut private = 0;
        for &pid in &pids.ids[..pids.count as usize] {
            unsafe {
                let process =
                    OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid as u32);
                if process.is_null() {
                    return None;
                }
                let mut info = PROCESS_MEMORY_COUNTERS_EX2::default();
                info.cb = std::mem::size_of_val(&info) as u32;
                let mut member = 0;
                let ok = IsProcessInJob(process, job, &mut member) != 0
                    && member != 0
                    && K32GetProcessMemoryInfo(process, &mut info as *mut _ as _, info.cb) != 0;
                CloseHandle(process);
                if !ok {
                    return None;
                }
                private += info.PrivateWorkingSetSize as u64;
            }
        }
        self.working_set_samples += 1;
        self.sampled_peak_private_working_set_bytes =
            Some(private.max(self.sampled_peak_private_working_set_bytes.unwrap_or(0)));
        Some(private)
    }

    pub(crate) fn accounting(&mut self, job: HANDLE) {
        let mut counters = JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION::default();
        if query(job, JobObjectBasicAndIoAccountingInformation, &mut counters) {
            self.cpu_ms = Some(
                ((counters.BasicInfo.TotalKernelTime + counters.BasicInfo.TotalUserTime) / 10_000)
                    as u64,
            );
            self.read_bytes = Some(counters.IoInfo.ReadTransferCount);
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        if query(job, JobObjectExtendedLimitInformation, &mut limits) {
            self.peak_commit_bytes = Some(limits.PeakJobMemoryUsed as u64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_shares_capacity_and_rechecks_both_resources() {
        let mut input = BudgetInput {
            kind: "test".into(),
            host: HostResources { total_ram_mb: 32768, free_ram_mb: 24576, logical_cores: 12 },
            active_cores: 0, active_reserved_ram_mb: 0, reserve_ram_mb: 4096,
            historical_ram_per_fork_mb: Some(1024), parallel_safe: Some(true),
            max_forks: None, module_count: 1, explicit_threads: None,
            explicit_forks: None, serial: false,
        };
        for expected in [6, 3, 2, 1] {
            let (cores, ram) = admit(&input, 12).unwrap().claim();
            assert_eq!(cores, expected);
            input.active_cores += cores;
            input.active_reserved_ram_mb += ram;
        }
        assert!(admit(&input, 12).is_none());
        input.active_cores = 2;
        input.active_reserved_ram_mb = 2048;
        assert!(admit(&input, 0).is_none());
        assert_eq!(admit(&input, 4).unwrap().effective_slots, 2);
        input.host.free_ram_mb = 7167;
        assert!(admit(&input, 12).is_none());
        input.host.free_ram_mb += 1;
        assert_eq!(admit(&input, 12).unwrap().claim(), (1, 1024));
        input.explicit_forks = Some(2);
        assert!(admit(&input, 12).is_none());
        input.kind = "build".into();
        input.explicit_threads = Some(3);
        assert!(admit(&input, 2).is_none());
        assert_eq!(admit(&input, 3).unwrap().claim(), (3, 1024));
        input.active_cores = 0;
        input.active_reserved_ram_mb = 0;
        input.host.free_ram_mb = 0;
        assert!(admit(&input, 0).is_some());
    }

    #[test]
    fn running_job_ram_is_charged_once() {
        const MIB: u64 = 1024 * 1024;
        // 9000 MiB free before the first job, which claims 3000. Reserve 3000, second job needs 3000.
        let second = |used: u64| {
            admit(&BudgetInput {
                kind: "test".into(),
                host: HostResources { total_ram_mb: 32768, free_ram_mb: 9000 - used, logical_cores: 12 },
                active_cores: 1, active_reserved_ram_mb: pending_claim_mb(3000, used * MIB),
                reserve_ram_mb: 3000, historical_ram_per_fork_mb: Some(3000),
                parallel_safe: None, max_forks: None, module_count: 1,
                explicit_threads: None, explicit_forks: None, serial: false,
            }, 11).is_some()
        };
        // It fits exactly, however much of its claim the first job has touched.
        for used in [0, 1, 2000, 3000] {
            assert!(second(used), "first job holds {used} MiB");
        }
        // Beyond its claim, only the real usage counts.
        assert!(!second(3001));
        assert_eq!(pending_claim_mb(3000, 0), 3000);
        assert_eq!(pending_claim_mb(3000, 4000 * MIB), 0);
    }

    #[test]
    fn parses_docker_memory_units() {
        assert_eq!(parse_docker_mem_bytes("245.5MiB / 7.77GiB"), Some((245.5 * 1024.0 * 1024.0) as u64));
        assert_eq!(parse_docker_mem_bytes("1.5GiB / 16GiB"), Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64));
        assert_eq!(parse_docker_mem_bytes("512KiB / 16GiB"), Some(512 * 1024));
        assert_eq!(parse_docker_mem_bytes("0B / 0B"), Some(0));
        assert_eq!(parse_docker_mem_bytes("invalid"), None);
    }

    #[test]
    fn calculates_forks_from_free_ram_and_cores() {
        let host = HostResources {
            total_ram_mb: 16384,
            free_ram_mb: 15872,
            logical_cores: 12,
        };
        // Single-module: (15872 - 3584) / 1536 = 8 slots shared -> 4 slots -> T=1, forks=4
        let budget = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: host.clone(),
            active_cores: 0,
            active_reserved_ram_mb: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: None,
            parallel_safe: Some(true),
            max_forks: None,
            module_count: 1,
            explicit_threads: None,
            explicit_forks: None,
            serial: false,
        });
        assert_eq!(budget.slots, 4);
        assert_eq!(budget.threads, 1);
        assert_eq!(budget.forks, 4);
        assert_eq!(budget.effective_slots, 4);
        assert_eq!(budget.ram_per_fork_source, "default");
        assert_eq!(budget.priority, "below_normal");
        assert_eq!(budget.build_threads, None);

        // Multi-module with 9 slots -> T=3, forks=3 (T * forks = 9 <= S)
        let multi = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: HostResources {
                total_ram_mb: 40960,
                free_ram_mb: 35984,
                logical_cores: 18,
            },
            active_cores: 0,
            active_reserved_ram_mb: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(1800),
            parallel_safe: Some(true),
            max_forks: None,
            module_count: 6,
            explicit_threads: None,
            explicit_forks: None,
            serial: false,
        });
        assert_eq!(multi.slots, 9);
        assert_eq!(multi.threads, 3);
        assert_eq!(multi.forks, 3);
        assert_eq!(multi.effective_slots, 9);

        // Multi-module with 4 slots picks T=2, forks=2 (uses all 4 slots, never 3x1)
        let four_multi = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: host.clone(),
            active_cores: 0,
            active_reserved_ram_mb: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: None,
            parallel_safe: Some(true),
            max_forks: None,
            module_count: 24,
            explicit_threads: None,
            explicit_forks: None,
            serial: false,
        });
        assert_eq!(four_multi.slots, 4);
        assert_eq!(four_multi.threads, 2);
        assert_eq!(four_multi.forks, 2);
        assert_eq!(four_multi.effective_slots, 4);

        // Explicit -T 2 discounts from S=6 -> forks=3, effective_slots=6
        let explicit_t = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: HostResources {
                total_ram_mb: 32768,
                free_ram_mb: 27584,
                logical_cores: 12,
            },
            active_cores: 0,
            active_reserved_ram_mb: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(2000),
            parallel_safe: Some(true),
            max_forks: None,
            module_count: 6,
            explicit_threads: Some(2),
            explicit_forks: None,
            serial: false,
        });
        assert_eq!(explicit_t.slots, 6);
        assert_eq!(explicit_t.effective_threads, 2);
        assert_eq!(explicit_t.effective_forks, 3);
        assert_eq!(explicit_t.effective_slots, 6);

        // Concurrent job active_reserved_ram_mb reduces available RAM for second job
        let concurrent = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: host.clone(),
            active_cores: 2,
            active_reserved_ram_mb: 9728,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(1536),
            parallel_safe: Some(true),
            max_forks: None,
            module_count: 1,
            explicit_threads: None,
            explicit_forks: None,
            serial: false,
        });
        // (15872 - 9728 - 3584) / 1536 = 2560 / 1536 = 1
        assert_eq!(concurrent.forks, 1);

        // Heavy project (5.6 GB per fork) -> clamped to 1 fork
        let heavy = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: host.clone(),
            active_cores: 0,
            active_reserved_ram_mb: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(5734),
            parallel_safe: Some(true),
            max_forks: None,
            module_count: 5,
            explicit_threads: None,
            explicit_forks: None,
            serial: false,
        });
        assert_eq!(heavy.forks, 1);
        assert_eq!(heavy.threads, 1);
        assert_eq!(heavy.ram_per_fork_source, "history");

        // Serial override forces 1 fork and 1 thread even when parallel_safe is true
        let serial = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: host.clone(),
            active_cores: 0,
            active_reserved_ram_mb: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(1024),
            parallel_safe: Some(true),
            max_forks: Some(8),
            module_count: 5,
            explicit_threads: Some(3),
            explicit_forks: Some(4),
            serial: true,
        });
        assert_eq!(serial.forks, 1);
        assert_eq!(serial.threads, 1);
        assert_eq!(serial.effective_slots, 1);

        // Unvalidated project (parallel_safe: None, max_forks: None) defaults to 1 fork
        let unvalidated = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: host.clone(),
            active_cores: 0,
            active_reserved_ram_mb: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(1024),
            parallel_safe: None,
            max_forks: None,
            module_count: 4,
            explicit_threads: None,
            explicit_forks: None,
            serial: false,
        });
        assert_eq!(unvalidated.forks, 1);
        assert!(!unvalidated.parallel_safe);

        // Build uses the assigned threads without forking
        let build = calculate_budget(&BudgetInput {
            kind: "build".into(),
            host,
            active_cores: 0,
            active_reserved_ram_mb: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(5734),
            parallel_safe: Some(false),
            max_forks: Some(1),
            module_count: 4,
            explicit_threads: None,
            explicit_forks: None,
            serial: false,
        });
        assert_eq!(build.build_threads.as_deref(), Some("1"));
    }

    #[test]
    fn parses_maven_thread_and_fork_counts() {
        assert_eq!(parse_maven_count("3", 12), Some(3));
        assert_eq!(parse_maven_count("1C", 12), Some(12));
        assert_eq!(parse_maven_count("0.5C", 12), Some(6));
        assert_eq!(parse_maven_count("0", 12), None);
    }

    #[test]
    fn estimates_ram_per_fork_from_history() {
        let gib = 1024 * 1024 * 1024;
        // 4 runs: 1G/1, 2G/1, 4G/2 (=2G), 6G/2 (=3G) -> sorted [1024, 2048, 2048, 3072], p75 = index 2 = 2048
        let mb = estimate_ram_per_fork_mb(&[(gib, 1), (2 * gib, 1), (4 * gib, 2), (6 * gib, 2)]);
        assert_eq!(mb, Some(2048));
    }
}
