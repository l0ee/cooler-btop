//! Direct Linux network telemetry (`/proc/net/dev`, `/sys/class/net`, `/proc/net/tcp`, `/proc/net/tcp6`).

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::disk::read_trimmed_text;
use crate::redaction::{normalize_link_identity, public_interface_name};

const MAX_CONNECTIONS: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterfaceMetrics {
    pub name: String,
    pub down: f64,
    pub up: f64,
    pub total_down: u64,
    pub total_up: u64,
    pub is_up: Option<bool>,
    pub speed_mbps: Option<u64>,
    pub mtu: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NetMetrics {
    pub down: f64,
    pub up: f64,
    pub total_down: u64,
    pub total_up: u64,
    pub interfaces: Vec<InterfaceMetrics>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectionInfo {
    pub port: u16,
    pub proto: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct InterfaceIdentity {
    name: String,
    ifindex: u32,
    link_identity: Option<String>,
}

pub struct NetReader {
    proc_path: PathBuf,
    sys_path: PathBuf,
    dev_file: Option<File>,
    dev_buf: Vec<u8>,
    last_counters: HashMap<InterfaceIdentity, (u64, u64)>,
    last_time: Instant,
}

impl NetReader {
    pub fn new(proc_path: PathBuf, sys_path: PathBuf) -> Self {
        let dev_file = File::open(proc_path.join("net/dev")).ok();
        let mut reader = Self {
            proc_path,
            sys_path,
            dev_file,
            dev_buf: Vec::with_capacity(4096),
            last_counters: HashMap::new(),
            last_time: Instant::now(),
        };
        // Warm baseline counters so first real tick reports rates cleanly.
        reader.last_counters = reader.sample_interface_counters();
        reader.last_time = Instant::now();
        reader
    }

    pub fn sample_net(&mut self) -> NetMetrics {
        let now = Instant::now();
        let dt = now.duration_since(self.last_time).as_secs_f64();
        let current = self.sample_interface_counters();

        let mut sorted: Vec<(&InterfaceIdentity, &(u64, u64))> = current.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(b.0));

        let mut interfaces = Vec::with_capacity(sorted.len());
        let mut total_down_rate = 0.0f64;
        let mut total_up_rate = 0.0f64;
        let mut total_down_bytes = 0u64;
        let mut total_up_bytes = 0u64;

        for (id, &(bytes_recv, bytes_sent)) in sorted {
            if id.name == "lo" {
                continue;
            }
            let (mut down, mut up) = (0.0f64, 0.0f64);
            if id.link_identity.is_some() && dt > 0.0 {
                if let Some(&(old_recv, old_sent)) = self.last_counters.get(id) {
                    if bytes_recv >= old_recv {
                        down = (bytes_recv - old_recv) as f64 / dt;
                    }
                    if bytes_sent >= old_sent {
                        up = (bytes_sent - old_sent) as f64 / dt;
                    }
                }
            }

            let (is_up, speed_mbps, mtu) = read_link_stats(&self.sys_path, &id.name);

            total_down_rate += down;
            total_up_rate += up;
            total_down_bytes = total_down_bytes.saturating_add(bytes_recv);
            total_up_bytes = total_up_bytes.saturating_add(bytes_sent);

            interfaces.push(InterfaceMetrics {
                name: public_interface_name(&id.name),
                down,
                up,
                total_down: bytes_recv,
                total_up: bytes_sent,
                is_up,
                speed_mbps,
                mtu,
            });
        }

        self.last_counters = current;
        self.last_time = now;

        NetMetrics {
            down: total_down_rate,
            up: total_up_rate,
            total_down: total_down_bytes,
            total_up: total_up_bytes,
            interfaces,
        }
    }

    fn sample_interface_counters(&mut self) -> HashMap<InterfaceIdentity, (u64, u64)> {
        let before = read_net_identities(&self.sys_path);
        let raw_counters = self.read_proc_net_dev();
        let after = read_net_identities(&self.sys_path);

        let mut stable = HashMap::with_capacity(raw_counters.len());
        for (name, (rx, tx)) in raw_counters {
            let Some((ifindex, link_after)) = after.get(&name) else {
                continue;
            };
            let stable_link = match before.get(&name) {
                Some((before_idx, before_link))
                    if before_idx == ifindex && before_link == link_after =>
                {
                    link_after.clone()
                }
                _ => None,
            };
            stable.insert(
                InterfaceIdentity {
                    name,
                    ifindex: *ifindex,
                    link_identity: stable_link,
                },
                (rx, tx),
            );
        }
        stable
    }

    fn read_proc_net_dev(&mut self) -> Vec<(String, (u64, u64))> {
        if self.dev_file.is_none() {
            self.dev_file = File::open(self.proc_path.join("net/dev")).ok();
        }
        let Some(file) = self.dev_file.as_mut() else {
            return Vec::new();
        };
        self.dev_buf.clear();
        if file.seek(SeekFrom::Start(0)).is_err() || file.read_to_end(&mut self.dev_buf).is_err() {
            self.dev_file = None;
            return Vec::new();
        }

        let mut out = Vec::new();
        let text = String::from_utf8_lossy(&self.dev_buf);
        for line in text.lines().skip(2) {
            let Some((iface_part, stats_part)) = line.split_once(':') else {
                continue;
            };
            let name = iface_part.trim();
            if name.is_empty() {
                continue;
            }
            let mut fields = stats_part.split_whitespace();
            let Some(rx_bytes) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            // Fields 1..7 are rx packets/errs/drop/fifo/frame/compressed/multicast; field 8 is tx_bytes.
            let Some(tx_bytes) = fields.nth(7).and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            out.push((name.to_string(), (rx_bytes, tx_bytes)));
        }
        out
    }

    pub fn sample_connections(&self) -> Vec<ConnectionInfo> {
        let tcp4 = fs::read_to_string(self.proc_path.join("net/tcp"))
            .map(|c| parse_listening_tcp_with_proto(&c, "TCP"))
            .unwrap_or_default();
        let tcp6 = fs::read_to_string(self.proc_path.join("net/tcp6"))
            .map(|c| parse_listening_tcp_with_proto(&c, "TCP6"))
            .unwrap_or_default();

        // Interleave IPv4 and IPv6 listeners so a saturated IPv4 table cannot crowd out IPv6.
        let mut conns = Vec::with_capacity(MAX_CONNECTIONS);
        let mut i4 = tcp4.into_iter();
        let mut i6 = tcp6.into_iter();
        while conns.len() < MAX_CONNECTIONS {
            let mut progressed = false;
            if let Some(c4) = i4.next() {
                conns.push(c4);
                progressed = true;
                if conns.len() >= MAX_CONNECTIONS {
                    break;
                }
            }
            if let Some(c6) = i6.next() {
                conns.push(c6);
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
        conns
    }
}

/// Parse IPv4 listening TCP rows independently so one malformed row is harmless.
pub fn parse_listening_tcp(content: &str) -> Vec<ConnectionInfo> {
    parse_listening_tcp_with_proto(content, "TCP")
}

/// Parse IPv6 listening TCP rows independently so one malformed row is harmless.
pub fn parse_listening_tcp6(content: &str) -> Vec<ConnectionInfo> {
    parse_listening_tcp_with_proto(content, "TCP6")
}

/// Parse listening TCP/TCP6 rows with per-line resilience and deduplication.
pub fn parse_listening_tcp_with_proto(content: &str, proto: &str) -> Vec<ConnectionInfo> {
    let mut conns = Vec::with_capacity(MAX_CONNECTIONS);
    let mut seen: HashSet<u16> = HashSet::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else { continue };
        if first.trim_end_matches(':').eq_ignore_ascii_case("sl") {
            continue;
        }
        let Some(local_addr) = parts.next() else {
            continue;
        };
        let Some(_rem_addr) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else { continue };
        if !state.eq_ignore_ascii_case("0a") {
            continue;
        }
        let Some((addr_hex, port_hex)) = local_addr.rsplit_once(':') else {
            continue;
        };
        // Validate hex address length (8 hex chars for IPv4, 32 for IPv6) so malformed addresses are skipped.
        let valid_addr_len = if proto == "TCP6" {
            addr_hex.len() == 32
        } else {
            addr_hex.len() == 8
        };
        if !valid_addr_len || !addr_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(port) = u16::from_str_radix(port_hex, 16) else {
            continue;
        };
        if !seen.insert(port) {
            continue;
        }
        conns.push(ConnectionInfo {
            port,
            proto: proto.to_string(),
        });
        if conns.len() >= MAX_CONNECTIONS {
            break;
        }
    }
    conns
}

fn read_net_identities(sys_path: &Path) -> HashMap<String, (u32, Option<String>)> {
    let root = sys_path.join("class/net");
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return map;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let base = entry.path();
        let ifindex = read_trimmed_text(&base.join("ifindex"))
            .and_then(|s| s.parse::<u32>().ok())
            .or_else(|| libc_if_nametoindex(&name));
        let Some(idx) = ifindex else {
            continue;
        };
        let link = read_trimmed_text(&base.join("address"))
            .and_then(|addr| normalize_link_identity(&addr));
        map.insert(name, (idx, link));
    }
    map
}

fn libc_if_nametoindex(name: &str) -> Option<u32> {
    let c = std::ffi::CString::new(name).ok()?;
    let idx = unsafe { libc::if_nametoindex(c.as_ptr()) };
    if idx == 0 {
        None
    } else {
        Some(idx)
    }
}

fn read_link_stats(sys_path: &Path, name: &str) -> (Option<bool>, Option<u64>, Option<u64>) {
    let base = sys_path.join("class/net").join(name);
    let is_up = read_trimmed_text(&base.join("operstate"))
        .map(|s| s.eq_ignore_ascii_case("up"))
        .or_else(|| read_trimmed_text(&base.join("carrier")).map(|s| s == "1"));
    let speed_mbps = read_trimmed_text(&base.join("speed"))
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|&v| v > 0)
        .map(|v| v as u64);
    let mtu = read_trimmed_text(&base.join("mtu"))
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&v| v > 0);
    (is_up, speed_mbps, mtu)
}
