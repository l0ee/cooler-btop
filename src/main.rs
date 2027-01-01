use clap::Parser;
use std::path::PathBuf;

use cooler_btop::config::{ThemeName, UserConfig};
use cooler_btop::db::{DEFAULT_LOG_RETENTION_ROWS, MAX_LOG_RETENTION_ROWS};
use cooler_btop::server::{resolve_auth_token, run_server_blocking, ServerConfig};
use cooler_btop::status_client::query_daemon_metrics;
use cooler_btop::telemetry::MetricsSnapshot;
use cooler_btop::ui::run_tui;

const MIN_REFRESH_INTERVAL: f64 = 0.1;
const MAX_REFRESH_INTERVAL: f64 = 3600.0;
const VERSION_BANNER: &str = concat!("Cooler btop v", env!("CARGO_PKG_VERSION"));

fn parse_interval(value: &str) -> Result<f64, String> {
    let interval: f64 = value
        .parse()
        .map_err(|_| "interval must be a finite number".to_string())?;
    if !interval.is_finite() {
        return Err("interval must be a finite number".to_string());
    }
    if !(MIN_REFRESH_INTERVAL..=MAX_REFRESH_INTERVAL).contains(&interval) {
        return Err(format!(
            "interval must be between {MIN_REFRESH_INTERVAL} and {MAX_REFRESH_INTERVAL} seconds"
        ));
    }
    Ok(interval)
}

fn parse_port(value: &str) -> Result<u16, String> {
    let port: i64 = value
        .parse()
        .map_err(|_| "port must be an integer".to_string())?;
    if !(1..=65535).contains(&port) {
        return Err("port must be between 1 and 65535".to_string());
    }
    Ok(port as u16)
}

fn parse_log_retention(value: &str) -> Result<usize, String> {
    let rows: i64 = value
        .parse()
        .map_err(|_| "log retention must be an integer".to_string())?;
    if rows < 1 || (rows as usize) > MAX_LOG_RETENTION_ROWS {
        return Err(format!(
            "log retention must be between 1 and {MAX_LOG_RETENTION_ROWS} rows"
        ));
    }
    Ok(rows as usize)
}

fn parse_theme(value: &str) -> Result<ThemeName, String> {
    ThemeName::parse(value)
        .ok_or_else(|| "theme must be one of: obsidian, catppuccin, nord, gruvbox".to_string())
}

#[derive(Parser, Debug)]
#[command(
    name = "cooler-btop",
    about = "Cooler btop — fast, low-overhead Linux system monitor",
    disable_version_flag = true
)]
struct Cli {
    /// Application-menu error handling (hidden)
    #[arg(long, hide = true)]
    desktop: bool,

    /// Run in headless web server mode
    #[arg(long, alias = "serve")]
    daemon: bool,

    /// Daemon bind address (default: 127.0.0.1)
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Port for the web server
    #[arg(long, value_parser = parse_port, default_value = "8080")]
    port: u16,

    /// Path to SQLite DB for historical metrics logging (Daemon mode only)
    #[arg(long)]
    log_db: Option<String>,

    /// Maximum number of SQLite metric rows to retain
    #[arg(long, value_parser = parse_log_retention)]
    log_retention: Option<usize>,

    /// Bearer token for the daemon API; required for non-loopback binds
    #[arg(long, conflicts_with = "auth_token_file")]
    auth_token: Option<String>,

    /// Read the daemon token from an owner-readable-only file (mode 0600)
    #[arg(long, value_name = "PATH", conflicts_with = "auth_token")]
    auth_token_file: Option<PathBuf>,

    /// Replace process command arguments with process names in daemon API data
    #[arg(long, alias = "mask-process-args")]
    privacy_mode: bool,

    /// Update interval in seconds (0.1-3600; default: 1.0 or config.toml)
    #[arg(long, value_parser = parse_interval)]
    interval: Option<f64>,

    /// Color theme for the TUI (obsidian, catppuccin, nord, gruvbox)
    #[arg(long, value_parser = parse_theme)]
    theme: Option<ThemeName>,

    /// Disable the animated ASCII pet in the TUI
    #[arg(long)]
    no_pet: bool,

    /// Print version and exit
    #[arg(long)]
    version: bool,

    /// Query the local daemon and print a CLI status summary
    #[arg(long)]
    status: bool,
}

fn main() {
    let cli = Cli::parse();

    if cli.version {
        println!("{VERSION_BANNER}");
        return;
    }

    let resolved_token = if cli.daemon || cli.status {
        match resolve_auth_token(cli.auth_token, cli.auth_token_file.as_deref()) {
            Ok(tok) => tok,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        }
    } else {
        None
    };

    if cli.status {
        let code = run_status(&cli.host, cli.port, resolved_token.as_deref());
        std::process::exit(code);
    }

    if cli.daemon {
        let config = ServerConfig {
            host: cli.host,
            port: cli.port,
            interval: cli.interval.unwrap_or(1.0),
            auth_token: resolved_token,
            privacy_mode: cli.privacy_mode,
            db_path: cli.log_db,
            log_retention: cli.log_retention.unwrap_or(DEFAULT_LOG_RETENTION_ROWS),
            ..ServerConfig::default()
        };
        let code = run_server_blocking(config);
        std::process::exit(code);
    }

    let (mut user_cfg, cfg_warn) = UserConfig::load_default();
    if let Some(interval) = cli.interval {
        user_cfg.refresh_interval = interval;
    }
    if let Some(theme) = cli.theme {
        user_cfg.theme = theme;
    }
    if cli.no_pet {
        user_cfg.show_pet = false;
    }
    let startup_notice = cfg_warn.map(|w| format!("Config ignored ({w}); using defaults."));
    let code = run_tui(user_cfg, cli.desktop, startup_notice);
    std::process::exit(code);
}

fn run_status(host: &str, port: u16, auth_token: Option<&str>) -> i32 {
    match query_daemon_metrics(host, port, auth_token) {
        Ok(resp) if resp.status_code == 200 => {
            match serde_json::from_slice::<MetricsSnapshot>(&resp.body) {
                Ok(data) => {
                    println!("Cooler Btop Daemon: ONLINE (Port {port})");
                    println!("Host: {} | Uptime: {}", data.sys.hostname, data.sys.uptime);
                    println!(
                        "CPU Load: {}% | RAM: {}%",
                        data.cpu.total, data.mem.mem.percent
                    );
                    0
                }
                Err(_) => {
                    println!("Daemon returned invalid metrics payload");
                    1
                }
            }
        }
        Ok(resp) => {
            println!("Daemon returned status code {}", resp.status_code);
            1
        }
        Err(_) => {
            println!("Daemon is offline or unreachable. Start it with `cooler-btop --daemon`.");
            1
        }
    }
}
