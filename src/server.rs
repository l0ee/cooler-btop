//! Zero-bloat, hardened HTTP/1.1 + SSE daemon server for Cooler btop.

use flate2::write::GzEncoder;
use flate2::Compression;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::db::{
    open_anchored_parent_dir, DbLogger, HistoryPoint, DEFAULT_HISTORY_LIMIT,
    DEFAULT_HISTORY_RANGE_SECS, DEFAULT_LOG_RETENTION_ROWS, MAX_HISTORY_LIMIT,
    MAX_HISTORY_RANGE_SECS,
};
use crate::redaction::redact_log_text;
use crate::telemetry::DataCollector;

pub const MIN_INTERVAL: f64 = 0.05;
pub const MAX_INTERVAL: f64 = 3600.0;
pub const DEFAULT_MAX_STREAM_CLIENTS: usize = 32;
pub const DEFAULT_MAX_CONNECTIONS: usize = 128;
pub const DEFAULT_STALE_MULTIPLIER: f64 = 3.0;
pub const MIN_STALE_SNAPSHOT_AGE: f64 = 1.0;
pub const MAX_AUTH_TOKEN_LENGTH: usize = 4096;
pub const AUTH_TOKEN_ENV: &str = "COOLER_BTOP_AUTH_TOKEN";
pub const AUTH_FILE_ENV: &str = "COOLER_BTOP_AUTH_TOKEN_FILE";
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const MAX_REQUEST_LINE_BYTES: usize = 8192;
const MAX_HEADER_LINES: usize = 64;
const MAX_TOTAL_HEADER_BYTES: usize = 32 * 1024;

const INDEX_HTML: &[u8] = include_bytes!("../web/index.html");

const SECURITY_HEADERS: &[(&str, &str)] = &[
    ("X-Content-Type-Options", "nosniff"),
    ("X-Frame-Options", "DENY"),
    ("Referrer-Policy", "no-referrer"),
    (
        "Content-Security-Policy",
        "default-src 'none'; base-uri 'none'; object-src 'none'; \
         connect-src 'self'; script-src 'unsafe-inline'; \
         style-src 'unsafe-inline'; img-src 'self' data:; \
         font-src 'self'; frame-ancestors 'none'; form-action 'none'",
    ),
];

static SIGNAL_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SIGNAL_STOP.store(true, Ordering::SeqCst);
}

/// Constant-time comparison for authentication tokens.
pub fn auth_token_matches(provided: Option<&str>, expected: Option<&str>) -> bool {
    let (Some(p), Some(e)) = (provided, expected) else {
        return false;
    };
    if p.is_empty() || e.is_empty() {
        return false;
    }
    let pb = p.as_bytes();
    let eb = e.as_bytes();
    let max_len = pb.len().max(eb.len());
    let mut diff: u8 = (pb.len() != eb.len()) as u8;
    for i in 0..max_len {
        let a = pb.get(i).copied().unwrap_or(0);
        let b = eb.get(i).copied().unwrap_or(0);
        diff |= a ^ b;
    }
    diff == 0
}

/// Read a UTF-8 auth token from a private, regular file (mode 0600, owned by current user,
/// opened via anchored `openat` with `O_NOFOLLOW` to prevent symlink/TOCTOU attacks).
pub fn read_auth_token_file(path: &Path) -> Result<String, String> {
    let abs = crate::db::absolutize(path)?;
    let parent = abs
        .parent()
        .ok_or_else(|| "auth token file has no parent directory".to_string())?;
    let file_name_os = abs
        .file_name()
        .ok_or_else(|| "auth token file has no file name".to_string())?;
    let file_name = CString::new(file_name_os.as_bytes())
        .map_err(|_| "auth token path contains NUL byte".to_string())?;

    let parent_fd = open_anchored_parent_dir(parent, false)?;
    let fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            file_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ELOOP) => Err("auth token file must not be a symlink".to_string()),
            _ => Err(format!("could not read auth token file: {err}")),
        };
    }

    let file = unsafe { fs::File::from_raw_fd(fd) };

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("could not read auth token file: {err}"));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err("auth token file must be a regular file".to_string());
    }
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err("auth token file must be owned by the current user".to_string());
    }
    let mode = st.st_mode;
    if (mode & libc::S_IRUSR) == 0 || (mode & 0o077) != 0 {
        return Err("auth token file must be owner-readable only (mode 0600)".to_string());
    }

    let mut raw = Vec::new();
    file.take((MAX_AUTH_TOKEN_LENGTH + 2) as u64)
        .read_to_end(&mut raw)
        .map_err(|e| format!("could not read auth token file: {e}"))?;

    let text = String::from_utf8(raw)
        .map_err(|_| "auth token file must contain UTF-8 text".to_string())?;
    let token = text.trim().to_string();
    if token.is_empty() || token.len() > MAX_AUTH_TOKEN_LENGTH {
        return Err(format!(
            "auth token must contain 1-{MAX_AUTH_TOKEN_LENGTH} characters"
        ));
    }
    Ok(token)
}

