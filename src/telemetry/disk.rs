//! Linux storage telemetry: mounted partitions (`statvfs`), physical disk I/O
//! (`/proc/diskstats` + root block device fingerprinting), block topology, and zram.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::cpu::round1;
use crate::redaction::{public_storage_source, redact_private_tokens};

const TOPOLOGY_CACHE_DURATION: Duration = Duration::from_secs(5);
const DISK_SECTOR_BYTES: f64 = 512.0;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiskIo {
    pub read_bytes: f64,
    pub write_bytes: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionInfo {
    pub mount: String,
    pub device: String,
    pub filesystem: Option<String>,
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub percent: f64,
    pub model: Option<String>,
    pub vendor: Option<String>,
    #[serde(rename = "type")]
    pub device_type: Option<String>,
    pub capacity: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskDeviceInfo {
    pub name: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    #[serde(rename = "type")]
    pub device_type: String,
    pub capacity: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZramInfo {
    pub name: String,
    pub original_bytes: u64,
    pub compressed_bytes: u64,
    pub memory_bytes: u64,
    pub limit_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiskMetrics {
    pub partitions: Vec<PartitionInfo>,
    pub io: DiskIo,
    pub devices: Vec<DiskDeviceInfo>,
    pub zram: Vec<ZramInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BlockFingerprint {
    real_path: PathBuf,
    diskseq: String,
    model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DiskIdentity {
    major: u32,
    minor: u32,
    fingerprint: BlockFingerprint,
}

pub struct DiskReader {
    proc_path: PathBuf,
    sys_path: PathBuf,
    prev_disk_rw: HashMap<DiskIdentity, (u64, u64)>,
    prev_disk_time: Instant,
    devices_cache: Option<(Instant, Vec<DiskDeviceInfo>)>,
    physical_fs_cache: Option<(Instant, HashSet<String>)>,
}

impl DiskReader {
    pub fn new(proc_path: PathBuf, sys_path: PathBuf) -> Self {
        Self {
            proc_path,
            sys_path,
            prev_disk_rw: HashMap::new(),
            prev_disk_time: Instant::now(),
            devices_cache: None,
            physical_fs_cache: None,
        }
    }

    pub fn sample(&mut self) -> DiskMetrics {
        let io = self.sample_disk_io();
        let devices = self.get_disk_devices();
        let partitions = self.get_partitions(&devices);
        let zram = self.get_zram();
        DiskMetrics {
            partitions,
            io,
            devices,
            zram,
        }
    }

    fn physical_filesystems(&mut self) -> HashSet<String> {
        let now = Instant::now();
        if let Some((cached_at, ref set)) = self.physical_fs_cache {
            if now.duration_since(cached_at) < TOPOLOGY_CACHE_DURATION {
                return set.clone();
            }
        }
        let mut set = HashSet::new();
        if let Ok(content) = fs::read_to_string(self.proc_path.join("filesystems")) {
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with("nodev") {
                    continue;
                }
                set.insert(trimmed.to_string());
            }
        }
        // Also permit common network/fuse/zfs filesystems if mounted explicitly.
        self.physical_fs_cache = Some((now, set.clone()));
        set
    }

    fn get_partitions(&mut self, devices: &[DiskDeviceInfo]) -> Vec<PartitionInfo> {
        let physical_fs = self.physical_filesystems();
        let mounts_path = {
            let self_mounts = self.proc_path.join("self/mounts");
            if self_mounts.exists() {
                self_mounts
            } else {
                self.proc_path.join("mounts")
            }
        };
        let Ok(content) = fs::read_to_string(mounts_path) else {
            return Vec::new();
        };

        let mut sorted_devices: Vec<&DiskDeviceInfo> = devices.iter().collect();
        sorted_devices.sort_by_key(|a| std::cmp::Reverse(a.name.len()));

        let mut partitions = Vec::new();
        let mut seen_mounts = HashSet::new();

        for line in content.lines() {
            let mut fields = line.split_whitespace();
            let Some(raw_dev) = fields.next() else {
                continue;
            };
            let Some(raw_mount) = fields.next() else {
                continue;
            };
            let Some(fstype) = fields.next() else {
                continue;
            };

            if !physical_fs.is_empty() && !physical_fs.contains(fstype) {
                continue;
            }
            if raw_dev.to_ascii_lowercase().contains("loop") {
                continue;
            }
            let mountpoint = unescape_mount_field(raw_mount);
            if !seen_mounts.insert(mountpoint.clone()) {
                continue;
            }

            let Some((total, used, free, percent)) = statvfs_usage(&mountpoint) else {
                continue;
            };
            if total == 0 {
                continue;
            }

            let dev_name = fs::canonicalize(raw_dev)
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| {
                    Path::new(raw_dev)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });

            let metadata = sorted_devices.iter().copied().find(|d| {
                dev_name == d.name
                    || dev_name.starts_with(&format!("{}p", d.name))
                    || (dev_name.starts_with(&d.name)
                        && !dev_name[d.name.len()..].is_empty()
                        && dev_name[d.name.len()..].bytes().all(|b| b.is_ascii_digit()))
            });

            partitions.push(PartitionInfo {
                mount: redact_private_tokens(&mountpoint),
                device: public_storage_source(raw_dev),
                filesystem: if fstype.is_empty() {
                    None
                } else {
                    Some(fstype.to_string())
                },
                total,
                used,
                free,
                percent,
                model: metadata.and_then(|m| m.model.clone()),
                vendor: metadata.and_then(|m| m.vendor.clone()),
                device_type: metadata.map(|m| m.device_type.clone()),
                capacity: metadata.and_then(|m| m.capacity),
            });
        }

        partitions
    }

    fn reset_io_baseline(&mut self, now: Instant) -> DiskIo {
        self.prev_disk_rw.clear();
        self.prev_disk_time = now;
        DiskIo::default()
    }

    fn sample_disk_io(&mut self) -> DiskIo {
        let now = Instant::now();
        let dt = now.duration_since(self.prev_disk_time).as_secs_f64();
        let dt = if dt > 0.0 { dt } else { 1.0 };

        let Some(fingerprints_before) = snapshot_block_fingerprints(&self.sys_path) else {
            return self.reset_io_baseline(now);
        };

        let Ok(content) = fs::read_to_string(self.proc_path.join("diskstats")) else {
            return self.reset_io_baseline(now);
        };

        let mut disk_stats: HashMap<(u32, u32), (String, u64, u64)> = HashMap::new();
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 14 {
                continue;
            }
            let (Ok(major), Ok(minor), Ok(r_sec), Ok(w_sec)) = (
                parts[0].parse::<u32>(),
                parts[1].parse::<u32>(),
                parts[5].parse::<u64>(),
                parts[9].parse::<u64>(),
            ) else {
                continue;
            };
            let dev = parts[2];
            if is_virtual_disk_name(dev) {
                continue;
            }
            disk_stats.insert((major, minor), (dev.to_string(), r_sec, w_sec));
        }

        let dev_names: Vec<&str> = disk_stats.values().map(|v| v.0.as_str()).collect();
        let Some(selected) = select_root_block_devices(&dev_names, &self.sys_path) else {
            return self.reset_io_baseline(now);
        };
        let selected_set: HashSet<String> = selected
            .into_iter()
            .filter(|n| !is_virtual_disk_name(n))
            .collect();

        let mut current_rw: HashMap<DiskIdentity, (u64, u64)> = HashMap::new();
        for ((major, minor), (dev, r_sec, w_sec)) in disk_stats {
            if !selected_set.contains(&dev) {
                continue;
            }
            let fp = block_device_fingerprint(&dev, &self.sys_path);
            let Some(fp) = fp else {
                return self.reset_io_baseline(now);
            };
            if fingerprints_before.get(&dev).and_then(|v| v.as_ref()) != Some(&fp) {
                return self.reset_io_baseline(now);
            }
            current_rw.insert(
                DiskIdentity {
                    major,
                    minor,
                    fingerprint: fp,
                },
                (r_sec, w_sec),
            );
        }

        let mut read_rate = 0.0f64;
        let mut write_rate = 0.0f64;
        for (id, &(r_sec, w_sec)) in &current_rw {
            if let Some(&(old_r, old_w)) = self.prev_disk_rw.get(id) {
                if r_sec >= old_r {
                    read_rate += ((r_sec - old_r) as f64) * DISK_SECTOR_BYTES / dt;
                }
                if w_sec >= old_w {
                    write_rate += ((w_sec - old_w) as f64) * DISK_SECTOR_BYTES / dt;
                }
            }
        }

        self.prev_disk_rw = current_rw;
        self.prev_disk_time = now;

        DiskIo {
            read_bytes: read_rate,
            write_bytes: write_rate,
        }
    }

    fn get_disk_devices(&mut self) -> Vec<DiskDeviceInfo> {
        let now = Instant::now();
        if let Some((cached_at, ref devs)) = self.devices_cache {
            if now.duration_since(cached_at) < TOPOLOGY_CACHE_DURATION {
                return devs.clone();
            }
        }
        let root = self.sys_path.join("class/block");
        let mut names: Vec<String> = fs::read_dir(&root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();

        let mut devices = Vec::new();
        for name in names {
            if is_virtual_disk_name(&name) || name.starts_with("dm-") {
                continue;
            }
            let base = root.join(&name);
            if base.join("partition").exists() {
                continue;
            }
            let model = read_trimmed_text(&base.join("device/model"));
            let vendor = read_trimmed_text(&base.join("device/vendor"));
            let capacity = read_trimmed_text(&base.join("size"))
                .and_then(|s| s.parse::<u64>().ok())
                .map(|sectors| sectors.saturating_mul(512));
            let rotational = read_trimmed_text(&base.join("queue/rotational"));
            let device_type = if name.starts_with("nvme") {
                "NVMe SSD"
            } else if rotational.as_deref() == Some("0") {
                "SSD"
            } else if rotational.as_deref() == Some("1") {
                "HDD"
            } else {
                "Block device"
            }
            .to_string();

            devices.push(DiskDeviceInfo {
                name,
                model,
                vendor,
                device_type,
                capacity,
            });
        }

        self.devices_cache = Some((now, devices.clone()));
        devices
    }

    fn get_zram(&self) -> Vec<ZramInfo> {
        let root = self.sys_path.join("block");
        let mut names: Vec<String> = fs::read_dir(&root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("zram"))
            .collect();
        names.sort();

        let mut out = Vec::new();
        for name in names {
            let Some(text) = read_trimmed_text(&root.join(&name).join("mm_stat")) else {
                continue;
            };
            let vals: Vec<u64> = text
                .split_whitespace()
                .filter_map(|v| v.parse::<u64>().ok())
                .collect();
            if vals.len() < 3 {
                continue;
            }
            let limit = vals.get(3).copied().filter(|&v| v > 0);
            out.push(ZramInfo {
                name,
                original_bytes: vals[0],
                compressed_bytes: vals[1],
                memory_bytes: vals[2],
                limit_bytes: limit,
            });
        }
        out
    }
}

pub fn is_virtual_disk_name(name: &str) -> bool {
    name.starts_with("loop") || name.starts_with("ram") || name.starts_with("zram")
}

/// Return whole physical devices without partitions or sysfs slaves.
pub fn select_root_block_devices(devices: &[&str], sys_path: &Path) -> Option<Vec<String>> {
    let block_root = sys_path.join("class/block");
    if !block_root.is_dir() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut roots = Vec::new();
    for &device in devices {
        if !seen.insert(device) {
            continue;
        }
        let block_path = block_root.join(device);
        let entries: HashSet<String> = fs::read_dir(&block_path)
            .ok()?
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        if entries.contains("partition") {
            continue;
        }
        if !entries.contains("slaves") {
            return None;
        }
        let has_slaves = fs::read_dir(block_path.join("slaves"))
            .ok()?
            .next()
            .is_some();
        if !has_slaves {
            roots.push(device.to_string());
        }
    }
    Some(roots)
}

fn block_device_fingerprint(device: &str, sys_path: &Path) -> Option<BlockFingerprint> {
    let block_path = sys_path.join("class/block").join(device);
    let model = read_trimmed_text(&block_path.join("device/model"));
    let diskseq = read_trimmed_text(&block_path.join("diskseq"))?;
    if diskseq.is_empty() || !diskseq.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let real_path = fs::canonicalize(&block_path).ok()?;
    Some(BlockFingerprint {
        real_path,
        diskseq,
        model,
    })
}

fn snapshot_block_fingerprints(
    sys_path: &Path,
) -> Option<HashMap<String, Option<BlockFingerprint>>> {
    let root = sys_path.join("class/block");
    let entries = fs::read_dir(&root).ok()?;
    let mut map = HashMap::new();
    for entry in entries.flatten() {
        if let Ok(name) = entry.file_name().into_string() {
            let fp = block_device_fingerprint(&name, sys_path);
            map.insert(name, fp);
        }
    }
    Some(map)
}

pub fn read_trimmed_text(path: &Path) -> Option<String> {
    let raw = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn unescape_mount_field(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &bytes[i + 1..i + 4];
            if oct.iter().all(|&b| (b'0'..=b'7').contains(&b)) {
                let val = ((oct[0] - b'0') << 6) | ((oct[1] - b'0') << 3) | (oct[2] - b'0');
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn statvfs_usage(mountpoint: &str) -> Option<(u64, u64, u64, f64)> {
    let c_path = CString::new(mountpoint).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let frsize = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    let total = (stat.f_blocks as u64).saturating_mul(frsize);
    let free = (stat.f_bavail as u64).saturating_mul(frsize);
    let free_root = (stat.f_bfree as u64).saturating_mul(frsize);
    let used = total.saturating_sub(free_root);
    let total_non_root = used.saturating_add(free);
    let percent = if total_non_root > 0 {
        round1((used as f64 / total_non_root as f64) * 100.0)
    } else {
        0.0
    };
    Some((total, used, free, percent))
}
