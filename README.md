# Cooler btop 3.0.0

Cooler btop is a native Rust Linux system monitor with an optional local,
read-only web dashboard. It is engineered for low CPU and memory overhead using
direct `/proc` and `/sys` readers and a Ratatui terminal interface.

## At a glance

| Area | Capabilities |
| --- | --- |
| Terminal | Ratatui interface, 4 built-in themes (`~/.config/cooler-btop/config.toml`), process filtering, tree view, Braille graphs |
| Telemetry | Direct Linux `/proc` & `/sys` readers (cgroup v2 aware, IPv4/IPv6 listening ports, DRM `hwmon` & dynamic NVML GPU, per-process disk I/O) |
| Local dashboard | Optional read-only HTTP/SSE server with embedded HTML dashboard, `/api/history` view, and gzip JSON |
| History | In-memory capture/replay (up to 300 samples) and optional SQLite logging + `/api/history` in daemon mode |
| Packaging | Static `musl` (`x86_64`/`aarch64`) tarballs, Fedora/Nobara 44 RPM, Debian `.deb`, Arch `PKGBUILD`, and minimal container image |

## Features

- Native Rust terminal interface (`ratatui` + `crossterm`) with responsive wide,
  compact, and narrow layouts.
- Reusable `/proc` and `/sys` file handles and buffers with UID and static
  metadata caching to minimize per-tick syscalls and heap churn.
- Process filtering, CPU/memory sorting, cumulative branch process trees,
  live process inspection, and verified same-user `pidfd` `SIGTERM` support.
- In-memory recording and replay (`r`, `e`, `[`, `]`, `l`).
- Optional headless JSON/SSE web server (`--daemon` / `--serve`) with an
  embedded single-file dashboard, constant-time Bearer/cookie auth,
  `--privacy-mode`, and bounded SQLite history (`--log-db`, `--log-retention`).

## Terminal Controls

- `q`: exit
- `tab` / `shift+tab`: cycle panes
- `g`: focus the process table
- `f` / `/`: filter processes (`Enter` apply, `Esc` clear)
- `t`: toggle flat list / process tree
- `T`: cycle color theme (`Obsidian`, `Catppuccin`, `Nord`, `Gruvbox`)
- `c`: sort by CPU
- `m`: sort by memory
- `Enter`: inspect selected process (including `/proc/<pid>/io` disk I/O)
- `k`: request termination of the selected process (defaults to Cancel)
- `p` / `space`: pause or resume
- `r`: start or stop an in-memory recording
- `e`: replay a recording
- `[` / `]`: step through replay samples
- `l`: return to live monitoring
- `h`: open field guide / help modal

Recordings hold up to 300 samples, remain in memory, and are lost when the
application exits. Process inspection and termination are disabled during
replay.

## Configuration & Themes

Optional TUI defaults can be stored in `~/.config/cooler-btop/config.toml`
(or `$XDG_CONFIG_HOME/cooler-btop/config.toml`):

```toml
refresh_interval = 1.0
sort_key = "cpu_percent" # or "memory_percent"
tree_view = false
show_pet = true
theme = "obsidian"       # obsidian | catppuccin | nord | gruvbox
```

CLI flags (`--interval`, `--theme`, `--no-pet`) override the config file, and
pressing `T` switches themes live.

## Building from Source

Requires **Rust 1.89 or newer** (`cargo`, `rustc`) and a C compiler (`gcc` /
`cc`) for bundled SQLite:

```bash
git clone https://github.com/l0ee/cooler-btop.git
cd cooler-btop
./install.sh
```

`./install.sh` builds a local release binary at `dist/cooler-btop` without
installing anything system-wide, invoking privilege escalation, or starting a
background service. It prints an optional per-user install command.

## Fedora/Nobara 44 Desktop RPM

New tagged releases publish a GitHub artifact attestation covering every file
listed in `SHA256SUMS`; maintainer verification instructions are in
`CONTRIBUTING.md`.

```bash
curl --fail --location --remote-name "https://github.com/l0ee/cooler-btop/releases/download/v3.0.0/cooler-btop-3.0.0-1.fc44.x86_64.rpm" &&
curl --fail --location --remote-name "https://github.com/l0ee/cooler-btop/releases/download/v3.0.0/SHA256SUMS" &&
awk '$2 == "cooler-btop-3.0.0-1.fc44.x86_64.rpm" { print }' SHA256SUMS | sha256sum --check - &&
sudo dnf install ./cooler-btop-3.0.0-1.fc44.x86_64.rpm
```

Launch **Cooler btop** from the desktop application grid or run `cooler-btop`
in a terminal. The RPM installs `/usr/bin/cooler-btop`; it does not replace or
conflict with `btop`, install a system service, or start daemon mode.

> **Note on static `musl` builds & NVIDIA GPUs:** Static `musl` release
> tarballs and `.deb` packages are self-contained across Linux distributions.
> Because static `musl` does not support `dlopen`, NVIDIA GPU telemetry in
> static builds automatically falls back to throttled `nvidia-smi` queries
> (whereas glibc builds load `libnvidia-ml.so.1` in-process when available).

## Container Daemon

The container bind is non-loopback, so Compose requires an authentication token
before it will start:

```bash
export COOLER_BTOP_AUTH_TOKEN="use-a-long-random-value"
docker compose up --build
```

This starts the read-only dashboard on
`http://127.0.0.1:8080/?token=$COOLER_BTOP_AUTH_TOKEN`. The token in the URL is
exchanged for an HttpOnly same-origin cookie so the browser's native SSE client
can authenticate. The query token is accepted only on the dashboard root, not
on API or SSE routes. Treat that URL as a secret; for scripted API access,
prefer an `Authorization: Bearer ...` header.

Outside the container, daemon mode binds to `127.0.0.1` by default. If you bind
it to another interface, provide `--auth-token` (or `--auth-token-file`,
`COOLER_BTOP_AUTH_TOKEN`, or `COOLER_BTOP_AUTH_TOKEN_FILE`) and apply network
access controls. Inline `--auth-token` values are visible in shell history and
process listings; prefer `--auth-token-file` with mode `0600` or an environment
variable supplied by a secret manager. The daemon serves plain HTTP and has no
built-in TLS, so use a TLS reverse proxy, VPN, or SSH tunnel before exposing it
beyond a trusted local machine. Use `--privacy-mode` to replace process command
arguments with process names, and `--log-retention N` to cap SQLite history at
`N` rows. SQLite metric files are created owner-readable only (`0600`).

## Development

| Command | Purpose |
| --- | --- |
| `make test` | Run unit and integration tests |
| `make lint` | Check `rustfmt` and `clippy -D warnings` |
| `make release-bin` | Build optimized native release binary |
| `make musl-tarball` | Build static `musl` release tarball |
| `make deb-binary` | Build Debian `.deb` package in `dist/` |
| `make benchmark` | Measure per-subsystem tick latency and RSS |
| `make source-dist` | Build deterministic vendored source tarball |

See [CONTRIBUTING.md](CONTRIBUTING.md) for development and release guidance and
[SECURITY.md](SECURITY.md) for vulnerability reporting.

## License

Released under the [MIT License](LICENSE).
