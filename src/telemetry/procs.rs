//! Ultra-fast bounded `/proc/<pid>` scanner with reusable buffers, UID caching,
//! PID-reuse protection, and hierarchical process tree builder.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::cpu::{parse_u64_ascii, round1};

pub const MAX_PROCESS_SCAN: usize = 4096;
pub const MAX_CMDLINE_BYTES: usize = 4096;
pub const MAX_STATUS_BYTES: usize = 64 * 1024;
const META_CACHE_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessInfo {
    pub pid: i32,
    pub ppid: i32,
    pub name: String,
    pub uid: Option<u32>,
    pub start_time: Option<u64>,
    pub username: String,
    pub cmdline: String,
    pub cpu_percent: f64,
    pub memory_percent: f64,
    pub rss: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cumulative_cpu: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cumulative_memory: Option<f64>,
}

struct CachedMeta {
    start_time: u64,
    uid: Option<u32>,
    username: String,
    cmdline: String,
    refreshed_at: Instant,
}

pub struct ProcsReader {
    proc_path: PathBuf,
    clock_ticks: f64,
    page_size: u64,
    prev_proc_cpu: HashMap<i32, (f64, u64)>,
    prev_proc_time: Instant,
    uid_cache: HashMap<u32, String>,
    meta_cache: HashMap<i32, CachedMeta>,
    stat_buf: Vec<u8>,
    aux_buf: Vec<u8>,
}

