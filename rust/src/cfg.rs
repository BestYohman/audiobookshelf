//! Options and folders, fixed after the start.
use crate::util::posix;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD_NUMBER: i64 = 1;

pub struct Cfg {
    /// Folder of the database, with forward slashes
    pub config: String,
    /// Folder of covers, logs, cache and backups, with forward slashes
    pub metadata: String,
    pub port: String,
    pub host: Option<String>,
    pub source: String,
    /// For example "/audiobookshelf", or empty
    pub base: String,
    pub x_accel: Option<String>,
    pub allow_cors: bool,
    /// None: requests to private addresses are blocked. Some(empty): allowed. Some(hosts): only those hosts are allowed.
    pub ssrf_allow: Option<Vec<String>>,
    pub podcast_download_timeout: u64,
    pub max_failed_episode_checks: i64,
}

static CFG: OnceLock<Cfg> = OnceLock::new();

pub fn cfg() -> &'static Cfg {
    CFG.get().expect("options are set at the start")
}

pub fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub fn env_num(name: &str) -> Option<i64> {
    env(name)?.trim().parse::<f64>().ok().map(|v| v as i64)
}

fn absolute(path: &str) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path))
}

fn normalize_base(base: &str) -> String {
    let base = base.trim();
    if base.is_empty() || base == "/" {
        return String::new();
    }
    let base = if base.starts_with('/') { base.to_string() } else { format!("/{base}") };
    base.strip_suffix('/').unwrap_or(&base).to_string()
}

fn allowed_private_hosts() -> Option<Vec<String>> {
    if env("EXP_PROXY_SUPPORT").as_deref() == Some("1") || env("DISABLE_SSRF_REQUEST_FILTER").as_deref() == Some("1") {
        return Some(vec![]);
    }
    let hosts: Vec<String> = env("SSRF_REQUEST_FILTER_WHITELIST")?.split(',').map(|h| h.trim().to_string()).filter(|h| !h.is_empty()).collect();
    (!hosts.is_empty()).then_some(hosts)
}

/// Options from the command line win over environment variables, like in the original.
pub fn init() -> &'static Cfg {
    let mut options = std::collections::HashMap::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name.to_string(), Some(value.to_string())),
            _ => (arg, None),
        };
        let key = match name.as_str() {
            "--config" | "-c" => "config",
            "--metadata" | "-m" => "metadata",
            "--port" | "-p" => "port",
            "--host" | "-h" => "host",
            "--source" | "-s" => "source",
            "--version" | "-v" => {
                println!("{VERSION}");
                std::process::exit(0);
            }
            other => {
                eprintln!("Unknown option {other}");
                continue;
            }
        };
        if let Some(value) = inline.or_else(|| args.next()) {
            options.insert(key, value);
        }
    }
    let mut pick = |name: &str, var: &str| options.remove(name).filter(|v| !v.is_empty()).or_else(|| env(var));

    let config = pick("config", "CONFIG_PATH").unwrap_or_else(|| "config".into());
    let metadata = pick("metadata", "METADATA_PATH").unwrap_or_else(|| "metadata".into());
    let cfg = Cfg {
        config: posix(&absolute(&config)),
        metadata: posix(&absolute(&metadata)),
        port: pick("port", "PORT").unwrap_or_else(|| "3333".into()),
        host: pick("host", "HOST"),
        source: pick("source", "SOURCE").unwrap_or_else(|| "debian".into()),
        base: normalize_base(&std::env::var("ROUTER_BASE_PATH").unwrap_or_else(|_| "/audiobookshelf".into())),
        x_accel: env("USE_X_ACCEL"),
        allow_cors: env("ALLOW_CORS").as_deref() == Some("1"),
        ssrf_allow: allowed_private_hosts(),
        podcast_download_timeout: env_num("PODCAST_DOWNLOAD_TIMEOUT").filter(|v| *v > 0).unwrap_or(30000) as u64,
        max_failed_episode_checks: env_num("MAX_FAILED_EPISODE_CHECKS").unwrap_or(24),
    };
    CFG.get_or_init(|| cfg)
}

/// A path inside the metadata folder
pub fn metadata_path(parts: &[&str]) -> String {
    let mut path = cfg().metadata.trim_end_matches('/').to_string();
    for part in parts {
        path.push('/');
        path.push_str(part);
    }
    path
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| PathBuf::from("."))
}
