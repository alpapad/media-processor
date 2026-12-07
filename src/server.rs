//! The HTTP server (axum on tokio). It never starts a media library. For each request it runs the same binary
//! again as `job`, in its own process group with rlimits, and kills the whole group on timeout.

use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::job::{temp_output, Request};

const MAX_STDOUT: usize = 8 << 20;
const MAX_STDERR: usize = 64 << 10;

#[derive(Default)]
struct Stats {
    requests: AtomicU64,
    ok: AtomicU64,
    bad_requests: AtomicU64,
    busy: AtomicU64,
    failed: AtomicU64,
    timeouts: AtomicU64,
}

struct AppState {
    config: Config,
    exe: PathBuf,
    slots: Arc<Semaphore>,
    stats: Stats,
}

pub fn main(config: Config) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(serve(config));
}

async fn serve(config: Config) {
    let exe = std::env::current_exe().expect("cannot find my own executable");
    let listener = tokio::net::TcpListener::bind(&config.listen)
        .await
        .unwrap_or_else(|e| panic!("cannot listen on {}: {e}", config.listen));
    eprintln!(
        "media-processor {} listening on {} (max {} jobs, {} threads each, {} MB each, root {:?})",
        env!("CARGO_PKG_VERSION"),
        config.listen,
        config.max_workers,
        config.worker_threads,
        config.worker_memory_mb,
        config.root
    );
    let state = Arc::new(AppState {
        slots: Arc::new(Semaphore::new(config.max_workers)),
        config,
        exe,
        stats: Stats::default(),
    });
    let app = Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route("/v1/process", post(process))
        .layer(DefaultBodyLimit::max(1 << 20))
        .with_state(state);
    axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await.expect("server failed");
    eprintln!("media-processor stopped; the running jobs finished first");
}

/// SIGTERM or Ctrl-C: stop taking requests, let the running jobs finish (Kubernetes'
/// terminationGracePeriodSeconds must be at least the longest job).
async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM");
    tokio::select! {
        _ = term.recv() => {},
        _ = tokio::signal::ctrl_c() => {},
    }
    eprintln!("shutdown requested");
}

async fn health(State(st): State<Arc<AppState>>) -> Json<Value> {
    let busy = st.config.max_workers - st.slots.available_permits();
    Json(json!({
        "ok": true,
        "pid": std::process::id(),
        "version": env!("CARGO_PKG_VERSION"),
        "busy": busy,
        "max_workers": st.config.max_workers,
    }))
}

async fn metrics(State(st): State<Arc<AppState>>) -> Response {
    let busy = st.config.max_workers - st.slots.available_permits();
    let s = &st.stats;
    let c = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let body = format!(
        "# TYPE mmp_workers_busy gauge\nmmp_workers_busy {busy}\n\
# TYPE mmp_workers_max gauge\nmmp_workers_max {}\n\
# TYPE mmp_requests_total counter\nmmp_requests_total {}\n\
# TYPE mmp_responses_total counter\n\
mmp_responses_total{{status=\"200\"}} {}\n\
mmp_responses_total{{status=\"400\"}} {}\n\
mmp_responses_total{{status=\"500\"}} {}\n\
mmp_responses_total{{status=\"503\"}} {}\n\
mmp_responses_total{{status=\"504\"}} {}\n",
        st.config.max_workers,
        c(&s.requests),
        c(&s.ok),
        c(&s.bad_requests),
        c(&s.failed),
        c(&s.busy),
        c(&s.timeouts),
    );
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response()
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

async fn process(State(st): State<Arc<AppState>>, body: Bytes) -> Response {
    st.stats.requests.fetch_add(1, Ordering::Relaxed);
    let request = serde_json::from_slice::<Request>(&body)
        .map_err(|e| format!("bad request: {e}"))
        .and_then(|r| r.validate(&st.config));
    let request = match request {
        Ok(r) => r,
        Err(e) => {
            st.stats.bad_requests.fetch_add(1, Ordering::Relaxed);
            return reply(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }));
        }
    };
    // No queue here: when every slot is busy, the caller retries (or another replica takes it).
    let Ok(permit) = st.slots.clone().try_acquire_owned() else {
        st.stats.busy.fetch_add(1, Ordering::Relaxed);
        let mut r = reply(StatusCode::SERVICE_UNAVAILABLE, json!({ "ok": false, "error": "all workers are busy" }));
        r.headers_mut().insert(header::RETRY_AFTER, "1".parse().unwrap());
        return r;
    };
    // The job runs in its own task: when the caller goes away (its HTTP timeout), axum drops this handler, but the
    // job still ends normally, renames its outputs and frees its slot. Nothing half-written stays behind.
    let job = tokio::spawn(async move {
        let response = run_job(&st, &request).await;
        drop(permit);
        response
    });
    job.await.unwrap_or_else(|e| {
        reply(StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "error": format!("job task: {e}") }))
    })
}