/// Resolve CLI, file, and environment auth token sources.
pub fn resolve_auth_token(
    explicit: Option<String>,
    file_path: Option<&Path>,
) -> Result<Option<String>, String> {
    if let Some(tok) = explicit {
        let trimmed = tok.trim().to_string();
        if trimmed.is_empty() || trimmed.len() > MAX_AUTH_TOKEN_LENGTH {
            return Err(format!(
                "auth_token must contain 1-{MAX_AUTH_TOKEN_LENGTH} characters"
            ));
        }
        return Ok(Some(trimmed));
    }
    if let Some(fp) = file_path {
        return read_auth_token_file(fp).map(Some);
    }
    if let Ok(env_tok) = std::env::var(AUTH_TOKEN_ENV) {
        let trimmed = env_tok.trim().to_string();
        if trimmed.is_empty() || trimmed.len() > MAX_AUTH_TOKEN_LENGTH {
            return Err(format!(
                "auth_token must contain 1-{MAX_AUTH_TOKEN_LENGTH} characters"
            ));
        }
        return Ok(Some(trimmed));
    }
    if let Ok(env_file) = std::env::var(AUTH_FILE_ENV) {
        if !env_file.is_empty() {
            return read_auth_token_file(Path::new(&env_file)).map(Some);
        }
    }
    Ok(None)
}

/// Return true only when `host` resolves entirely to loopback addresses.
pub fn host_is_loopback(host: &str) -> bool {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    let Ok(addrs) = (trimmed, 0u16).to_socket_addrs() else {
        return false;
    };
    let ips: Vec<IpAddr> = addrs.map(|a| a.ip()).collect();
    !ips.is_empty() && ips.iter().all(IpAddr::is_loopback)
}

/// Return whether `Accept-Encoding` permits gzip compression (respecting `q=0`).
pub fn accepts_gzip(accept_encoding: &str) -> bool {
    let mut explicit_gzip: Option<f64> = None;
    let mut wildcard: Option<f64> = None;

    for item in accept_encoding.split(',') {
        let mut parts = item.split(';');
        let encoding = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        if encoding.is_empty() {
            continue;
        }
        let mut quality = 1.0f64;
        let mut invalid = false;
        for param in parts {
            let trimmed = param.trim();
            if let Some((name, val)) = trimmed.split_once('=') {
                if name.trim().eq_ignore_ascii_case("q") {
                    match val.trim().parse::<f64>() {
                        Ok(q) if q.is_finite() && (0.0..=1.0).contains(&q) => quality = q,
                        _ => {
                            invalid = true;
                            break;
                        }
                    }
                }
            } else if trimmed.eq_ignore_ascii_case("q") {
                invalid = true;
                break;
            }
        }
        if encoding == "gzip" {
            let q = if invalid { 0.0 } else { quality };
            explicit_gzip = Some(match explicit_gzip {
                Some(prev) => prev.min(q),
                None => q,
            });
        } else if encoding == "*" && !invalid {
            wildcard = Some(match wildcard {
                Some(prev) => prev.min(quality),
                None => quality,
            });
        }
    }

    if let Some(q) = explicit_gzip {
        return q > 0.0;
    }
    wildcard.map(|q| q > 0.0).unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub interval: f64,
    pub auth_token: Option<String>,
    pub privacy_mode: bool,
    pub db_path: Option<String>,
    pub log_retention: usize,
    pub max_stream_clients: usize,
    pub max_connections: usize,
    pub stale_after: Option<f64>,
    pub heartbeat_interval: Duration,
    pub header_timeout: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8080,
            interval: 1.0,
            auth_token: None,
            privacy_mode: false,
            db_path: None,
            log_retention: DEFAULT_LOG_RETENTION_ROWS,
            max_stream_clients: DEFAULT_MAX_STREAM_CLIENTS,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            stale_after: None,
            heartbeat_interval: HEARTBEAT_INTERVAL,
            header_timeout: SOCKET_TIMEOUT,
        }
    }
}

struct SharedState {
    snapshot: Option<Arc<Vec<u8>>>,
    snapshot_at: Option<Instant>,
    version: u64,
    stream_clients: usize,
    stopped: bool,
}

struct ServerContext {
    state: Mutex<SharedState>,
    condvar: Condvar,
    active_connections: AtomicUsize,
    max_connections: usize,
    interval: f64,
    stale_after: Duration,
    heartbeat_interval: Duration,
    header_timeout: Duration,
    max_stream_clients: usize,
    auth_token: Option<String>,
    db_logger: Option<Arc<DbLogger>>,
}

impl ServerContext {
    fn retry_after_header(&self) -> String {
        (self.interval.ceil() as u64).max(1).to_string()
    }

    fn is_fresh_locked(&self, st: &SharedState, now: Instant) -> bool {
        match (&st.snapshot, st.snapshot_at) {
            (Some(_), Some(at)) => now.saturating_duration_since(at) <= self.stale_after,
            _ => false,
        }
    }

