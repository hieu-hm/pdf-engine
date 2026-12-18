//! Settings: a TOML file (first argument, or `PDF_ENGINE_CONFIG`), then a few
//! environment variables over it.

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Address to listen on.
    pub listen: String,
    /// Chrome, Chromium or chrome-headless-shell; looked up on PATH when unset.
    pub chrome: Option<PathBuf>,
    /// Chrome's sandbox; unset = on where it can start (not as root, not under
    /// Ubuntu's AppArmor rule on unprivileged user namespaces).
    pub sandbox: Option<bool>,
    /// Extra Chrome command-line switches.
    pub chrome_args: Vec<String>,
    /// Chrome processes kept running.
    pub browsers: usize,
    /// Documents loaded or printed at the same time, all jobs together.
    pub tabs: usize,
    /// Header/footer sheets printed per tab: the overlay of a long job is split.
    pub overlay_sheets_per_tab: usize,
    /// Resources Odoo uploaded, by SHA-256.
    pub cache_dir: PathBuf,
    pub cache_max_mb: u64,
    /// A job running longer is abandoned.
    pub job_timeout_secs: u64,
    /// A Chrome call unanswered this long fails the job.
    pub call_timeout_secs: u64,
    /// Largest request body (a render request carries every record's HTML).
    pub max_request_mb: usize,
    /// Client name = bearer token. Empty: no authentication (local use only).
    pub tokens: HashMap<String, String>,
}

impl Default for Config {
    fn default() -> Self {
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        Self {
            listen: "127.0.0.1:8090".into(),
            chrome: None,
            sandbox: None,
            chrome_args: Vec::new(),
            browsers: 2,
            tabs: (cpus / 2).clamp(2, 16),
            overlay_sheets_per_tab: 100,
            cache_dir: env::temp_dir().join("pdf-engine-cache"),
            cache_max_mb: 2048,
            job_timeout_secs: 900,
            call_timeout_secs: 300,
            max_request_mb: 512,
            tokens: HashMap::new(),
        }
    }
}

pub fn load() -> Result<Config> {
    let path = env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .or_else(|| env::var_os("PDF_ENGINE_CONFIG").map(PathBuf::from));
    let mut cfg = match &path {
        Some(p) => {
            let text = std::fs::read_to_string(p).with_context(|| format!("cannot read {}", p.display()))?;
            toml::from_str(&text).with_context(|| format!("invalid configuration {}", p.display()))?
        }
        None => Config::default(),
    };
    if let Ok(v) = env::var("PDF_ENGINE_LISTEN") {
        cfg.listen = v;
    }
    if let Some(v) = env::var_os("PDF_ENGINE_CHROME") {
        cfg.chrome = Some(v.into());
    }
    if let Ok(v) = env::var("PDF_ENGINE_TOKEN") {
        cfg.tokens.insert("default".into(), v);
    }
    Ok(cfg)
}

const BINARY_NAMES: &[&str] = &[
    "chrome-headless-shell",
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "chrome",
];

fn on_path(name: &Path) -> Option<PathBuf> {
    if name.is_file() {
        return Some(name.to_path_buf());
    }
    let paths = env::var_os("PATH")?;
    env::split_paths(&paths).map(|dir| dir.join(name)).find(|p| p.is_file())
}

impl Config {
    pub fn chrome_binary(&self) -> Option<PathBuf> {
        match &self.chrome {
            Some(p) => on_path(p),
            None => BINARY_NAMES.iter().find_map(|n| on_path(Path::new(n))),
        }
    }
}

/// Whether Chrome's sandbox can start here.
pub fn sandbox_supported() -> bool {
    if !cfg!(unix) {
        return true;
    }
    let root = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2).map(|euid| euid == "0"))
        })
        .unwrap_or(false);
    if root {
        return false;
    }
    match std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns") {
        Ok(v) => v.trim() != "1",
        Err(_) => true,
    }
}
