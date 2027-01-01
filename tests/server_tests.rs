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

    // 6. SSE stream emits valid `data:` JSON frame and enforces max_stream_clients=1
    let mut sse = TcpStream::connect(addr).unwrap();
    sse.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    sse.write_all(
        b"GET /api/metrics/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret-42\r\n\r\n",
    )
    .unwrap();
    let mut sse_buf = Vec::new();
    let mut tmp = [0u8; 4096];
    for _ in 0..8 {
        let n = sse.read(&mut tmp).unwrap();
        if n == 0 {
            break;
        }
        sse_buf.extend_from_slice(&tmp[..n]);
        let so_far = String::from_utf8_lossy(&sse_buf);
        if so_far.contains("data: {") && so_far.contains("\n\n") {
            break;
        }
    }
    let chunk = String::from_utf8_lossy(&sse_buf);
    assert!(chunk.contains("text/event-stream"));
    let data_line = chunk
        .lines()
        .find(|l| l.starts_with("data: "))
        .expect("SSE stream must deliver a data frame");
    let sse_json: serde_json::Value = serde_json::from_str(&data_line[6..]).unwrap();
    assert!(sse_json.get("cpu").is_some());
    assert!(sse_json.get("mem").is_some());
    assert!(sse_json.get("sys").is_some());

    // Second concurrent stream should receive 503 because max_stream_clients=1
    let (st2, hdrs2, _) = http_request(
        addr,
        "GET /api/metrics/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret-42\r\n\r\n",
    );
    assert_eq!(st2, 503);
    assert!(hdrs2.contains("Retry-After:"));

    // 7. Multibyte UTF-8 in Authorization header and query never panics the daemon
    let (st_utf8, _, _) = http_request(
        addr,
        "GET /api/metrics?€€€token=secret HTTP/1.1\r\nHost: localhost\r\nAuthorization: ééééééé\r\n\r\n",
    );
    assert_eq!(st_utf8, 401);

    // 8. HEAD on SSE returns 200 headers immediately without hanging, and HEAD errors have no body
    let (st_head_sse, hdrs_head_sse, body_head_sse) = http_request(
        addr,
        "HEAD /api/metrics/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret-42\r\n\r\n",
    );
    assert_eq!(st_head_sse, 200);
    assert!(hdrs_head_sse.contains("text/event-stream"));
    assert!(body_head_sse.is_empty());

    let (st_head_err, _, body_head_err) = http_request(
        addr,
        "HEAD /api/metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st_head_err, 401);
    assert!(body_head_err.is_empty());

    // 9. Excess headers without terminating blank line rejected with 431
    let mut big_req = String::from("GET /api/metrics HTTP/1.1\r\nHost: localhost\r\n");
    for i in 0..70 {
        big_req.push_str(&format!("X-H-{i}: val\r\n"));
    }
    big_req.push_str("\r\n");
    let (st_431, _, _) = http_request(addr, &big_req);
    assert_eq!(st_431, 431);

    drop(sse);
    server.shutdown();
}