async fn read_limited<R: AsyncRead + Unpin>(mut r: R, max: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16 << 10];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < max {
                    let take = n.min(max - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    buf
}

fn stderr_lines(stderr: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stderr).lines().filter(|l| !l.trim().is_empty()).map(|l| format!("stderr: {l}")).collect()
}

fn signal_name(sig: i32) -> &'static str {
    match sig {
        libc::SIGKILL => "SIGKILL",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGABRT => "SIGABRT (often: out of memory under RLIMIT_AS)",
        libc::SIGXCPU => "SIGXCPU (CPU time limit)",
        libc::SIGBUS => "SIGBUS",
        _ => "signal",
    }
}

async fn run_job(st: &AppState, request: &Request) -> Response {
    let timeout = request.timeout(&st.config);
    let memory = st.config.worker_memory_mb << 20;
    let cpu_secs = timeout.as_secs() * st.config.worker_threads as u64 + 30;

    let mut cmd = tokio::process::Command::new(&st.exe);
    cmd.arg("job")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    // Between fork and exec: only async-signal-safe calls (setrlimit).
    unsafe {
        cmd.pre_exec(move || {
            let set = |res, v: u64| {
                let lim = libc::rlimit { rlim_cur: v as libc::rlim_t, rlim_max: v as libc::rlim_t };
                libc::setrlimit(res, &lim);
            };
            if memory > 0 {
                set(libc::RLIMIT_AS, memory);
            }
            set(libc::RLIMIT_CPU, cpu_secs);
            set(libc::RLIMIT_CORE, 0);
            Ok(())
        });
    }
    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            st.stats.failed.fetch_add(1, Ordering::Relaxed);
            return reply(StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "error": format!("cannot start a job: {e}") }));
        }
    };
    let pid = child.id().unwrap_or(0);
    let job = serde_json::to_vec(request).unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let work = async {
        let write = async move {
            let _ = stdin.write_all(&job).await;
            drop(stdin);
        };
        let (_, out, err, status) =
            tokio::join!(write, read_limited(stdout, MAX_STDOUT), read_limited(stderr, MAX_STDERR), child.wait());
        (out, err, status)
    };
    let outcome = tokio::time::timeout(timeout, work).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    let (out, err, status) = match outcome {
        Ok(v) => v,
        Err(_) => {
            // The whole process group: FFmpeg, libvips and ImageMagick threads all go.
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
            let _ = child.wait().await;
            remove_temp_outputs(request, pid);
            st.stats.timeouts.fetch_add(1, Ordering::Relaxed);
            return reply(
                StatusCode::GATEWAY_TIMEOUT,
                json!({ "ok": false, "pid": pid, "elapsed_ms": elapsed_ms,
                        "error": format!("timeout after {} s; the job was killed", timeout.as_secs()) }),
            );
        }
    };
    let status = match status {
        Ok(s) => s,
        Err(e) => {
            st.stats.failed.fetch_add(1, Ordering::Relaxed);
            return reply(StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "error": format!("wait: {e}") }));
        }
    };

    if status.success() {
        if let Ok(mut body) = serde_json::from_slice::<Value>(&out) {
            if let Some(log) = body.get_mut("log").and_then(Value::as_array_mut) {
                log.extend(stderr_lines(&err).into_iter().map(Value::String));
            }
            st.stats.ok.fetch_add(1, Ordering::Relaxed);
            return reply(StatusCode::OK, body);
        }
    }
    remove_temp_outputs(request, pid);
    st.stats.failed.fetch_add(1, Ordering::Relaxed);
    let error = match (status.signal(), status.code()) {
        (Some(sig), _) => format!("the job was killed by signal {sig} {}", signal_name(sig)),
        (None, Some(code)) => format!("the job ended with code {code}"),
        _ => "the job ended".to_string(),
    };
    reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "ok": false, "pid": pid, "elapsed_ms": elapsed_ms, "error": error,
                "stdout": String::from_utf8_lossy(&out[..out.len().min(4096)]), "log": stderr_lines(&err) }),
    )
}

/// A killed or crashed job cannot clean up. Its half-written outputs have names with its pid.
fn remove_temp_outputs(request: &Request, pid: u32) {
    for output in request.outputs() {
        let _ = std::fs::remove_file(temp_output(output, pid));
    }
}