    fn try_acquire_connection(&self) -> bool {
        let mut cur = self.active_connections.load(Ordering::Relaxed);
        loop {
            if cur >= self.max_connections {
                return false;
            }
            match self.active_connections.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    fn release_connection(&self) {
        self.active_connections.fetch_sub(1, Ordering::AcqRel);
    }

    fn try_acquire_stream(&self) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.stopped || st.stream_clients >= self.max_stream_clients {
            return false;
        }
        st.stream_clients += 1;
        true
    }

    fn release_stream(&self) {
        let mut st = self.state.lock().unwrap();
        st.stream_clients = st.stream_clients.saturating_sub(1);
    }
}

pub struct RunningServer {
    local_addr: SocketAddr,
    ctx: Arc<ServerContext>,
    stop_flag: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    sampler_thread: Option<JoinHandle<()>>,
}

impl RunningServer {
    pub fn addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Test helper: force the current snapshot timestamp into the past so staleness paths
    /// can be exercised deterministically.
    pub fn expire_snapshot_for_test(&self) {
        let mut st = self.ctx.state.lock().unwrap();
        st.snapshot_at = Instant::now().checked_sub(self.ctx.stale_after + Duration::from_secs(1));
        self.ctx.condvar.notify_all();
    }

    pub fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        {
            let mut st = self.ctx.state.lock().unwrap();
            st.stopped = true;
            self.ctx.condvar.notify_all();
        }
        let _ = TcpStream::connect_timeout(&self.local_addr, Duration::from_millis(200));
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.sampler_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn resolve_and_validate_bind_addrs(
    host: &str,
    port: u16,
    has_auth_token: bool,
) -> Result<Vec<SocketAddr>, String> {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.is_empty() {
        return Err("bind host must not be empty".to_string());
    }
    let addrs: Vec<SocketAddr> = if let Ok(ip) = trimmed.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        (trimmed, port)
            .to_socket_addrs()
            .map_err(|e| format!("failed to resolve bind host {host}: {e}"))?
            .collect()
    };
    if addrs.is_empty() {
        return Err(format!("bind host {host} resolved to no addresses"));
    }
    if !has_auth_token && !addrs.iter().all(|a| a.ip().is_loopback()) {
        return Err("non-loopback daemon binds require --auth-token \
             (or COOLER_BTOP_AUTH_TOKEN/COOLER_BTOP_AUTH_TOKEN_FILE)"
            .to_string());
    }
    Ok(addrs)
}

pub fn start_server(
    config: ServerConfig,
    mut collector: DataCollector,
) -> Result<RunningServer, String> {
    if !config.interval.is_finite() || config.interval <= 0.0 {
        return Err("interval must be a positive, finite number".to_string());
    }
    let interval = config.interval.clamp(MIN_INTERVAL, MAX_INTERVAL);

    if config.max_stream_clients == 0 {
        return Err("max_stream_clients must be a positive integer".to_string());
    }
    if config.max_connections == 0 {
        return Err("max_connections must be a positive integer".to_string());
    }

    let auth_token = match config.auth_token {
        Some(t) => {
            let trimmed = t.trim().to_string();
            if trimmed.is_empty() || trimmed.len() > MAX_AUTH_TOKEN_LENGTH {
                return Err(format!(
                    "auth_token must contain 1-{MAX_AUTH_TOKEN_LENGTH} characters"
                ));
            }
            Some(trimmed)
        }
        None => None,
    };

    // Resolve once, validate loopback against resolved addresses, and bind one of those exact addresses.
    let resolved_addrs =
        resolve_and_validate_bind_addrs(&config.host, config.port, auth_token.is_some())?;

    let stale_after_secs = config
        .stale_after
        .unwrap_or_else(|| (interval * DEFAULT_STALE_MULTIPLIER).max(MIN_STALE_SNAPSHOT_AGE));
    if !stale_after_secs.is_finite() || stale_after_secs <= 0.0 {
        return Err("stale_after must be a positive, finite number".to_string());
    }

    let db_logger = match config.db_path {
        Some(ref path) => Some(Arc::new(DbLogger::open(path, config.log_retention)?)),
        None => None,
    };

    let listener = TcpListener::bind(&resolved_addrs[..])
        .map_err(|e| format!("failed to bind {}:{}: {e}", config.host, config.port))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to inspect local address: {e}"))?;
    if auth_token.is_none() && !local_addr.ip().is_loopback() {
        return Err("non-loopback daemon binds require --auth-token \
             (or COOLER_BTOP_AUTH_TOKEN/COOLER_BTOP_AUTH_TOKEN_FILE)"
            .to_string());
    }
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed to configure listener: {e}"))?;

    let ctx = Arc::new(ServerContext {
        state: Mutex::new(SharedState {
            snapshot: None,
            snapshot_at: None,
            version: 0,
            stream_clients: 0,
            stopped: false,
        }),
        condvar: Condvar::new(),
        active_connections: AtomicUsize::new(0),
        max_connections: config.max_connections,
        interval,
        stale_after: Duration::from_secs_f64(stale_after_secs),
        heartbeat_interval: config.heartbeat_interval,
        header_timeout: config.header_timeout,
        max_stream_clients: config.max_stream_clients,
        auth_token,
        db_logger: db_logger.clone(),
    });
    let stop_flag = Arc::new(AtomicBool::new(false));

    // Background sampler thread waiting on a monotonic deadline (never woken early by SSE disconnects).
    let sampler_ctx = Arc::clone(&ctx);
    let sampler_stop = Arc::clone(&stop_flag);
    let privacy_mode = config.privacy_mode;
    let sampler_db = db_logger.clone();
    let sampler_thread = thread::Builder::new()
        .name("metrics-sampler".to_string())
        .spawn(move || {
            let sleep_dur = Duration::from_secs_f64(interval);
            let mut next_tick = Instant::now();
            while !sampler_stop.load(Ordering::SeqCst) {
                let snap = collector.sample_snapshot(interval, Some(50), privacy_mode);
                match serde_json::to_vec(&snap) {
                    Ok(bytes) => {
                        let payload = Arc::new(bytes);
                        {
                            let mut st = sampler_ctx.state.lock().unwrap();
                            if st.stopped {
                                break;
                            }
                            st.snapshot = Some(payload);
                            st.snapshot_at = Some(Instant::now());
                            st.version = st.version.wrapping_add(1).max(1);
                            sampler_ctx.condvar.notify_all();
                        }
                        if let Some(ref db) = sampler_db {
                            if let Err(err) = db.log(&snap.cpu, &snap.mem, &snap.net) {
                                eprintln!("[ERROR] Failed to log metrics to SQLite: {err}");
                            }
                        }
                    }
                    Err(err) => {
                        eprintln!("[ERROR] Failed to serialize metrics: {err}");
                        let mut st = sampler_ctx.state.lock().unwrap();
                        st.snapshot = None;
                        st.snapshot_at = None;
                        sampler_ctx.condvar.notify_all();
                    }
                }
                next_tick += sleep_dur;
                let now = Instant::now();
                if next_tick < now {
                    next_tick = now + sleep_dur;
                }
                let mut st = sampler_ctx.state.lock().unwrap();
                while !st.stopped {
                    let remaining = next_tick.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (new_st, _) = sampler_ctx.condvar.wait_timeout(st, remaining).unwrap();
                    st = new_st;
                }
                if st.stopped {
                    break;
                }
            }
            if let Some(ref db) = sampler_db {
                db.close();
            }
        })
        .map_err(|e| format!("failed to spawn sampler thread: {e}"))?;

    // Accept loop thread using poll() + bounded worker admission control.
    let accept_ctx = Arc::clone(&ctx);
    let accept_stop = Arc::clone(&stop_flag);
    let accept_thread = thread::Builder::new()
        .name("metrics-accept".to_string())
        .spawn(move || {
            let listener_fd = listener.as_raw_fd();
            while !accept_stop.load(Ordering::SeqCst) {
                let mut pfd = libc::pollfd {
                    fd: listener_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
                if ready <= 0 {
                    continue;
                }
                loop {
                    match listener.accept() {
                        Ok((mut stream, peer)) => {
                            if !accept_ctx.try_acquire_connection() {
                                let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                                let retry = accept_ctx.retry_after_header();
                                write_response(
                                    &mut stream,
                                    "GET",
                                    503,
                                    "Service Unavailable",
                                    "application/json",
                                    b"{\"status\":\"error\",\"message\":\"Too many active connections\"}",
                                    &[("Cache-Control", "no-store"), ("Retry-After", &retry)],
                                );
                                continue;
                            }
                            let conn_ctx = Arc::clone(&accept_ctx);
                            if thread::Builder::new()
                                .name("http-client".to_string())
                                .spawn(move || handle_connection(stream, peer, conn_ctx))
                                .is_err()
                            {
                                accept_ctx.release_connection();
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            if accept_stop.load(Ordering::SeqCst) {
                                return;
                            }
                            break;
                        }
                    }
                }
            }
        })
        .map_err(|e| format!("failed to spawn accept thread: {e}"))?;

    Ok(RunningServer {
        local_addr,
        ctx,
        stop_flag,
        accept_thread: Some(accept_thread),
        sampler_thread: Some(sampler_thread),
    })
}

/// Run the daemon in the foreground until `SIGINT`/`SIGTERM` is received.
pub fn run_server_blocking(config: ServerConfig) -> i32 {
    SIGNAL_STOP.store(false, Ordering::SeqCst);
    install_signal_handlers();

    let host_display = config.host.clone();
    let port_display = config.port;
    let db_display = config.db_path.clone();

    let collector = DataCollector::new();
    let mut server = match start_server(config, collector) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Cooler btop daemon could not start.\n{err}");
            eprintln!("Check the bind address, port, permissions, and interval, then retry.");
            eprintln!("Report reproducible failures at https://github.com/l0ee/cooler-btop/issues");
            return 1;
        }
    };

    eprintln!(
        "[INFO] Server started on http://{}:{port_display}",
        if host_display.contains(':') && !host_display.starts_with('[') {
            format!("[{host_display}]")
        } else {
            host_display
        }
    );
    if let Some(ref db) = db_display {
        eprintln!("[INFO] Logging metrics to {db}");
    }

    while !SIGNAL_STOP.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(100));
    }
    eprintln!("[INFO] Shutting down daemon...");
    server.shutdown();
    eprintln!("[INFO] Server shutdown complete.");
    0
}

