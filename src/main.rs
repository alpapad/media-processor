//! media-processor: an HTTP service for the core backend's media work. FFmpeg, libvips and ImageMagick 7 are
//! linked into this one static executable. The server keeps a pool of worker processes (this same executable,
//! `worker`); a crash, an out-of-memory or a timeout ends only one worker, and the server starts a new one.
//!
//!   media-processor [serve]   the HTTP server (default)
//!   media-processor worker    a worker: one job per line on stdin, one result per line on stdout
//!   media-processor version   library versions

mod clean;
mod config;
mod dovi;
mod ff;
mod job;
mod logcap;
mod magick;
mod net;
mod rules;
mod run;
mod server;
mod vips;
mod worker;

fn main() {
    let config = config::Config::from_env();
    match std::env::args().nth(1).as_deref().unwrap_or("serve") {
        "serve" => server::main(config),
        "worker" | "job" => worker::main(&config),
        "version" => {
            let vips = vips::init(1).unwrap_or_else(|e| e);
            let magick = magick::init(64 << 20, 64 << 20);
            println!(
                "{}",
                serde_json::json!({
                    "media-processor": env!("CARGO_PKG_VERSION"),
                    "ffmpeg": ff::version(), "vips": vips, "imagemagick": magick,
                })
            );
        }
        other => {
            eprintln!("unknown command {other}: use serve, worker or version");
            std::process::exit(2);
        }
    }
}
