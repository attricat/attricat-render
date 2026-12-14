//! The service's settings, from the environment.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Config {
    /// The bearer token every request but `/health` must carry.
    pub token: String,
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    pub concurrency: usize,
    pub max_request_bytes: usize,
    pub max_output_bytes: usize,
    pub max_pages: usize,
    pub memory_bytes: u64,
    pub cpu_seconds: u64,
    pub timeout: Duration,
    pub retention: Duration,
    /// How often expired results are deleted.
    pub sweep_interval: Duration,
    /// The binary run as the render child: this one.
    pub program: PathBuf,
}

/// The data directory when RENDER_DATA_DIR is unset: the system one if it
/// exists, else `./data`.
pub const SYSTEM_DATA_DIR: &str = "/var/lib/attricat-render";

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let program = std::env::current_exe()
            .map_err(|error| format!("this program's path is unknown: {error}"))?;
        Self::from_lookup(|name| std::env::var(name).ok(), program)
    }

    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
        program: PathBuf,
    ) -> Result<Self, String> {
        let token = lookup("RENDER_TOKEN").unwrap_or_default();
        if token.is_empty() {
            return Err("RENDER_TOKEN is unset or empty; refusing to start".into());
        }
        let number = |name: &str, default: u64| -> Result<u64, String> {
            match lookup(name) {
                None => Ok(default),
                Some(value) if value.trim().is_empty() => Ok(default),
                Some(value) => value
                    .trim()
                    .parse()
                    .map_err(|_| format!("{name} must be a whole number, not {value:?}")),
            }
        };
        let positive = |name: &str, default: u64| -> Result<u64, String> {
            match number(name, default)? {
                0 => Err(format!("{name} must be at least 1")),
                value => Ok(value),
            }
        };
        let bind = lookup("RENDER_BIND").unwrap_or_else(|| "0.0.0.0:8080".into());
        let bind = bind
            .parse()
            .map_err(|_| format!("RENDER_BIND must be an address and port, not {bind:?}"))?;
        let data_dir = match lookup("RENDER_DATA_DIR").filter(|dir| !dir.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None if Path::new(SYSTEM_DATA_DIR).is_dir() => PathBuf::from(SYSTEM_DATA_DIR),
            None => PathBuf::from("data"),
        };
        Ok(Config {
            token,
            bind,
            data_dir,
            concurrency: positive("RENDER_CONCURRENCY", 2)? as usize,
            max_request_bytes: positive("RENDER_MAX_REQUEST_BYTES", 33_554_432)? as usize,
            max_output_bytes: positive("RENDER_MAX_OUTPUT_BYTES", 67_108_864)? as usize,
            max_pages: positive("RENDER_MAX_PAGES", 500)? as usize,
            memory_bytes: positive("RENDER_MEMORY_BYTES", 536_870_912)?,
            cpu_seconds: positive("RENDER_CPU_SECONDS", 30)?,
            timeout: Duration::from_secs(positive("RENDER_TIMEOUT_SECONDS", 60)?),
            retention: Duration::from_secs(number("RENDER_RETENTION_SECONDS", 86_400)?),
            sweep_interval: Duration::from_secs(60),
            program,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(pairs: &[(&str, &str)]) -> Result<Config, String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|name| map.get(name).cloned(), "/bin/true".into())
    }

    #[test]
    fn a_token_is_required() {
        assert!(config(&[]).is_err());
        assert!(config(&[("RENDER_TOKEN", "")]).is_err());
        let config = config(&[("RENDER_TOKEN", "t")]).unwrap();
        assert_eq!(config.bind.to_string(), "0.0.0.0:8080");
        assert_eq!(config.concurrency, 2);
        assert_eq!(config.memory_bytes, 536_870_912);
        assert_eq!(config.timeout, Duration::from_secs(60));
        assert_eq!(config.retention, Duration::from_secs(86_400));
    }

    #[test]
    fn numbers_are_checked() {
        assert!(config(&[("RENDER_TOKEN", "t"), ("RENDER_CONCURRENCY", "0")]).is_err());
        assert!(config(&[("RENDER_TOKEN", "t"), ("RENDER_MAX_PAGES", "many")]).is_err());
        let config = config(&[("RENDER_TOKEN", "t"), ("RENDER_MAX_PAGES", "7")]).unwrap();
        assert_eq!(config.max_pages, 7);
    }
}
