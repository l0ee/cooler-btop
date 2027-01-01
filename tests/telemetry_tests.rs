use cooler_btop::braille::make_braille_graph;
use cooler_btop::config::{ThemeName, UserConfig};
use cooler_btop::process_control::{load_process_details, parse_proc_io};
use cooler_btop::redaction::{
    normalize_link_identity, public_interface_name, public_storage_source, redact_private_tokens,
};
use cooler_btop::telemetry::gpu::read_drm_hwmon;
use cooler_btop::telemetry::mem::parse_meminfo_bytes;
use cooler_btop::telemetry::net::{parse_listening_tcp, parse_listening_tcp6};
use cooler_btop::telemetry::procs::{
    bound_cmdline, build_process_tree, prepare_processes, ProcessInfo,
};
use cooler_btop::telemetry::{DataCollector, TelemetryPaths};
use cooler_btop::ui::format::ThemePalette;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use tempfile::TempDir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn meminfo_handles_units_and_missing_available() {
    let raw = b"MemTotal:       16384 kB\nMemFree:        4096 kB\nBuffers:        1024 kB\nCached:         2048 kB\nSwapTotal:      4096 kB\nSwapFree:       9999 kB\n";
    let m = parse_meminfo_bytes(raw);
    assert_eq!(m.mem.total, 16384 * 1024);
    // Estimated available = 4096 + 1024 + 2048 = 7168 kB
    assert_eq!(m.mem.available, 7168 * 1024);
    assert_eq!(m.mem.used, (16384 - 7168) * 1024);
    assert_eq!(m.swap.total, 4096 * 1024);
    // SwapFree clamped to SwapTotal
    assert_eq!(m.swap.free, 4096 * 1024);
    assert_eq!(m.swap.used, 0);
}

#[test]
fn listening_tcp_skips_malformed_rows() {
    let content = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 12345
   1: BADLINE 00000000:0000 0A 00 00 00 0 0 0
   2: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 12346
   3: 0100007F:0050 00000000:0000 01 00000000:00000000 00:00000000 00000000     0        0 12347
";
    let conns = parse_listening_tcp(content);
    assert_eq!(conns.len(), 2);
    assert_eq!(conns[0].port, 8080);
    assert_eq!(conns[1].port, 22);
}

#[test]
fn process_tree_orders_by_cumulative_usage_and_handles_cycles() {
    let mk = |pid: i32, ppid: i32, name: &str, cpu: f64, mem: f64| ProcessInfo {
        pid,
        ppid,
        name: name.to_string(),
        uid: Some(1000),
        start_time: Some(100),
        username: "alice".to_string(),
        cmdline: name.to_string(),
        cpu_percent: cpu,
        memory_percent: mem,
        rss: 1024,
        tree_prefix: None,
        cumulative_cpu: None,
        cumulative_memory: None,
    };

    let procs = vec![
        mk(10, 1, "parent-low", 1.0, 1.0),
        mk(11, 10, "child-heavy", 45.0, 2.0),
        mk(20, 1, "solo-mid", 20.0, 10.0),
        // Cycle: 30 <-> 31
        mk(30, 31, "cyc-a", 2.0, 1.0),
        mk(31, 30, "cyc-b", 3.0, 1.0),
    ];

    let tree = build_process_tree(&procs, "cpu_percent");
    assert_eq!(tree.len(), 5);
    // Branch 10+11 has cumulative 46.0 > solo-mid 20.0
    assert_eq!(tree[0].pid, 10);
    assert_eq!(tree[1].pid, 11);
    assert!(tree[1].name.starts_with("└─ "));
    assert_eq!(tree[2].pid, 20);

    // Filtered view flattens automatically
    let filtered = prepare_processes(&procs, "cpu_percent", "child", true, None);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].pid, 11);
    assert_eq!(filtered[0].tree_prefix, None);
}

#[test]
fn cmdline_bounding_truncates_safely() {
    let long = "a".repeat(5000);
    let bounded = bound_cmdline(&long, true);
    assert!(bounded.len() <= 4096);
    assert!(bounded.ends_with("..."));
}

