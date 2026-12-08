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
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostResources {
    pub total_ram_mb: u64,
    pub free_ram_mb: u64,
    pub logical_cores: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceBudget {
    pub forks: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_threads: Option<String>,
    pub serial: bool,
    pub parallel_safe: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_forks: Option<u32>,
    pub free_ram_mb: u64,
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

pub struct BudgetInput {
    pub kind: String,
    pub host: HostResources,
    pub active_cores: u32,
    pub reserve_ram_mb: u64,
    pub historical_ram_per_fork_mb: Option<u64>,
    pub parallel_safe: Option<bool>,
    pub max_forks: Option<u32>,
    pub serial: bool,
}

pub fn calculate_budget(input: &BudgetInput) -> ResourceBudget {
    let free_cores = input.host.logical_cores.saturating_sub(input.active_cores).max(1);
    let effective_reserve = if input.host.total_ram_mb > 0 && input.host.total_ram_mb < 8192 {
        input.reserve_ram_mb.min(input.host.total_ram_mb / 4)
    } else {
        input.reserve_ram_mb
    };
    let (ram_per_fork_mb, source) = match input.historical_ram_per_fork_mb {
        Some(mb) if mb > 0 => (mb.max(MIN_RAM_PER_FORK_MB), "history".to_owned()),
        _ => (DEFAULT_RAM_PER_FORK_MB, "default".to_owned()),
    };
    let effective_parallel_safe = match input.parallel_safe {
        Some(value) => value,
        None => input.max_forks.is_some_and(|max| max > 1),
    };
    let (forks, build_threads) = if input.kind == "build" {
        let threads = if input.serial {
            Some("1".into())
        } else if input.active_cores == 0 {
            Some("1C".into())
        } else {
            Some(free_cores.to_string())
        };
        (1, threads)
    } else if input.serial || !effective_parallel_safe {
        (1, None)
    } else {
        let usable_ram_mb = input.host.free_ram_mb.saturating_sub(effective_reserve);
        let ram_forks = (usable_ram_mb / ram_per_fork_mb).min(u32::MAX as u64) as u32;
        let mut forks = free_cores.min(ram_forks).max(1);
        if let Some(cap) = input.max_forks {
            forks = forks.min(cap.max(1));
        }
        (forks, None)
    };
    ResourceBudget {
        forks,
        build_threads,
        serial: input.serial,
        parallel_safe: effective_parallel_safe,
        max_forks: input.max_forks,
        free_ram_mb: input.host.free_ram_mb,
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

impl TreeUsage {
    pub(crate) fn sample_memory(&mut self, job: HANDLE) {
        let mut pids = Pids {
            assigned: 0,
            count: 0,
            ids: [0; 256],
        };
        if !query(job, JobObjectBasicProcessIdList, &mut pids)
            || pids.count == 0
            || pids.count != pids.assigned
        {
            return;
        }
        let mut private = 0;
        for &pid in &pids.ids[..pids.count as usize] {
            unsafe {
                let process =
                    OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid as u32);
                if process.is_null() {
                    return;
                }
                let mut info = PROCESS_MEMORY_COUNTERS_EX2::default();
                info.cb = std::mem::size_of_val(&info) as u32;
                let mut member = 0;
                let ok = IsProcessInJob(process, job, &mut member) != 0
                    && member != 0
                    && K32GetProcessMemoryInfo(process, &mut info as *mut _ as _, info.cb) != 0;
                CloseHandle(process);
                if !ok {
                    return;
                }
                private += info.PrivateWorkingSetSize as u64;
            }
        }
        self.working_set_samples += 1;
        self.sampled_peak_private_working_set_bytes =
            Some(private.max(self.sampled_peak_private_working_set_bytes.unwrap_or(0)));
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
            free_ram_mb: 10240,
            logical_cores: 12,
        };
        // (10240 - 3584) / 1536 = 6656 / 1536 = 4 forks
        let budget = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: host.clone(),
            active_cores: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: None,
            parallel_safe: Some(true),
            max_forks: None,
            serial: false,
        });
        assert_eq!(budget.forks, 4);
        assert_eq!(budget.ram_per_fork_source, "default");
        assert_eq!(budget.priority, "below_normal");
        assert_eq!(budget.build_threads, None);

        // Heavy project (5.6 GB per fork) -> clamped to 1 fork
        let heavy = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: host.clone(),
            active_cores: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(5734),
            parallel_safe: Some(true),
            max_forks: None,
            serial: false,
        });
        assert_eq!(heavy.forks, 1);
        assert_eq!(heavy.ram_per_fork_source, "history");

        // Serial override forces 1 fork even when parallel_safe is true
        let serial = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: host.clone(),
            active_cores: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(1024),
            parallel_safe: Some(true),
            max_forks: Some(8),
            serial: true,
        });
        assert_eq!(serial.forks, 1);

        // Unvalidated project (parallel_safe: None, max_forks: None) defaults to 1 fork
        let unvalidated = calculate_budget(&BudgetInput {
            kind: "test".into(),
            host: host.clone(),
            active_cores: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(1024),
            parallel_safe: None,
            max_forks: None,
            serial: false,
        });
        assert_eq!(unvalidated.forks, 1);
        assert!(!unvalidated.parallel_safe);

        // Build kind uses -T 1C without fork limits
        let build = calculate_budget(&BudgetInput {
            kind: "build".into(),
            host,
            active_cores: 0,
            reserve_ram_mb: DEFAULT_RAM_RESERVE_MB,
            historical_ram_per_fork_mb: Some(5734),
            parallel_safe: Some(false),
            max_forks: Some(1),
            serial: false,
        });
        assert_eq!(build.build_threads.as_deref(), Some("1C"));
    }

    #[test]
    fn estimates_ram_per_fork_from_history() {
        let gib = 1024 * 1024 * 1024;
        // 4 runs: 1G/1, 2G/1, 4G/2 (=2G), 6G/2 (=3G) -> sorted [1024, 2048, 2048, 3072], p75 = index 2 = 2048
        let mb = estimate_ram_per_fork_mb(&[(gib, 1), (2 * gib, 1), (4 * gib, 2), (6 * gib, 2)]);
        assert_eq!(mb, Some(2048));
    }
}
