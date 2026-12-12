//! The worker process: `media-processor worker`. The server keeps a pool of these (the same binary, run
//! again), each in its own process group with RLIMIT_AS. A worker reads one job per line on stdin, runs its ops in
//! order and writes one JSON line on stdout, then waits for the next job. The libraries start once per worker,
//! when the first op needs them. A crash, an out-of-memory or a timeout ends only this worker; the server starts a
//! new one. The server also replaces a worker after MMP_WORKER_MAX_JOBS jobs or above MMP_WORKER_MAX_RSS_MB.

use std::fs::File;
use std::io::{BufRead, Write};
use std::os::fd::FromRawFd;
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::job::{temp_output, Incoming, Op, Request, Work};
use crate::{ff, logcap, magick, media, vips};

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
    // The responses go to the real stdout; fd 1 becomes stderr, so no library can print into the protocol.
    let mut protocol = unsafe {
        let fd = libc::dup(1);
        assert!(fd >= 0, "dup stdout");
        libc::dup2(2, 1);
        File::from_raw_fd(fd)
    };
    logcap::install();
    ff::set_cpu_count(config.worker_threads);
    let pid = std::process::id();
    let mut libs = Libraries { versions: Map::new(), vips: false, magick: false };
    libs.versions.insert("ffmpeg".into(), json!(ff::version()));

    let mut jobs = 0u64;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        logcap::take(); // nothing from an earlier job
        let mut body = match serde_json::from_str::<Incoming>(&line) {
            Ok(incoming) => {
                let (work, timeout_secs) = incoming.into_parts();
                set_cpu_budget(timeout_secs);
                match work {
                    Work::Ops(request) => run_job(&request, config, &mut libs, pid),
                    Work::Check(r) => run_media(&mut libs, config, pid, |_| media::check(&r)),
                    Work::Process(r) => run_media(&mut libs, config, pid, |c| media::process(&r, c)),
                }
            }
            Err(e) => json!({ "ok": false, "error": format!("bad job: {e}") }),
        };
        jobs += 1;
        body["worker"] = json!({ "pid": pid, "jobs": jobs, "rss_kb": rss_kb(), "threads": threads(), "fds": fds() });
        let retire = body["retire"] == json!(true);
        let mut text = serde_json::to_vec(&body).unwrap();
        text.push(b'\n');
        if protocol.write_all(&text).and_then(|_| protocol.flush()).is_err() || retire {
            break;
        }
    }
    std::process::exit(0)
}

/// A media call: the libraries, the call, then the fields that every answer has.
fn run_media(libs: &mut Libraries, config: &Config, pid: u32, call: impl FnOnce(&Config) -> Value) -> Value {
    let started = Instant::now();
    let rss_before = reset_peak_rss();
    let cpu_before = cpu_ms();
    let mut body = match libs.vips(config) {
        Ok(()) => {
            libs.magick(config);
            call(config)
        }
        Err(e) => json!({ "status": "retry", "code": "OPTIMIZATION_TRANSIENT_FAILURE", "retryable": true,
                          "reason": "LIBRARY_FAILED", "message": e }),
    };
    body["ok"] = json!(true);
    body["pid"] = json!(pid);
    body["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
    body["mem"] = json!({ "rss_before_kb": rss_before, "peak_rss_kb": peak_rss_kb(), "cpu_ms": cpu_ms().saturating_sub(cpu_before) });
    body["versions"] = json!(libs.versions);
    body["log"] = json!(logcap::take());
    body
}

/// RLIMIT_CPU counts the whole life of the process, so each job gets "used so far + its budget". The budget is
/// only a backstop for a job that the server could not kill: the wall time × every CPU that the process can use,
/// so it never ends a job before the server's time limit does. (It was the time × MMP_WORKER_THREADS, but FFmpeg's
/// filter and decoder threads use more CPUs than that: a 4K Dolby Vision transcode got SIGXCPU.)
fn set_cpu_budget(wall_secs: u64) {
    let cpus = std::thread::available_parallelism().map(|n| n.get() as u64).unwrap_or(64);
    let secs = wall_secs.saturating_mul(cpus).saturating_add(30);
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        let used = (usage.ru_utime.tv_sec + usage.ru_stime.tv_sec) as u64;
        let lim = libc::rlimit { rlim_cur: (used + secs) as libc::rlim_t, rlim_max: libc::RLIM_INFINITY };
        libc::setrlimit(libc::RLIMIT_CPU, &lim);
    }
}

