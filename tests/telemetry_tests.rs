use cooler_btop::braille::make_braille_graph;
use cooler_btop::redaction::{
    normalize_link_identity, public_interface_name, public_storage_source, redact_private_tokens,
};
use cooler_btop::telemetry::mem::parse_meminfo_bytes;
use cooler_btop::telemetry::net::parse_listening_tcp;
use cooler_btop::telemetry::procs::{
    bound_cmdline, build_process_tree, prepare_processes, ProcessInfo,
};
use cooler_btop::telemetry::{DataCollector, TelemetryPaths};
use std::fs;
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
