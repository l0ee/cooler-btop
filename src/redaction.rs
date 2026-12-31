//! Privacy-preserving redaction for storage paths, network identifiers, and logs.

use std::net::IpAddr;

/// Normalize a hardware link address (6 to 20 colon-separated hex octets),
/// returning `None` for invalid or all-zero addresses.
pub fn normalize_link_identity(address: &str) -> Option<String> {
    let trimmed = address.trim().to_ascii_lowercase();
    let parts: Vec<&str> = trimmed.split(':').collect();
    if !(6..=20).contains(&parts.len()) {
        return None;
    }
    let mut all_zero = true;
    for part in &parts {
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        if *part != "00" {
            all_zero = false;
        }
    }
    if all_zero {
        return None;
    }
    Some(trimmed)
}

/// Mask MAC-derived predictable interface names (`enx<mac>`, `wlx<mac>`, `wwx<mac>`).
pub fn public_interface_name(name: &str) -> String {
    let bytes = name.as_bytes();
    if bytes.len() == 15 && bytes[3..].iter().all(u8::is_ascii_hexdigit) {
        if bytes[..3].eq_ignore_ascii_case(b"enx") {
            return "Ethernet".to_string();
        }
        if bytes[..3].eq_ignore_ascii_case(b"wlx") {
            return "Wi-Fi".to_string();
        }
        if bytes[..3].eq_ignore_ascii_case(b"wwx") {
            return "WWAN".to_string();
        }
    }
    name.to_string()
}

/// Convert a storage source path into a public-safe label.
pub fn public_storage_source(source: &str) -> String {
    if source
        .as_bytes()
        .get(..13)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"/dev/disk/by-"))
    {
        return "Persistent device".to_string();
    }
    if source.contains(':') || source.starts_with("//") {
        return "Network filesystem".to_string();
    }
    redact_private_tokens(source)
}

