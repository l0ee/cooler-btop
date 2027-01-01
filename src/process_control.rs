//! Safe local-only process inspection and race-free PID termination via `pidfd`.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::telemetry::procs::{bound_cmdline, lookup_username, MAX_CMDLINE_BYTES};
use crate::ui::format::format_bytes;

#[derive(Debug, Clone)]
pub struct ProcessDetails {
    pub pid: i32,
    pub rows: Vec<(&'static str, String)>,
}

/// Return `(uid, start_time)` from `/proc/<pid>` for PID reuse verification.
pub fn read_process_identity(proc_path: &Path, pid: i32) -> Option<(u32, u64)> {
    if pid <= 0 {
        return None;
    }
    let proc_dir = proc_path.join(pid.to_string());
    let uid = fs::metadata(&proc_dir).ok()?.uid();
    let stat_data = fs::read(proc_dir.join("stat")).ok()?;
    let rparen = stat_data.iter().rposition(|&b| b == b')')?;
    if rparen + 2 > stat_data.len() {
        return None;
    }
    let rest = &stat_data[rparen + 2..];
    let field19 = rest
        .split(|&b| b == b' ' || b == b'\t' || b == b'\n' || b == b'\r')
        .filter(|s| !s.is_empty())
        .nth(19)?;
    let start_time = std::str::from_utf8(field19).ok()?.parse::<u64>().ok()?;
    Some((uid, start_time))
}

/// Allow PID signaling only when the supplied procfs root is a genuine `procfs` mount
/// whose PID numbering matches the caller's current PID namespace.
pub fn proc_root_is_current_namespace(proc_path: &Path) -> bool {
    let Ok(canon_arg) = fs::canonicalize(proc_path) else {
        return false;
    };
    let Ok(canon_proc) = fs::canonicalize("/proc") else {
        return false;
    };
    if canon_arg != canon_proc {
        return false;
    }
    // Verify the mount is actually procfs (PROC_SUPER_MAGIC = 0x9fa0).
    let Ok(c_path) = std::ffi::CString::new(canon_arg.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    #[allow(clippy::unnecessary_cast)]
    if unsafe { libc::statfs(c_path.as_ptr(), &mut sfs) } != 0
        || (sfs.f_type as u64) != (libc::PROC_SUPER_MAGIC as u64)
    {
        return false;
    }
    // Verify procfs PID numbering matches our PID namespace: in an ancestor-mounted
    // /proc, `/proc/self` resolves to the ancestor PID rather than `getpid()`.
    let my_pid = std::process::id().to_string();
    matches!(
        fs::read_link(proc_path.join("self")),
        Ok(target) if target.to_str() == Some(my_pid.as_str())
    )
}

/// Send `SIGTERM` to `pid` using Linux `pidfd_open` + `pidfd_send_signal` after
/// verifying same-user ownership, PID namespace, and kernel start time.
pub fn terminate_process(
    proc_path: &Path,
    pid: i32,
    expected_uid: Option<u32>,
    expected_start_time: Option<u64>,
) -> Result<(), String> {
    let my_pid = std::process::id() as i32;
    let my_uid = unsafe { libc::getuid() };

    if pid <= 0 {
        return Err("Select a process with a positive PID first.".to_string());
    }
    if pid == 1 || pid == my_pid {
        return Err("Cooler btop will not terminate PID 1 or itself.".to_string());
    }
    let (Some(uid), Some(start_time)) = (expected_uid, expected_start_time) else {
        return Err("Only verified processes owned by your user can be terminated.".to_string());
    };
    if uid != my_uid {
        return Err("Only verified processes owned by your user can be terminated.".to_string());
    }
    if !proc_root_is_current_namespace(proc_path) {
        return Err(
            "Process termination is disabled when procfs root is outside this PID namespace."
                .to_string(),
        );
    }

    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if pidfd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("Could not terminate PID {pid}: {err}"));
    }
    let pidfd = pidfd as libc::c_int;