fn install_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_shutdown_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

fn handle_connection(stream: TcpStream, peer: SocketAddr, ctx: Arc<ServerContext>) {
    struct ConnGuard(Arc<ServerContext>);
    impl Drop for ConnGuard {
        fn drop(&mut self) {
            self.0.release_connection();
        }
    }
    let _conn_guard = ConnGuard(Arc::clone(&ctx));

    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));

    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let header_deadline = Instant::now() + ctx.header_timeout;
    let mut total_header_bytes = 0usize;

    // Read request line (bounded by size and total absolute header deadline).
    let mut request_line = String::new();
    match read_bounded_line(
        &mut reader,
        &mut request_line,
        MAX_REQUEST_LINE_BYTES,
        header_deadline,
    ) {
        Ok(0) => return,
        Ok(n) => total_header_bytes += n,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            write_response(
                &mut writer,
                "GET",
                431,
                "Request Header Fields Too Large",
                "application/json",
                b"{\"status\":\"error\",\"message\":\"Request line too long\"}",
                &[("Cache-Control", "no-store")],
            );
            return;
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            write_response(
                &mut writer,
                "GET",
                408,
                "Request Timeout",
                "application/json",
                b"{\"status\":\"error\",\"message\":\"Request header timeout\"}",
                &[("Cache-Control", "no-store")],
            );
            return;
        }
        Err(_) => return,
    }
    let trimmed_req = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed_req.split_whitespace();
    let Some(method) = parts.next() else {
        write_response(
            &mut writer,
            "GET",
            400,
            "Bad Request",
            "application/json",
            b"{\"status\":\"error\",\"message\":\"Invalid request target\"}",
            &[("Cache-Control", "no-store")],
        );
        return;
    };
    let Some(target) = parts.next() else {
        write_response(
            &mut writer,
            method,
            400,
            "Bad Request",
            "application/json",
            b"{\"status\":\"error\",\"message\":\"Invalid request target\"}",
            &[("Cache-Control", "no-store")],
        );
        return;
    };

    // Read headers with strict total deadline, line count cap, aggregate size cap,
    // and mandatory blank-line terminator.
    let mut headers: HashMap<String, String> = HashMap::new();
    let mut saw_end_of_headers = false;
    for _ in 0..=MAX_HEADER_LINES {
        let mut line = String::new();
        match read_bounded_line(
            &mut reader,
            &mut line,
            MAX_REQUEST_LINE_BYTES,
            header_deadline,
        ) {
            Ok(0) => return,
            Ok(n) => {
                total_header_bytes = total_header_bytes.saturating_add(n);
                if total_header_bytes > MAX_TOTAL_HEADER_BYTES {
                    write_response(
                        &mut writer,
                        method,
                        431,
                        "Request Header Fields Too Large",
                        "application/json",
                        b"{\"status\":\"error\",\"message\":\"Request headers too large\"}",
                        &[("Cache-Control", "no-store")],
                    );
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                write_response(
                    &mut writer,
                    method,
                    431,
                    "Request Header Fields Too Large",
                    "application/json",
                    b"{\"status\":\"error\",\"message\":\"Request header line too long\"}",
                    &[("Cache-Control", "no-store")],
                );
                return;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                write_response(
                    &mut writer,
                    method,
                    408,
                    "Request Timeout",
                    "application/json",
                    b"{\"status\":\"error\",\"message\":\"Request header timeout\"}",
                    &[("Cache-Control", "no-store")],
                );
                return;
            }
            Err(_) => return,
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            saw_end_of_headers = true;
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            headers
                .entry(key)
                .and_modify(|existing| {
                    existing.push_str(", ");
                    existing.push_str(&val);
                })
                .or_insert(val);
        }
    }

    if !saw_end_of_headers {
        write_response(
            &mut writer,
            method,
            431,
            "Request Header Fields Too Large",
            "application/json",
            b"{\"status\":\"error\",\"message\":\"Too many request headers\"}",
            &[("Cache-Control", "no-store")],
        );
        return;
    }

    let (path, query) = split_target(target);
    eprintln!(
        "[INFO] {} - \"{} {}\"",
        peer.ip(),
        method,
        redact_log_text(target)
    );

    if method == "POST" {
        if !is_authorized(&ctx, &headers, None) {
            write_unauthorized(&mut writer, method);
            return;
        }
        write_response(
            &mut writer,
            method,
            404,
            "Not Found",
            "application/json",
            b"{\"status\":\"error\",\"message\":\"Not found\"}",
            &[],
        );
        return;
    }

    if method != "GET" && method != "HEAD" {
        write_response(
            &mut writer,
            method,
            405,
            "Method Not Allowed",
            "application/json",
            b"{\"status\":\"error\",\"message\":\"Method not allowed\"}",
            &[("Allow", "GET, HEAD")],
        );
        return;
    }

    let allow_query = path == "/";
    let query_token = query.and_then(extract_query_token);
    if !is_authorized(
        &ctx,
        &headers,
        if allow_query {
            query_token.as_deref()
        } else {
            None
        },
    ) {
        write_unauthorized(&mut writer, method);
        return;
    }

    match path {
        "/" => {
            let mut extra: Vec<(&str, String)> = vec![("Cache-Control", "no-store".to_string())];
            if let Some(ref qt) = query_token {
                if auth_token_matches(Some(qt.as_str()), ctx.auth_token.as_deref()) {
                    extra.push((
                        "Set-Cookie",
                        format!(
                            "cooler_btop_token={}; Path=/; HttpOnly; SameSite=Strict",
                            percent_encode(qt)
                        ),
                    ));
                }
            }
            let extra_refs: Vec<(&str, &str)> =
                extra.iter().map(|(k, v)| (*k, v.as_str())).collect();
            write_response(
                &mut writer,
                method,
                200,
                "OK",
                "text/html; charset=utf-8",
                INDEX_HTML,
                &extra_refs,
            );
        }
        "/api/metrics" => {
            let snap_opt = {
                let st = ctx.state.lock().unwrap();
                if !st.stopped && ctx.is_fresh_locked(&st, Instant::now()) {
                    st.snapshot.clone()
                } else {
                    None
                }
            };
            let retry_after = ctx.retry_after_header();
            let Some(payload) = snap_opt else {
                write_response(
                    &mut writer,
                    method,
                    503,
                    "Service Unavailable",
                    "application/json",
                    b"{\"status\":\"error\",\"message\":\"Metrics are unavailable\"}",
                    &[
                        ("Cache-Control", "no-store"),
                        ("Vary", "Accept-Encoding"),
                        ("Retry-After", &retry_after),
                    ],
                );
                return;
            };

            let accept_enc = headers
                .get("accept-encoding")
                .map(String::as_str)
                .unwrap_or("");
            if accepts_gzip(accept_enc) {
                let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
                if encoder.write_all(&payload).is_ok() {
                    if let Ok(compressed) = encoder.finish() {
                        write_response(
                            &mut writer,
                            method,
                            200,
                            "OK",
                            "application/json",
                            &compressed,
                            &[
                                ("Cache-Control", "no-store"),
                                ("Vary", "Accept-Encoding"),
                                ("Content-Encoding", "gzip"),
                            ],
                        );
                        return;
                    }
                }
            }

            write_response(
                &mut writer,
                method,
                200,
                "OK",
                "application/json",
                &payload,
                &[("Cache-Control", "no-store"), ("Vary", "Accept-Encoding")],
            );
        }
        "/api/history" => {
            handle_history_request(&mut writer, method, query, &headers, &ctx);
        }
        "/api/metrics/stream" => {
            if method == "HEAD" {
                let retry_after = ctx.retry_after_header();
                write_sse_headers(&mut writer, &retry_after);
                return;
            }
            handle_sse_stream(&mut writer, &ctx);
        }
        _ => {
            write_response(
                &mut writer,
                method,
                404,
                "Not Found",
                "application/json",
                b"{\"status\":\"error\",\"message\":\"Not found\"}",
                &[],
            );
        }
    }
}