#[test]
fn synthetic_proc_and_sys_telemetry_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let proc_dir = tmp.path().join("proc");
    let sys_dir = tmp.path().join("sys");
    let root_dir = tmp.path().join("root");

    write_file(
        &proc_dir.join("stat"),
        "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 50 0 50 400 0 0 0 0 0 0\ncpu1 50 0 50 400 0 0 0 0 0 0\nprocesses 4200\nprocs_running 2\nbtime 1700000000\n",
    );
    write_file(
        &proc_dir.join("meminfo"),
        "MemTotal:       8192 kB\nMemFree:        2048 kB\nMemAvailable:   4096 kB\nBuffers:         512 kB\nCached:         1024 kB\nSwapTotal:      2048 kB\nSwapFree:       1024 kB\n",
    );
    write_file(&proc_dir.join("uptime"), "90061.50 1000.0\n");
    write_file(&proc_dir.join("sys/kernel/hostname"), "test-host\n");
    write_file(&proc_dir.join("sys/kernel/osrelease"), "6.12.0-test\n");
    write_file(&proc_dir.join("sys/fs/file-nr"), "128\t0\t65536\n");
    write_file(&proc_dir.join("loadavg"), "0.25 0.50 0.75 1/100 123\n");
    write_file(
        &proc_dir.join("cpuinfo"),
        "processor\t: 0\nmodel name\t: Test CPU\nphysical id\t: 0\ncore id\t\t: 0\ncpu MHz\t\t: 3200.0\n\nprocessor\t: 1\nmodel name\t: Test CPU\nphysical id\t: 0\ncore id\t\t: 1\ncpu MHz\t\t: 3200.0\n",
    );
    write_file(
        &root_dir.join("etc/os-release"),
        "PRETTY_NAME=\"Test Linux 44\"\n",
    );
    write_file(&sys_dir.join("class/dmi/id/sys_vendor"), "Acme\n");
    write_file(&sys_dir.join("class/dmi/id/product_name"), "Workstation\n");
    write_file(&sys_dir.join("class/dmi/id/chassis_type"), "9\n");

    // Sensors: coretemp package + cores + fan
    write_file(&sys_dir.join("class/hwmon/hwmon0/name"), "coretemp\n");
    write_file(
        &sys_dir.join("class/hwmon/hwmon0/temp1_label"),
        "Package id 0\n",
    );
    write_file(&sys_dir.join("class/hwmon/hwmon0/temp1_input"), "54500\n");
    write_file(&sys_dir.join("class/hwmon/hwmon0/temp2_label"), "Core 0\n");
    write_file(&sys_dir.join("class/hwmon/hwmon0/temp2_input"), "51000\n");
    write_file(&sys_dir.join("class/hwmon/hwmon0/fan1_label"), "cpu_fan\n");
    write_file(&sys_dir.join("class/hwmon/hwmon0/fan1_input"), "1800\n");

    // Battery
    write_file(&sys_dir.join("class/power_supply/BAT0/type"), "Battery\n");
    write_file(&sys_dir.join("class/power_supply/BAT0/capacity"), "80\n");
    write_file(
        &sys_dir.join("class/power_supply/BAT0/status"),
        "Discharging\n",
    );
    write_file(
        &sys_dir.join("class/power_supply/BAT0/power_now"),
        "10000000\n",
    );
    write_file(
        &sys_dir.join("class/power_supply/BAT0/energy_now"),
        "40000000\n",
    );
    write_file(
        &sys_dir.join("class/power_supply/BAT0/energy_full"),
        "50000000\n",
    );

    // Process with parens in comm name
    write_file(
        &proc_dir.join("42/stat"),
        "42 (web (worker)) S 1 42 42 0 -1 4194304 0 0 0 0 15 5 0 0 20 0 1 0 12345 100000 100 0\n",
    );
    write_file(&proc_dir.join("42/statm"), "100 50 10 0 0 0 0\n");
    write_file(
        &proc_dir.join("42/status"),
        "Name:\tweb\nUid:\t0\t0\t0\t0\n",
    );
    write_file(&proc_dir.join("42/cmdline"), "worker\0--secret-arg\0");

    // Network interface with MAC-derived name
    write_file(
        &proc_dir.join("net/dev"),
        "Inter-|   Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n  lo: 100 1 0 0 0 0 0 0 100 1 0 0 0 0 0 0\n  enx001122334455: 1000 10 0 0 0 0 0 0 500 5 0 0 0 0 0 0\n",
    );
    write_file(&sys_dir.join("class/net/enx001122334455/ifindex"), "2\n");
    write_file(
        &sys_dir.join("class/net/enx001122334455/address"),
        "00:11:22:33:44:55\n",
    );
    write_file(&sys_dir.join("class/net/enx001122334455/operstate"), "up\n");
    write_file(&sys_dir.join("class/net/enx001122334455/speed"), "1000\n");
    write_file(&sys_dir.join("class/net/enx001122334455/mtu"), "1500\n");

    let mut collector = DataCollector::with_paths(TelemetryPaths {
        proc_path: proc_dir.clone(),
        sys_path: sys_dir.clone(),
        host_root: root_dir.clone(),
    });

    // Advance CPU stat for delta calculation: +50 active, +50 idle => 50%
    write_file(
        &proc_dir.join("stat"),
        "cpu  150 0 100 850 0 0 0 0 0 0\ncpu0 100 0 50 400 0 0 0 0 0 0\ncpu1 50 0 50 450 0 0 0 0 0 0\nprocesses 4201\nprocs_running 3\nbtime 1700000000\n",
    );

    let snap = collector.sample_snapshot(1.0, Some(50), true);
    assert_eq!(snap.cpu.total, 50.0);
    assert_eq!(snap.cpu.per_core, vec![100.0, 0.0]);
    assert_eq!(snap.cpu.freq, 3200.0);
    assert_eq!(snap.mem.mem.percent, 50.0);
    assert_eq!(snap.sys.hostname, "test-host");
    assert_eq!(snap.sys.kernel, "6.12.0-test");
    assert_eq!(snap.sys.uptime, "1d 1h 1m");
    assert_eq!(snap.sys.cpu_temp, 54.5);
    assert_eq!(snap.sys.battery, "80% (Discharging)");
    assert_eq!(snap.sys.specs.os.as_deref(), Some("Test Linux 44"));
    assert_eq!(snap.sys.specs.chassis.as_deref(), Some("Laptop"));
    assert_eq!(snap.sys.specs.physical_cores, Some(2));
    assert_eq!(snap.sys.specs.logical_cores, Some(2));

    // Privacy mode masks process args with process name
    assert_eq!(snap.procs.len(), 1);
    assert_eq!(snap.procs[0].name, "web (worker)");
    assert_eq!(snap.procs[0].cmdline, "web (worker)");

    // MAC-derived interface masked to "Ethernet", `lo` excluded
    assert_eq!(snap.net.interfaces.len(), 1);
    assert_eq!(snap.net.interfaces[0].name, "Ethernet");
    assert_eq!(snap.net.interfaces[0].speed_mbps, Some(1000));
    assert_eq!(snap.net.interfaces[0].mtu, Some(1500));
}