impl ProcsReader {
    pub fn new(proc_path: PathBuf) -> Self {
        let clock_ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGE_SIZE) };
        Self {
            proc_path,
            clock_ticks: if clock_ticks > 0 {
                clock_ticks as f64
            } else {
                100.0
            },
            page_size: if page_size > 0 {
                page_size as u64
            } else {
                4096
            },
            prev_proc_cpu: HashMap::with_capacity(512),
            prev_proc_time: Instant::now(),
            uid_cache: HashMap::with_capacity(64),
            meta_cache: HashMap::with_capacity(512),
            stat_buf: Vec::with_capacity(1024),
            aux_buf: Vec::with_capacity(8192),
        }
    }

    pub fn sample(&mut self, total_mem_bytes: u64) -> Vec<ProcessInfo> {
        let now = Instant::now();
        let dt = now.duration_since(self.prev_proc_time).as_secs_f64();
        let dt = if dt > 0.0 { dt } else { 1.0 };

        let mut procs = Vec::with_capacity(self.prev_proc_cpu.len().max(128));
        let mut new_proc_cpu = HashMap::with_capacity(self.prev_proc_cpu.len().max(128));
        let mut seen_pids = HashSet::with_capacity(self.prev_proc_cpu.len().max(128));

        let Ok(entries) = fs::read_dir(&self.proc_path) else {
            self.prev_proc_cpu.clear();
            self.meta_cache.clear();
            self.prev_proc_time = now;
            return procs;
        };

        let mut scanned = 0usize;
        let mut path_buf = self.proc_path.clone();

        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(pid_str) = name_os.to_str() else {
                continue;
            };
            if pid_str.is_empty() || !pid_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            scanned += 1;
            if scanned > MAX_PROCESS_SCAN {
                break;
            }
            let Ok(pid) = pid_str.parse::<i32>() else {
                continue;
            };
            if pid <= 0 {
                continue;
            }

            path_buf.push(pid_str);
            let parsed = self.read_one_proc(pid, &path_buf, total_mem_bytes, dt, now);
            path_buf.pop();

            if let Some((proc_info, cpu_time, start_time)) = parsed {
                seen_pids.insert(pid);
                new_proc_cpu.insert(pid, (cpu_time, start_time));
                procs.push(proc_info);
            }
        }

        self.meta_cache.retain(|pid, _| seen_pids.contains(pid));
        self.prev_proc_cpu = new_proc_cpu;
        self.prev_proc_time = now;
        procs
    }

    fn read_one_proc(
        &mut self,
        pid: i32,
        pid_path: &Path,
        total_mem_bytes: u64,
        dt: f64,
        now: Instant,
    ) -> Option<(ProcessInfo, f64, u64)> {
        // 1. Read /proc/<pid>/stat into reusable buffer (single open+read per PID on steady-state ticks!).
        let mut file_path = pid_path.to_path_buf();
        file_path.push("stat");
        read_into_limited(&file_path, &mut self.stat_buf, 8192)?;
        let stat_parsed = parse_proc_stat(&self.stat_buf)?;

        // Use field 23 (index 21 after ')') RSS directly from /proc/<pid>/stat to avoid a second open/read
        // of statm on every process every tick; fall back to statm only when stat omitted RSS.
        let rss_pages = if stat_parsed.has_rss {
            stat_parsed.rss_pages
        } else {
            file_path.set_file_name("statm");
            read_statm_rss(&file_path, &mut self.aux_buf).unwrap_or(0)
        };
        let rss_bytes = rss_pages.saturating_mul(self.page_size);

        let cpu_time =
            (stat_parsed.utime.saturating_add(stat_parsed.stime)) as f64 / self.clock_ticks;
        let mut cpu_percent = 0.0f64;
        if let Some(&(prev_cpu, prev_start)) = self.prev_proc_cpu.get(&pid) {
            if prev_start == stat_parsed.start_time {
                let delta_c = cpu_time - prev_cpu;
                if delta_c > 0.0 && dt > 0.0 {
                    cpu_percent = (delta_c / dt) * 100.0;
                }
            }
        }

        let mem_percent = if total_mem_bytes > 0 {
            (rss_bytes as f64 / total_mem_bytes as f64) * 100.0
        } else {
            0.0
        };

        // 2. Reuse cached (uid, username, cmdline) when (pid, start_time) matches and fresh.
        let cache_hit = self.meta_cache.get(&pid).and_then(|c| {
            if c.start_time == stat_parsed.start_time
                && now.duration_since(c.refreshed_at) < META_CACHE_TTL
            {
                Some((c.uid, c.username.clone(), c.cmdline.clone()))
            } else {
                None
            }
        });

        let (uid, username, cmdline) = if let Some(cached) = cache_hit {
            cached
        } else {
            file_path.set_file_name("status");
            let uid = read_process_uid(&file_path, &mut self.aux_buf);
            let username = match uid {
                Some(u) => self.resolve_username(u),
                None => "Unavailable".to_string(),
            };
            file_path.set_file_name("cmdline");
            let cmdline = read_process_cmdline(&file_path, &stat_parsed.name, &mut self.aux_buf);

            // Re-verify start_time after reading auxiliary files to guard against PID reuse.
            file_path.set_file_name("stat");
            read_into_limited(&file_path, &mut self.stat_buf, 8192)?;
            let check = parse_proc_stat(&self.stat_buf)?;
            if check.start_time != stat_parsed.start_time {
                return None;
            }

            self.meta_cache.insert(
                pid,
                CachedMeta {
                    start_time: stat_parsed.start_time,
                    uid,
                    username: username.clone(),
                    cmdline: cmdline.clone(),
                    refreshed_at: now,
                },
            );
            (uid, username, cmdline)
        };

        let info = ProcessInfo {
            pid,
            ppid: stat_parsed.ppid,
            name: stat_parsed.name,
            uid,
            start_time: Some(stat_parsed.start_time),
            username,
            cmdline,
            cpu_percent: round1(cpu_percent),
            memory_percent: round1(mem_percent),
            rss: rss_bytes,
            tree_prefix: None,
            cumulative_cpu: None,
            cumulative_memory: None,
        };
        Some((info, cpu_time, stat_parsed.start_time))
    }

    fn resolve_username(&mut self, uid: u32) -> String {
        if let Some(cached) = self.uid_cache.get(&uid) {
            return cached.clone();
        }
        let name = lookup_username(uid).unwrap_or_else(|| uid.to_string());
        self.uid_cache.insert(uid, name.clone());
        name
    }
}

struct ParsedStat {
    name: String,
    ppid: i32,
    utime: u64,
    stime: u64,
    start_time: u64,
    rss_pages: u64,
    has_rss: bool,
}