#[derive(serde::Serialize)]
struct HistoryResponse {
    range_secs: u64,
    limit: usize,
    points: Vec<HistoryPoint>,
}

fn parse_history_params(query: Option<&str>) -> Result<(u64, usize), &'static str> {
    let mut range_secs = DEFAULT_HISTORY_RANGE_SECS;
    let mut limit = DEFAULT_HISTORY_LIMIT;
    let Some(q) = query else {
        return Ok((range_secs, limit));
    };
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "range" | "since" => {
                let parsed = v
                    .parse::<u64>()
                    .map_err(|_| "range must be a positive integer in seconds")?;
                if parsed == 0 || parsed > MAX_HISTORY_RANGE_SECS {
                    return Err("range must be between 1 and 604800 seconds");
                }
                range_secs = parsed;
            }
            "limit" => {
                let parsed = v
                    .parse::<usize>()
                    .map_err(|_| "limit must be a positive integer")?;
                if parsed == 0 || parsed > MAX_HISTORY_LIMIT {
                    return Err("limit must be between 1 and 2000");
                }
                limit = parsed;
            }
            _ => {}
        }
    }
    Ok((range_secs, limit))
}

fn handle_history_request(
    writer: &mut TcpStream,
    method: &str,
    query: Option<&str>,
    headers: &HashMap<String, String>,
    ctx: &ServerContext,
) {
    let Some(ref db) = ctx.db_logger else {
        write_response(
            writer,
            method,
            404,
            "Not Found",
            "application/json",
            b"{\"status\":\"error\",\"message\":\"Historical metrics logging is not enabled\"}",
            &[("Cache-Control", "no-store")],
        );
        return;
    };

    let (range_secs, limit) = match parse_history_params(query) {
        Ok(params) => params,
        Err(msg) => {
            let body = serde_json::json!({"status": "error", "message": msg}).to_string();
            write_response(
                writer,
                method,
                400,
                "Bad Request",
                "application/json",
                body.as_bytes(),
                &[("Cache-Control", "no-store")],
            );
            return;
        }
    };

    let points = match db.query_history(range_secs, limit) {
        Ok(pts) => pts,
        Err(_) => {
            write_response(
                writer,
                method,
                503,
                "Service Unavailable",
                "application/json",
                b"{\"status\":\"error\",\"message\":\"Historical metrics are unavailable\"}",
                &[("Cache-Control", "no-store")],
            );
            return;
        }
    };

    let Ok(payload) = serde_json::to_vec(&HistoryResponse {
        range_secs,
        limit,
        points,
    }) else {
        write_response(
            writer,
            method,
            500,
            "Internal Server Error",
            "application/json",
            b"{\"status\":\"error\",\"message\":\"Failed to serialize history\"}",
            &[("Cache-Control", "no-store")],
        );
        return;
    };

    let accept_enc = headers
        .get("accept-encoding")
        .map(String::as_str)
        .unwrap_or("");
    if accepts_gzip(accept_enc) {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        if encoder.write_all(&payload).is_ok() {
            if let Ok(compressed) = encoder.finish() {
                write_response(
                    writer,
                    method,
                    200,
                    "OK",
                    "application/json",
                    &compressed,
                    &[
                        ("Cache-Control", "no-store"),
                        ("Vary", "Accept-Encoding"),
                        ("Content-Encoding", "gzip"),
                    ],
                );
                return;
            }
        }
    }

    write_response(
        writer,
        method,
        200,
        "OK",
        "application/json",
        &payload,
        &[("Cache-Control", "no-store"), ("Vary", "Accept-Encoding")],
    );
}

