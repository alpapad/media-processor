//! media-processor: an HTTP service for the core backend's media work. FFmpeg, libvips and ImageMagick 7 are
//! linked into this one static executable. Each request runs in a new process of this same executable
//! (`job`), so a crash, an out-of-memory or a timeout ends only that request.
//!
//!   media-processor [serve]   the HTTP server (default)
//!   media-processor job       one job: request JSON on stdin, result JSON on stdout (started by serve)
//!   media-processor version   library versions

mod config;
mod ff;
mod job;
mod logcap;
mod magick;
mod server;
mod vips;
mod worker;

fn main() {
    let config = config::Config::from_env();
    match std::env::args().nth(1).as_deref().unwrap_or("serve") {
        "serve" => server::main(config),
        "job" => worker::main(&config),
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
            eprintln!("unknown command {other}: use serve, job or version");
            std::process::exit(2);
        }
    }
}
