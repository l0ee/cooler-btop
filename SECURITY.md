# Security Policy

## Supported Versions

Version 3.0.x on Linux (with Fedora 44 and Fedora 44-based Nobara desktop
packages) is currently supported.

| Version | Platform | Supported |
| ------- | -------- | --------- |
| 3.0.x | Linux (Fedora 44 and Nobara desktop RPM) | Yes |
| Other versions or platforms | Any | No |

## Reporting a Vulnerability

Do not disclose vulnerability details in a public issue. Report them privately
through [GitHub private vulnerability reporting](https://github.com/l0ee/cooler-btop/security/advisories/new).

## Threat Model & Considerations

### 1. Headless Daemon API (`--daemon`)
The headless API binds to `127.0.0.1` by default. Its dashboard and HTTP API are
read-only: they expose system metrics and do not provide process-control
operations. A non-loopback bind is rejected unless `--auth-token`,
`--auth-token-file`, `COOLER_BTOP_AUTH_TOKEN`, or
`COOLER_BTOP_AUTH_TOKEN_FILE` is configured. API clients should send that value
as a Bearer token. The dashboard root accepts a `?token=` URL for browser
bootstrap and exchanges a valid value for a same-origin HttpOnly cookie; query
tokens are not accepted on API or SSE routes. Protect such URLs. Inline
command-line tokens are visible in process listings and shell history, so a
private token file (mode `0600`) or a secret-managed environment variable is
preferred.

The daemon serves plain HTTP and has no built-in TLS. Use a TLS reverse proxy,
VPN, or SSH tunnel before making it reachable beyond a trusted local machine.
Responses use a restrictive CSP and `no-store` cache controls. Access logs
redact `token=` query values, but URL paths and other request metadata can
still identify a client.

Process command arguments can contain sensitive values. Use `--privacy-mode` to
replace them with process names. SQLite logging is bounded to 100,000 rows by
default; `--log-retention` can lower or raise that cap within its documented
range. SQLite database files are created or tightened to mode `0600`, new
parent directories use mode `0700`, symlinks along the path are rejected, and
`PRAGMA secure_delete=ON` is enabled.

Process termination is local-only, limited to verified same-user snapshots,
and uses Linux `pidfd_open` and `pidfd_send_signal` syscalls after re-verifying
process identity. It is refused when `HOST_PROC` points outside the current PID
namespace, and there is no unsafe `kill(2)` fallback.

### 2. Container Scope
The supplied Compose service runs as an unprivileged user with a read-only
filesystem, no Linux capabilities, and no host PID namespace or host `/proc`
mount. It reports its own container namespace rather than host-wide metrics.
No elevated permissions are needed for that supported configuration.

### 3. File Descriptor Exhaustion
Each Server-Sent Events (SSE) client holds an HTTP connection open. The daemon
limits active streams to 32 by default and enforces socket timeouts and bounded
request headers. It is intended for a small number of local dashboard clients,
not as an internet-facing multi-user metrics service.
