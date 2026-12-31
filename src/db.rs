//! Hardened SQLite historical metrics logger with private file permissions
//! (mode 0600 file, mode 0700 parent dir, symlink rejection, secure_delete, rowid pruning).

use rusqlite::{params, Connection};
use std::ffi::CString;
use std::fs::{self, DirBuilder};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::telemetry::{CpuMetrics, MemMetrics, NetMetrics};

pub const DEFAULT_LOG_RETENTION_ROWS: usize = 100_000;
pub const MAX_LOG_RETENTION_ROWS: usize = 10_000_000;
const PRIVATE_DB_MODE: libc::mode_t = 0o600;
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Fail closed if any existing path component is a symlink or non-directory.
pub fn reject_symlink_components(path: &Path) -> Result<(), String> {
    let absolute = absolutize(path)?;
    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::RootDir => {
                current.push(Component::RootDir);
                continue;
            }
            Component::CurDir => continue,
            Component::ParentDir => {
                current.pop();
                continue;
            }
            Component::Normal(part) => current.push(part),
            Component::Prefix(p) => current.push(p.as_os_str()),
        }
        match fs::symlink_metadata(&current) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("could not inspect path {}: {e}", current.display())),
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() {
                    return Err("paths must not contain symlinks".to_string());
                }
                if !ft.is_dir() {
                    return Err("parent path components must be directories".to_string());
                }
            }
        }
    }
    Ok(())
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

/// Create or verify a SQLite database path with private `0600` file and `0700` dir permissions.
pub fn prepare_private_database_path(path: &str) -> Result<String, String> {
    if path == ":memory:" {
        return Ok(path.to_string());
    }
    let absolute = absolutize(Path::new(path))?;
    let parent = absolute
        .parent()
        .ok_or_else(|| "SQLite database path has no parent directory".to_string())?;
    reject_symlink_components(parent)?;

    let mut builder = DirBuilder::new();
    builder.recursive(true).mode(PRIVATE_DIR_MODE);
    builder
        .create(parent)
        .map_err(|e| format!("could not create SQLite database directory: {e}"))?;
    reject_symlink_components(parent)?;

    match fs::symlink_metadata(&absolute) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("could not inspect SQLite database: {e}")),
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_symlink() {
                return Err("SQLite database paths must not be symlinks".to_string());
            }
            if !ft.is_file() || ft.is_fifo() || ft.is_socket() {
                return Err("SQLite database path must be a regular file".to_string());
            }
        }
    }

    let c_path = CString::new(absolute.as_os_str().as_bytes())
        .map_err(|_| "SQLite database path contains NUL byte".to_string())?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW,
            PRIVATE_DB_MODE,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("could not prepare SQLite database: {err}"));
    }

    let check = (|| {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("could not stat SQLite database: {err}"));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err("SQLite database path must be a regular file".to_string());
        }
        if unsafe { libc::fchmod(fd, PRIVATE_DB_MODE) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("could not set SQLite database permissions: {err}"));
        }
        Ok(())
    })();

    unsafe {
        libc::close(fd);
    }
    check?;

    Ok(absolute.to_string_lossy().into_owned())
}

struct DbInner {
    conn: Option<Connection>,
    writes_since_prune: usize,
    prune_every: usize,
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
        let prepared = prepare_private_database_path(db_path)?;
        let conn = if prepared == ":memory:" {
            Connection::open_in_memory()
        } else {
            Connection::open(&prepared)
        }
        .map_err(|e| format!("could not open SQLite database: {e}"))?;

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

        let prune_every = (max_rows / 10).clamp(1, 1000);
        Ok(Self {
            inner: Mutex::new(DbInner {
                conn: Some(conn),
                writes_since_prune: 0,
                prune_every,
                max_rows,
            }),
        })
    }

    pub fn log(&self, cpu: &CpuMetrics, mem: &MemMetrics, net: &NetMetrics) -> Result<(), String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "DB lock poisoned".to_string())?;
        let next_writes = guard.writes_since_prune + 1;
        let should_prune = next_writes >= guard.prune_every;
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

        if should_prune {
            tx.execute(
                "DELETE FROM metrics WHERE rowid NOT IN \
                 (SELECT rowid FROM metrics ORDER BY timestamp DESC, rowid DESC LIMIT ?1)",
                params![max_rows],
            )
            .map_err(|e| format!("SQLite prune failed: {e}"))?;
        }
        tx.commit()
            .map_err(|e| format!("SQLite commit failed: {e}"))?;

        guard.writes_since_prune = if should_prune { 0 } else { next_writes };
        Ok(())
    }

    pub fn close(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.conn.take();
        }
    }
}
