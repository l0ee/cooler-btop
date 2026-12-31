//! Linux GPU telemetry via `/sys/class/drm` and throttled `nvidia-smi` fallback.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::cpu::round1;
use super::disk::read_trimmed_text;

const TOPOLOGY_CACHE_DURATION: Duration = Duration::from_secs(5);
const NVIDIA_CACHE_DURATION: Duration = Duration::from_secs(2);
const NVIDIA_STALE_DURATION: Duration = Duration::from_secs(30);
const NVIDIA_TIMEOUT: Duration = Duration::from_millis(800);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuMetrics {
    pub name: String,
    pub vendor: Option<String>,
    pub load: Option<f64>,
    pub mem_used: Option<f64>,
    pub mem_total: Option<f64>,
    pub mem_pct: Option<f64>,
    pub temperature: Option<f64>,
    pub power_w: Option<f64>,
    pub fan_pct: Option<f64>,
    pub clock_graphics_mhz: Option<f64>,
    pub clock_memory_mhz: Option<f64>,
    pub status: String,
}

impl GpuMetrics {
    fn record(name: String, vendor: Option<String>, status: &str) -> Self {
        Self {
            name,
            vendor,
            load: None,
            mem_used: None,
            mem_total: None,
            mem_pct: None,
            temperature: None,
            power_w: None,
            fan_pct: None,
            clock_graphics_mhz: None,
            clock_memory_mhz: None,
            status: status.to_string(),
        }
    }
}

type DrmDeviceEntry = (String, PathBuf, String);

pub struct GpuReader {
    sys_path: PathBuf,
    drm_cache: Option<(Instant, Vec<DrmDeviceEntry>)>,
    nvidia_cache: Vec<GpuMetrics>,
    nvidia_cache_at: Option<Instant>,
    nvidia_retry_at: Option<Instant>,
    nvidia_failures: u32,
    nvidia_missing: bool,
}

impl GpuReader {
    pub fn new(sys_path: PathBuf) -> Self {
        Self {
            sys_path,
            drm_cache: None,
            nvidia_cache: Vec::new(),
            nvidia_cache_at: None,
            nvidia_retry_at: None,
            nvidia_failures: 0,
            nvidia_missing: false,
        }
    }

    pub fn sample(&mut self) -> Vec<GpuMetrics> {
        let mut drm = self.get_drm_gpus();
        let nvidia = self.get_nvidia_gpus();
        if !nvidia.is_empty() {
            drm.retain(|g| g.vendor.as_deref() != Some("NVIDIA"));
            drm.extend(nvidia);
        }
        if !drm.is_empty() {
            return drm;
        }
        vec![GpuMetrics::record(
            "No GPU".to_string(),
            None,
            "unavailable",
        )]
    }

    fn get_drm_devices(&mut self) -> Vec<(String, PathBuf, String)> {
        let now = Instant::now();
        if let Some((cached_at, ref devs)) = self.drm_cache {
            if now.duration_since(cached_at) < TOPOLOGY_CACHE_DURATION {
                return devs.clone();
            }
        }
        let root = self.sys_path.join("class/drm");
        let mut cards: Vec<String> = fs::read_dir(&root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| {
                name.starts_with("card")
                    && name.len() > 4
                    && name[4..].bytes().all(|b| b.is_ascii_digit())
            })
            .collect();
        cards.sort();

        let mut devices = Vec::with_capacity(cards.len());
        for card in cards {
            let device_path = root.join(&card).join("device");
            let vendor_id = read_trimmed_text(&device_path.join("vendor"))
                .unwrap_or_default()
                .to_ascii_lowercase();
            let vendor = match vendor_id.as_str() {
                "0x8086" => "Intel".to_string(),
                "0x1002" => "AMD".to_string(),
                "0x10de" => "NVIDIA".to_string(),
                "" => "Unknown".to_string(),
                other => other.to_string(),
            };
            devices.push((card, device_path, vendor));
        }

        self.drm_cache = Some((now, devices.clone()));
        devices
    }

    fn get_drm_gpus(&mut self) -> Vec<GpuMetrics> {
        let devices = self.get_drm_devices();
        let mut gpus = Vec::with_capacity(devices.len());
        for (card, path, vendor) in devices {
            let load = read_trimmed_text(&path.join("gpu_busy_percent"))
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite());

            let mut clock = None;
            if vendor == "Intel" {
                let card_path = self.sys_path.join("class/drm").join(&card);
                for rel in ["gt_cur_freq_mhz", "gt/gt0/rps_cur_freq_mhz"] {
                    if let Some(val) = read_trimmed_text(&card_path.join(rel))
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|v| v.is_finite() && *v >= 0.0)
                    {
                        clock = Some(val);
                        break;
                    }
                }
            }