fn is_hex_n(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_mac_exact(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 17 {
        return false;
    }
    for i in 0..6 {
        if !bytes[i * 3].is_ascii_hexdigit() || !bytes[i * 3 + 1].is_ascii_hexdigit() {
            return false;
        }
        if i < 5 && bytes[i * 3 + 2] != b':' && bytes[i * 3 + 2] != b'-' {
            return false;
        }
    }
    true
}

fn is_private_path_component(c: &str) -> bool {
    if is_hex_n(c, 12) || is_hex_n(c, 16) || is_mac_exact(c) {
        return true;
    }
    let b = c.as_bytes();
    b.len() == 9
        && b[4] == b'-'
        && b[..4].iter().all(|x| x.is_ascii_hexdigit())
        && b[5..].iter().all(|x| x.is_ascii_hexdigit())
}

fn is_uuid_at(b: &[u8], i: usize) -> bool {
    if i + 36 > b.len() {
        return false;
    }
    if i > 0 && b[i - 1].is_ascii_hexdigit() {
        return false;
    }
    if i + 36 < b.len() && b[i + 36].is_ascii_hexdigit() {
        return false;
    }
    let slice = &b[i..i + 36];
    for (idx, &ch) in slice.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn is_mac_at(b: &[u8], i: usize) -> bool {
    if i + 17 > b.len() {
        return false;
    }
    if i > 0 && b[i - 1].is_ascii_hexdigit() {
        return false;
    }
    if i + 17 < b.len() && b[i + 17].is_ascii_hexdigit() {
        return false;
    }
    let slice = &b[i..i + 17];
    for g in 0..6 {
        if !slice[g * 3].is_ascii_hexdigit() || !slice[g * 3 + 1].is_ascii_hexdigit() {
            return false;
        }
        if g < 5 && slice[g * 3 + 2] != b':' && slice[g * 3 + 2] != b'-' {
            return false;
        }
    }
    true
}

fn redact_uuids(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < b.len() {
        if is_uuid_at(b, i) {
            out.push_str("[redacted]");
            i += 36;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn redact_macs(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < b.len() {
        if is_mac_at(b, i) {
            out.push_str("[redacted]");
            i += 17;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn redact_scoped_ipv6(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < b.len() {
        let prev_alnum = i > 0 && b[i - 1].is_ascii_alphanumeric();
        if !prev_alnum && (b[i] == b'[' || b[i].is_ascii_hexdigit() || b[i] == b':') {
            let mut j = i;
            if b[j] == b'[' {
                j += 1;
            }
            let addr_start = j;
            let mut has_colon = false;
            while j < b.len() && (b[j].is_ascii_hexdigit() || b[j] == b':' || b[j] == b'.') {
                if b[j] == b':' {
                    has_colon = true;
                }
                j += 1;
            }
            if has_colon && j > addr_start && j < b.len() && b[j] == b'%' {
                j += 1;
                let zone_start = j;
                while j < b.len()
                    && (b[j].is_ascii_alphanumeric()
                        || b[j] == b'_'
                        || b[j] == b'.'
                        || b[j] == b'-')
                {
                    j += 1;
                }
                if j > zone_start {
                    if j < b.len() && b[j] == b']' {
                        j += 1;
                    }
                    let next_alnum = j < b.len() && b[j].is_ascii_alphanumeric();
                    if !next_alnum {
                        out.push_str("[redacted]");
                        i = j;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_ipv4(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < b.len() {
        let prev_digit = i > 0 && b[i - 1].is_ascii_digit();
        if !prev_digit && b[i].is_ascii_digit() {
            let mut j = i;
            let mut dots = 0;
            let mut ok = true;
            for part in 0..4 {
                let start = j;
                while j < b.len() && b[j].is_ascii_digit() && j - start < 3 {
                    j += 1;
                }
                if j == start {
                    ok = false;
                    break;
                }
                if part < 3 {
                    if j < b.len() && b[j] == b'.' {
                        dots += 1;
                        j += 1;
                    } else {
                        ok = false;
                        break;
                    }
                }
            }
            let next_digit = j < b.len() && b[j].is_ascii_digit();
            if ok && dots == 3 && !next_digit && input[i..j].parse::<IpAddr>().is_ok() {
                out.push_str("[redacted]");
                i = j;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_ips(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < b.len() {
        let prev_alnum = i > 0 && b[i - 1].is_ascii_alphanumeric();
        if !prev_alnum
            && (b[i] == b'['
                || b[i].is_ascii_hexdigit()
                || b[i] == b':'
                || b[i] == b'.'
                || b[i] == b'%')
        {
            let mut j = i;
            if b[j] == b'[' {
                j += 1;
            }
            let body_start = j;
            while j < b.len()
                && (b[j].is_ascii_hexdigit() || b[j] == b':' || b[j] == b'.' || b[j] == b'%')
            {
                j += 1;
            }
            if j >= body_start + 2 {
                let mut end = j;
                if end < b.len() && b[end] == b']' {
                    end += 1;
                }
                let next_alnum = end < b.len() && b[end].is_ascii_alphanumeric();
                if !next_alnum {
                    let candidate = &input[i..end];
                    let stripped = candidate.trim_matches(['[', ']']);
                    let addr = stripped.split('%').next().unwrap_or("");
                    if addr.parse::<IpAddr>().is_ok() {
                        out.push_str("[redacted]");
                        i = end;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_mac_interfaces(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < b.len() {
        let prev_alnum = i > 0 && b[i - 1].is_ascii_alphanumeric();
        if !prev_alnum && i + 15 <= b.len() {
            let next_alnum = i + 15 < b.len() && b[i + 15].is_ascii_alphanumeric();
            if !next_alnum {
                let prefix = &b[i..i + 3];
                let rest = &b[i + 3..i + 15];
                if (prefix.eq_ignore_ascii_case(b"enx")
                    || prefix.eq_ignore_ascii_case(b"wlx")
                    || prefix.eq_ignore_ascii_case(b"wwx"))
                    && rest.iter().all(|c| c.is_ascii_hexdigit())
                {
                    out.push_str("[redacted]");
                    i += 15;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Redact UUIDs, MAC addresses, IP addresses, and MAC-derived interface names from a path/value.
pub fn redact_private_tokens(value: &str) -> String {
    let parts: Vec<String> = value
        .split('/')
        .map(|component| {
            if is_private_path_component(component) {
                return "[redacted]".to_string();
            }
            let s = redact_uuids(component);
            let s = redact_macs(&s);
            let s = redact_scoped_ipv6(&s);
            let s = redact_ipv4(&s);
            let s = redact_ips(&s);
            redact_mac_interfaces(&s)
        })
        .collect();
    parts.join("/")
}

/// Redact `?token=...` or `&token=...` values in log strings (UTF-8 safe).
pub fn redact_log_text(value: &str) -> String {
    let b = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < b.len() {
        if (b[i] == b'?' || b[i] == b'&')
            && i + 7 <= b.len()
            && b[i + 1..i + 7].eq_ignore_ascii_case(b"token=")
        {
            out.push_str(&value[i..i + 7]);
            out.push_str("[redacted]");
            i += 7;
            while i < b.len() {
                let ch = value[i..].chars().next().unwrap();
                if ch == '&' || ch == '"' || ch.is_whitespace() {
                    break;
                }
                i += ch.len_utf8();
            }
            continue;
        }
        let ch = value[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_uuids_macs_ips_and_interfaces() {
        assert_eq!(
            redact_private_tokens("/run/media/12345678-1234-1234-1234-123456789abc/data"),
            "/run/media/[redacted]/data"
        );
        assert_eq!(
            redact_private_tokens("/mnt/fe80::1%enx001122334455"),
            "/mnt/[redacted]"
        );
        assert_eq!(
            redact_private_tokens("/mnt/host-192.168.1.42"),
            "/mnt/host-[redacted]"
        );
        assert_eq!(
            redact_private_tokens("/mnt/aa:bb:cc:dd:ee:ff"),
            "/mnt/[redacted]"
        );
        assert_eq!(public_interface_name("enx001122334455"), "Ethernet");
        assert_eq!(public_interface_name("wlx001122334455"), "Wi-Fi");
        assert_eq!(public_interface_name("wwx001122334455"), "WWAN");
        assert_eq!(public_interface_name("eth0"), "eth0");
    }

    #[test]
    fn multibyte_utf8_never_panics() {
        // Inputs with multibyte UTF-8 crossing fixed byte offsets (3, 7, 13, 15).
        assert_eq!(public_interface_name("ééé001122334455"), "ééé001122334455");
        assert_eq!(public_interface_name("€0123456789ab"), "€0123456789ab");
        assert_eq!(
            public_storage_source("/dev/disk/by€foo"),
            "/dev/disk/by€foo"
        );
        assert_eq!(
            redact_private_tokens("/mnt/€€€€€€€€€€€€€€€/enx001122334455"),
            "/mnt/€€€€€€€€€€€€€€€/[redacted]"
        );
        assert_eq!(
            redact_log_text("GET /?€€€token=secret HTTP/1.1"),
            "GET /?€€€token=secret HTTP/1.1"
        );
        assert_eq!(
            redact_log_text("GET /?token=s€crét&x=1 HTTP/1.1"),
            "GET /?token=[redacted]&x=1 HTTP/1.1"
        );
    }

    #[test]
    fn storage_source_classification() {
        assert_eq!(
            public_storage_source("/dev/disk/by-uuid/1234"),
            "Persistent device"
        );
        assert_eq!(
            public_storage_source("10.0.0.1:/export"),
            "Network filesystem"
        );
        assert_eq!(
            public_storage_source("//server/share"),
            "Network filesystem"
        );
        assert_eq!(public_storage_source("/dev/nvme0n1p2"), "/dev/nvme0n1p2");
    }

    #[test]
    fn log_redaction() {
        assert_eq!(
            redact_log_text("GET /?token=secret123&foo=1 HTTP/1.1"),
            "GET /?token=[redacted]&foo=1 HTTP/1.1"
        );
    }

    #[test]
    fn link_identity_normalization() {
        assert_eq!(
            normalize_link_identity("AA:BB:CC:DD:EE:FF"),
            Some("aa:bb:cc:dd:ee:ff".to_string())
        );
        assert_eq!(normalize_link_identity("00:00:00:00:00:00"), None);
        assert_eq!(normalize_link_identity("not-a-mac"), None);
    }
}