fn write_sse_headers(writer: &mut TcpStream, retry_after: &str) -> bool {
    let mut header_buf = String::with_capacity(512);
    header_buf.push_str("HTTP/1.1 200 OK\r\n");
    header_buf.push_str("Server: cooler-btop\r\n");
    header_buf.push_str("Content-Type: text/event-stream\r\n");
    header_buf.push_str("Cache-Control: no-store\r\n");
    header_buf.push_str("Connection: close\r\n");
    header_buf.push_str("X-Accel-Buffering: no\r\n");
    header_buf.push_str(&format!("Retry-After: {retry_after}\r\n"));
    for &(name, value) in SECURITY_HEADERS {
        header_buf.push_str(&format!("{name}: {value}\r\n"));
    }
    header_buf.push_str("\r\n");
    writer.write_all(header_buf.as_bytes()).is_ok() && writer.flush().is_ok()
}

fn handle_sse_stream(writer: &mut TcpStream, ctx: &ServerContext) {
    let retry_after = ctx.retry_after_header();
    if !ctx.try_acquire_stream() {
        write_response(
            writer,
            "GET",
            503,
            "Service Unavailable",
            "application/json",
            b"{\"status\":\"error\",\"message\":\"Too many metric streams\"}",
            &[("Cache-Control", "no-store"), ("Retry-After", &retry_after)],
        );
        return;
    }

    struct StreamGuard<'a>(&'a ServerContext);
    impl Drop for StreamGuard<'_> {
        fn drop(&mut self) {
            self.0.release_stream();
        }
    }
    let _guard = StreamGuard(ctx);

    if !write_sse_headers(writer, &retry_after) {
        return;
    }

    let mut version: u64 = 0;
    let mut stale_deadline = Instant::now() + ctx.stale_after;

    loop {
        let (stale, payload, next_version) = {
            let mut st = ctx.state.lock().unwrap();
            if st.stopped {
                break;
            }
            let now = Instant::now();
            if let Some(at) = st.snapshot_at {
                stale_deadline = at + ctx.stale_after;
            }
            let fresh = ctx.is_fresh_locked(&st, now);

            if !fresh && now >= stale_deadline {
                (true, None, version)
            } else if fresh && st.version != version {
                (false, st.snapshot.clone(), st.version)
            } else {
                let remaining = stale_deadline.saturating_duration_since(now);
                let wait_timeout = ctx.heartbeat_interval.min(remaining);
                let (new_st, _) = ctx
                    .condvar
                    .wait_timeout_while(st, wait_timeout, |s| {
                        !s.stopped
                            && !(ctx.is_fresh_locked(s, Instant::now()) && s.version != version)
                    })
                    .unwrap();
                st = new_st;
                if st.stopped {
                    break;
                }
                let now2 = Instant::now();
                if let Some(at) = st.snapshot_at {
                    stale_deadline = at + ctx.stale_after;
                }
                let fresh2 = ctx.is_fresh_locked(&st, now2);
                if !fresh2 && now2 >= stale_deadline {
                    (true, None, version)
                } else if fresh2 && st.version != version {
                    (false, st.snapshot.clone(), st.version)
                } else {
                    (false, None, version)
                }
            }
        };

        if stale {
            let _ = writer.write_all(
                b"event: stale\nretry: 1000\ndata: {\"status\":\"error\",\"message\":\"Metrics snapshot is stale\"}\n\n",
            );
            let _ = writer.flush();
            break;
        }
        if let Some(bytes) = payload {
            if writer.write_all(b"data: ").is_err()
                || writer.write_all(&bytes).is_err()
                || writer.write_all(b"\n\n").is_err()
                || writer.flush().is_err()
            {
                break;
            }
            version = next_version;
        } else if writer.write_all(b": heartbeat\n\n").is_err() || writer.flush().is_err() {
            break;
        }
    }
}

