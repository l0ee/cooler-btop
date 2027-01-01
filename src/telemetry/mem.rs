//! Persistent zero-churn `/proc/meminfo` reader.

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use super::cgroup::read_cgroup_memory;
use super::cpu::{parse_u64_ascii, round1};

const MAX_MEMINFO_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MemDetail {
    pub total: u64,
    pub available: u64,
    pub percent: f64,
    pub used: u64,
    pub free: u64,
    pub buffers: u64,
    pub cached: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_limit: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SwapDetail {
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub percent: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MemMetrics {
    pub mem: MemDetail,
    pub swap: SwapDetail,
}

pub struct MemReader {
    proc_path: PathBuf,
    sys_path: PathBuf,
    mem_file: Option<File>,
    buf: Vec<u8>,
}

impl MemReader {
    pub fn new(proc_path: PathBuf, sys_path: PathBuf) -> Self {
        let mem_file = File::open(proc_path.join("meminfo")).ok();
        Self {
            proc_path,
            sys_path,
            mem_file,
            buf: Vec::with_capacity(4096),
        }
    }

    pub fn sample(&mut self) -> MemMetrics {
        if self.mem_file.is_none() {
            self.mem_file = File::open(self.proc_path.join("meminfo")).ok();
        }
        let Some(file) = self.mem_file.as_mut() else {
            return MemMetrics::default();
        };

        self.buf.clear();
        if file.seek(SeekFrom::Start(0)).is_err() {
            self.mem_file = None;
            return MemMetrics::default();
        }
        let mut limited = file.take(MAX_MEMINFO_BYTES as u64);
        if limited.read_to_end(&mut self.buf).is_err() || self.buf.is_empty() {
            self.mem_file = None;
            return MemMetrics::default();
        }

        let mut metrics = parse_meminfo_bytes(&self.buf);
        if let Some(cg) = read_cgroup_memory(&self.proc_path, &self.sys_path) {
            if metrics.mem.total == 0 || cg.limit_bytes < metrics.mem.total {
                let total = cg.limit_bytes;
                let used = cg.current_bytes.min(total);
                let avail = total.saturating_sub(used);
                let cached = cg.file_bytes.unwrap_or(0).min(total);
                metrics.mem = MemDetail {
                    total,
                    available: avail,
                    percent: round1((used as f64 / total as f64) * 100.0),
                    used,
                    free: avail,
                    buffers: 0,
                    cached,
                    cgroup_limit: Some(total),
                };
            }
        }
        metrics
    }
}

pub fn parse_meminfo_bytes(raw: &[u8]) -> MemMetrics {
    let mut mem_total: u64 = 0;
    let mut mem_free: Option<u64> = None;
    let mut mem_available: Option<u64> = None;
    let mut swap_total: u64 = 0;
    let mut swap_free: u64 = 0;
    let mut buffers: u64 = 0;
    let mut cached: u64 = 0;

    for line in raw.split(|&b| b == b'\n') {
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let key = trim_ascii(&line[..colon]);
        let target: u8 = match key {
            b"MemTotal" => 1,
            b"MemAvailable" => 2,
            b"MemFree" => 3,
            b"SwapTotal" => 4,
            b"SwapFree" => 5,
            b"Buffers" => 6,
            b"Cached" => 7,
            _ => continue,
        };
        let mut parts = line[colon + 1..]
            .split(|&b| b == b' ' || b == b'\t' || b == b'\r')
            .filter(|s| !s.is_empty());
        let Some(num_bytes) = parts.next() else {
            continue;
        };
        let Some(number) = parse_u64_ascii(num_bytes) else {
            continue;
        };
        let multiplier: u64 = match parts.next() {
            None => 1024,
            Some(unit) => match_unit_multiplier(unit).unwrap_or(0),
        };
        if multiplier == 0 {
            continue;
        }
        let bytes = number.saturating_mul(multiplier);
        match target {
            1 => mem_total = bytes,
            2 => mem_available = Some(bytes),
            3 => mem_free = Some(bytes),
            4 => swap_total = bytes,
            5 => swap_free = bytes,
            6 => buffers = bytes,
            7 => cached = bytes,
            _ => {}
        }
    }

    if mem_total == 0 {
        return MemMetrics::default();
    }

    let mut avail = match mem_available {
        Some(a) => a,
        None => {
            let est = mem_free
                .unwrap_or(0)
                .saturating_add(buffers)
                .saturating_add(cached);
            if est > 0 {
                est
            } else {
                mem_total
            }
        }
    };
    avail = avail.min(mem_total);
    let mem_used = mem_total.saturating_sub(avail);
    let mem_pct = round1((mem_used as f64 / mem_total as f64) * 100.0);

    let swap_free_clamped = swap_free.min(swap_total);
    let swap_used = swap_total.saturating_sub(swap_free_clamped);
    let swap_pct = if swap_total > 0 {
        round1((swap_used as f64 / swap_total as f64) * 100.0)
    } else {
        0.0
    };

    MemMetrics {
        mem: MemDetail {
            total: mem_total,
            available: avail,
            percent: mem_pct,
            used: mem_used,
            free: mem_free.unwrap_or(avail),
            buffers,
            cached,
            cgroup_limit: None,
        },
        swap: SwapDetail {
            total: swap_total,
            used: swap_used,
            free: swap_free_clamped,
            percent: swap_pct,
        },
    }
}

fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

fn match_unit_multiplier(unit: &[u8]) -> Option<u64> {
    if unit.eq_ignore_ascii_case(b"b") {
        Some(1)
    } else if unit.eq_ignore_ascii_case(b"kb") || unit.eq_ignore_ascii_case(b"kib") {
        Some(1024)
    } else if unit.eq_ignore_ascii_case(b"mb") || unit.eq_ignore_ascii_case(b"mib") {
        Some(1024 * 1024)
    } else if unit.eq_ignore_ascii_case(b"gb") || unit.eq_ignore_ascii_case(b"gib") {
        Some(1024 * 1024 * 1024)
    } else {
        None
    }
}
