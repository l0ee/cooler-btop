//! Linux cgroup v2 memory and CPU quota awareness for containerized environments.

use std::fs;
use std::path::{Component, Path, PathBuf};

use super::disk::read_trimmed_text;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CgroupMemoryLimits {
    pub limit_bytes: u64,
    pub current_bytes: u64,
    pub file_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CgroupCpuQuota {
    pub quota_cores: f64,
    pub usage_usec: Option<u64>,
}

/// Resolve the active cgroup v2 directory from `/proc/self/cgroup` under `<sys_path>/fs/cgroup`,
/// falling back to `<sys_path>/fs/cgroup` itself (standard in cgroup-namespaced containers).
pub fn resolve_cgroup_v2_dir(proc_path: &Path, sys_path: &Path) -> PathBuf {
    let base = sys_path.join("fs/cgroup");
    if let Ok(content) = fs::read_to_string(proc_path.join("self/cgroup")) {
        for line in content.lines() {
            if let Some(rel) = line.strip_prefix("0::") {
                let trimmed = rel.trim().trim_start_matches('/');
                if !trimmed.is_empty() {
                    let mut candidate = base.clone();
                    let mut safe = true;
                    for comp in Path::new(trimmed).components() {
                        match comp {
                            Component::Normal(part) => candidate.push(part),
                            _ => {
                                safe = false;
                                break;
                            }
                        }
                    }
                    if safe && candidate.is_dir() {
                        return candidate;
                    }
                }
            }
        }
    }
    base
}

/// Read cgroup v2 `memory.max`, `memory.current`, and optional `memory.stat` (`file`)
/// from the resolved cgroup directory (or `<sys_path>/fs/cgroup` fallback).
pub fn read_cgroup_memory(proc_path: &Path, sys_path: &Path) -> Option<CgroupMemoryLimits> {
    let dir = resolve_cgroup_v2_dir(proc_path, sys_path);
    let root = sys_path.join("fs/cgroup");
    read_cgroup_memory_from_dir(&dir).or_else(|| {
        if dir != root {
            read_cgroup_memory_from_dir(&root)
        } else {
            None
        }
    })
}

pub fn read_cgroup_memory_from_dir(dir: &Path) -> Option<CgroupMemoryLimits> {
    let max_raw = read_trimmed_text(&dir.join("memory.max"))?;
    if max_raw.eq_ignore_ascii_case("max") {
        return None;
    }
    let limit_bytes = max_raw.parse::<u64>().ok().filter(|&v| v > 0)?;
    let current_raw = read_trimmed_text(&dir.join("memory.current"))?;
    let current_bytes = current_raw.parse::<u64>().ok()?;

    let file_bytes = fs::read_to_string(dir.join("memory.stat"))
        .ok()
        .and_then(|stat| {
            stat.lines().find_map(|line| {
                let mut parts = line.split_whitespace();
                let key = parts.next()?;
                if key == "file" {
                    parts.next()?.parse::<u64>().ok()
                } else {
                    None
                }
            })
        });

    Some(CgroupMemoryLimits {
        limit_bytes,
        current_bytes,
        file_bytes,
    })
}

/// Read cgroup v2 `cpu.max` (`<quota> <period>`) and optional `cpu.stat` (`usage_usec`).
pub fn read_cgroup_cpu_quota(proc_path: &Path, sys_path: &Path) -> Option<CgroupCpuQuota> {
    let dir = resolve_cgroup_v2_dir(proc_path, sys_path);
    let root = sys_path.join("fs/cgroup");
    read_cgroup_cpu_quota_from_dir(&dir).or_else(|| {
        if dir != root {
            read_cgroup_cpu_quota_from_dir(&root)
        } else {
            None
        }
    })
}

pub fn read_cgroup_cpu_quota_from_dir(dir: &Path) -> Option<CgroupCpuQuota> {
    let raw = read_trimmed_text(&dir.join("cpu.max"))?;
    let mut parts = raw.split_whitespace();
    let quota_str = parts.next()?;
    let period_str = parts.next()?;
    if quota_str.eq_ignore_ascii_case("max") {
        return None;
    }
    let quota = quota_str.parse::<u64>().ok().filter(|&v| v > 0)?;
    let period = period_str.parse::<u64>().ok().filter(|&v| v > 0)?;
    let quota_cores = quota as f64 / period as f64;
    if !quota_cores.is_finite() || quota_cores <= 0.0 {
        return None;
    }

    let usage_usec = fs::read_to_string(dir.join("cpu.stat"))
        .ok()
        .and_then(|stat| {
            stat.lines().find_map(|line| {
                let mut p = line.split_whitespace();
                if p.next()? == "usage_usec" {
                    p.next()?.parse::<u64>().ok()
                } else {
                    None
                }
            })
        });

    Some(CgroupCpuQuota {
        quota_cores,
        usage_usec,
    })
}
