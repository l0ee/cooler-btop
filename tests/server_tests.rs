use cooler_btop::db::DbLogger;
use cooler_btop::server::{
    accepts_gzip, auth_token_matches, host_is_loopback, read_auth_token_file, start_server,
    ServerConfig,
};
use cooler_btop::telemetry::{
    CpuMetrics, DataCollector, MemDetail, MemMetrics, NetMetrics, SwapDetail,
};
use flate2::read::GzDecoder;
use rusqlite::Connection;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::time::Duration;
use tempfile::TempDir;

fn http_request(addr: SocketAddr, raw_req: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream.write_all(raw_req.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let pos = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response should contain header separator");
    let headers = String::from_utf8_lossy(&raw[..pos]).into_owned();
    let status = headers
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    (status, headers, raw[pos + 4..].to_vec())
}

fn wait_for_ready(addr: SocketAddr, auth_header: Option<&str>) {
    for _ in 0..50 {
        let mut req = String::from("GET /api/metrics HTTP/1.1\r\nHost: localhost\r\n");
        if let Some(h) = auth_header {
            req.push_str(h);
            req.push_str("\r\n");
        }
        req.push_str("Connection: close\r\n\r\n");
        let (status, _, _) = http_request(addr, &req);
        if status == 200 {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("server did not become ready with a fresh snapshot");
}

#[test]
fn security_helpers_behavior() {
    assert!(auth_token_matches(
        Some("secret-token"),
        Some("secret-token")
    ));
    assert!(!auth_token_matches(
        Some("secret-token"),
        Some("secret-tokeN")
    ));
    assert!(!auth_token_matches(Some(""), Some("")));

    assert!(host_is_loopback("127.0.0.1"));
    assert!(host_is_loopback("::1"));
    assert!(!host_is_loopback("0.0.0.0"));
    assert!(!host_is_loopback("192.168.1.5"));

    assert!(accepts_gzip("gzip, deflate"));
    assert!(accepts_gzip("br, *;q=0.5"));
    assert!(!accepts_gzip("gzip;q=0, *;q=1"));
    assert!(!accepts_gzip("gzip;q=invalid, *;q=1"));
    assert!(!accepts_gzip("identity"));
}

#[test]
fn rejects_non_loopback_bind_without_auth_token() {
    let cfg = ServerConfig {
        host: "0.0.0.0".to_string(),
        port: 0,
        auth_token: None,
        ..ServerConfig::default()
    };
    let err = start_server(cfg, DataCollector::new())
        .err()
        .expect("non-loopback bind without auth token must fail");
    assert!(err.contains("non-loopback"));
}

#[test]
fn auth_token_file_enforces_mode_0600_and_no_symlinks() {
    let dir = TempDir::new().unwrap();
    let token_path = dir.path().join("token.txt");
    fs::write(&token_path, "  my-secret-token  \n").unwrap();

    // Mode 0644 rejected
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_auth_token_file(&token_path).is_err());

    // Mode 0600 accepted
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        read_auth_token_file(&token_path).unwrap(),
        "my-secret-token"
    );

    // Symlink rejected
    let link_path = dir.path().join("link.txt");
    symlink(&token_path, &link_path).unwrap();
    assert!(read_auth_token_file(&link_path).is_err());
}

#[test]
fn daemon_auth_cookies_gzip_sse_and_privacy_mode() {
    let cfg = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        interval: 0.1,
        auth_token: Some("top-secret-42".to_string()),
        privacy_mode: true,
        max_stream_clients: 1,
        ..ServerConfig::default()
    };
    let mut server = start_server(cfg, DataCollector::new()).unwrap();
    let addr = server.addr();
    wait_for_ready(addr, Some("Authorization: Bearer top-secret-42"));

    // 1. Unauthenticated rejected with 401 + WWW-Authenticate
    let (st, hdrs, _) = http_request(addr, "GET /api/metrics HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(st, 401);
    assert!(hdrs.contains("WWW-Authenticate: Bearer"));
    assert!(hdrs.contains("X-Content-Type-Options: nosniff"));
    assert!(hdrs.contains("Content-Security-Policy:"));

    // 2. Query token REJECTED on API route
    let (st, _, _) = http_request(
        addr,
        "GET /api/metrics?token=top-secret-42 HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st, 401);

    // 3. Query token ACCEPTED on dashboard root and exchanged for HttpOnly SameSite=Strict cookie
    let (st, hdrs, body) = http_request(
        addr,
        "GET /?token=top-secret-42 HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st, 200);
    assert!(hdrs.contains(
        "Set-Cookie: cooler_btop_token=top-secret-42; Path=/; HttpOnly; SameSite=Strict"
    ));
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("cooler-btop"));
    assert!(html.contains("/api/metrics/stream"));

    // 4. Cookie authenticates /api/metrics + gzip works + privacy_mode masks cmdlines
    let (st, hdrs, body) = http_request(
        addr,
        "GET /api/metrics HTTP/1.1\r\nHost: localhost\r\nCookie: cooler_btop_token=top-secret-42\r\nAccept-Encoding: gzip\r\n\r\n",
    );
    assert_eq!(st, 200);
    assert!(hdrs.contains("Content-Encoding: gzip"));
    let mut decoder = GzDecoder::new(&body[..]);
    let mut json_str = String::new();
    decoder.read_to_string(&mut json_str).unwrap();
    let v: serde_json::Value = serde_json::from_str(&json_str).unwrap();
    assert!(v.get("cpu").is_some());
    assert!(v.get("mem").is_some());
    assert!(v.get("sys").is_some());
    for proc_item in v["procs"].as_array().unwrap() {
        assert_eq!(proc_item["cmdline"], proc_item["name"]);
    }

    // 5. POST is read-only (401 unauth, 404 auth)
    let (st, _, _) = http_request(
        addr,
        "POST /api/metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st, 401);
    let (st, _, _) = http_request(
        addr,
        "POST /api/metrics HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret-42\r\n\r\n",
    );
    assert_eq!(st, 404);

    // 6. SSE stream emits valid `data:` frame and enforces max_stream_clients=1
    let mut sse = TcpStream::connect(addr).unwrap();
    sse.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    sse.write_all(
        b"GET /api/metrics/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret-42\r\n\r\n",
    )
    .unwrap();
    let mut buf = [0u8; 4096];
    let n = sse.read(&mut buf).unwrap();
    let chunk = String::from_utf8_lossy(&buf[..n]);
    assert!(chunk.contains("text/event-stream"));

    // Second concurrent stream should receive 503 because max_stream_clients=1
    let (st2, hdrs2, _) = http_request(
        addr,
        "GET /api/metrics/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret-42\r\n\r\n",
    );
    assert_eq!(st2, 503);
    assert!(hdrs2.contains("Retry-After:"));

    drop(sse);
    server.shutdown();
}

#[test]
fn sqlite_logger_enforces_permissions_symlinks_and_retention() {
    let dir = TempDir::new().unwrap();
    let nested = dir.path().join("private/metrics.sqlite");
    let logger = DbLogger::open(nested.to_str().unwrap(), 5).unwrap();

    let file_mode = fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);
    let dir_mode = fs::metadata(nested.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);

    let cpu = CpuMetrics {
        total: 12.5,
        per_core: vec![12.5],
        core_ids: vec![0],
        freq: 2500.0,
    };
    let mem = MemMetrics {
        mem: MemDetail {
            used: 1024,
            ..Default::default()
        },
        swap: SwapDetail::default(),
    };
    let net = NetMetrics {
        down: 100.0,
        up: 50.0,
        ..Default::default()
    };

    for _ in 0..12 {
        logger.log(&cpu, &mem, &net).unwrap();
    }
    logger.close();

    let conn = Connection::open(&nested).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM metrics", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 5);

    // Symlink target must be rejected
    let link = dir.path().join("symlink.sqlite");
    symlink(&nested, &link).unwrap();
    assert!(DbLogger::open(link.to_str().unwrap(), 10).is_err());
}
