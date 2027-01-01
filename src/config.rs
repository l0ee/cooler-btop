//! Hardened optional user configuration (`~/.config/cooler-btop/config.toml`)
//! and built-in TUI theme definitions.

use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};

use crate::db::{absolutize, open_anchored_parent_dir};

pub const MIN_CONFIG_INTERVAL: f64 = 0.1;
pub const MAX_CONFIG_INTERVAL: f64 = 3600.0;
const MAX_CONFIG_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeName {
    #[default]
    Obsidian,
    Catppuccin,
    Nord,
    Gruvbox,
}

impl ThemeName {
    pub const ALL: [ThemeName; 4] = [
        ThemeName::Obsidian,
        ThemeName::Catppuccin,
        ThemeName::Nord,
        ThemeName::Gruvbox,
    ];

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "obsidian" | "default" => Some(Self::Obsidian),
            "catppuccin" | "catppuccin-mocha" | "mocha" => Some(Self::Catppuccin),
            "nord" => Some(Self::Nord),
            "gruvbox" | "gruvbox-dark" => Some(Self::Gruvbox),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Obsidian => "obsidian",
            Self::Catppuccin => "catppuccin",
            Self::Nord => "nord",
            Self::Gruvbox => "gruvbox",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Obsidian => "Obsidian",
            Self::Catppuccin => "Catppuccin",
            Self::Nord => "Nord",
            Self::Gruvbox => "Gruvbox",
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&t| t == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UserConfig {
    pub refresh_interval: f64,
    pub sort_key: &'static str,
    pub tree_view: bool,
    pub show_pet: bool,
    pub theme: ThemeName,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            refresh_interval: 1.0,
            sort_key: "cpu_percent",
            tree_view: false,
            show_pet: true,
            theme: ThemeName::Obsidian,
        }
    }
}

impl UserConfig {
    /// Resolve `~/.config/cooler-btop/config.toml` (honoring `XDG_CONFIG_HOME`).
    pub fn default_path() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() && Path::new(trimmed).is_absolute() {
                return Some(PathBuf::from(trimmed).join("cooler-btop/config.toml"));
            }
        }
        let home = std::env::var("HOME").ok()?;
        let trimmed = home.trim();
        if trimmed.is_empty() || !Path::new(trimmed).is_absolute() {
            return None;
        }
        Some(PathBuf::from(trimmed).join(".config/cooler-btop/config.toml"))
    }

    /// Load the user config from the default path if it exists; return defaults if absent.
    pub fn load_default() -> (Self, Option<String>) {
        let Some(path) = Self::default_path() else {
            return (Self::default(), None);
        };
        match Self::load_from_path(&path) {
            Ok(Some(cfg)) => (cfg, None),
            Ok(None) => (Self::default(), None),
            Err(err) => (Self::default(), Some(err)),
        }
    }

    /// Open and parse `path` using anchored `openat(..., O_NOFOLLOW | O_CLOEXEC)` + owner check.
    /// Returns `Ok(None)` when the file or its parent directory does not exist.
    pub fn load_from_path(path: &Path) -> Result<Option<Self>, String> {
        let abs = absolutize(path)?;
        let parent = abs
            .parent()
            .ok_or_else(|| "config path has no parent directory".to_string())?;
        let file_name_os = abs
            .file_name()
            .ok_or_else(|| "config path has no file name".to_string())?;
        let file_name = CString::new(file_name_os.as_bytes())
            .map_err(|_| "config path contains NUL byte".to_string())?;

        if !parent.exists() {
            return Ok(None);
        }

        let parent_fd = open_anchored_parent_dir(parent, false)?;
        // O_NONBLOCK prevents stalling on a FIFO before fstat rejects non-regular files.
        let fd = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                file_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP) => Err("config file must not be a symlink".to_string()),
                _ => Err(format!("could not open config file: {err}")),
            };
        }

        let file = unsafe { File::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
            return Err(format!(
                "could not stat config file: {}",
                std::io::Error::last_os_error()
            ));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err("config file must be a regular file".to_string());
        }
        let euid = unsafe { libc::geteuid() };
        if st.st_uid != euid {
            return Err("config file must be owned by the current user".to_string());
        }

        let mut raw = Vec::new();
        file.take((MAX_CONFIG_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .map_err(|e| format!("could not read config file: {e}"))?;
        if raw.len() > MAX_CONFIG_BYTES {
            return Err(format!(
                "config file exceeds maximum size of {MAX_CONFIG_BYTES} bytes"
            ));
        }
        let text =
            String::from_utf8(raw).map_err(|_| "config file must be valid UTF-8".to_string())?;
        Self::parse_toml(&text).map(Some)
    }

    /// Parse a flat TOML configuration file (supporting `#` comments and optional `[section]` headers).
    pub fn parse_toml(input: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
        for (line_idx, raw_line) in input.lines().enumerate() {
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                // Accept optional table headers like [ui] or [general].
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once('=') else {
                return Err(format!(
                    "config line {}: expected key = value",
                    line_idx + 1
                ));
            };
            let key = raw_key.trim().to_ascii_lowercase();
            let val = raw_val.trim();

            match key.as_str() {
                "refresh_interval" | "interval" => {
                    let parsed = val.parse::<f64>().map_err(|_| {
                        format!("config line {}: invalid refresh_interval", line_idx + 1)
                    })?;
                    if !parsed.is_finite()
                        || !(MIN_CONFIG_INTERVAL..=MAX_CONFIG_INTERVAL).contains(&parsed)
                    {
                        return Err(format!(
                            "config line {}: refresh_interval must be between {MIN_CONFIG_INTERVAL} and {MAX_CONFIG_INTERVAL}",
                            line_idx + 1
                        ));
                    }
                    cfg.refresh_interval = parsed;
                }
                "sort_key" | "sort" => {
                    let s = parse_toml_string(val).ok_or_else(|| {
                        format!("config line {}: sort_key must be a string", line_idx + 1)
                    })?;
                    cfg.sort_key = match s.trim().to_ascii_lowercase().as_str() {
                        "cpu" | "cpu_percent" => "cpu_percent",
                        "mem" | "memory" | "memory_percent" => "memory_percent",
                        other => {
                            return Err(format!(
                                "config line {}: unsupported sort_key '{other}' (expected cpu_percent or memory_percent)",
                                line_idx + 1
                            ));
                        }
                    };
                }
                "tree_view" | "tree" => {
                    cfg.tree_view = parse_toml_bool(val).ok_or_else(|| {
                        format!(
                            "config line {}: tree_view must be true or false",
                            line_idx + 1
                        )
                    })?;
                }
                "show_pet" | "pet" => {
                    cfg.show_pet = parse_toml_bool(val).ok_or_else(|| {
                        format!(
                            "config line {}: show_pet must be true or false",
                            line_idx + 1
                        )
                    })?;
                }
                "theme" => {
                    let s = parse_toml_string(val).ok_or_else(|| {
                        format!("config line {}: theme must be a string", line_idx + 1)
                    })?;
                    cfg.theme = ThemeName::parse(&s).ok_or_else(|| {
                        format!(
                            "config line {}: unknown theme '{s}' (expected obsidian, catppuccin, nord, or gruvbox)",
                            line_idx + 1
                        )
                    })?;
                }
                _ => {
                    // Ignore unknown keys for forward compatibility.
                }
            }
        }
        Ok(cfg)
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        Some(trimmed[1..trimmed.len() - 1].to_string())
    } else {
        None
    }
}

fn parse_toml_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