#[test]
fn guest_cpu_jiffies_are_not_double_subtracted() {
    let tmp = TempDir::new().unwrap();
    let proc_dir = tmp.path().join("proc");
    let sys_dir = tmp.path().join("sys");
    let root_dir = tmp.path().join("root");

    write_file(
        &proc_dir.join("stat"),
        "cpu  100 0 0 100 0 0 0 0 50 0\ncpu0 100 0 0 100 0 0 0 0 50 0\n",
    );
    let mut collector = DataCollector::with_paths(TelemetryPaths {
        proc_path: proc_dir.clone(),
        sys_path: sys_dir,
        host_root: root_dir,
    });
    // +100 user (of which +100 is guest), +0 idle => 100% CPU utilization, not 0%!
    write_file(
        &proc_dir.join("stat"),
        "cpu  200 0 0 100 0 0 0 0 150 0\ncpu0 200 0 0 100 0 0 0 0 150 0\n",
    );
    let cpu = collector.get_cpu();
    assert_eq!(cpu.total, 100.0);
    assert_eq!(cpu.per_core, vec![100.0]);
}

#[test]
fn process_termination_rejects_foreign_proc_root() {
    let tmp = TempDir::new().unwrap();
    assert!(!cooler_btop::process_control::proc_root_is_current_namespace(tmp.path()));
    let my_uid = unsafe { libc::getuid() };
    let res = cooler_btop::process_control::terminate_process(
        tmp.path(),
        999_999,
        Some(my_uid),
        Some(12345),
    );
    assert!(res.is_err());
    assert!(res.unwrap_err().contains("PID namespace"));
}

