//! The job process: `media-processor job`. The server starts one for each request (the same binary, run
//! again), with the request on stdin, rlimits and its own process group. It starts only the libraries its ops
//! need, runs the ops in order, writes one JSON object on stdout and exits. A crash, an out-of-memory or a
//! timeout ends only this process.

use std::io::{Read, Write};
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::job::{temp_output, Op, Request};
use crate::{ff, logcap, magick, vips};

struct Libraries {
    versions: Map<String, Value>,
    vips: bool,
    magick: bool,
}

impl Libraries {
    fn vips(&mut self, config: &Config) -> Result<(), String> {
        if !self.vips {
            let v = vips::init(config.worker_threads as i32)?;
            self.versions.insert("vips".into(), json!(v));
            self.vips = true;
        }
        Ok(())
    }

    fn magick(&mut self, config: &Config) {
        if !self.magick {
            let v = magick::init(config.magick_memory_mb << 20, config.magick_map_mb << 20);
            self.versions.insert("imagemagick".into(), json!(v));
            self.magick = true;
        }
    }
}

pub fn main(config: &Config) -> ! {
    let mut input = String::new();
    let request: Result<Request, String> = std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| e.to_string())
        .and_then(|_| serde_json::from_str(&input).map_err(|e| e.to_string()));
    let request = match request {
        Ok(r) => r,
        Err(e) => finish(json!({ "ok": false, "error": format!("bad job: {e}") }), 2),
    };

    logcap::install();
    ff::set_cpu_count(config.worker_threads);
    let pid = std::process::id();
    let started = Instant::now();
    let mut libs = Libraries { versions: Map::new(), vips: false, magick: false };
    libs.versions.insert("ffmpeg".into(), json!(ff::version()));

    let mut results = Vec::new();
    let mut failed = false;
    for op in &request.ops {
        if failed {
            results.push(json!({ "op": op.name(), "ok": false, "skipped": true }));
            continue;
        }
        let t = Instant::now();
        let temp = op.output().map(|o| temp_output(o, pid));
        let temp_str = temp.as_ref().map(|p| p.to_string_lossy().into_owned());
        let mut outcome = run(op, &request.input, temp_str.as_deref(), config, &mut libs);
        if let (Ok(result), Some(temp), Some(output)) = (&mut outcome, &temp, op.output()) {
            match std::fs::rename(temp, output) {
                Ok(()) => {
                    let o = result.as_object_mut().unwrap();
                    o.insert("output".into(), json!(output));
                    o.insert("bytes".into(), json!(std::fs::metadata(output).map(|m| m.len()).ok()));
                    if is_ffmpeg_output(op) {
                        o.insert("output_info".into(), output_info(output));
                    }
                }
                Err(e) => outcome = Err(format!("rename {}: {e}", temp.display())),
            }
        }
        let ms = t.elapsed().as_millis() as u64;
        results.push(match outcome {
            Ok(result) => json!({ "op": op.name(), "ok": true, "ms": ms, "result": result }),
            Err(error) => {
                failed = true;
                if let Some(temp) = &temp {
                    let _ = std::fs::remove_file(temp);
                }
                json!({ "op": op.name(), "ok": false, "ms": ms, "error": error })
            }
        });
    }

    finish(
        json!({
            "ok": !failed,
            "pid": pid,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "versions": libs.versions,
            "results": results,
            "log": logcap::take(),
        }),
        0,
    )
}

fn run(op: &Op, input: &str, out: Option<&str>, config: &Config, libs: &mut Libraries) -> Result<Value, String> {
    let out = || out.ok_or_else(|| "no output".to_string());
    match op {
        Op::Probe => ff::probe(input),
        Op::Decodes { stream } => ff::decodes(input, stream),
        Op::TranscodeMp4 { crf, preset, include_audio, audio_stream, max_short_side, .. } => ff::transcode_mp4(
            input,
            out()?,
            &ff::Encode {
                crf: *crf,
                preset,
                include_audio: *include_audio,
                audio_stream: *audio_stream,
                max_short_side: *max_short_side,
                threads: config.worker_threads,
            },
        ),
        Op::StoryMp4 { overlay, crop, crf, preset, include_audio, audio_stream, max_short_side, .. } => ff::story_mp4(
            input,
            overlay.as_deref(),
            *crop,
            out()?,
            &ff::Encode {
                crf: *crf,
                preset,
                include_audio: *include_audio,
                audio_stream: *audio_stream,
                max_short_side: *max_short_side,
                threads: config.worker_threads,
            },
        ),
        Op::RemuxMp4 { audio_stream, reencode_audio, audio_channels, .. } => {
            ff::remux_mp4(input, out()?, *audio_stream, *reencode_audio, *audio_channels)
        }
        Op::VideoThumbnail { cover_time_ms, .. } => ff::video_thumbnail(input, out()?, *cover_time_ms),
        Op::FirstFrame { .. } => ff::first_frame(input, out()?),
        Op::AnimatedWebp { width, quality, .. } => ff::animated_webp(input, out()?, *width, *quality),
        Op::ImageWebp { .. } => ff::image_webp(input, out()?),
        Op::VipsHeader => {
            libs.vips(config)?;
            vips::header(input)
        }
        Op::Thumbnail { width, save, import_srgb, .. } => {
            libs.vips(config)?;
            vips::thumbnail(input, out()?, *width as i32, save, *import_srgb)
        }
        Op::MagickNormalize { cap, jpeg_size, .. } => {
            libs.magick(config);
            magick::normalize(input, out()?, *cap as usize, jpeg_size.as_deref())
        }
        Op::TestCrash => {
            // Rust's own SIGSEGV handler (stack overflow check) returns on a raised signal; use the default action.
            unsafe {
                libc::signal(libc::SIGSEGV, libc::SIG_DFL);
                libc::raise(libc::SIGSEGV);
            }
            Err("still alive".into())
        }
        Op::TestSleep { secs } => {
            std::thread::sleep(std::time::Duration::from_secs(*secs));
            Ok(json!({ "slept": secs }))
        }
        Op::TestAlloc { mb } => {
            let mut v: Vec<u8> = Vec::new();
            v.try_reserve_exact((*mb as usize) << 20).map_err(|e| format!("allocation of {mb} MB failed: {e}"))?;
            v.resize((*mb as usize) << 20, 1);
            Ok(json!({ "allocated_mb": mb, "check": v[v.len() / 2] }))
        }
    }
}

fn is_ffmpeg_output(op: &Op) -> bool {
    matches!(
        op,
        Op::TranscodeMp4 { .. } | Op::StoryMp4 { .. } | Op::RemuxMp4 { .. } | Op::VideoThumbnail { .. } | Op::FirstFrame { .. }
    )
}

/// A short probe of what we wrote, so the caller does not need a second request.
fn output_info(path: &str) -> Value {
    match ff::probe(path) {
        Ok(p) => {
            let v = &p["video"];
            json!({
                "format_name": p["format_name"],
                "duration_seconds": p["duration_seconds"],
                "width": v["width"], "height": v["height"], "video_codec": v["codec"],
                "pix_fmt": v["pix_fmt"], "color_transfer": v["color_transfer"],
                "audio_codec": p["audio_streams"].get(0).map(|a| a["codec"].clone()),
            })
        }
        Err(e) => json!({ "error": e }),
    }
}

fn finish(body: Value, code: i32) -> ! {
    let mut stdout = std::io::stdout().lock();
    let _ = serde_json::to_writer(&mut stdout, &body);
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
    std::process::exit(code)
}