            // Read AMD/DRM VRAM when available with zero subprocess cost.
            let (mem_used, mem_total, mem_pct) = if vendor == "AMD" {
                read_amd_vram(&path)
            } else {
                (None, None, None)
            };
            let status = if load.is_some() {
                "available"
            } else if clock.is_some() {
                "frequency only"
            } else {
                "limited telemetry"
            };
            let mut rec = GpuMetrics::record(format!("{vendor} GPU"), Some(vendor), status);
            rec.load = load;
            rec.clock_graphics_mhz = clock;
            rec.mem_used = mem_used;
            rec.mem_total = mem_total;
            rec.mem_pct = mem_pct;
            gpus.push(rec);
        }
        gpus
    }

    fn get_nvidia_gpus(&mut self) -> Vec<GpuMetrics> {
        if self.nvidia_missing {
            return Vec::new();
        }
        let now = Instant::now();
        if let Some(cached_at) = self.nvidia_cache_at {
            if now.duration_since(cached_at) < NVIDIA_CACHE_DURATION {
                return self.nvidia_cache.clone();
            }
        }
        if let Some(retry_at) = self.nvidia_retry_at {
            if now < retry_at {
                return self.stale_or_empty(now);
            }
        }

        let output = run_nvidia_smi_with_timeout();
        match output {
            NvidiaResult::NotFound => {
                // Binary not installed; do not keep trying to spawn on every tick.
                self.nvidia_missing = true;
                self.nvidia_cache.clear();
                Vec::new()
            }
            NvidiaResult::Output(text) => {
                let gpus = parse_nvidia_csv(&text);
                if !gpus.is_empty() {
                    self.nvidia_cache = gpus.clone();
                    self.nvidia_cache_at = Some(now);
                    self.nvidia_failures = 0;
                    self.nvidia_retry_at = Some(now);
                    gpus
                } else {
                    self.record_nvidia_failure(now)
                }
            }
            NvidiaResult::Failed => self.record_nvidia_failure(now),
        }
    }

    fn record_nvidia_failure(&mut self, now: Instant) -> Vec<GpuMetrics> {
        self.nvidia_failures = self.nvidia_failures.saturating_add(1);
        let delay_secs = if self.nvidia_failures == 1 {
            0.0
        } else {
            (2.0f64.powi((self.nvidia_failures - 1).min(4) as i32)).min(10.0)
        };
        self.nvidia_retry_at = Some(now + Duration::from_secs_f64(delay_secs));
        self.stale_or_empty(now)
    }

    fn stale_or_empty(&mut self, now: Instant) -> Vec<GpuMetrics> {
        if let Some(cached_at) = self.nvidia_cache_at {
            if now.duration_since(cached_at) <= NVIDIA_STALE_DURATION {
                return self
                    .nvidia_cache
                    .iter()
                    .cloned()
                    .map(|mut g| {
                        g.status = "stale telemetry".to_string();
                        g
                    })
                    .collect();
            }
        }
        self.nvidia_cache.clear();
        Vec::new()
    }
}

fn read_amd_vram(device_path: &Path) -> (Option<f64>, Option<f64>, Option<f64>) {
    let used = read_trimmed_text(&device_path.join("mem_info_vram_used"))
        .and_then(|s| s.parse::<u64>().ok());
    let total = read_trimmed_text(&device_path.join("mem_info_vram_total"))
        .and_then(|s| s.parse::<u64>().ok());
    match (used, total) {
        (Some(u), Some(t)) if t > 0 => {
            let used_mb = round1(u as f64 / (1024.0 * 1024.0));
            let total_mb = round1(t as f64 / (1024.0 * 1024.0));
            let pct = round1((u as f64 / t as f64) * 100.0);
            (Some(used_mb), Some(total_mb), Some(pct))
        }
        _ => (None, None, None),
    }
}

enum NvidiaResult {
    NotFound,
    Failed,
    Output(String),
}

fn run_nvidia_smi_with_timeout() -> NvidiaResult {
    const FIELDS: &str = "name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,fan.speed,clocks.gr,clocks.mem";
    let mut child = match Command::new("nvidia-smi")
        .arg(format!("--query-gpu={FIELDS}"))
        .arg("--format=csv,noheader,nounits")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return NvidiaResult::NotFound,
        Err(_) => return NvidiaResult::Failed,
    };

    let deadline = Instant::now() + NVIDIA_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return NvidiaResult::Failed;
                }
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    use std::io::Read;
                    let _ = stdout.read_to_string(&mut out);
                }
                return NvidiaResult::Output(out);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return NvidiaResult::Failed;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return NvidiaResult::Failed;
            }
        }
    }
}

fn optional_float(s: &str) -> Option<f64> {
    let trimmed = s.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("n/a")
        || trimmed.eq_ignore_ascii_case("na")
        || trimmed.eq_ignore_ascii_case("[not supported]")
        || trimmed.eq_ignore_ascii_case("not supported")
    {
        return None;
    }
    trimmed.parse::<f64>().ok().filter(|v| v.is_finite())
}

pub fn parse_nvidia_csv(output: &str) -> Vec<GpuMetrics> {
    let mut gpus = Vec::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts.len() != 9 || parts[0].is_empty() {
            continue;
        }
        let load = optional_float(parts[1]);
        let mem_used = optional_float(parts[2]);
        let mem_total = optional_float(parts[3]);
        let temperature = optional_float(parts[4]);
        let power_w = optional_float(parts[5]);
        let fan_pct = optional_float(parts[6]);
        let clock_graphics_mhz = optional_float(parts[7]);
        let clock_memory_mhz = optional_float(parts[8]);
        let mem_pct = match (mem_used, mem_total) {
            (Some(u), Some(t)) if t > 0.0 => Some(round1(u / t * 100.0)),
            _ => None,
        };
        let status = if load.is_some() {
            "available"
        } else {
            "sleeping or unavailable"
        };
        let mut rec = GpuMetrics::record(parts[0].to_string(), Some("NVIDIA".to_string()), status);
        rec.load = load;
        rec.mem_used = mem_used;
        rec.mem_total = mem_total;
        rec.mem_pct = mem_pct;
        rec.temperature = temperature;
        rec.power_w = power_w;
        rec.fan_pct = fan_pct;
        rec.clock_graphics_mhz = clock_graphics_mhz;
        rec.clock_memory_mhz = clock_memory_mhz;
        gpus.push(rec);
    }
    gpus
}
