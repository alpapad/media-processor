//! Runs in the forked child: one request, then the process ends. A crash or an out-of-memory here ends only
//! this request; the server answers 500 for it (see main.rs).

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::http::{self, Request};
use crate::json::Json;
use crate::{magick, probe, sys, vips};

pub fn serve(mut stream: TcpStream, config: &Config) -> ! {
    sys::own_process_group();
    if config.worker_memory_bytes > 0 {
        sys::set_limit(sys::RLIMIT_AS, config.worker_memory_bytes);
    }
    sys::set_limit(sys::RLIMIT_CPU, config.worker_cpu_seconds);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));

    let (status, body) = match http::read_request(&mut stream) {
        Err(e) => (400, error_body(&e)),
        Ok(request) => route(&request, config),
    };
    http::write_json(&mut stream, status, &body);
    drop(stream);
    sys::exit_now(0)
}

fn error_body(message: &str) -> Json {
    Json::obj().with("ok", false).with("error", message).with("pid", sys::pid())
}

fn route(request: &Request, config: &Config) -> (u16, Json) {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/health") => (200, Json::obj().with("ok", true).with("pid", sys::pid())),
        ("POST", "/v1/process") => match std::str::from_utf8(&request.body).map_err(|_| "body is not UTF-8".to_owned())
            .and_then(Json::parse)
        {
            Err(e) => (400, error_body(&format!("bad JSON: {e}"))),
            Ok(json) => match process(&json, config) {
                Ok(body) => (200, body),
                Err(e) => (400, error_body(&e)),
            },
        },
        (_, "/health" | "/v1/process") => (405, error_body("method not allowed")),
        _ => (404, error_body("not found")),
    }
}

/// Paths must be absolute; with MMP_ROOT set, they must also be inside it (after symbolic links are resolved).
fn checked_path(path: &str, root: Option<&Path>, existing: bool) -> Result<String, String> {
    let given = Path::new(path);
    if !given.is_absolute() {
        return Err(format!("path must be absolute: {path}"));
    }
    let Some(root) = root else { return Ok(path.to_owned()) };
    let resolved: PathBuf = if existing {
        given.canonicalize().map_err(|e| format!("{path}: {e}"))?
    } else {
        let parent = given.parent().ok_or("output has no folder")?;
        let name = given.file_name().ok_or("output has no file name")?;
        parent.canonicalize().map_err(|e| format!("{}: {e}", parent.display()))?.join(name)
    };
    if resolved.starts_with(root) {
        Ok(resolved.to_string_lossy().into_owned())
    } else {
        Err(format!("path is outside MMP_ROOT: {path}"))
    }
}

fn process(request: &Json, config: &Config) -> Result<Json, String> {
    let started = Instant::now();
    let root = config.root.as_deref();
    let input = checked_path(request.str_field("input").ok_or("'input' is required")?, root, true)?;
    let ops = request.get("ops").and_then(Json::as_array).ok_or("'ops' must be an array")?;
    if ops.is_empty() || ops.len() > 16 {
        return Err("'ops' must have 1 to 16 operations".into());
    }
    let op_names: Vec<&str> = ops.iter().map(|op| op.str_field("op").unwrap_or("")).collect();

    // Start each library only when the request needs it.
    probe::capture_log();
    let mut versions = Json::obj();
    if op_names.iter().any(|name| matches!(*name, "vips_header" | "thumbnail")) {
        let concurrency = request.int_field("vips_concurrency", config.vips_concurrency, 1, 16)? as i32;
        versions = versions.with("libvips", vips::init(concurrency)?);
    }
    if op_names.contains(&"magick_normalize") {
        versions = versions.with("imagemagick", magick::init(config.magick_memory_bytes, config.magick_map_bytes));
    }

    let mut results = Vec::new();
    let mut all_ok = true;
    for (op, name) in ops.iter().zip(&op_names) {
        let op_started = Instant::now();
        let outcome = run_op(name, op, &input, root, config);
        let entry = Json::obj().with("op", *name).with("ms", op_started.elapsed().as_millis() as u64);
        results.push(match outcome {
            Ok(result) => entry.with("ok", true).with("result", result),
            Err(error) => {
                all_ok = false;
                entry.with("ok", false).with("error", error)
            }
        });
    }
    Ok(Json::obj()
        .with("ok", all_ok)
        .with("pid", sys::pid())
        .with("elapsed_ms", started.elapsed().as_millis() as u64)
        .with("versions", versions)
        .with("results", Json::Arr(results))
        .with("log", Json::Arr(probe::take_log().into_iter().map(Json::from).collect())))
}

fn run_op(name: &str, op: &Json, input: &str, root: Option<&Path>, config: &Config) -> Result<Json, String> {
    match name {
        "probe" => probe::probe(input),
        "vips_header" => vips::header(input),
        "thumbnail" => {
            let output = checked_path(op.str_field("output").ok_or("'output' is required")?, root, false)?;
            let width = op.int_field("width", 1080, 1, 20_000)? as i32;
            let save = op.str_field("save").unwrap_or("Q=80,strip");
            let import_srgb = op.get("import_srgb").and_then(Json::as_bool).unwrap_or(false);
            vips::thumbnail(input, &output, width, save, import_srgb)
        }
        "magick_normalize" => {
            let output = checked_path(op.str_field("output").ok_or("'output' is required")?, root, false)?;
            let cap = op.int_field("cap", 4096, 1, 20_000)? as usize;
            magick::normalize(input, &output, cap, op.str_field("jpeg_size"))
        }
        // Test operations, to show the isolation. Only with MMP_TEST_OPS=1.
        "test_crash" if config.test_ops => {
            std::process::abort();
        }
        "test_sleep" if config.test_ops => {
            std::thread::sleep(Duration::from_secs(op.int_field("seconds", 5, 0, 3600)? as u64));
            Ok(Json::obj())
        }
        "test_alloc" if config.test_ops => {
            let mb = op.int_field("mb", 1024, 1, 1 << 20)? as usize;
            // Past MMP_WORKER_MEMORY_MB the allocation fails and the child aborts; the server answers 500.
            let blocks: Vec<Vec<u8>> = (0..mb).map(|_| vec![1u8; 1 << 20]).collect();
            Ok(Json::obj().with("allocated_mb", blocks.len() as u64))
        }
        _ => Err(format!("unknown op '{name}'")),
    }
}
