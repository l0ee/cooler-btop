//! Hardened SQLite historical metrics logger with anchored `openat` traversal,
//! private permissions (mode 0600 file, mode 0700 parent dir), owner verification,
//! symlink rejection, `PRAGMA secure_delete=ON`, and strict row retention.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::telemetry::{CpuMetrics, MemMetrics, NetMetrics};

pub const DEFAULT_LOG_RETENTION_ROWS: usize = 100_000;
pub const MAX_LOG_RETENTION_ROWS: usize = 10_000_000;
pub const DEFAULT_HISTORY_RANGE_SECS: u64 = 3600;
pub const MAX_HISTORY_RANGE_SECS: u64 = 7 * 24 * 3600;
pub const DEFAULT_HISTORY_LIMIT: usize = 300;
pub const MAX_HISTORY_LIMIT: usize = 2000;
const PRIVATE_DB_MODE: libc::mode_t = 0o600;
const PRIVATE_DIR_MODE: libc::mode_t = 0o700;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryPoint {
    pub timestamp: f64,
    pub cpu_total: f64,
    pub mem_used: f64,
    pub net_down: f64,
    pub net_up: f64,
}

pub fn absolutize(path: &Path) -> Result<PathBuf, String> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("could not determine current directory: {e}"))?
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

/// Walk from `/` to `dir_path` using anchored `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
/// descriptors, optionally creating missing components with mode `0700`.
/// Verifies no component is a symlink and checks immediate parent ownership/permissions.
pub fn open_anchored_parent_dir(dir_path: &Path, create_missing: bool) -> Result<OwnedFd, String> {
    let abs = absolutize(dir_path)?;
    let root_c = CString::new("/").unwrap();
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(format!(
            "could not open root directory: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut current_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };

    for component in abs.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        let c_part = CString::new(part.as_bytes())
            .map_err(|_| "path component contains NUL byte".to_string())?;
        use std::os::unix::io::AsRawFd;
        let mut next_fd = unsafe {
            libc::openat(
                current_fd.as_raw_fd(),
                c_part.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            let err = std::io::Error::last_os_error();
            if create_missing && err.raw_os_error() == Some(libc::ENOENT) {
                let mk = unsafe {
                    libc::mkdirat(current_fd.as_raw_fd(), c_part.as_ptr(), PRIVATE_DIR_MODE)
                };
                if mk < 0 {
                    let mk_err = std::io::Error::last_os_error();
                    if mk_err.raw_os_error() != Some(libc::EEXIST) {
                        return Err(format!("could not create directory: {mk_err}"));
                    }
                }
                next_fd = unsafe {
                    libc::openat(
                        current_fd.as_raw_fd(),
                        c_part.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
            }
        }
        if next_fd < 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ELOOP) => Err("paths must not contain symlinks".to_string()),
                Some(libc::ENOTDIR) => {
                    Err("parent path components must be directories".to_string())
                }
                _ => Err(format!("could not open parent directory: {err}")),
            };
        }
        current_fd = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }

    // Verify immediate parent directory ownership and safety.
    use std::os::unix::io::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(current_fd.as_raw_fd(), &mut st) } != 0 {
        return Err(format!(
            "could not stat parent directory: {}",
            std::io::Error::last_os_error()
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid && st.st_uid != 0 {
        return Err("parent directory must be owned by current user or root".to_string());
    }
    // Reject world-writable parent directories without sticky bit.
    if (st.st_mode & libc::S_IWOTH) != 0 && (st.st_mode & libc::S_ISVTX) == 0 {
        return Err("parent directory must not be world-writable without sticky bit".to_string());
    }

    Ok(current_fd)
}

struct PreparedDb {
    path: String,
    parent_fd: Option<OwnedFd>,
    file_name: Option<CString>,
    dev_ino: Option<(u64, u64)>,
}

/// Create or verify a SQLite database path with anchored `openat`, owner check,
/// and private `0600` file / `0700` dir permissions.
fn prepare_private_database(path: &str) -> Result<PreparedDb, String> {
    if path == ":memory:" {
        return Ok(PreparedDb {
            path: path.to_string(),
            parent_fd: None,
            file_name: None,
            dev_ino: None,
        });
    }
    let absolute = absolutize(Path::new(path))?;
    let parent = absolute
        .parent()
        .ok_or_else(|| "SQLite database path has no parent directory".to_string())?;
    let file_name_os = absolute
        .file_name()
        .ok_or_else(|| "SQLite database path has no file name".to_string())?;
    let file_name = CString::new(file_name_os.as_bytes())
        .map_err(|_| "SQLite database file name contains NUL byte".to_string())?;

    let parent_fd = open_anchored_parent_dir(parent, true)?;
    use std::os::unix::io::AsRawFd;
    let fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            file_name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            PRIVATE_DB_MODE,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ELOOP) => Err("SQLite database paths must not be symlinks".to_string()),
            _ => Err(format!("could not prepare SQLite database: {err}")),
        };
    }
    let owned_file = unsafe { OwnedFd::from_raw_fd(fd) };

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned_file.as_raw_fd(), &mut st) } != 0 {
        return Err(format!(
            "could not stat SQLite database: {}",
            std::io::Error::last_os_error()
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err("SQLite database path must be a regular file".to_string());
    }
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err("SQLite database file must be owned by the current user".to_string());
    }
    if unsafe { libc::fchmod(owned_file.as_raw_fd(), PRIVATE_DB_MODE) } != 0 {
        return Err(format!(
            "could not set SQLite database permissions: {}",
            std::io::Error::last_os_error()
        ));
    }

    Ok(PreparedDb {
        path: absolute.to_string_lossy().into_owned(),
        parent_fd: Some(parent_fd),
        file_name: Some(file_name),
        dev_ino: Some((st.st_dev, st.st_ino)),
    })
}

