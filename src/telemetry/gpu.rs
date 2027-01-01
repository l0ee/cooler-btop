//! Linux GPU telemetry via `/sys/class/drm` (+ `hwmon`), dynamic NVML (`libnvidia-ml.so.1`),
//! and throttled `nvidia-smi` fallback.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, c_ulonglong, c_void, CStr};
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
    drm_energy_prev: HashMap<String, (u64, Instant)>,
    nvml: Option<NvmlHandle>,
    nvml_attempted: bool,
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
            drm_energy_prev: HashMap::new(),
            nvml: None,
            nvml_attempted: false,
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

            let hwmon = read_drm_hwmon(&path);
            let mut power_w = hwmon.power_w;
            if power_w.is_none() {
                if let Some(energy_uj) = hwmon.energy_uj {
                    let now = Instant::now();
                    if let Some(&(prev_uj, prev_at)) = self.drm_energy_prev.get(&card) {
                        let dt = now.duration_since(prev_at).as_secs_f64();
                        if dt > 0.0 && energy_uj >= prev_uj {
                            let watts = ((energy_uj - prev_uj) as f64 / 1_000_000.0) / dt;
                            if watts.is_finite() {
                                power_w = Some(round1(watts));
                            }
                        }
                    }
                    self.drm_energy_prev.insert(card.clone(), (energy_uj, now));
                }
            }

            let mut clock_gr = hwmon.clock_graphics_mhz;
            let mut clock_mem = hwmon.clock_memory_mhz;
            if vendor == "Intel" && clock_gr.is_none() {
                let card_path = self.sys_path.join("class/drm").join(&card);
                // Check both i915 (card*/gt*) and Intel Xe (card*/device/tile0/gt0/freq0/*) paths.
                let candidates = [
                    card_path.join("gt_cur_freq_mhz"),
                    card_path.join("gt/gt0/rps_cur_freq_mhz"),
                    path.join("tile0/gt0/freq0/act_freq"),
                    path.join("tile0/gt0/freq0/cur_freq"),
                ];
                for cand in &candidates {
                    if let Some(val) = read_trimmed_text(cand)
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|v| v.is_finite() && *v >= 0.0)
                    {
                        clock_gr = Some(round1(val));
                        break;
                    }
                }
            } else if vendor == "AMD" {
                if clock_gr.is_none() {
                    clock_gr = read_amd_dpm_clock(&path.join("pp_dpm_sclk"));
                }
                if clock_mem.is_none() {
                    clock_mem = read_amd_dpm_clock(&path.join("pp_dpm_mclk"));
                }
            }

            // Read AMD/DRM VRAM when available with zero subprocess cost.
            let (mem_used, mem_total, mem_pct) = if vendor == "AMD" {
                read_amd_vram(&path)
            } else {
                (None, None, None)
            };

            let has_rich = load.is_some()
                || hwmon.temperature.is_some()
                || power_w.is_some()
                || mem_total.is_some();
            let status = if has_rich {
                "available"
            } else if clock_gr.is_some() {
                "frequency only"
            } else {
                "limited telemetry"
            };
            let mut rec = GpuMetrics::record(format!("{vendor} GPU"), Some(vendor), status);
            rec.load = load;
            rec.clock_graphics_mhz = clock_gr;
            rec.clock_memory_mhz = clock_mem;
            rec.temperature = hwmon.temperature;
            rec.power_w = power_w;
            rec.fan_pct = hwmon.fan_pct;
            rec.mem_used = mem_used;
            rec.mem_total = mem_total;
            rec.mem_pct = mem_pct;
            gpus.push(rec);
        }
        gpus
    }

    fn get_nvidia_gpus(&mut self) -> Vec<GpuMetrics> {
        let now = Instant::now();

        // 1. Prefer lightweight dynamic NVML (libnvidia-ml.so.1 via dlopen) — zero subprocesses.
        if !self.nvml_attempted {
            self.nvml_attempted = true;
            self.nvml = NvmlHandle::open();
        }
        if let Some(ref nvml) = self.nvml {
            if let Some(cached_at) = self.nvidia_cache_at {
                if now.duration_since(cached_at) < NVIDIA_CACHE_DURATION {
                    return self.nvidia_cache.clone();
                }
            }
            let gpus = nvml.query_gpus();
            if !gpus.is_empty() {
                self.nvidia_cache = gpus.clone();
                self.nvidia_cache_at = Some(now);
                return gpus;
            }
        }

        // 2. Fallback to throttled `nvidia-smi` subprocess.
        if self.nvidia_missing {
            return Vec::new();
        }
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

#[derive(Debug, Default)]
pub struct DrmHwmonTelemetry {
    pub temperature: Option<f64>,
    pub power_w: Option<f64>,
    pub energy_uj: Option<u64>,
    pub fan_pct: Option<f64>,
    pub clock_graphics_mhz: Option<f64>,
    pub clock_memory_mhz: Option<f64>,
}

/// Read temperature, power, fan percentage, and clocks from `/sys/class/drm/card*/device/hwmon/hwmon*`.
pub fn read_drm_hwmon(device_path: &Path) -> DrmHwmonTelemetry {
    let mut out = DrmHwmonTelemetry::default();
    let hwmon_root = device_path.join("hwmon");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&hwmon_root)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("hwmon"))
        })
        .map(|e| e.path())
        .collect();
    dirs.sort();

    for dir in dirs {
        if out.temperature.is_none() {
            out.temperature = read_hwmon_temp(&dir);
        }
        if out.power_w.is_none() {
            out.power_w = read_trimmed_text(&dir.join("power1_average"))
                .or_else(|| read_trimmed_text(&dir.join("power1_input")))
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|uw| round1(uw / 1_000_000.0));
        }
        if out.energy_uj.is_none() {
            out.energy_uj =
                read_trimmed_text(&dir.join("energy1_input")).and_then(|s| s.parse::<u64>().ok());
        }
        if out.fan_pct.is_none() {
            out.fan_pct = read_hwmon_fan_pct(&dir);
        }
        if out.clock_graphics_mhz.is_none() {
            out.clock_graphics_mhz = read_trimmed_text(&dir.join("freq1_input"))
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|hz| round1(hz / 1_000_000.0));
        }
        if out.clock_memory_mhz.is_none() {
            out.clock_memory_mhz = read_trimmed_text(&dir.join("freq2_input"))
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|hz| round1(hz / 1_000_000.0));
        }
    }
    out
}