    let result = (|| {
        if read_process_identity(proc_path, pid) != Some((uid, start_time)) {
            return Err("Process changed or exited; no signal was sent.".to_string());
        }
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd,
                libc::SIGTERM,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("Could not terminate PID {pid}: {err}"));
        }
        Ok(())
    })();

    unsafe {
        libc::close(pidfd);
    }
    result
}

/// Inspect a single live process directly from `/proc/<pid>` with identity verification.
pub fn load_process_details(
    proc_path: &Path,
    pid: i32,
    expected_uid: Option<u32>,
    expected_start_time: Option<u64>,
    total_mem_bytes: u64,
) -> Result<ProcessDetails, String> {
    if let (Some(uid), Some(start)) = (expected_uid, expected_start_time) {
        if read_process_identity(proc_path, pid) != Some((uid, start)) {
            return Err("Process changed or exited; details are unavailable.".to_string());
        }
    }

    let pid_dir = proc_path.join(pid.to_string());
    let stat_data =
        fs::read(pid_dir.join("stat")).map_err(|e| format!("Process unavailable: {e}"))?;
    let lparen = stat_data.iter().position(|&b| b == b'(');
    let rparen = stat_data.iter().rposition(|&b| b == b')');
    let (Some(lp), Some(rp)) = (lparen, rparen) else {
        return Err("Process unavailable: malformed stat".to_string());
    };
    if rp <= lp || rp + 2 > stat_data.len() {
        return Err("Process unavailable: malformed stat".to_string());
    }
    let name = String::from_utf8_lossy(&stat_data[lp + 1..rp]).into_owned();
    let fields: Vec<&str> = std::str::from_utf8(&stat_data[rp + 2..])
        .unwrap_or("")
        .split_whitespace()
        .collect();

    let state = fields
        .first()
        .map(|s| match *s {
            "R" => "running",
            "S" => "sleeping",
            "D" => "disk-sleep",
            "Z" => "zombie",
            "T" => "stopped",
            "t" => "tracing-stop",
            "I" => "idle",
            other => other,
        })
        .unwrap_or("Unavailable")
        .to_string();
    let ppid = fields.get(1).copied().unwrap_or("Unavailable").to_string();
    let threads = fields.get(17).copied().unwrap_or("Unavailable").to_string();
    let start_ticks = fields.get(19).and_then(|s| s.parse::<u64>().ok());

    let page_size = unsafe { libc::sysconf(libc::_SC_PAGE_SIZE) }.max(4096) as u64;
    let rss_pages = fs::read_to_string(pid_dir.join("statm"))
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
        })
        .or_else(|| {
            fields
                .get(21)
                .and_then(|s| s.parse::<i64>().ok())
                .map(|v| v.max(0) as u64)
        })
        .unwrap_or(0);
    let rss_bytes = rss_pages.saturating_mul(page_size);
    let mem_pct = if total_mem_bytes > 0 {
        (rss_bytes as f64 / total_mem_bytes as f64) * 100.0
    } else {
        0.0
    };
    let mem_str = format!("{mem_pct:.1}% / {} RSS", format_bytes(rss_bytes as f64));

    let cmdline = match fs::read(pid_dir.join("cmdline")) {
        Ok(raw) if !raw.is_empty() => {
            let truncated = raw.len() > MAX_CMDLINE_BYTES;
            let slice = &raw[..raw.len().min(MAX_CMDLINE_BYTES)];
            let joined = slice
                .split(|&b| b == 0)
                .filter(|p| !p.is_empty())
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            if joined.is_empty() {
                name.clone()
            } else {
                bound_cmdline(&joined, truncated)
            }
        }
        _ => name.clone(),
    };

    let exe = fs::read_link(pid_dir.join("exe"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "Unavailable".to_string());

    let user = fs::metadata(&pid_dir)
        .ok()
        .map(|m| m.uid())
        .map(|u| lookup_username(u).unwrap_or_else(|| u.to_string()))
        .unwrap_or_else(|| "Unavailable".to_string());

    let created =
        format_created_time(proc_path, start_ticks).unwrap_or_else(|| "Unavailable".to_string());

    let (open_fds, socket_inodes) = inspect_fds(&pid_dir.join("fd"));
    let open_fds_str = open_fds
        .map(|n| n.to_string())
        .unwrap_or_else(|| "Unavailable".to_string());
    let conns_str = match socket_inodes {
        Some(inodes) => count_matching_sockets(proc_path, &inodes).to_string(),
        None => "Unavailable".to_string(),
    };
    let disk_io_str = match read_process_io(&pid_dir.join("io")) {
        Some((read_bytes, write_bytes)) => format!(
            "R {} / W {}",
            format_bytes(read_bytes as f64),
            format_bytes(write_bytes as f64)
        ),
        None => "Unavailable".to_string(),
    };

    if let (Some(uid), Some(start)) = (expected_uid, expected_start_time) {
        if read_process_identity(proc_path, pid) != Some((uid, start)) {
            return Err("Process changed or exited; details are unavailable.".to_string());
        }
    }

    Ok(ProcessDetails {
        pid,
        rows: vec![
            ("Name", name),
            ("Command", cmdline),
            ("Executable", exe),
            ("User", user),
            ("Parent PID", ppid),
            ("Status", state),
            ("Created", created),
            ("Memory", mem_str),
            ("Disk I/O", disk_io_str),
            ("Threads", threads),
            ("Open FDs", open_fds_str),
            ("Connections", conns_str),
        ],
    })
}