#[test]
fn stale_snapshot_returns_503_and_sse_stale_event() {
    let cfg = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        interval: 60.0,
        stale_after: Some(1.0),
        ..ServerConfig::default()
    };
    let mut server = start_server(cfg, DataCollector::new()).unwrap();
    let addr = server.addr();
    wait_for_ready(addr, None);

    server.expire_snapshot_for_test();

    let (st, hdrs, _) = http_request(addr, "GET /api/metrics HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(st, 503);
    assert!(hdrs.contains("Retry-After:"));

    let (st_sse, _, body_sse) = http_request(
        addr,
        "GET /api/metrics/stream HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st_sse, 200);
    assert!(String::from_utf8_lossy(&body_sse).contains("event: stale"));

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
        ..Default::default()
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

    // Reopening with a smaller retention cap prunes immediately on open
    let smaller = DbLogger::open(nested.to_str().unwrap(), 2).unwrap();
    smaller.close();
    let count_after_reopen: i64 = conn
        .query_row("SELECT COUNT(*) FROM metrics", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count_after_reopen, 2);

    // Symlink target must be rejected
    let link = dir.path().join("symlink.sqlite");
    symlink(&nested, &link).unwrap();
    assert!(DbLogger::open(link.to_str().unwrap(), 10).is_err());
}

#[test]
fn history_endpoint_enforces_auth_bounds_and_returns_logged_points() {
    // 1. Without --log-db, /api/history returns 404 with security headers and Cache-Control: no-store
    let cfg_no_db = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        interval: 0.1,
        auth_token: Some("hist-secret".to_string()),
        ..ServerConfig::default()
    };
    let mut srv_no_db = start_server(cfg_no_db, DataCollector::new()).unwrap();
    let addr_no_db = srv_no_db.addr();
    wait_for_ready(addr_no_db, Some("Authorization: Bearer hist-secret"));

    // Unauthenticated rejected with 401
    let (st, _, _) = http_request(
        addr_no_db,
        "GET /api/history HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st, 401);

    // Query token rejected on /api/history
    let (st, _, _) = http_request(
        addr_no_db,
        "GET /api/history?token=hist-secret HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st, 401);

    // Authenticated returns 404 when logging is disabled
    let (st, hdrs, _) = http_request(
        addr_no_db,
        "GET /api/history HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hist-secret\r\n\r\n",
    );
    assert_eq!(st, 404);
    assert!(hdrs.contains("Cache-Control: no-store"));
    assert!(hdrs.contains("Content-Security-Policy:"));
    srv_no_db.shutdown();

    // 2. With --log-db active, /api/history validates bounds and returns chronological points
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("hist.sqlite");
    let cfg_db = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        interval: 0.1,
        auth_token: Some("hist-secret".to_string()),
        db_path: Some(db_path.to_string_lossy().into_owned()),
        log_retention: 100,
        ..ServerConfig::default()
    };
    let mut srv_db = start_server(cfg_db, DataCollector::new()).unwrap();
    let addr_db = srv_db.addr();
    wait_for_ready(addr_db, Some("Authorization: Bearer hist-secret"));
    std::thread::sleep(Duration::from_millis(250));

    // Out-of-bounds range / limit rejected with 400
    let (st_bad_range, _, _) = http_request(
        addr_db,
        "GET /api/history?range=0 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hist-secret\r\n\r\n",
    );
    assert_eq!(st_bad_range, 400);

    let (st_huge_range, _, _) = http_request(
        addr_db,
        "GET /api/history?range=99999999 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hist-secret\r\n\r\n",
    );
    assert_eq!(st_huge_range, 400);

    let (st_bad_limit, _, _) = http_request(
        addr_db,
        "GET /api/history?limit=99999 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hist-secret\r\n\r\n",
    );
    assert_eq!(st_bad_limit, 400);

    let (st_nan, _, _) = http_request(
        addr_db,
        "GET /api/history?limit=abc HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hist-secret\r\n\r\n",
    );
    assert_eq!(st_nan, 400);

    // Valid bounded request succeeds with security headers, Cache-Control: no-store, and points
    let (st_ok, hdrs_ok, body_ok) = http_request(
        addr_db,
        "GET /api/history?range=300&limit=50 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hist-secret\r\n\r\n",
    );
    assert_eq!(st_ok, 200);
    assert!(hdrs_ok.contains("Cache-Control: no-store"));
    assert!(hdrs_ok.contains("X-Content-Type-Options: nosniff"));
    assert!(hdrs_ok.contains("Content-Security-Policy:"));
    let v: serde_json::Value = serde_json::from_slice(&body_ok).unwrap();
    assert_eq!(v["range_secs"], 300);
    assert_eq!(v["limit"], 50);
    let points = v["points"].as_array().unwrap();
    assert!(
        !points.is_empty(),
        "expected at least one logged metric row"
    );
    for w in points.windows(2) {
        assert!(w[0]["timestamp"].as_f64().unwrap() <= w[1]["timestamp"].as_f64().unwrap());
    }

    srv_db.shutdown();
}

#[test]
fn fragmented_request_line_and_header_enforce_absolute_deadline() {
    let cfg = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        interval: 0.2,
        header_timeout: Duration::from_millis(250),
        ..ServerConfig::default()
    };
    let mut srv = start_server(cfg, DataCollector::new()).unwrap();
    let addr = srv.addr();
    wait_for_ready(addr, None);

    // 1. Fragmented request line stalled past absolute deadline -> 408 Request Timeout
    {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"GET /api/met").unwrap();
        s.flush().unwrap();
        std::thread::sleep(Duration::from_millis(120));
        let _ = s.write_all(b"rics");
        let _ = s.flush();
        let mut raw = Vec::new();
        let _ = s.read_to_end(&mut raw);
        let resp = String::from_utf8_lossy(&raw);
        assert!(
            resp.starts_with("HTTP/1.1 408 "),
            "expected 408 for stalled request line, got: {resp}"
        );
    }

    // 2. Fragmented header line stalled past absolute deadline -> 408 Request Timeout
    {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"GET /api/metrics HTTP/1.1\r\nHost: local")
            .unwrap();
        s.flush().unwrap();
        std::thread::sleep(Duration::from_millis(120));
        let _ = s.write_all(b"host");
        let _ = s.flush();
        let mut raw = Vec::new();
        let _ = s.read_to_end(&mut raw);
        let resp = String::from_utf8_lossy(&raw);
        assert!(
            resp.starts_with("HTTP/1.1 408 "),
            "expected 408 for stalled header line, got: {resp}"
        );
    }

    srv.shutdown();
}

#[test]
fn history_bucketing_spans_full_window_when_rows_exceed_limit() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("bucket.sqlite");
    let logger = DbLogger::open(db_path.to_str().unwrap(), 1000).unwrap();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    // Seed 60 rows evenly spaced across the last 600 seconds directly into SQLite.
    {
        let conn = Connection::open(&db_path).unwrap();
        for i in 0..60 {
            let ts = now - 600.0 + (i as f64) * 10.0;
            conn.execute(
                "INSERT INTO metrics (timestamp, cpu_total, mem_used, net_down, net_up) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![ts, i as f64, 1024.0 * (i as f64 + 1.0), 10.0, 5.0],
            )
            .unwrap();
        }
    }

    let points = logger.query_history(700, 10).unwrap();
    assert!(
        points.len() <= 10 && points.len() >= 5,
        "expected bucketed points <= 10, got {}",
        points.len()
    );
    let span = points.last().unwrap().timestamp - points.first().unwrap().timestamp;
    assert!(
        span > 400.0,
        "bucketed history should span the full window, got span={span}s"
    );
    logger.close();
}