fn is_authorized(
    ctx: &ServerContext,
    headers: &HashMap<String, String>,
    query_token: Option<&str>,
) -> bool {
    let Some(expected) = ctx.auth_token.as_deref() else {
        return true;
    };
    let mut provided: Option<String> = None;

    if let Some(auth) = headers.get("authorization") {
        if auth
            .as_bytes()
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer "))
        {
            // Safe because prefix `b"bearer "` is 7 ASCII bytes.
            let tok = auth[7..].trim();
            if !tok.is_empty() {
                provided = Some(tok.to_string());
            }
        }
    }
    if provided.is_none() {
        if let Some(hdr) = headers.get("x-cooler-btop-token") {
            if !hdr.is_empty() {
                provided = Some(hdr.clone());
            }
        }
    }
    if provided.is_none() {
        if let Some(qt) = query_token {
            provided = Some(qt.to_string());
        }
    }
    if provided.is_none() {
        if let Some(cookie) = headers.get("cookie") {
            provided = extract_cookie_token(cookie);
        }
    }

    auth_token_matches(provided.as_deref(), Some(expected))
}

fn write_unauthorized(writer: &mut TcpStream, method: &str) {
    write_response(
        writer,
        method,
        401,
        "Unauthorized",
        "application/json",
        b"{\"status\":\"error\",\"message\":\"Authentication required\"}",
        &[
            ("Cache-Control", "no-store"),
            ("WWW-Authenticate", "Bearer"),
        ],
    );
}

