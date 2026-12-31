//! Zero-bloat, hardened HTTP/1.1 + SSE daemon server for Cooler btop.

use flate2::write::GzEncoder;
use flate2::Compression;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::db::{reject_symlink_components, DbLogger, DEFAULT_LOG_RETENTION_ROWS};
use crate::redaction::redact_log_text;
use crate::telemetry::DataCollector;

pub const MIN_INTERVAL: f64 = 0.05;
pub const MAX_INTERVAL: f64 = 3600.0;
pub const DEFAULT_MAX_STREAM_CLIENTS: usize = 32;
pub const DEFAULT_STALE_MULTIPLIER: f64 = 3.0;
pub const MIN_STALE_SNAPSHOT_AGE: f64 = 1.0;
pub const MAX_AUTH_TOKEN_LENGTH: usize = 4096;
pub const AUTH_TOKEN_ENV: &str = "COOLER_BTOP_AUTH_TOKEN";
pub const AUTH_FILE_ENV: &str = "COOLER_BTOP_AUTH_TOKEN_FILE";
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const MAX_REQUEST_LINE_BYTES: usize = 8192;
const MAX_HEADER_LINES: usize = 64;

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

/// Read a UTF-8 auth token from a private, regular file (mode 0600, no symlinks).
pub fn read_auth_token_file(path: &Path) -> Result<String, String> {
    let abs = crate::db::absolutize(path)?;
    if let Some(parent) = abs.parent() {
        reject_symlink_components(parent)?;
    }
    let meta =
        fs::symlink_metadata(&abs).map_err(|e| format!("could not read auth token file: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err("auth token file must not be a symlink".to_string());
    }

    let c_path = CString::new(abs.as_os_str().as_bytes())
        .map_err(|_| "auth token path contains NUL byte".to_string())?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("could not read auth token file: {err}"));
    }

    use std::os::unix::io::FromRawFd;
    let file = unsafe { fs::File::from_raw_fd(fd) };

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("could not read auth token file: {err}"));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err("auth token file must be a regular file".to_string());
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
    pub stale_after: Option<f64>,
    pub heartbeat_interval: Duration,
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
            stale_after: None,
            heartbeat_interval: HEARTBEAT_INTERVAL,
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
    interval: f64,
    stale_after: Duration,
    heartbeat_interval: Duration,
    max_stream_clients: usize,
    auth_token: Option<String>,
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
        self.condvar.notify_all();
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

    pub fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        {
            let mut st = self.ctx.state.lock().unwrap();
            st.stopped = true;
            self.ctx.condvar.notify_all();
        }
        // Wake blocking accept loop if needed.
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

    if !host_is_loopback(&config.host) && auth_token.is_none() {
        return Err("non-loopback daemon binds require --auth-token \
             (or COOLER_BTOP_AUTH_TOKEN/COOLER_BTOP_AUTH_TOKEN_FILE)"
            .to_string());
    }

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

    let bind_addr = format_host_port(&config.host, config.port);
    let listener =
        TcpListener::bind(&bind_addr).map_err(|e| format!("failed to bind {bind_addr}: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to inspect local address: {e}"))?;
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
        interval,
        stale_after: Duration::from_secs_f64(stale_after_secs),
        heartbeat_interval: config.heartbeat_interval,
        max_stream_clients: config.max_stream_clients,
        auth_token,
    });
    let stop_flag = Arc::new(AtomicBool::new(false));

    // Background sampler thread: single collector shared by all HTTP/SSE clients!
    let sampler_ctx = Arc::clone(&ctx);
    let sampler_stop = Arc::clone(&stop_flag);
    let privacy_mode = config.privacy_mode;
    let sampler_db = db_logger.clone();
    let sampler_thread = thread::Builder::new()
        .name("metrics-sampler".to_string())
        .spawn(move || {
            let sleep_dur = Duration::from_secs_f64(interval);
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
                let st = sampler_ctx.state.lock().unwrap();
                if st.stopped {
                    break;
                }
                let _ = sampler_ctx.condvar.wait_timeout(st, sleep_dur);
            }
            if let Some(ref db) = sampler_db {
                db.close();
            }
        })
        .map_err(|e| format!("failed to spawn sampler thread: {e}"))?;

    // Accept loop thread using poll() for instant wakeup (<0.1ms) and zero busy-spin.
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
                        Ok((stream, peer)) => {
                            let conn_ctx = Arc::clone(&accept_ctx);
                            let _ = thread::Builder::new()
                                .name("http-client".to_string())
                                .spawn(move || handle_connection(stream, peer, conn_ctx));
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

fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn handle_connection(stream: TcpStream, peer: SocketAddr, ctx: Arc<ServerContext>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));

    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    // Read request line (bounded).
    let mut request_line = String::new();
    match read_bounded_line(&mut reader, &mut request_line, MAX_REQUEST_LINE_BYTES) {
        Ok(0) | Err(_) => return,
        Ok(_) => {}
    }
    let trimmed_req = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed_req.split_whitespace();
    let Some(method) = parts.next() else {
        write_response(
            &mut writer,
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
            400,
            "Bad Request",
            "application/json",
            b"{\"status\":\"error\",\"message\":\"Invalid request target\"}",
            &[("Cache-Control", "no-store")],
        );
        return;
    };

    // Read headers (bounded).
    let mut headers: HashMap<String, String> = HashMap::new();
    for _ in 0..MAX_HEADER_LINES {
        let mut line = String::new();
        match read_bounded_line(&mut reader, &mut line, MAX_REQUEST_LINE_BYTES) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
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

    let (path, query) = split_target(target);
    eprintln!(
        "[INFO] {} - \"{} {}\"",
        peer.ip(),
        method,
        redact_log_text(target)
    );

    if method == "POST" {
        if !is_authorized(&ctx, &headers, None) {
            write_unauthorized(&mut writer);
            return;
        }
        write_response(
            &mut writer,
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
        write_unauthorized(&mut writer);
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
            let body = if method == "HEAD" {
                &[][..]
            } else {
                INDEX_HTML
            };
            write_response_with_len(
                &mut writer,
                200,
                "OK",
                "text/html; charset=utf-8",
                body,
                INDEX_HTML.len(),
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
                        let body = if method == "HEAD" {
                            &[][..]
                        } else {
                            &compressed[..]
                        };
                        write_response_with_len(
                            &mut writer,
                            200,
                            "OK",
                            "application/json",
                            body,
                            compressed.len(),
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

            let body = if method == "HEAD" {
                &[][..]
            } else {
                &payload[..]
            };
            write_response_with_len(
                &mut writer,
                200,
                "OK",
                "application/json",
                body,
                payload.len(),
                &[("Cache-Control", "no-store"), ("Vary", "Accept-Encoding")],
            );
        }
        "/api/metrics/stream" => {
            handle_sse_stream(&mut writer, &ctx);
        }
        _ => {
            write_response(
                &mut writer,
                404,
                "Not Found",
                "application/json",
                b"{\"status\":\"error\",\"message\":\"Not found\"}",
                &[],
            );
        }
    }
}

fn handle_sse_stream(writer: &mut TcpStream, ctx: &ServerContext) {
    let retry_after = ctx.retry_after_header();
    if !ctx.try_acquire_stream() {
        write_response(
            writer,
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
    if writer.write_all(header_buf.as_bytes()).is_err() || writer.flush().is_err() {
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
        if auth.len() >= 7 && auth[..7].eq_ignore_ascii_case("bearer ") {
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

fn write_unauthorized(writer: &mut TcpStream) {
    write_response(
        writer,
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
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) {
    write_response_with_len(
        writer,
        status,
        reason,
        content_type,
        body,
        body.len(),
        extra_headers,
    );
}

fn write_response_with_len(
    writer: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    content_length: usize,
    extra_headers: &[(&str, &str)],
) {
    let mut header = String::with_capacity(512);
    header.push_str(&format!("HTTP/1.1 {status} {reason}\r\n"));
    header.push_str("Server: cooler-btop\r\n");
    header.push_str(&format!("Content-Type: {content_type}\r\n"));
    header.push_str(&format!("Content-Length: {content_length}\r\n"));
    header.push_str("Connection: close\r\n");
    for &(k, v) in SECURITY_HEADERS {
        header.push_str(&format!("{k}: {v}\r\n"));
    }
    for &(k, v) in extra_headers {
        header.push_str(&format!("{k}: {v}\r\n"));
    }
    header.push_str("\r\n");
    let _ = writer.write_all(header.as_bytes());
    if !body.is_empty() {
        let _ = writer.write_all(body);
    }
    let _ = writer.flush();
}

fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    out: &mut String,
    limit: usize,
) -> std::io::Result<usize> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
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
