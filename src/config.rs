//! Settings from environment variables.

use std::path::PathBuf;

pub struct Config {
    pub listen: String,
    /// Children that run at the same time. More connections wait in the listen queue.
    pub max_workers: usize,
    pub timeout_secs: u64,
    /// RLIMIT_AS of a child; 0 = no limit.
    pub worker_memory_bytes: u64,
    pub worker_cpu_seconds: u64,
    /// When set, every input and output path must be inside this folder.
    pub root: Option<PathBuf>,
    pub vips_concurrency: i64,
    pub magick_memory_bytes: u64,
    pub magick_map_bytes: u64,
    pub test_ops: bool,
}

fn var<T: std::str::FromStr>(name: &str, default: T) -> T {
    match std::env::var(name) {
        Ok(value) => value.trim().parse().unwrap_or_else(|_| panic!("{name} is not valid: {value}")),
        Err(_) => default,
    }
}

impl Config {
    pub fn from_env() -> Config {
        const MB: u64 = 1024 * 1024;
        Config {
            listen: var("MMP_LISTEN", "0.0.0.0:8086".to_owned()),
            max_workers: var("MMP_MAX_WORKERS", 4usize).max(1),
            timeout_secs: var("MMP_TIMEOUT_SECS", 120u64),
            worker_memory_bytes: var("MMP_WORKER_MEMORY_MB", 2048u64) * MB,
            worker_cpu_seconds: var("MMP_WORKER_CPU_SECS", 300u64),
            root: std::env::var("MMP_ROOT").ok().filter(|v| !v.is_empty()).map(|v| {
                PathBuf::from(&v).canonicalize().unwrap_or_else(|e| panic!("MMP_ROOT {v}: {e}"))
            }),
            vips_concurrency: var("MMP_VIPS_CONCURRENCY", 2i64),
            magick_memory_bytes: var("MMP_MAGICK_MEMORY_MB", 256u64) * MB,
            magick_map_bytes: var("MMP_MAGICK_MAP_MB", 512u64) * MB,
            test_ops: var("MMP_TEST_OPS", 0u8) == 1,
        }
    }
}
