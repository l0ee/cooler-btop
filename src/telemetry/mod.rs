//! Unified Linux telemetry collector combining direct `/proc` and `/sys` readers.

pub mod cgroup;
pub mod cpu;
pub mod disk;
pub mod gpu;
pub mod mem;
pub mod net;
pub mod procs;
pub mod sysinfo;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub use cpu::{CpuMetrics, CpuReader};
pub use disk::{DiskDeviceInfo, DiskIo, DiskMetrics, DiskReader, PartitionInfo, ZramInfo};
pub use gpu::{GpuMetrics, GpuReader};
pub use mem::{MemDetail, MemMetrics, MemReader, SwapDetail};
pub use net::{ConnectionInfo, InterfaceMetrics, NetMetrics, NetReader};
pub use procs::{build_process_tree, prepare_processes, ProcessInfo, ProcsReader};
pub use sysinfo::{BatteryInfo, SensorInfo, SpecsInfo, SysInfo, SysInfoReader};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryPaths {
    pub proc_path: PathBuf,
    pub sys_path: PathBuf,
    pub host_root: PathBuf,
}

impl TelemetryPaths {
    pub fn from_env() -> Self {
        Self {
            proc_path: PathBuf::from(
                std::env::var("HOST_PROC").unwrap_or_else(|_| "/proc".to_string()),
            ),
            sys_path: PathBuf::from(
                std::env::var("HOST_SYS").unwrap_or_else(|_| "/sys".to_string()),
            ),
            host_root: PathBuf::from(
                std::env::var("HOST_ROOT").unwrap_or_else(|_| "/".to_string()),
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub cpu: CpuMetrics,
    pub mem: MemMetrics,
    pub gpu: Vec<GpuMetrics>,
    pub disk: DiskMetrics,
    pub net: NetMetrics,
    pub procs: Vec<ProcessInfo>,
    pub conns: Vec<ConnectionInfo>,
    pub sys: SysInfo,
    pub timestamp: f64,
    pub interval: f64,
}

pub struct DataCollector {
    paths: TelemetryPaths,
    cpu: CpuReader,
    mem: MemReader,
    disk: DiskReader,
    net: NetReader,
    gpu: GpuReader,
    procs: ProcsReader,
    sys: SysInfoReader,
}

impl DataCollector {
    pub fn new() -> Self {
        Self::with_paths(TelemetryPaths::from_env())
    }

    pub fn with_paths(paths: TelemetryPaths) -> Self {
        Self {
            cpu: CpuReader::new(paths.proc_path.clone(), paths.sys_path.clone()),
            mem: MemReader::new(paths.proc_path.clone(), paths.sys_path.clone()),
            disk: DiskReader::new(paths.proc_path.clone(), paths.sys_path.clone()),
            net: NetReader::new(paths.proc_path.clone(), paths.sys_path.clone()),
            gpu: GpuReader::new(paths.sys_path.clone()),
            procs: ProcsReader::new(paths.proc_path.clone()),
            sys: SysInfoReader::new(
                paths.proc_path.clone(),
                paths.sys_path.clone(),
                paths.host_root.clone(),
            ),
            paths,
        }
    }

    pub fn paths(&self) -> &TelemetryPaths {
        &self.paths
    }

    pub fn get_cpu(&mut self) -> CpuMetrics {
        self.cpu.sample()
    }

    pub fn get_mem(&mut self) -> MemMetrics {
        self.mem.sample()
    }

    pub fn get_disk(&mut self) -> DiskMetrics {
        self.disk.sample()
    }

    pub fn get_net(&mut self) -> NetMetrics {
        self.net.sample_net()
    }

    pub fn get_gpu(&mut self) -> Vec<GpuMetrics> {
        self.gpu.sample()
    }

    pub fn get_connections(&self) -> Vec<ConnectionInfo> {
        self.net.sample_connections()
    }

    pub fn get_sys_info(&mut self) -> SysInfo {
        self.sys.sample()
    }

    pub fn get_procs(
        &mut self,
        sort_by: &str,
        filter_str: &str,
        tree: bool,
        limit: Option<usize>,
    ) -> Vec<ProcessInfo> {
        let total_mem = self.mem.sample().mem.total;
        let raw = self.procs.sample(total_mem);
        prepare_processes(&raw, sort_by, filter_str, tree, limit)
    }

    /// Collect one complete snapshot (reusing `mem.total` so `/proc/meminfo` is read only once).
    pub fn sample_snapshot(
        &mut self,
        interval: f64,
        proc_limit: Option<usize>,
        privacy_mode: bool,
    ) -> MetricsSnapshot {
        let cpu = self.cpu.sample();
        let mem = self.mem.sample();
        let gpu = self.gpu.sample();
        let disk = self.disk.sample();
        let net = self.net.sample_net();
        let conns = self.net.sample_connections();
        let raw_procs = self.procs.sample(mem.mem.total);
        let sys = self.sys.sample_with_hint(Some(raw_procs.len()));
        let mut procs = prepare_processes(&raw_procs, "cpu_percent", "", false, proc_limit);
        if privacy_mode {
            for p in &mut procs {
                p.cmdline = if p.name.is_empty() {
                    "unknown".to_string()
                } else {
                    p.name.clone()
                };
            }
        }
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);

        MetricsSnapshot {
            cpu,
            mem,
            gpu,
            disk,
            net,
            procs,
            conns,
            sys,
            timestamp,
            interval,
        }
    }
}

impl Default for DataCollector {
    fn default() -> Self {
        Self::new()
    }
}
