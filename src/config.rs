//! Settings from environment variables. The server and the job processes read the same variables.

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub listen: String,
    /// Jobs at the same time. One more request gets 503 at once (the caller retries).
    pub max_workers: usize,
    /// Upper limit of the time of one request, whatever its ops add up to.
    pub max_timeout_secs: u64,
    /// Address space of a job process (RLIMIT_AS). 0 = no limit.
    pub worker_memory_mb: u64,
    /// CPUs a job uses: FFmpeg's CPU count (every "auto" thread count, the filter graph too),
    /// x264 threads and libvips concurrency.
    pub worker_threads: u32,
    /// When set, every input and output must be inside this folder.
    pub root: Option<PathBuf>,
    /// A worker is replaced after this many jobs (0 = never).
    pub worker_max_jobs: u64,
    /// A worker is replaced when its RSS after a job is above this (0 = never).
    pub worker_max_rss_mb: u64,
    pub magick_memory_mb: u64,
    pub magick_map_mb: u64,
    /// Adds test_crash, test_sleep and test_alloc, to show the isolation.
    pub test_ops: bool,
    /// The work folders of `/v1/media/run` (the downloads and the outputs before the upload).
    pub work_dir: PathBuf,
    /// A PEM file of root certificates instead of the built-in Mozilla roots (a private CA).
    pub ca_file: Option<String>,
}

fn var<T: std::str::FromStr>(name: &str, default: T) -> T {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("{name}: cannot read '{v}'")),
        _ => default,
    }
}

impl Config {
    pub fn from_env() -> Config {
        Config::read()
    }

    fn read() -> Config {
        Config {
            listen: var("MMP_LISTEN", "0.0.0.0:8086".to_string()),
            max_workers: var("MMP_MAX_WORKERS", 4usize).max(1),
            max_timeout_secs: var("MMP_MAX_TIMEOUT_SECS", 3600u64).max(1),
            worker_memory_mb: var("MMP_WORKER_MEMORY_MB", 3072u64),
            worker_threads: var("MMP_WORKER_THREADS", 2u32).max(1),
            root: std::env::var("MMP_ROOT")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(|v| std::fs::canonicalize(&v).unwrap_or_else(|e| panic!("MMP_ROOT {v}: {e}"))),
            worker_max_jobs: var("MMP_WORKER_MAX_JOBS", 500u64),
            worker_max_rss_mb: var("MMP_WORKER_MAX_RSS_MB", 1024u64),
            magick_memory_mb: var("MMP_MAGICK_MEMORY_MB", 256u64),
            magick_map_mb: var("MMP_MAGICK_MAP_MB", 512u64),
            test_ops: var("MMP_TEST_OPS", 0u8) == 1,
            work_dir: std::env::var("MMP_WORK_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir),
            ca_file: std::env::var("MMP_CA_FILE").ok().filter(|v| !v.trim().is_empty()),
        }
    }
}
