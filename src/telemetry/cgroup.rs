//! Linux cgroup v2 memory and CPU quota awareness for containerized environments.
//! Walks the mounted cgroup v2 hierarchy from the process's leaf cgroup up to the
//! cgroup root so inherited parent limits are enforced accurately.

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

/// Return the chain of cgroup directories from leaf up to `<sys_path>/fs/cgroup` (inclusive).
fn cgroup_hierarchy(proc_path: &Path, sys_path: &Path) -> Vec<PathBuf> {
    let root = sys_path.join("fs/cgroup");
    let leaf = resolve_cgroup_v2_dir(proc_path, sys_path);
    let mut chain = Vec::new();
    let mut cur = leaf;
    loop {
        chain.push(cur.clone());
        if cur == root {
            break;
        }
        match cur.parent() {
            Some(parent) if parent.starts_with(&root) => cur = parent.to_path_buf(),
            _ => {
                if !chain.contains(&root) {
                    chain.push(root);
                }
                break;
            }
        }
    }
    chain
}

fn parse_memory_max(dir: &Path) -> Option<u64> {
    let max_raw = read_trimmed_text(&dir.join("memory.max"))?;
    if max_raw.eq_ignore_ascii_case("max") {
        return None;
    }
    max_raw.parse::<u64>().ok().filter(|&v| v > 0)
}

fn parse_memory_current(dir: &Path) -> Option<u64> {
    read_trimmed_text(&dir.join("memory.current"))?
        .parse::<u64>()
        .ok()
}

fn parse_memory_file_bytes(dir: &Path) -> Option<u64> {
    let stat = fs::read_to_string(dir.join("memory.stat")).ok()?;
    stat.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        if parts.next()? == "file" {
            parts.next()?.parse::<u64>().ok()
        } else {
            None
        }
    })
}

/// Walk the cgroup v2 hierarchy to find the tightest enforced `memory.max` and
/// pair it with the corresponding `memory.current` and `memory.stat` (`file`).
pub fn read_cgroup_memory(proc_path: &Path, sys_path: &Path) -> Option<CgroupMemoryLimits> {
    let chain = cgroup_hierarchy(proc_path, sys_path);
    let mut tightest: Option<(u64, &PathBuf)> = None;
    for dir in &chain {
        if let Some(lim) = parse_memory_max(dir) {
            if tightest.is_none_or(|(best, _)| lim < best) {
                tightest = Some((lim, dir));
            }
        }
    }
    let (limit_bytes, enforcing_dir) = tightest?;
    // Prefer the enforcing cgroup's current usage (or fall back to leaf).
    let current_bytes = parse_memory_current(enforcing_dir)
        .or_else(|| chain.first().and_then(|d| parse_memory_current(d)))?;
    let file_bytes = parse_memory_file_bytes(enforcing_dir)
        .or_else(|| chain.first().and_then(|d| parse_memory_file_bytes(d)));

    Some(CgroupMemoryLimits {
        limit_bytes,
        current_bytes,
        file_bytes,
    })
}

pub fn read_cgroup_memory_from_dir(dir: &Path) -> Option<CgroupMemoryLimits> {
    let limit_bytes = parse_memory_max(dir)?;
    let current_bytes = parse_memory_current(dir)?;
    let file_bytes = parse_memory_file_bytes(dir);
    Some(CgroupMemoryLimits {
        limit_bytes,
        current_bytes,
        file_bytes,
    })
}

fn parse_cpu_max(dir: &Path) -> Option<f64> {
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
    if quota_cores.is_finite() && quota_cores > 0.0 {
        Some(quota_cores)
    } else {
        None
    }
}

fn parse_cpu_usage_usec(dir: &Path) -> Option<u64> {
    let stat = fs::read_to_string(dir.join("cpu.stat")).ok()?;
    stat.lines().find_map(|line| {
        let mut p = line.split_whitespace();
        if p.next()? == "usage_usec" {
            p.next()?.parse::<u64>().ok()
        } else {
            None
        }
    })
}

/// Walk the cgroup v2 hierarchy to find the tightest enforced `cpu.max` and
/// read `cpu.stat` (`usage_usec`) from the enforcing cgroup (or leaf).
pub fn read_cgroup_cpu_quota(proc_path: &Path, sys_path: &Path) -> Option<CgroupCpuQuota> {
    let chain = cgroup_hierarchy(proc_path, sys_path);
    let mut tightest: Option<(f64, &PathBuf)> = None;
    for dir in &chain {
        if let Some(quota) = parse_cpu_max(dir) {
            if tightest.is_none_or(|(best, _)| quota < best) {
                tightest = Some((quota, dir));
            }
        }
    }
    let (quota_cores, enforcing_dir) = tightest?;
    let usage_usec = parse_cpu_usage_usec(enforcing_dir)
        .or_else(|| chain.first().and_then(|d| parse_cpu_usage_usec(d)));

    Some(CgroupCpuQuota {
        quota_cores,
        usage_usec,
    })
}

pub fn read_cgroup_cpu_quota_from_dir(dir: &Path) -> Option<CgroupCpuQuota> {
    let quota_cores = parse_cpu_max(dir)?;
    let usage_usec = parse_cpu_usage_usec(dir);
    Some(CgroupCpuQuota {
        quota_cores,
        usage_usec,
    })
}