fn status_field(name: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with(name))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn rss_kb() -> Option<u64> {
    status_field("VmRSS:")
}

/// User + system CPU time of the process, all threads.
fn cpu_ms() -> u64 {
    unsafe {
        let mut u: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut u);
        let t = |v: libc::timeval| v.tv_sec as u64 * 1000 + v.tv_usec as u64 / 1000;
        t(u.ru_utime) + t(u.ru_stime)
    }
}

/// Peak RSS (VmHWM) since the last reset_peak_rss().
fn peak_rss_kb() -> Option<u64> {
    status_field("VmHWM:")
}

/// Sets the kernel's peak RSS counter back to the current RSS ("5" > /proc/self/clear_refs), so the
/// next VmHWM is the peak of one op. Returns the RSS at the reset.
fn reset_peak_rss() -> Option<u64> {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    rss_kb()
}

fn threads() -> Option<u64> {
    status_field("Threads:")
}

fn fds() -> Option<usize> {
    std::fs::read_dir("/proc/self/fd").ok().map(|d| d.count())
}

fn run_job(request: &Request, config: &Config, libs: &mut Libraries, pid: u32) -> Value {
    let started = Instant::now();
    let mut results = Vec::new();
    let mut failed = false;
    for op in &request.ops {
        if failed {
            results.push(json!({ "op": op.name(), "ok": false, "skipped": true }));
            continue;
        }
        let rss_before = reset_peak_rss();
        let cpu_before = cpu_ms();
        let t = Instant::now();
        let temp = op.output().map(|o| temp_output(o, pid));
        let temp_str = temp.as_ref().map(|p| p.to_string_lossy().into_owned());
        let mut outcome = run(op, &request.input, temp_str.as_deref(), config, libs);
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
        let mem = json!({ "rss_before_kb": rss_before, "peak_rss_kb": peak_rss_kb(), "rss_after_kb": rss_kb(),
            "cpu_ms": cpu_ms().saturating_sub(cpu_before) });
        results.push(match outcome {
            Ok(result) => json!({ "op": op.name(), "ok": true, "ms": ms, "mem": mem, "result": result }),
            Err(error) => {
                failed = true;
                if let Some(temp) = &temp {
                    let _ = std::fs::remove_file(temp);
                }
                json!({ "op": op.name(), "ok": false, "ms": ms, "mem": mem, "error": error })
            }
        });
    }

    json!({
        "ok": !failed,
        "pid": pid,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "versions": libs.versions,
        "results": results,
        "log": logcap::take(),
    })
}

fn run(op: &Op, input: &str, out: Option<&str>, config: &Config, libs: &mut Libraries) -> Result<Value, String> {
    let out = || out.ok_or_else(|| "no output".to_string());
    match op {
        Op::Probe => ff::probe(input),
        Op::Decodes { stream } => ff::decodes(input, stream),
        Op::TranscodeMp4 { crf, preset, include_audio, audio_stream, max_short_side, crop, trim, .. } => {
            ff::transcode_mp4(
                input,
                out()?,
                &ff::Encode {
                    crf: *crf,
                    preset,
                    include_audio: *include_audio,
                    audio_stream: *audio_stream,
                    max_short_side: *max_short_side,
                    threads: config.worker_threads,
                    trim: *trim,
                },
                *crop,
            )
        }
        Op::StoryMp4 { overlay, crop, crf, preset, include_audio, audio_stream, max_short_side, trim, .. } => ff::story_mp4(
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
                trim: *trim,
            },
        ),
        Op::RemuxMp4 { audio_stream, reencode_audio, audio_channels, .. } => {
            ff::remux_mp4(input, out()?, *audio_stream, *reencode_audio, *audio_channels)
        }
        Op::VideoThumbnail { cover_time_ms, width, .. } => ff::video_thumbnail(input, out()?, *cover_time_ms, *width),
        Op::FirstFrame { .. } => ff::first_frame(input, out()?),
        Op::AnimatedWebp { width, quality, .. } => ff::animated_webp(input, out()?, *width, *quality),
        Op::ImageWebp { quality, .. } => ff::image_webp(input, out()?, *quality),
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