fn read_hwmon_temp(dir: &Path) -> Option<f64> {
    let mut fallback: Option<f64> = None;
    for idx in 1..=8 {
        let input_path = dir.join(format!("temp{idx}_input"));
        let Some(mc) = read_trimmed_text(&input_path).and_then(|s| s.parse::<f64>().ok()) else {
            continue;
        };
        let c = mc / 1000.0;
        if !c.is_finite() || !(-40.0..=150.0).contains(&c) {
            continue;
        }
        let label = read_trimmed_text(&dir.join(format!("temp{idx}_label")))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if label == "edge" || label == "junction" || label == "gpu" {
            return Some(round1(c));
        }
        if fallback.is_none() {
            fallback = Some(round1(c));
        }
    }
    fallback
}

fn read_hwmon_fan_pct(dir: &Path) -> Option<f64> {
    if let Some(pwm) = read_trimmed_text(&dir.join("pwm1")).and_then(|s| s.parse::<f64>().ok()) {
        let max_pwm = read_trimmed_text(&dir.join("pwm1_max"))
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(255.0);
        if pwm.is_finite() && pwm >= 0.0 {
            return Some(round1(((pwm / max_pwm) * 100.0).clamp(0.0, 100.0)));
        }
    }
    if let (Some(rpm), Some(max_rpm)) = (
        read_trimmed_text(&dir.join("fan1_input")).and_then(|s| s.parse::<f64>().ok()),
        read_trimmed_text(&dir.join("fan1_max")).and_then(|s| s.parse::<f64>().ok()),
    ) {
        if rpm.is_finite() && max_rpm.is_finite() && rpm >= 0.0 && max_rpm > 0.0 {
            return Some(round1(((rpm / max_rpm) * 100.0).clamp(0.0, 100.0)));
        }
    }
    None
}

fn read_amd_dpm_clock(path: &Path) -> Option<f64> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if line.contains('*') {
            for token in line.split_whitespace() {
                let lower = token.to_ascii_lowercase();
                if let Some(mhz_str) = lower.strip_suffix("mhz") {
                    if let Ok(mhz) = mhz_str.parse::<f64>() {
                        if mhz.is_finite() && mhz >= 0.0 {
                            return Some(round1(mhz));
                        }
                    }
                }
            }
        }
    }
    None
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