fn parse_proc_stat(data: &[u8]) -> Option<ParsedStat> {
    let lparen = data.iter().position(|&b| b == b'(')?;
    let rparen = data.iter().rposition(|&b| b == b')')?;
    if rparen <= lparen || rparen + 2 > data.len() {
        return None;
    }
    let name = String::from_utf8_lossy(&data[lparen + 1..rparen]).into_owned();
    let rest = &data[rparen + 2..];

    let mut ppid: i32 = 0;
    let mut utime: u64 = 0;
    let mut stime: u64 = 0;
    let mut start_time: u64 = 0;
    let mut rss_pages: u64 = 0;
    let mut has_rss = false;
    let mut idx = 0usize;

    for field in rest
        .split(|&b| b == b' ' || b == b'\t' || b == b'\n' || b == b'\r')
        .filter(|s| !s.is_empty())
    {
        match idx {
            1 => {
                ppid = std::str::from_utf8(field).ok()?.parse::<i32>().ok()?;
            }
            11 => {
                utime = parse_u64_ascii(field)?;
            }
            12 => {
                stime = parse_u64_ascii(field)?;
            }
            19 => {
                start_time = parse_u64_ascii(field)?;
            }
            21 => {
                rss_pages = std::str::from_utf8(field)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                    .map(|v| v.max(0) as u64)
                    .unwrap_or(0);
                has_rss = true;
                break;
            }
            _ => {}
        }
        idx += 1;
    }
    if idx < 20 {
        return None;
    }
    Some(ParsedStat {
        name,
        ppid,
        utime,
        stime,
        start_time,
        rss_pages,
        has_rss,
    })
}

fn read_into_limited(path: &Path, buf: &mut Vec<u8>, limit: usize) -> Option<()> {
    let file = File::open(path).ok()?;
    buf.clear();
    file.take(limit as u64).read_to_end(buf).ok()?;
    Some(())
}

fn read_statm_rss(path: &Path, buf: &mut Vec<u8>) -> Option<u64> {
    read_into_limited(path, buf, 256)?;
    let mut parts = buf
        .split(|&b| b == b' ' || b == b'\t' || b == b'\n' || b == b'\r')
        .filter(|s| !s.is_empty());
    let _size = parts.next()?;
    let rss = parts.next()?;
    parse_u64_ascii(rss)
}

fn read_process_uid(path: &Path, buf: &mut Vec<u8>) -> Option<u32> {
    read_into_limited(path, buf, MAX_STATUS_BYTES)?;
    for line in buf.split(|&b| b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"Uid:") {
            let first = rest
                .split(|&b| b == b' ' || b == b'\t' || b == b'\r')
                .find(|s| !s.is_empty())?;
            return parse_u64_ascii(first).and_then(|v| u32::try_from(v).ok());
        }
    }
    None
}

pub fn bound_cmdline(value: &str, truncated: bool) -> String {
    const SUFFIX: &str = "...";
    if !truncated && value.len() <= MAX_CMDLINE_BYTES {
        return value.to_string();
    }
    let max_prefix = MAX_CMDLINE_BYTES.saturating_sub(SUFFIX.len());
    let mut end = value.len().min(max_prefix);
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    let trimmed = value[..end].trim_end();
    let mut out = String::with_capacity(trimmed.len() + SUFFIX.len());
    out.push_str(trimmed);
    out.push_str(SUFFIX);
    out
}

fn read_process_cmdline(path: &Path, fallback: &str, buf: &mut Vec<u8>) -> String {
    if read_into_limited(path, buf, MAX_CMDLINE_BYTES + 1).is_none() || buf.is_empty() {
        return fallback.to_string();
    }
    let truncated = buf.len() > MAX_CMDLINE_BYTES;
    let slice = if truncated {
        &buf[..MAX_CMDLINE_BYTES]
    } else {
        &buf[..]
    };
    let mut out = String::new();
    for part in slice.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&String::from_utf8_lossy(part));
    }
    if out.is_empty() {
        return fallback.to_string();
    }
    bound_cmdline(&out, truncated)
}

pub fn lookup_username(uid: u32) -> Option<String> {
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let mut buf = vec![0u8; 1024];
    loop {
        let rc = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                &mut pwd,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if result.is_null() || pwd.pw_name.is_null() {
                return None;
            }
            let cstr = unsafe { CStr::from_ptr(pwd.pw_name) };
            return Some(cstr.to_string_lossy().into_owned());
        }
        if rc == libc::ERANGE && buf.len() < 65536 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        return None;
    }
}