#[test]
fn live_host_smoke_collection() {
    let mut collector = DataCollector::new();
    let snap = collector.sample_snapshot(1.0, Some(20), false);
    assert!(!snap.sys.hostname.is_empty());
    assert!(snap.mem.mem.total > 0);
    assert!(!snap.procs.is_empty());
    assert!(!make_braille_graph(&[10.0, 50.0, 90.0], 4, 2).is_empty());
    assert_eq!(public_interface_name("wlx001122334455"), "Wi-Fi");
    assert_eq!(
        public_storage_source("/dev/disk/by-id/foo"),
        "Persistent device"
    );
    assert_eq!(
        redact_private_tokens("/mnt/192.168.0.10"),
        "/mnt/[redacted]"
    );
    assert_eq!(normalize_link_identity("00:00:00:00:00:00"), None);
}

#[test]
fn cgroup_v2_limits_memory_and_cpu_quota() {
    let tmp = TempDir::new().unwrap();
    let proc_dir = tmp.path().join("proc");
    let sys_dir = tmp.path().join("sys");
    let root_dir = tmp.path().join("root");

    write_file(
        &proc_dir.join("stat"),
        "cpu  100 0 0 300 0 0 0 0 0 0\ncpu0 25 0 0 75 0 0 0 0 0 0\ncpu1 25 0 0 75 0 0 0 0 0 0\ncpu2 25 0 0 75 0 0 0 0 0 0\ncpu3 25 0 0 75 0 0 0 0 0 0\n",
    );
    // Host has 16 GiB RAM. Leaf cgroup (/kubepods/pod1/ctr1) is unlimited ("max"),
    // while intermediate ancestor (/kubepods) enforces 512 MiB memory and 2.0-core CPU quota.
    write_file(
        &proc_dir.join("meminfo"),
        "MemTotal:       16777216 kB\nMemFree:         8388608 kB\nMemAvailable:   10485760 kB\n",
    );
    write_file(&proc_dir.join("self/cgroup"), "0::/kubepods/pod1/ctr1\n");
    let parent_cg = sys_dir.join("fs/cgroup/kubepods");
    let leaf_cg = sys_dir.join("fs/cgroup/kubepods/pod1/ctr1");
    let limit = 512 * 1024 * 1024u64;
    let current = 256 * 1024 * 1024u64;
    write_file(&parent_cg.join("memory.max"), &format!("{limit}\n"));
    write_file(&parent_cg.join("memory.current"), &format!("{current}\n"));
    write_file(&parent_cg.join("memory.stat"), "anon 1000\nfile 67108864\n");
    write_file(&parent_cg.join("cpu.max"), "200000 100000\n");
    write_file(&parent_cg.join("cpu.stat"), "usage_usec 1000000\n");
    write_file(&leaf_cg.join("memory.max"), "max\n");
    write_file(&leaf_cg.join("cpu.max"), "max 100000\n");

    let mut collector = DataCollector::with_paths(TelemetryPaths {
        proc_path: proc_dir.clone(),
        sys_path: sys_dir.clone(),
        host_root: root_dir,
    });

    // Advance cgroup usage_usec over a small sleep so cgroup CPU delta is exercised directly.
    std::thread::sleep(std::time::Duration::from_millis(40));
    write_file(&parent_cg.join("cpu.stat"), "usage_usec 1040000\n");

    let mem = collector.get_mem();
    assert_eq!(mem.mem.total, limit);
    assert_eq!(mem.mem.used, current);
    assert_eq!(mem.mem.available, limit - current);
    assert_eq!(mem.mem.percent, 50.0);
    assert_eq!(mem.mem.cached, 67_108_864);
    assert_eq!(mem.mem.cgroup_limit, Some(limit));

    let cpu = collector.get_cpu();
    assert_eq!(cpu.cgroup_cpu_quota, Some(2.0));
    assert!(
        cpu.total > 0.0 && cpu.total <= 100.0,
        "expected positive cgroup usage_usec CPU %, got {}",
        cpu.total
    );

    // Unlimited ("max") across all ancestors falls back to host memory totals
    write_file(&parent_cg.join("memory.max"), "max\n");
    let mem_unlimited = collector.get_mem();
    assert_eq!(mem_unlimited.mem.total, 16_777_216 * 1024);
    assert_eq!(mem_unlimited.mem.cgroup_limit, None);
}