// ---------------------------------------------------------------------------
// Dynamic NVML (libnvidia-ml.so.1) loader via libc::dlopen
// ---------------------------------------------------------------------------

const NVML_SUCCESS: c_int = 0;
const NVML_TEMPERATURE_GPU: c_uint = 0;
const NVML_CLOCK_GRAPHICS: c_uint = 0;
const NVML_CLOCK_MEM: c_uint = 2;

#[repr(C)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
struct NvmlMemory {
    total: c_ulonglong,
    free: c_ulonglong,
    used: c_ulonglong,
}

type NvmlDevice = *mut c_void;
type FnInit = unsafe extern "C" fn() -> c_int;
type FnShutdown = unsafe extern "C" fn() -> c_int;
type FnDeviceGetCount = unsafe extern "C" fn(*mut c_uint) -> c_int;
type FnDeviceGetHandle = unsafe extern "C" fn(c_uint, *mut NvmlDevice) -> c_int;
type FnDeviceGetName = unsafe extern "C" fn(NvmlDevice, *mut c_char, c_uint) -> c_int;
type FnDeviceGetUtil = unsafe extern "C" fn(NvmlDevice, *mut NvmlUtilization) -> c_int;
type FnDeviceGetMem = unsafe extern "C" fn(NvmlDevice, *mut NvmlMemory) -> c_int;
type FnDeviceGetTemp = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;
type FnDeviceGetPower = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_int;
type FnDeviceGetFan = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_int;
type FnDeviceGetClock = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;

struct NvmlHandle {
    lib: *mut c_void,
    shutdown: FnShutdown,
    device_count: FnDeviceGetCount,
    device_handle: FnDeviceGetHandle,
    device_name: FnDeviceGetName,
    device_util: Option<FnDeviceGetUtil>,
    device_mem: Option<FnDeviceGetMem>,
    device_temp: Option<FnDeviceGetTemp>,
    device_power: Option<FnDeviceGetPower>,
    device_fan: Option<FnDeviceGetFan>,
    device_clock: Option<FnDeviceGetClock>,
}

// SAFETY: NVML library calls are thread-safe per NVIDIA NVML documentation,
// and GpuReader is only accessed through `&mut self`.
unsafe impl Send for NvmlHandle {}

