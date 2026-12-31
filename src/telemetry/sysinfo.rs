//! System host info, hardware specs, hwmon sensors, thermal zones, and batteries.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::cpu::round1;
use super::disk::read_trimmed_text;

const MIN_TEMPERATURE_C: f64 = -40.0;
const MAX_TEMPERATURE_C: f64 = 150.0;
const SLOW_SYSFS_TTL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SpecsInfo {
    pub os: Option<String>,
    pub architecture: Option<String>,
    pub chassis: Option<String>,
    pub vendor: Option<String>,
    pub product_model: Option<String>,
    pub product_version: Option<String>,
    pub bios_version: Option<String>,
    pub bios_date: Option<String>,
    pub cpu_model: Option<String>,
    pub logical_cores: Option<usize>,
    pub physical_cores: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SensorInfo {
    pub label: String,
    pub category: String,
    #[serde(rename = "type")]
    pub sensor_type: String,
    pub value: f64,
    pub unit: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatteryInfo {
    pub name: String,
    pub percentage: Option<f64>,
    pub status: Option<String>,
    pub power_w: Option<f64>,
    pub energy_now_wh: Option<f64>,
    pub energy_full_wh: Option<f64>,
    pub voltage_v: Option<f64>,
    pub time_remaining_s: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SysInfo {
    pub hostname: String,
    pub kernel: String,
    pub uptime: String,
    pub procs_running: u64,
    pub procs_total: usize,
    pub forks: u64,
    pub cpu_temp: f64,
    pub battery: String,
    pub battery_info: Vec<BatteryInfo>,
    pub sensors: Vec<SensorInfo>,
    pub specs: SpecsInfo,
    pub open_fds: u64,
    pub max_fds: u64,
    pub load_avg: String,
}

impl Default for SysInfo {
    fn default() -> Self {
        Self {
            hostname: "unknown".to_string(),
            kernel: "unknown".to_string(),
            uptime: "0m".to_string(),
            procs_running: 0,
            procs_total: 0,
            forks: 0,
            cpu_temp: 0.0,
            battery: "N/A".to_string(),
            battery_info: Vec::new(),
            sensors: Vec::new(),
            specs: SpecsInfo::default(),
            open_fds: 0,
            max_fds: 0,
            load_avg: "0.0 0.0 0.0".to_string(),
        }
    }
}

struct SlowSysfsCache {
    cached_at: Instant,
    sensors: Vec<SensorInfo>,
    cpu_temp: f64,
    battery_info: Vec<BatteryInfo>,
    battery: String,
}

pub struct SysInfoReader {
    proc_path: PathBuf,
    sys_path: PathBuf,
    host_root: PathBuf,
    specs_cache: Option<SpecsInfo>,
    slow_cache: Option<SlowSysfsCache>,
}

impl SysInfoReader {
    pub fn new(proc_path: PathBuf, sys_path: PathBuf, host_root: PathBuf) -> Self {
        Self {
            proc_path,
            sys_path,
            host_root,
            specs_cache: None,
            slow_cache: None,
        }
    }

    pub fn sample(&mut self) -> SysInfo {
        self.sample_with_hint(None)
    }

    pub fn sample_with_hint(&mut self, procs_total_hint: Option<usize>) -> SysInfo {
        let specs = self.get_specs();
        let Ok(uptime_raw) = fs::read_to_string(self.proc_path.join("uptime")) else {
            return SysInfo {
                specs,
                ..Default::default()
            };
        };
        let Some(uptime_s) = uptime_raw
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
        else {
            return SysInfo {
                specs,
                ..Default::default()
            };
        };

        let Some(hostname) = read_trimmed_text(&self.proc_path.join("sys/kernel/hostname")) else {
            return SysInfo {
                specs,
                ..Default::default()
            };
        };
        let Some(kernel) = read_trimmed_text(&self.proc_path.join("sys/kernel/osrelease")) else {
            return SysInfo {
                specs,
                ..Default::default()
            };
        };

        let mut procs_running = 0u64;
        let mut forks = 0u64;
        if let Ok(stat) = fs::read_to_string(self.proc_path.join("stat")) {
            for line in stat.lines() {
                if let Some(rest) = line.strip_prefix("procs_running") {
                    if let Some(v) = rest.split_whitespace().next().and_then(|s| s.parse().ok()) {
                        procs_running = v;
                    }
                } else if let Some(rest) = line.strip_prefix("processes") {
                    if let Some(v) = rest.split_whitespace().next().and_then(|s| s.parse().ok()) {
                        forks = v;
                    }
                }
            }
        }

        let procs_total = procs_total_hint.unwrap_or_else(|| {
            fs::read_dir(&self.proc_path)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .filter(|entry| {
                    let name = entry.file_name();
                    let Some(s) = name.to_str() else { return false };
                    !s.is_empty()
                        && s.bytes().all(|b| b.is_ascii_digit())
                        && entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                })
                .count()
        });

        let now = Instant::now();
        let (sensors, cpu_temp, battery_info, battery) = if let Some(ref c) = self.slow_cache {
            if now.duration_since(c.cached_at) < SLOW_SYSFS_TTL {
                (
                    c.sensors.clone(),
                    c.cpu_temp,
                    c.battery_info.clone(),
                    c.battery.clone(),
                )
            } else {
                self.refresh_slow_sysfs(now)
            }
        } else {
            self.refresh_slow_sysfs(now)
        };

        let (open_fds, max_fds) = fs::read_to_string(self.proc_path.join("sys/fs/file-nr"))
            .ok()
            .and_then(|raw| {
                let parts: Vec<&str> = raw.split_whitespace().collect();
                if parts.len() >= 3 {
                    Some((parts[0].parse().ok()?, parts[2].parse().ok()?))
                } else {
                    None
                }
            })
            .unwrap_or((0, 0));

        let load_avg = fs::read_to_string(self.proc_path.join("loadavg"))
            .ok()
            .map(|raw| {
                let parts: Vec<&str> = raw.split_whitespace().take(3).collect();
                if parts.len() == 3 {
                    format!("{} {} {}", parts[0], parts[1], parts[2])
                } else {
                    String::new()
                }
            })
            .unwrap_or_default();

        let total_mins = (uptime_s as u64) / 60;
        let mins = total_mins % 60;
        let total_hours = total_mins / 60;
        let hours = total_hours % 24;
        let days = total_hours / 24;
        let uptime = format!("{days}d {hours}h {mins}m");

        SysInfo {
            hostname,
            kernel,
            uptime,
            procs_running,
            procs_total,
            forks,
            cpu_temp,
            battery,
            battery_info,
            sensors,
            specs,
            open_fds,
            max_fds,
            load_avg,
        }
    }

    fn refresh_slow_sysfs(
        &mut self,
        now: Instant,
    ) -> (Vec<SensorInfo>, f64, Vec<BatteryInfo>, String) {
        let sensors = self.get_sensors();
        let cpu_temp = round1(self.get_cpu_temperature(&sensors));
        let battery_info = self.get_battery_info();
        let battery = battery_info
            .iter()
            .find_map(|item| {
                item.percentage.map(|pct| {
                    let status = item.status.as_deref().unwrap_or("Unknown");
                    format!("{}% ({})", format_compact(pct), status)
                })
            })
            .unwrap_or_else(|| "N/A".to_string());
        self.slow_cache = Some(SlowSysfsCache {
            cached_at: now,
            sensors: sensors.clone(),
            cpu_temp,
            battery_info: battery_info.clone(),
            battery: battery.clone(),
        });
        (sensors, cpu_temp, battery_info, battery)
    }

    fn get_specs(&mut self) -> SpecsInfo {
        if let Some(ref cached) = self.specs_cache {
            return cached.clone();
        }

        let mut os_name = None;
        if let Some(release) = read_trimmed_text(&self.host_root.join("etc/os-release")) {
            let mut fields = HashMap::new();
            for line in release.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = trimmed.split_once('=') {
                    let clean = v.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
                    fields.insert(k.trim().to_string(), clean);
                }
            }
            os_name = fields
                .remove("PRETTY_NAME")
                .or_else(|| fields.remove("NAME"));
        }

        let dmi_root = self.sys_path.join("class/dmi/id");
        let vendor = read_trimmed_text(&dmi_root.join("sys_vendor"));
        let product_model = read_trimmed_text(&dmi_root.join("product_name"));
        let product_version = read_trimmed_text(&dmi_root.join("product_version"));
        let bios_version = read_trimmed_text(&dmi_root.join("bios_version"));
        let bios_date = read_trimmed_text(&dmi_root.join("bios_date"));
        let chassis = read_trimmed_text(&dmi_root.join("chassis_type")).map(|code| {
            match code.as_str() {
                "3" => "Desktop",
                "4" => "Low Profile Desktop",
                "6" => "Mini Tower",
                "7" => "Tower",
                "8" => "Portable",
                "9" => "Laptop",
                "10" => "Notebook",
                "11" => "Hand Held",
                "13" => "All in One",
                "14" => "Sub Notebook",
                "17" => "Main Server",
                "23" => "Rack Mount",
                "30" => "Tablet",
                "31" => "Convertible",
                "32" => "Detachable",
                "35" => "Mini PC",
                other => other,
            }
            .to_string()
        });

        let mut cpu_model = None;
        let mut records: Vec<HashMap<String, String>> = Vec::new();
        if let Some(cpuinfo) = read_trimmed_text(&self.proc_path.join("cpuinfo")) {
            let mut current = HashMap::new();
            for line in cpuinfo.lines().chain(std::iter::once("")) {
                if line.trim().is_empty() {
                    if !current.is_empty() {
                        records.push(std::mem::take(&mut current));
                    }
                    continue;
                }
                if let Some((k, v)) = line.split_once(':') {
                    current.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            for rec in &records {
                if cpu_model.is_none() {
                    for field in ["model name", "cpu", "hardware", "machine", "uarch"] {
                        if let Some(val) = rec.get(field).filter(|s| !s.is_empty()) {
                            cpu_model = Some(val.clone());
                            break;
                        }
                    }
                }
            }
        }

        let processors: Vec<&HashMap<String, String>> = records
            .iter()
            .filter(|r| {
                r.get("processor")
                    .map(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                    .unwrap_or(false)
            })
            .collect();

        let mut physical_cores: HashSet<(String, String)> = HashSet::new();
        let mut complete_topology = 0usize;
        for proc_rec in &processors {
            if let (Some(pid), Some(cid)) = (proc_rec.get("physical id"), proc_rec.get("core id")) {
                complete_topology += 1;
                physical_cores.insert((pid.clone(), cid.clone()));
            }
        }

        let mut cpu_ids: Vec<String> = processors
            .iter()
            .enumerate()
            .map(|(i, r)| {
                r.get("processor")
                    .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                    .cloned()
                    .unwrap_or_else(|| i.to_string())
            })
            .collect();

        if cpu_ids.is_empty() {
            let cpu_root = self.sys_path.join("devices/system/cpu");
            if let Ok(entries) = fs::read_dir(&cpu_root) {
                cpu_ids = entries
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| {
                        n.starts_with("cpu")
                            && n.len() > 3
                            && n[3..].bytes().all(|b| b.is_ascii_digit())
                    })
                    .map(|n| n[3..].to_string())
                    .collect();
                cpu_ids.sort();
            }
        }

        if processors.is_empty() || complete_topology != processors.len() {
            physical_cores.clear();
            for cpu_id in &cpu_ids {
                let topo = self
                    .sys_path
                    .join("devices/system/cpu")
                    .join(format!("cpu{cpu_id}"))
                    .join("topology");
                if let (Some(pkg), Some(cid)) = (
                    read_trimmed_text(&topo.join("physical_package_id")),
                    read_trimmed_text(&topo.join("core_id")),
                ) {
                    physical_cores.insert((pkg, cid));
                }
            }
        }

        let logical_cores = if !processors.is_empty() {
            Some(processors.len())
        } else if !cpu_ids.is_empty() {
            Some(cpu_ids.len())
        } else {
            std::thread::available_parallelism().ok().map(|n| n.get())
        };

        let architecture = Some(std::env::consts::ARCH.to_string());
        let specs = SpecsInfo {
            os: os_name,
            architecture: architecture.clone(),
            chassis,
            vendor,
            product_model,
            product_version,
            bios_version,
            bios_date,
            cpu_model: cpu_model.or(architecture),
            logical_cores,
            physical_cores: if physical_cores.is_empty() {
                None
            } else {
                Some(physical_cores.len())
            },
        };
        self.specs_cache = Some(specs.clone());
        specs
    }

    fn get_sensors(&self) -> Vec<SensorInfo> {
        let root = self.sys_path.join("class/hwmon");
        let mut entries: Vec<String> = fs::read_dir(&root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("hwmon"))
            .collect();
        entries.sort();

        let mut sensors = Vec::new();
        let mut core_values = Vec::new();

        for hwmon in entries {
            let base = root.join(&hwmon);
            let driver = read_trimmed_text(&base.join("name"))
                .unwrap_or_default()
                .to_ascii_lowercase();
            let mut filenames: Vec<String> = fs::read_dir(&base)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            filenames.sort();

            let category = sensor_category(&driver);
            for filename in filenames {
                if filename.starts_with("temp") && filename.ends_with("_input") {
                    let Some(cat) = category else { continue };
                    let sensor_id = &filename[..filename.len() - 6];
                    let label = read_trimmed_text(&base.join(format!("{sensor_id}_label")));
                    let Some(value) = read_number(&base.join(&filename), 1000.0) else {
                        continue;
                    };
                    if !valid_temperature(value) {
                        continue;
                    }
                    if cat == "CPU" {
                        if let Some(ref lbl) = label {
                            if lbl.to_ascii_lowercase().starts_with("core ") {
                                core_values.push(value);
                                continue;
                            }
                        }
                    }
                    sensors.push(SensorInfo {
                        label: sensor_label(cat, &driver, label.as_deref(), sensors.len() + 1),
                        category: cat.to_string(),
                        sensor_type: "temperature".to_string(),
                        value: round1(value),
                        unit: "C".to_string(),
                    });
                } else if filename.starts_with("fan") && filename.ends_with("_input") {
                    let sensor_id = &filename[..filename.len() - 6];
                    let Some(value) = read_number(&base.join(&filename), 1.0) else {
                        continue;
                    };
                    if value < 0.0 {
                        continue;
                    }
                    let raw_label = read_trimmed_text(&base.join(format!("{sensor_id}_label")))
                        .unwrap_or_else(|| format!("{driver} fan {}", &sensor_id[3..]));
                    let label = raw_label
                        .replace('_', " ")
                        .split_whitespace()
                        .map(|word| {
                            if word.eq_ignore_ascii_case("cpu") || word.eq_ignore_ascii_case("gpu")
                            {
                                word.to_ascii_uppercase()
                            } else {
                                word.to_ascii_lowercase()
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    sensors.push(SensorInfo {
                        label,
                        category: "Fan".to_string(),
                        sensor_type: "fan".to_string(),
                        value: round1(value),
                        unit: "RPM".to_string(),
                    });
                }
            }
        }

        if let Some(max_core) = core_values.into_iter().reduce(f64::max) {
            sensors.push(SensorInfo {
                label: "CPU Cores (max)".to_string(),
                category: "CPU".to_string(),
                sensor_type: "temperature".to_string(),
                value: round1(max_core),
                unit: "C".to_string(),
            });
        }

        sensors.sort_by(|a, b| {
            category_order(&a.category)
                .cmp(&category_order(&b.category))
                .then_with(|| a.label.cmp(&b.label))
        });
        sensors.truncate(24);
        sensors
    }

    fn get_cpu_temperature(&self, sensors: &[SensorInfo]) -> f64 {
        let cpu_temps: Vec<&SensorInfo> = sensors
            .iter()
            .filter(|s| {
                s.category == "CPU" && s.sensor_type == "temperature" && valid_temperature(s.value)
            })
            .collect();

        for prefix in ["CPU Tdie", "CPU Package", "CPU Tctl", "CPU Cores"] {
            let mut matches: Vec<&SensorInfo> = cpu_temps
                .iter()
                .copied()
                .filter(|s| s.label.starts_with(prefix))
                .collect();
            if !matches.is_empty() {
                matches.sort_by(|a, b| a.label.cmp(&b.label));
                return matches[0].value;
            }
        }

        // Direct thermal_zone fallback.
        let thermal_root = self.sys_path.join("class/thermal");
        let mut zones: Vec<String> = fs::read_dir(&thermal_root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("thermal_zone"))
            .collect();
        zones.sort();

        let mut candidates: Vec<(u8, String, f64)> = Vec::new();
        for zone in zones {
            let base = thermal_root.join(&zone);
            let Some(ztype) = read_trimmed_text(&base.join("type")) else {
                continue;
            };
            let Some(temp) = read_number(&base.join("temp"), 1000.0) else {
                continue;
            };
            if !valid_temperature(temp) {
                continue;
            }
            let zlower = ztype.to_ascii_lowercase();
            let priority = if zlower.contains("x86_pkg_temp") || zlower.contains("cpu") {
                0
            } else if zlower.contains("acpitz") {
                1
            } else {
                continue;
            };
            candidates.push((priority, zone, temp));
        }
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        candidates.first().map(|c| c.2).unwrap_or(0.0)
    }

    fn get_battery_info(&self) -> Vec<BatteryInfo> {
        let root = self.sys_path.join("class/power_supply");
        let mut names: Vec<String> = fs::read_dir(&root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();

        let mut out = Vec::new();
        for name in names {
            let base = root.join(&name);
            let supply_type = read_trimmed_text(&base.join("type"));
            if supply_type.as_deref() != Some("Battery") && !name.starts_with("BAT") {
                continue;
            }
            let percentage = read_number(&base.join("capacity"), 1.0);
            let status = read_trimmed_text(&base.join("status"));
            let voltage = read_number(&base.join("voltage_now"), 1_000_000.0);
            let mut power = read_number(&base.join("power_now"), 1_000_000.0);
            let mut energy_now = read_number(&base.join("energy_now"), 1_000_000.0);
            let mut energy_full = read_number(&base.join("energy_full"), 1_000_000.0);
            let charge_now = read_number(&base.join("charge_now"), 1_000_000.0);
            let charge_full = read_number(&base.join("charge_full"), 1_000_000.0);
            let current = read_number(&base.join("current_now"), 1_000_000.0);

            if let Some(v) = voltage {
                if energy_now.is_none() {
                    energy_now = charge_now.map(|c| c * v);
                }
                if energy_full.is_none() {
                    energy_full = charge_full.map(|c| c * v);
                }
                if power.is_none() {
                    power = current.map(|c| c * v);
                }
            }

            let time_remaining_s = match (power, status.as_deref()) {
                (Some(p), Some(st)) if p > 0.0 && st.eq_ignore_ascii_case("charging") => {
                    match (energy_full, energy_now) {
                        (Some(ef), Some(en)) => {
                            Some(((ef - en).max(0.0) / p * 3600.0).round() as u64)
                        }
                        _ => None,
                    }
                }
                (Some(p), Some(st)) if p > 0.0 && st.eq_ignore_ascii_case("discharging") => {
                    energy_now.map(|en| ((en.max(0.0)) / p * 3600.0).round() as u64)
                }
                _ => None,
            };

            out.push(BatteryInfo {
                name,
                percentage,
                status,
                power_w: power.map(round2),
                energy_now_wh: energy_now.map(round2),
                energy_full_wh: energy_full.map(round2),
                voltage_v: voltage.map(round2),
                time_remaining_s,
            });
        }
        out
    }
}

fn read_number(path: &Path, scale: f64) -> Option<f64> {
    let text = read_trimmed_text(path)?;
    let num = text.parse::<f64>().ok()? / scale;
    if num.is_finite() {
        Some(num)
    } else {
        None
    }
}

fn valid_temperature(v: f64) -> bool {
    v.is_finite() && (MIN_TEMPERATURE_C..=MAX_TEMPERATURE_C).contains(&v)
}

fn sensor_category(driver: &str) -> Option<&'static str> {
    match driver {
        "coretemp" | "k10temp" | "zenpower" => Some("CPU"),
        "nvme" => Some("NVMe"),
        d if d.starts_with("spd") => Some("DIMM"),
        d if d.starts_with("iwlwifi") => Some("Wi-Fi"),
        "amdgpu" | "nouveau" => Some("GPU"),
        _ => None,
    }
}

fn sensor_label(category: &str, driver: &str, label: Option<&str>, index: usize) -> String {
    let clean = label.unwrap_or("").replace('_', " ");
    let clean = clean.trim();
    if category == "CPU" {
        if clean.to_ascii_lowercase().contains("package") {
            let suffix = clean
                .rsplit(' ')
                .next()
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()) && !s.is_empty())
                .unwrap_or("");
            return format!("CPU Package {suffix}").trim_end().to_string();
        }
        if clean.eq_ignore_ascii_case("tdie") {
            return "CPU Tdie".to_string();
        }
        if clean.eq_ignore_ascii_case("tctl") {
            return "CPU Tctl".to_string();
        }
    }
    if category == "NVMe" {
        return format!(
            "NVMe {}",
            if clean.is_empty() {
                "Temperature"
            } else {
                clean
            }
        );
    }
    if category == "DIMM" {
        return format!("DIMM {index}");
    }
    if category == "Wi-Fi" {
        return "Wi-Fi Temperature".to_string();
    }
    if category == "GPU" {
        return format!(
            "GPU {}",
            if clean.is_empty() {
                "Temperature"
            } else {
                clean
            }
        );
    }
    if !clean.is_empty() {
        clean.to_string()
    } else if !driver.is_empty() {
        driver.to_string()
    } else {
        format!("Sensor {index}")
    }
}

fn category_order(cat: &str) -> u8 {
    match cat {
        "CPU" => 0,
        "GPU" => 1,
        "NVMe" => 2,
        "DIMM" => 3,
        "Wi-Fi" => 4,
        "Fan" => 5,
        _ => 9,
    }
}

fn round2(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 100.0).round() / 100.0
}

fn format_compact(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v}")
    }
}