fn format_created_time(proc_path: &Path, start_ticks: Option<u64>) -> Option<String> {
    let ticks = start_ticks?;
    let stat = fs::read_to_string(proc_path.join("stat")).ok()?;
    let btime = stat.lines().find_map(|line| {
        line.strip_prefix("btime ")
            .and_then(|v| v.trim().parse::<i64>().ok())
    })?;
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    let created_epoch = btime.saturating_add((ticks / clk_tck) as i64) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let res = unsafe { libc::localtime_r(&created_epoch, &mut tm) };
    if res.is_null() {
        return None;
    }
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    ))
}

fn inspect_fds(fd_dir: &Path) -> (Option<usize>, Option<HashSet<String>>) {
    let Ok(entries) = fs::read_dir(fd_dir) else {
        return (None, None);
    };
    let mut count = 0usize;
    let mut sockets = HashSet::new();
    for entry in entries.flatten() {
        count += 1;
        if let Ok(target) = fs::read_link(entry.path()) {
            if let Some(s) = target.to_str() {
                if let Some(rest) = s.strip_prefix("socket:[") {
                    if let Some(inode) = rest.strip_suffix(']') {
                        sockets.insert(inode.to_string());
                    }
                }
            }
        }
    }
    (Some(count), Some(sockets))
}

fn count_matching_sockets(proc_path: &Path, inodes: &HashSet<String>) -> usize {
    if inodes.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    for table in ["net/tcp", "net/tcp6", "net/udp", "net/udp6"] {
        if let Ok(content) = fs::read_to_string(proc_path.join(table)) {
            for line in content.lines().skip(1) {
                if let Some(inode) = line.split_whitespace().nth(9) {
                    if inodes.contains(inode) {
                        count += 1;
                    }
                }
            }
        }
    }
    count
}

/// Parse `/proc/<pid>/io` `read_bytes` and `write_bytes` counters.
/// Returns `None` when the file is unreadable (e.g. `EACCES` on another user's process) or malformed.
pub fn read_process_io(io_path: &Path) -> Option<(u64, u64)> {
    let content = fs::read_to_string(io_path).ok()?;
    parse_proc_io(&content)
}

pub fn parse_proc_io(content: &str) -> Option<(u64, u64)> {
    let mut read_bytes: Option<u64> = None;
    let mut write_bytes: Option<u64> = None;
    for line in content.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if key == "read_bytes" {
                read_bytes = v.trim().parse::<u64>().ok();
            } else if key == "write_bytes" {
                write_bytes = v.trim().parse::<u64>().ok();
            }
        }
    }
    Some((read_bytes?, write_bytes?))
}