/// Build an ordered process tree using branch-cumulative totals while retaining each PID's own usage.
pub fn build_process_tree(processes: &[ProcessInfo], sort_by: &str) -> Vec<ProcessInfo> {
    let by_mem = sort_by == "memory_percent";
    let mut by_pid: HashMap<i32, usize> = HashMap::with_capacity(processes.len());
    for (idx, p) in processes.iter().enumerate() {
        by_pid.insert(p.pid, idx);
    }

    let n = processes.len();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut roots: Vec<usize> = Vec::new();
    for (idx, p) in processes.iter().enumerate() {
        if let Some(&parent_idx) = by_pid.get(&p.ppid) {
            if parent_idx != idx {
                children[parent_idx].push(idx);
                continue;
            }
        }
        roots.push(idx);
    }

    let mut cum_cpu: Vec<f64> = processes.iter().map(|p| p.cpu_percent).collect();
    let mut cum_mem: Vec<f64> = processes.iter().map(|p| p.memory_percent).collect();
    let mut visited = vec![false; n];
    let mut forest: Vec<usize> = Vec::new();

    let candidates: Vec<usize> = roots.into_iter().chain(0..n).collect();
    for start in candidates {
        if visited[start] {
            continue;
        }
        forest.push(start);
        let mut stack: Vec<(usize, bool)> = vec![(start, false)];
        while let Some((node, expanded)) = stack.pop() {
            if expanded {
                for &child in &children[node] {
                    cum_cpu[node] += cum_cpu[child];
                    cum_mem[node] += cum_mem[child];
                }
                children[node].sort_by(|&a, &b| {
                    let metric_a = if by_mem { cum_mem[a] } else { cum_cpu[a] };
                    let metric_b = if by_mem { cum_mem[b] } else { cum_cpu[b] };
                    metric_b
                        .total_cmp(&metric_a)
                        .then_with(|| processes[a].pid.cmp(&processes[b].pid))
                });
            } else {
                visited[node] = true;
                children[node].retain(|&c| !visited[c]);
                stack.push((node, true));
                for &c in children[node].iter().rev() {
                    stack.push((c, false));
                }
            }
        }
    }

    forest.sort_by(|&a, &b| {
        let metric_a = if by_mem { cum_mem[a] } else { cum_cpu[a] };
        let metric_b = if by_mem { cum_mem[b] } else { cum_cpu[b] };
        metric_b
            .total_cmp(&metric_a)
            .then_with(|| processes[a].pid.cmp(&processes[b].pid))
    });

    let mut result = Vec::with_capacity(n);
    let mut stack: Vec<(usize, String, bool, bool)> = forest
        .into_iter()
        .rev()
        .map(|r| (r, String::new(), true, true))
        .collect();

    while let Some((node, prefix, is_last, is_root)) = stack.pop() {
        let tree_prefix = if is_root {
            String::new()
        } else {
            format!("{prefix}{}", if is_last { "└─ " } else { "├─ " })
        };
        let mut item = processes[node].clone();
        item.name = format!("{tree_prefix}{}", item.name);
        item.tree_prefix = Some(tree_prefix);
        item.cumulative_cpu = Some(round1(cum_cpu[node]));
        item.cumulative_memory = Some(round1(cum_mem[node]));
        result.push(item);

        let child_prefix = if is_root {
            String::new()
        } else {
            format!("{prefix}{}", if is_last { "   " } else { "│  " })
        };
        let kids = &children[node];
        for (i, &child) in kids.iter().enumerate().rev() {
            stack.push((child, child_prefix.clone(), i + 1 == kids.len(), false));
        }
    }

    result
}

/// Filter, sort, and optionally build a process tree from a snapshot without resampling.
pub fn prepare_processes(
    processes: &[ProcessInfo],
    sort_by: &str,
    filter_str: &str,
    tree: bool,
    limit: Option<usize>,
) -> Vec<ProcessInfo> {
    let query = filter_str.trim().to_lowercase();
    let mut filtered: Vec<ProcessInfo> = if query.is_empty() {
        processes.to_vec()
    } else {
        processes
            .iter()
            .filter(|p| {
                let hay =
                    format!("{} {} {} {}", p.pid, p.name, p.cmdline, p.username).to_lowercase();
                hay.contains(&query)
            })
            .cloned()
            .collect()
    };

    if tree && query.is_empty() {
        filtered = build_process_tree(&filtered, sort_by);
    } else {
        let by_mem = sort_by == "memory_percent";
        filtered.sort_by(|a, b| {
            let ma = if by_mem {
                a.memory_percent
            } else {
                a.cpu_percent
            };
            let mb = if by_mem {
                b.memory_percent
            } else {
                b.cpu_percent
            };
            mb.total_cmp(&ma).then_with(|| a.pid.cmp(&b.pid))
        });
    }

    if let Some(lim) = limit {
        filtered.truncate(lim);
    }
    filtered
}
