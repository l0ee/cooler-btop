//! Persistent zero-churn `/proc/stat` CPU collector and frequency reader.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::cgroup::read_cgroup_cpu_quota;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CpuMetrics {
    pub total: f64,
    pub per_core: Vec<f64>,
    pub core_ids: Vec<usize>,
    pub freq: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_cpu_quota: Option<f64>,
}

pub struct CpuReader {
    proc_path: PathBuf,
    sys_path: PathBuf,
    stat_file: Option<File>,
    buf: Vec<u8>,
    last_total: u64,
    last_idle: u64,
    last_per_core_total: HashMap<usize, u64>,
    last_per_core_idle: HashMap<usize, u64>,
    has_baseline: bool,
    last_cgroup_usage_usec: Option<u64>,
    last_cgroup_time: Option<Instant>,
}

impl CpuReader {
    pub fn new(proc_path: PathBuf, sys_path: PathBuf) -> Self {
        let stat_file = File::open(proc_path.join("stat")).ok();
        let mut reader = Self {
            proc_path,
            sys_path,
            stat_file,
            buf: Vec::with_capacity(16 * 1024),
            last_total: 0,
            last_idle: 0,
            last_per_core_total: HashMap::new(),
            last_per_core_idle: HashMap::new(),
            has_baseline: false,
            last_cgroup_usage_usec: None,
            last_cgroup_time: None,
        };
        // Warm baseline on construction so the first real tick has deltas.
        let _ = reader.sample();
        reader
    }

    pub fn sample(&mut self) -> CpuMetrics {
        if self.stat_file.is_none() {
            self.stat_file = File::open(self.proc_path.join("stat")).ok();
        }
        let Some(file) = self.stat_file.as_mut() else {
            return CpuMetrics {
                freq: self.read_freq_mhz(),
                ..Default::default()
            };
        };

        self.buf.clear();
        if file.seek(SeekFrom::Start(0)).is_err() || file.read_to_end(&mut self.buf).is_err() {
            // Treat a procfs read race or remount as a missing sample; reopen next tick.
            self.stat_file = None;
            return CpuMetrics {
                freq: self.read_freq_mhz(),
                ..Default::default()
            };
        }

        let prev_total = self.last_total;
        let prev_idle = self.last_idle;
        let prev_had_baseline = self.has_baseline;

        let mut global_pct = 0.0f64;
        let mut per_core = Vec::new();
        let mut core_ids = Vec::new();
        let mut new_per_core_total = HashMap::with_capacity(self.last_per_core_total.len().max(16));
        let mut new_per_core_idle = HashMap::with_capacity(self.last_per_core_idle.len().max(16));
        let mut saw_global = false;

        for line in self.buf.split(|&b| b == b'\n') {
            if !line.starts_with(b"cpu") {
                if saw_global {
                    // CPU lines are contiguous at the top of /proc/stat.
                    break;
                }
                continue;
            }
            let mut fields = line
                .split(|&b| b == b' ' || b == b'\t')
                .filter(|s| !s.is_empty());
            let Some(label) = fields.next() else {
                continue;
            };
            let mut values = [0u64; 10];
            let mut count = 0usize;
            let mut parse_err = false;
            for f in fields.take(10) {
                match parse_u64_ascii(f) {
                    Some(v) => {
                        values[count] = v;
                        count += 1;
                    }
                    None => {
                        parse_err = true;
                        break;
                    }
                }
            }
            if parse_err || count < 4 {
                continue;
            }

            // idle = idle + iowait; guest and guest_nice are already included in user/nice,
            // so summing the first 8 counters gives the true total jiffies.
            let idle = values[3].saturating_add(values[4]);
            let total: u64 = values[..8].iter().copied().fold(0u64, u64::saturating_add);

            if label == b"cpu" {
                saw_global = true;
                let total_delta = total.saturating_sub(prev_total);
                let idle_delta = idle.saturating_sub(prev_idle);
                self.last_total = total;
                self.last_idle = idle;
                self.has_baseline = true;
                if prev_had_baseline && total_delta > 0 {
                    let active = total_delta.saturating_sub(idle_delta);
                    global_pct = (100.0 * (active as f64) / (total_delta as f64)).clamp(0.0, 100.0);
                }
            } else if let Some(core_id) = parse_usize_ascii(&label[3..]) {
                core_ids.push(core_id);
                let pct = match (
                    self.last_per_core_total.get(&core_id),
                    self.last_per_core_idle.get(&core_id),
                ) {
                    (Some(&pt), Some(&pi)) => {
                        let td = total.saturating_sub(pt);
                        let id = idle.saturating_sub(pi);
                        if td > 0 {
                            let active = td.saturating_sub(id);
                            (100.0 * (active as f64) / (td as f64)).clamp(0.0, 100.0)
                        } else {
                            0.0
                        }
                    }
                    _ => 0.0,
                };
                new_per_core_total.insert(core_id, total);
                new_per_core_idle.insert(core_id, idle);
                per_core.push(round1(pct));
            }
        }

        self.last_per_core_total = new_per_core_total;
        self.last_per_core_idle = new_per_core_idle;

        let mut cgroup_cpu_quota = None;
        if let Some(cg) = read_cgroup_cpu_quota(&self.proc_path, &self.sys_path) {
            let host_cores = per_core.len() as f64;
            if host_cores == 0.0 || cg.quota_cores < host_cores {
                cgroup_cpu_quota = Some((cg.quota_cores * 100.0).round() / 100.0);
                let now = Instant::now();
                if let Some(cur_usec) = cg.usage_usec {
                    if let (Some(prev_usec), Some(prev_time)) =
                        (self.last_cgroup_usage_usec, self.last_cgroup_time)
                    {
                        let dt_usec = now.duration_since(prev_time).as_secs_f64() * 1_000_000.0;
                        if dt_usec > 0.0 {
                            let delta_usec = cur_usec.saturating_sub(prev_usec) as f64;
                            global_pct = ((delta_usec / (dt_usec * cg.quota_cores)) * 100.0)
                                .clamp(0.0, 100.0);
                        }
                    }
                    self.last_cgroup_usage_usec = Some(cur_usec);
                    self.last_cgroup_time = Some(now);
                }
                // When cpu.stat usage_usec is unavailable, preserve host global_pct instead of
                // rescaling by host_cores/quota_cores (which can make an idle cgroup look saturated).
            }
        }

        CpuMetrics {
            total: round1(global_pct),
            per_core,
            core_ids,
            freq: self.read_freq_mhz(),
            cgroup_cpu_quota,
        }
    }