fn verify_same_inode(prepared: &PreparedDb) -> Result<(), String> {
    let (Some(ref parent_fd), Some(ref file_name), Some((expected_dev, expected_ino))) =
        (&prepared.parent_fd, &prepared.file_name, prepared.dev_ino)
    else {
        return Ok(());
    };
    use std::os::unix::io::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            parent_fd.as_raw_fd(),
            file_name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(format!(
            "could not re-verify SQLite database inode: {}",
            std::io::Error::last_os_error()
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || st.st_dev != expected_dev
        || st.st_ino != expected_ino
    {
        return Err("SQLite database path changed during open".to_string());
    }
    Ok(())
}

struct DbInner {
    conn: Option<Connection>,
    max_rows: usize,
}

pub struct DbLogger {
    inner: Mutex<DbInner>,
}

impl DbLogger {
    pub fn open(db_path: &str, max_rows: usize) -> Result<Self, String> {
        if max_rows == 0 || max_rows > MAX_LOG_RETENTION_ROWS {
            return Err(format!(
                "max_rows must be between 1 and {MAX_LOG_RETENTION_ROWS}"
            ));
        }
        let prepared = prepare_private_database(db_path)?;
        let conn = if prepared.path == ":memory:" {
            Connection::open_in_memory()
        } else {
            Connection::open(&prepared.path)
        }
        .map_err(|e| format!("could not open SQLite database: {e}"))?;

        verify_same_inode(&prepared)?;

        conn.execute_batch(
            "PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS metrics (
                 timestamp REAL,
                 cpu_total REAL,
                 mem_used REAL,
                 net_down REAL,
                 net_up REAL
             );
             CREATE INDEX IF NOT EXISTS metrics_timestamp_idx ON metrics(timestamp);",
        )
        .map_err(|e| format!("could not initialize SQLite schema: {e}"))?;

        // Enforce retention immediately on open in case --log-retention was lowered.
        conn.execute(
            "DELETE FROM metrics WHERE rowid NOT IN \
             (SELECT rowid FROM metrics ORDER BY timestamp DESC, rowid DESC LIMIT ?1)",
            params![max_rows as i64],
        )
        .map_err(|e| format!("SQLite initial prune failed: {e}"))?;

        Ok(Self {
            inner: Mutex::new(DbInner {
                conn: Some(conn),
                max_rows,
            }),
        })
    }

    pub fn log(&self, cpu: &CpuMetrics, mem: &MemMetrics, net: &NetMetrics) -> Result<(), String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "DB lock poisoned".to_string())?;
        let max_rows = guard.max_rows as i64;
        let Some(ref mut conn) = guard.conn else {
            return Ok(());
        };
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);

        let tx = conn
            .transaction()
            .map_err(|e| format!("SQLite begin failed: {e}"))?;
        tx.execute(
            "INSERT INTO metrics (timestamp, cpu_total, mem_used, net_down, net_up) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![ts, cpu.total, mem.mem.used as f64, net.down, net.up],
        )
        .map_err(|e| format!("SQLite insert failed: {e}"))?;

        tx.execute(
            "DELETE FROM metrics WHERE rowid NOT IN \
             (SELECT rowid FROM metrics ORDER BY timestamp DESC, rowid DESC LIMIT ?1)",
            params![max_rows],
        )
        .map_err(|e| format!("SQLite prune failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("SQLite commit failed: {e}"))?;
        Ok(())
    }

    pub fn query_history(
        &self,
        range_secs: u64,
        limit: usize,
    ) -> Result<Vec<HistoryPoint>, String> {
        let clamped_range = range_secs.clamp(1, MAX_HISTORY_RANGE_SECS);
        let clamped_limit = limit.clamp(1, MAX_HISTORY_LIMIT);
        let guard = self
            .inner
            .lock()
            .map_err(|_| "DB lock poisoned".to_string())?;
        let Some(ref conn) = guard.conn else {
            return Err("SQLite database is closed".to_string());
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let cutoff = (now - clamped_range as f64).max(0.0);

        let total_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM metrics WHERE timestamp >= ?1",
                params![cutoff],
                |r| r.get(0),
            )
            .map_err(|e| format!("SQLite count failed: {e}"))?;

        let mut out = Vec::new();
        if total_rows <= clamped_limit as i64 {
            let mut stmt = conn
                .prepare(
                    "SELECT timestamp, cpu_total, mem_used, net_down, net_up \
                     FROM metrics \
                     WHERE timestamp >= ?1 \
                     ORDER BY timestamp ASC, rowid ASC \
                     LIMIT ?2",
                )
                .map_err(|e| format!("SQLite query prepare failed: {e}"))?;
            let rows = stmt
                .query_map(params![cutoff, clamped_limit as i64], |row| {
                    Ok(HistoryPoint {
                        timestamp: row.get(0)?,
                        cpu_total: row.get(1)?,
                        mem_used: row.get(2)?,
                        net_down: row.get(3)?,
                        net_up: row.get(4)?,
                    })
                })
                .map_err(|e| format!("SQLite query failed: {e}"))?;
            for item in rows {
                out.push(item.map_err(|e| format!("SQLite row decode failed: {e}"))?);
            }
        } else {
            // Downsample across the full requested time window into bounded buckets so
            // long ranges (1h/6h/24h) never silently truncate to only the most recent rows.
            let bucket_secs = (clamped_range as f64 / clamped_limit as f64).max(1.0);
            let mut stmt = conn
                .prepare(
                    "SELECT AVG(timestamp) AS ts, AVG(cpu_total), AVG(mem_used), \
                            AVG(net_down), AVG(net_up) \
                     FROM metrics \
                     WHERE timestamp >= ?1 \
                     GROUP BY CAST((timestamp - ?1) / ?2 AS INTEGER) \
                     ORDER BY ts ASC \
                     LIMIT ?3",
                )
                .map_err(|e| format!("SQLite bucket query prepare failed: {e}"))?;
            let rows = stmt
                .query_map(params![cutoff, bucket_secs, clamped_limit as i64], |row| {
                    Ok(HistoryPoint {
                        timestamp: row.get(0)?,
                        cpu_total: row.get(1)?,
                        mem_used: row.get(2)?,
                        net_down: row.get(3)?,
                        net_up: row.get(4)?,
                    })
                })
                .map_err(|e| format!("SQLite bucket query failed: {e}"))?;
            for item in rows {
                out.push(item.map_err(|e| format!("SQLite row decode failed: {e}"))?);
            }
        }
        Ok(out)
    }

    pub fn close(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.conn.take();
        }
    }
}