#[test]
fn ipv6_and_ipv4_listening_ports_parsed_and_deduplicated() {
    let tcp6 = "\
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:01BB 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 20001
   1: 00000000000000000000000001000000:01BB 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 20002
   2: CORRUPT_LINE 0000:0000 0A 0 0 0
   3: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 20003
   4: 00000000000000000000000000000000:0050 00000000000000000000000000000000:0000 01 00000000:00000000 00:00000000 00000000     0        0 20004
";
    let conns6 = parse_listening_tcp6(tcp6);
    assert_eq!(conns6.len(), 2);
    assert_eq!(conns6[0].port, 443);
    assert_eq!(conns6[0].proto, "TCP6");
    assert_eq!(conns6[1].port, 8080);
    assert_eq!(conns6[1].proto, "TCP6");

    let tmp = TempDir::new().unwrap();
    let proc_dir = tmp.path().join("proc");
    let sys_dir = tmp.path().join("sys");
    let root_dir = tmp.path().join("root");
    write_file(
        &proc_dir.join("net/tcp"),
        "  sl local_address rem_address st\n   0: 0100007F:0050 00000000:0000 0A\n   1: 00000000:0050 00000000:0000 0A\n",
    );
    write_file(&proc_dir.join("net/tcp6"), tcp6);

    let collector = DataCollector::with_paths(TelemetryPaths {
        proc_path: proc_dir,
        sys_path: sys_dir,
        host_root: root_dir,
    });
    let combined = collector.get_connections();
    assert_eq!(combined.len(), 3);
    assert_eq!(combined[0].proto, "TCP");
    assert_eq!(combined[0].port, 80);
    assert_eq!(combined[1].proto, "TCP6");
    assert_eq!(combined[1].port, 443);
    assert_eq!(combined[2].proto, "TCP6");
    assert_eq!(combined[2].port, 8080);
}

#[test]
fn drm_hwmon_gpu_telemetry_reads_temp_fan_power_and_clocks() {
    let tmp = TempDir::new().unwrap();
    let dev = tmp.path().join("sys/class/drm/card0/device");
    write_file(&dev.join("vendor"), "0x1002\n");
    write_file(&dev.join("gpu_busy_percent"), "62\n");
    write_file(&dev.join("mem_info_vram_used"), "2147483648\n");
    write_file(&dev.join("mem_info_vram_total"), "8589934592\n");
    write_file(&dev.join("hwmon/hwmon3/temp1_label"), "edge\n");
    write_file(&dev.join("hwmon/hwmon3/temp1_input"), "63500\n");
    write_file(&dev.join("hwmon/hwmon3/power1_average"), "145500000\n");
    write_file(&dev.join("hwmon/hwmon3/pwm1"), "128\n");
    write_file(&dev.join("hwmon/hwmon3/pwm1_max"), "255\n");
    write_file(&dev.join("hwmon/hwmon3/freq1_input"), "2100000000\n");
    write_file(&dev.join("hwmon/hwmon3/freq2_input"), "1000000000\n");

    let hw = read_drm_hwmon(&dev);
    assert_eq!(hw.temperature, Some(63.5));
    assert_eq!(hw.power_w, Some(145.5));
    assert_eq!(hw.fan_pct, Some(50.2));
    assert_eq!(hw.clock_graphics_mhz, Some(2100.0));
    assert_eq!(hw.clock_memory_mhz, Some(1000.0));

    let mut collector = DataCollector::with_paths(TelemetryPaths {
        proc_path: tmp.path().join("proc"),
        sys_path: tmp.path().join("sys"),
        host_root: tmp.path().join("root"),
    });
    let gpus = collector.get_gpu();
    let amd = gpus
        .iter()
        .find(|g| g.vendor.as_deref() == Some("AMD"))
        .expect("AMD GPU should be detected");
    assert_eq!(amd.load, Some(62.0));
    assert_eq!(amd.temperature, Some(63.5));
    assert_eq!(amd.power_w, Some(145.5));
    assert_eq!(amd.fan_pct, Some(50.2));
    assert_eq!(amd.clock_graphics_mhz, Some(2100.0));
    assert_eq!(amd.clock_memory_mhz, Some(1000.0));
    assert_eq!(amd.mem_pct, Some(25.0));
    assert_eq!(amd.status, "available");
}