impl NvmlHandle {
    fn open() -> Option<Self> {
        let lib_name = c"libnvidia-ml.so.1";
        let lib = unsafe { libc::dlopen(lib_name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return None;
        }

        unsafe fn load_sym<T>(lib: *mut c_void, name: &CStr) -> Option<T> {
            let ptr = libc::dlsym(lib, name.as_ptr());
            if ptr.is_null() {
                None
            } else {
                Some(std::mem::transmute_copy::<*mut c_void, T>(&ptr))
            }
        }

        let init: Option<FnInit> =
            unsafe { load_sym(lib, c"nvmlInit_v2").or_else(|| load_sym(lib, c"nvmlInit")) };
        let shutdown: Option<FnShutdown> = unsafe { load_sym(lib, c"nvmlShutdown") };
        let device_count: Option<FnDeviceGetCount> = unsafe {
            load_sym(lib, c"nvmlDeviceGetCount_v2").or_else(|| load_sym(lib, c"nvmlDeviceGetCount"))
        };
        let device_handle: Option<FnDeviceGetHandle> = unsafe {
            load_sym(lib, c"nvmlDeviceGetHandleByIndex_v2")
                .or_else(|| load_sym(lib, c"nvmlDeviceGetHandleByIndex"))
        };
        let device_name: Option<FnDeviceGetName> = unsafe { load_sym(lib, c"nvmlDeviceGetName") };

        let (
            Some(init),
            Some(shutdown),
            Some(device_count),
            Some(device_handle),
            Some(device_name),
        ) = (init, shutdown, device_count, device_handle, device_name)
        else {
            unsafe { libc::dlclose(lib) };
            return None;
        };

        if unsafe { init() } != NVML_SUCCESS {
            unsafe { libc::dlclose(lib) };
            return None;
        }

        Some(Self {
            lib,
            shutdown,
            device_count,
            device_handle,
            device_name,
            device_util: unsafe { load_sym(lib, c"nvmlDeviceGetUtilizationRates") },
            device_mem: unsafe { load_sym(lib, c"nvmlDeviceGetMemoryInfo") },
            device_temp: unsafe { load_sym(lib, c"nvmlDeviceGetTemperature") },
            device_power: unsafe { load_sym(lib, c"nvmlDeviceGetPowerUsage") },
            device_fan: unsafe { load_sym(lib, c"nvmlDeviceGetFanSpeed") },
            device_clock: unsafe { load_sym(lib, c"nvmlDeviceGetClockInfo") },
        })
    }

    fn query_gpus(&self) -> Vec<GpuMetrics> {
        let mut count: c_uint = 0;
        if unsafe { (self.device_count)(&mut count) } != NVML_SUCCESS || count == 0 {
            return Vec::new();
        }
        let max_gpus = count.min(16);
        let mut gpus = Vec::with_capacity(max_gpus as usize);

        for idx in 0..max_gpus {
            let mut dev: NvmlDevice = std::ptr::null_mut();
            if unsafe { (self.device_handle)(idx, &mut dev) } != NVML_SUCCESS || dev.is_null() {
                continue;
            }

            let mut name_buf = [0 as c_char; 96];
            let name = if unsafe {
                (self.device_name)(dev, name_buf.as_mut_ptr(), name_buf.len() as c_uint)
            } == NVML_SUCCESS
            {
                name_buf[name_buf.len() - 1] = 0;
                unsafe { CStr::from_ptr(name_buf.as_ptr()) }
                    .to_string_lossy()
                    .trim()
                    .to_string()
            } else {
                format!("NVIDIA GPU {idx}")
            };

            let load = self.device_util.and_then(|f| {
                let mut u = NvmlUtilization { gpu: 0, memory: 0 };
                if unsafe { f(dev, &mut u) } == NVML_SUCCESS {
                    Some(round1(u.gpu as f64))
                } else {
                    None
                }
            });

            let (mem_used, mem_total, mem_pct) = self
                .device_mem
                .and_then(|f| {
                    let mut m = NvmlMemory {
                        total: 0,
                        free: 0,
                        used: 0,
                    };
                    if unsafe { f(dev, &mut m) } == NVML_SUCCESS && m.total > 0 {
                        let used_mb = round1(m.used as f64 / (1024.0 * 1024.0));
                        let total_mb = round1(m.total as f64 / (1024.0 * 1024.0));
                        let pct = round1((m.used as f64 / m.total as f64) * 100.0);
                        Some((Some(used_mb), Some(total_mb), Some(pct)))
                    } else {
                        None
                    }
                })
                .unwrap_or((None, None, None));

            let temperature = self.device_temp.and_then(|f| {
                let mut t: c_uint = 0;
                if unsafe { f(dev, NVML_TEMPERATURE_GPU, &mut t) } == NVML_SUCCESS {
                    Some(round1(t as f64))
                } else {
                    None
                }
            });

            let power_w = self.device_power.and_then(|f| {
                let mut mw: c_uint = 0;
                if unsafe { f(dev, &mut mw) } == NVML_SUCCESS {
                    Some(round1(mw as f64 / 1000.0))
                } else {
                    None
                }
            });

            let fan_pct = self.device_fan.and_then(|f| {
                let mut pct: c_uint = 0;
                if unsafe { f(dev, &mut pct) } == NVML_SUCCESS {
                    Some(round1(pct as f64))
                } else {
                    None
                }
            });

            let clock_graphics_mhz = self.device_clock.and_then(|f| {
                let mut mhz: c_uint = 0;
                if unsafe { f(dev, NVML_CLOCK_GRAPHICS, &mut mhz) } == NVML_SUCCESS {
                    Some(round1(mhz as f64))
                } else {
                    None
                }
            });

            let clock_memory_mhz = self.device_clock.and_then(|f| {
                let mut mhz: c_uint = 0;
                if unsafe { f(dev, NVML_CLOCK_MEM, &mut mhz) } == NVML_SUCCESS {
                    Some(round1(mhz as f64))
                } else {
                    None
                }
            });

            let status = if load.is_some() {
                "available"
            } else {
                "sleeping or unavailable"
            };
            let mut rec = GpuMetrics::record(name, Some("NVIDIA".to_string()), status);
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
}

impl Drop for NvmlHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.shutdown)();
            libc::dlclose(self.lib);
        }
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