fn write_response(
    writer: &mut TcpStream,
    method: &str,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) {
    let send_body = if method == "HEAD" { &[][..] } else { body };
    let mut header = String::with_capacity(512);
    header.push_str(&format!("HTTP/1.1 {status} {reason}\r\n"));
    header.push_str("Server: cooler-btop\r\n");
    header.push_str(&format!("Content-Type: {content_type}\r\n"));
    header.push_str(&format!("Content-Length: {}\r\n", body.len()));
    header.push_str("Connection: close\r\n");
    for &(k, v) in SECURITY_HEADERS {
        header.push_str(&format!("{k}: {v}\r\n"));
    }
    for &(k, v) in extra_headers {
        header.push_str(&format!("{k}: {v}\r\n"));
    }
    header.push_str("\r\n");
    let _ = writer.write_all(header.as_bytes());
    if !send_body.is_empty() {
        let _ = writer.write_all(send_body);
    }
    let _ = writer.flush();
}

fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    out: &mut String,
    limit: usize,
    deadline: Instant,
) -> std::io::Result<usize> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "header deadline exceeded",
            ));
        };
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "header deadline exceeded",
            ));
        }
        let _ = reader.get_ref().set_read_timeout(Some(remaining));
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "header line too long",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            total += take;
            break;
        }
        let len = available.len();
        if total + len > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "header line too long",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
    *out = String::from_utf8_lossy(&buf).into_owned();
    Ok(total)
}

fn split_target(target: &str) -> (&str, Option<&str>) {
    match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    }
}

fn extract_query_token(query: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "token" && !v.is_empty() {
                return Some(percent_decode(v));
            }
        }
    }
    None
}

fn extract_cookie_token(cookie_header: &str) -> Option<String> {
    for item in cookie_header.split(';') {
        if let Some((k, v)) = item.trim().split_once('=') {
            if k.trim() == "cooler_btop_token" {
                let raw = v.trim().trim_matches('"');
                if !raw.is_empty() {
                    return Some(percent_decode(raw));
                }
            }
        }
    }
    None
}

pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn percent_decode(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(hex_str) = std::str::from_utf8(&b[i + 1..i + 3]) {
                if let Ok(byte) = u8::from_str_radix(hex_str, 16) {
                    out.push(byte);
                    i += 3;
                    continue;
                }
            }
        } else if b[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