#[test]
fn config_toml_loading_themes_and_symlink_rejection() {
    let parsed = UserConfig::parse_toml(
        "\
# Cooler btop user config
[ui]
refresh_interval = 0.5
sort_key = \"memory_percent\"
tree_view = true
show_pet = false
theme = \"nord\" # inline comment
",
    )
    .unwrap();
    assert_eq!(parsed.refresh_interval, 0.5);
    assert_eq!(parsed.sort_key, "memory_percent");
    assert!(parsed.tree_view);
    assert!(!parsed.show_pet);
    assert_eq!(parsed.theme, ThemeName::Nord);

    // Invalid theme rejected
    assert!(UserConfig::parse_toml("theme = \"neon-invalid\"\n").is_err());
    // Invalid interval rejected
    assert!(UserConfig::parse_toml("refresh_interval = 0.01\n").is_err());

    // Theme cycler visits all 4 themes and produces distinct palettes
    let mut t = ThemeName::Obsidian;
    let mut seen = Vec::new();
    for _ in 0..4 {
        seen.push(t);
        let _ = ThemePalette::for_theme(t);
        t = t.next();
    }
    assert_eq!(t, ThemeName::Obsidian);
    assert_eq!(
        seen,
        vec![
            ThemeName::Obsidian,
            ThemeName::Catppuccin,
            ThemeName::Nord,
            ThemeName::Gruvbox
        ]
    );

    // File loading & symlink rejection
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    assert_eq!(UserConfig::load_from_path(&cfg_path).unwrap(), None);
    write_file(&cfg_path, "theme = \"gruvbox\"\ntree_view = true\n");
    let loaded = UserConfig::load_from_path(&cfg_path).unwrap().unwrap();
    assert_eq!(loaded.theme, ThemeName::Gruvbox);
    assert!(loaded.tree_view);

    let link_path = tmp.path().join("link.toml");
    symlink(&cfg_path, &link_path).unwrap();
    assert!(UserConfig::load_from_path(&link_path).is_err());
}

#[test]
fn per_process_io_parsing_and_details_modal_fallback() {
    let io_raw = "rchar: 12345\nwchar: 6789\nread_bytes: 2097152\nwrite_bytes: 524288\n";
    assert_eq!(parse_proc_io(io_raw), Some((2_097_152, 524_288)));
    assert_eq!(parse_proc_io("rchar: 100\n"), None);

    let tmp = TempDir::new().unwrap();
    let proc_dir = tmp.path().join("proc");
    write_file(&proc_dir.join("stat"), "btime 1700000000\n");
    write_file(
        &proc_dir.join("99/stat"),
        "99 (worker) S 1 99 99 0 -1 0 0 0 0 0 10 5 0 0 20 0 1 0 500 100000 50 0\n",
    );
    write_file(&proc_dir.join("99/cmdline"), "worker\0--run\0");

    // Without /proc/99/io => "Unavailable"
    let details_no_io = load_process_details(&proc_dir, 99, None, None, 1024 * 1024).unwrap();
    let io_row = details_no_io
        .rows
        .iter()
        .find(|(k, _)| *k == "Disk I/O")
        .expect("Disk I/O row present");
    assert_eq!(io_row.1, "Unavailable");

    // With /proc/99/io => formatted read/write bytes
    write_file(&proc_dir.join("99/io"), io_raw);
    let details_with_io = load_process_details(&proc_dir, 99, None, None, 1024 * 1024).unwrap();
    let io_row = details_with_io
        .rows
        .iter()
        .find(|(k, _)| *k == "Disk I/O")
        .expect("Disk I/O row present");
    assert_eq!(io_row.1, "R 2.0MB / W 512.0KB");
}

