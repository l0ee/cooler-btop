//! Lightweight zero-dependency HTTP/1.1 client for `cooler-btop --status`.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

pub struct StatusResponse {
    pub status_code: u16,
    pub body: Vec<u8>,
}

pub fn query_daemon_metrics(
    host: &str,
    port: u16,
    auth_token: Option<&str>,
) -> Result<StatusResponse, String> {
    let host_clean = host.trim().trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<_> = (host_clean, port)
        .to_socket_addrs()
        .map_err(|e| format!("could not resolve {host}:{port}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("could not resolve {host}:{port}"));
    }

    let mut stream = None;
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = stream.ok_or_else(|| {
        format!(
            "could not connect to {host}:{port}: {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".to_string())
        )
    })?;

    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let host_header = if host_clean.contains(':') {
        format!("[{host_clean}]:{port}")
    } else {
        format!("{host_clean}:{port}")
    };

    let mut req = format!(
        "GET /api/metrics HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: cooler-btop\r\nAccept-Encoding: identity\r\nConnection: close\r\n"
    );
    if let Some(tok) = auth_token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("failed to send request: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("failed to flush request: {e}"))?;

    let mut raw = Vec::new();
    stream
        .take(MAX_RESPONSE_BYTES as u64)
        .read_to_end(&mut raw)
        .map_err(|e| format!("failed to read response: {e}"))?;

    let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("malformed HTTP response".to_string());
    };
    let header_text = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| "invalid UTF-8 in HTTP status headers".to_string())?;
    let status_line = header_text
        .lines()
        .next()
        .ok_or_else(|| "empty HTTP response".to_string())?;
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "invalid HTTP status code".to_string())?;

    let body = raw[header_end + 4..].to_vec();
    Ok(StatusResponse { status_code, body })
}
