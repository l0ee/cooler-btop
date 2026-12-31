use cooler_btop::telemetry::DataCollector;
use std::time::{Duration, Instant};

fn read_rss_kb() -> u64 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    return kb;
                }
            }
        }
    }
    0
}

fn main() {
    let iterations: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(50);

    let t_init_start = Instant::now();
    let mut collector = DataCollector::new();
    std::thread::sleep(Duration::from_millis(100));
    let init_ms = t_init_start.elapsed().as_secs_f64() * 1000.0;

    // Warm one full snapshot (caches specs, topology, UIDs, static proc metadata).
    let _ = collector.sample_snapshot(1.0, None, false);

    let mut full_times = Vec::with_capacity(iterations);
    let mut cpu_ms = 0.0;
    let mut mem_ms = 0.0;
    let mut disk_ms = 0.0;
    let mut net_ms = 0.0;
    let mut gpu_ms = 0.0;
    let mut procs_ms = 0.0;
    let mut conns_ms = 0.0;
    let mut sys_ms = 0.0;

    for _ in 0..iterations {
        let t = Instant::now();
        let _ = collector.get_cpu();
        cpu_ms += t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let _ = collector.get_mem();
        mem_ms += t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let _ = collector.get_disk();
        disk_ms += t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let _ = collector.get_net();
        net_ms += t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let _ = collector.get_gpu();
        gpu_ms += t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let _ = collector.get_procs("cpu_percent", "", false, None);
        procs_ms += t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let _ = collector.get_connections();
        conns_ms += t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let _ = collector.get_sys_info();
        sys_ms += t.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let _ = collector.sample_snapshot(1.0, None, false);
        full_times.push(t1.elapsed().as_secs_f64() * 1000.0);
    }

    let n = iterations as f64;
    let avg_full = full_times.iter().sum::<f64>() / n;
    full_times.sort_by(|a, b| a.total_cmp(b));
    let p50_full = full_times[full_times.len() / 2];
    let p95_full = full_times[(full_times.len() * 95) / 100];
    let rss_mb = read_rss_kb() as f64 / 1024.0;

    println!("Cooler btop Rust benchmark ({iterations} iterations)");
    println!("  Init (incl. 100ms baseline): {init_ms:.2} ms");
    println!("  Per-subsystem avg:");
    println!("    cpu:   {:.3} ms", cpu_ms / n);
    println!("    mem:   {:.3} ms", mem_ms / n);
    println!("    disk:  {:.3} ms", disk_ms / n);
    println!("    net:   {:.3} ms", net_ms / n);
    println!("    gpu:   {:.3} ms", gpu_ms / n);
    println!("    procs: {:.3} ms", procs_ms / n);
    println!("    conns: {:.3} ms", conns_ms / n);
    println!("    sys:   {:.3} ms", sys_ms / n);
    println!("  Full tick (all panels) avg:  {avg_full:.3} ms (p50: {p50_full:.3} ms, p95: {p95_full:.3} ms)");
    println!("  Resident Memory (VmRSS):     {rss_mb:.2} MB");
}
