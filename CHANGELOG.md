# Changelog

## [3.0.0] - 2026-12-31

### Changed
- **Pure Rust Rewrite**: Replaced the Python + Textual + psutil runtime with a
  single native Rust binary (`ratatui` + `crossterm`), cutting resident memory
  to ~3.4 MB and full telemetry tick latency to ~3.2 ms (~36x faster than the
  Python collector baseline).
- **Direct Linux Telemetry**: Implemented persistent-handle `/proc` and `/sys`
  readers for CPU, memory, storage, network, GPU, listening TCP ports, sensors,
  batteries, and processes with UID and metadata caching.
- **Native HTTP/SSE Daemon**: Replaced Python's `ThreadingHTTPServer` with a
  zero-async-bloat hardened HTTP/1.1 + SSE server embedding `web/index.html`,
  preserving Bearer/cookie auth, gzip negotiation, privacy mode, security
  headers, and bounded SQLite logging (`rusqlite` with `bundled` SQLite).
- **Packaging & CI**: Updated `Makefile`, `install.sh`, `Dockerfile`,
  `docker-compose.yml`, Fedora RPM spec, and GitHub Actions workflows for native
  Rust builds.

## [2.0.0] - 2026-09-13

### Added
- **Textual TUI**: Rewrote the terminal interface using the Textual framework.
- **Braille Graphs**: Integrated high-density Unicode Braille mapping for Network and CPU history.
- **CPU Core Heatmaps**: Replaced flat bars with color-coded density grids for per-core monitoring.
- **Process Trees**: Added hierarchical process-tree sorting.
- **Headless Daemon**: Added an optional HTTP/SSE metrics server (`--daemon`).
- **Web Dashboard**: Added a self-contained HTML dashboard with local CSS and vanilla canvas graphs.
- **Read-only Web API**: Added JSON and SSE metrics endpoints without remote process controls.
- **Historical SQLite Logging**: Added optional metric recording via `--log-db`.

### Changed
- **Linux Telemetry**: Uses direct `/proc` and `/sys` readers with psutil fallbacks.
- **Bandwidth Usage**: Compresses REST payloads with `gzip` when clients support it.
- **Packaging**: Ships pure Python wheels and a local source archive suitable for RPM builds.

### Fixed
- Stabilized Textual `DataTable` rendering, eliminating Row/Column lookup crashes.
- Fixed unclosed file descriptor `ResourceWarnings` across the `FastTelemetry` garbage collection sweeps.
- Removed obsolete system service packaging and unsafe container privileges.