#[test]
fn ipv4_saturation_does_not_crowd_out_ipv6_listeners() {
    let tmp = TempDir::new().unwrap();
    let proc_dir = tmp.path().join("proc");
    let mut tcp4 = String::from("  sl local_address rem_address st\n");
    for i in 0..25u16 {
        let port = 8000 + i;
        tcp4.push_str(&format!("  {i}: 0100007F:{port:04X} 00000000:0000 0A\n"));
    }
    let tcp6 = "\
  sl local_address rem_address st
   0: 00000000000000000000000000000000:01BB 00000000000000000000000000000000:0000 0A
   1: 00000000000000000000000000000000:2328 00000000000000000000000000000000:0000 0A
";
    write_file(&proc_dir.join("net/tcp"), &tcp4);
    write_file(&proc_dir.join("net/tcp6"), tcp6);

    let collector = DataCollector::with_paths(TelemetryPaths {
        proc_path: proc_dir,
        sys_path: tmp.path().join("sys"),
        host_root: tmp.path().join("root"),
    });
    let conns = collector.get_connections();
    assert_eq!(conns.len(), 20);
    assert!(conns.iter().any(|c| c.proto == "TCP6" && c.port == 443));
    assert!(conns.iter().any(|c| c.proto == "TCP6" && c.port == 9000));
    assert!(conns.iter().any(|c| c.proto == "TCP" && c.port == 8000));
}

#[test]
fn intel_xe_gpu_energy_delta_and_per_gt_clock() {
    let tmp = TempDir::new().unwrap();
    let dev = tmp.path().join("sys/class/drm/card0/device");
    write_file(&dev.join("vendor"), "0x8086\n");
    write_file(&dev.join("tile0/gt0/freq0/cur_freq"), "1450\n");
    write_file(&dev.join("hwmon/hwmon0/energy1_input"), "10000000\n");

    let mut collector = DataCollector::with_paths(TelemetryPaths {
        proc_path: tmp.path().join("proc"),
        sys_path: tmp.path().join("sys"),
        host_root: tmp.path().join("root"),
    });
    let first = collector.get_gpu();
    let intel1 = first
        .iter()
        .find(|g| g.vendor.as_deref() == Some("Intel"))
        .expect("Intel Xe GPU should be detected");
    assert_eq!(intel1.clock_graphics_mhz, Some(1450.0));
    assert_eq!(intel1.power_w, None);

    std::thread::sleep(std::time::Duration::from_millis(50));
    // +1.5 Joules (1_500_000 uJ) over ~0.05s => ~30 W
    write_file(&dev.join("hwmon/hwmon0/energy1_input"), "11500000\n");
    let second = collector.get_gpu();
    let intel2 = second
        .iter()
        .find(|g| g.vendor.as_deref() == Some("Intel"))
        .expect("Intel Xe GPU should be detected on second tick");
    assert_eq!(intel2.clock_graphics_mhz, Some(1450.0));
    assert!(
        intel2.power_w.is_some_and(|w| w > 0.0),
        "expected positive power_w from energy1_input delta, got {:?}",
        intel2.power_w
    );
    assert_eq!(intel2.status, "available");
}

#[test]
fn config_toml_fifo_rejected_without_blocking() {
    let tmp = TempDir::new().unwrap();
    let fifo_path = tmp.path().join("config.toml");
    let c_path = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed");
    let err = UserConfig::load_from_path(&fifo_path).expect_err("FIFO config must be rejected");
    assert!(err.contains("regular file"), "unexpected error: {err}");
}