    fn read_freq_mhz(&self) -> f64 {
        // Fast path: average scaling_cur_freq (in kHz) across online CPUs, or cpu0.
        let cpu_root = self.sys_path.join("devices/system/cpu");
        if let Some(mhz) = read_cpufreq_mhz(&cpu_root) {
            return mhz;
        }
        // Fallback: parse first `cpu MHz` from /proc/cpuinfo
        if let Ok(text) = std::fs::read_to_string(self.proc_path.join("cpuinfo")) {
            let mut sum = 0.0;
            let mut count = 0usize;
            for line in text.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("cpu mhz") {
                        if let Ok(mhz) = v.trim().parse::<f64>() {
                            if mhz.is_finite() && mhz > 0.0 {
                                sum += mhz;
                                count += 1;
                            }
                        }
                    }
                }
            }
            if count > 0 {
                return (sum / count as f64 * 10.0).round() / 10.0;
            }
        }
        0.0
    }
}

fn read_cpufreq_mhz(cpu_root: &Path) -> Option<f64> {
    let entries = std::fs::read_dir(cpu_root).ok()?;
    let mut sum_khz = 0.0f64;
    let mut count = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("cpu") || name_str.len() <= 3 {
            continue;
        }
        if !name_str[3..].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let path = entry.path().join("cpufreq/scaling_cur_freq");
        if let Ok(raw) = std::fs::read_to_string(path) {
            if let Ok(khz) = raw.trim().parse::<f64>() {
                if khz.is_finite() && khz > 0.0 {
                    sum_khz += khz;
                    count += 1;
                }
            }
        }
    }
    if count > 0 {
        Some(((sum_khz / count as f64) / 1000.0 * 10.0).round() / 10.0)
    } else {
        None
    }
}

#[inline]
pub fn round1(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 10.0).round() / 10.0
}

#[inline]
pub fn parse_u64_ascii(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: u64 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(acc)
}

#[inline]
pub fn parse_usize_ascii(bytes: &[u8]) -> Option<usize> {
    parse_u64_ascii(bytes).and_then(|v| usize::try_from(v).ok())
}
