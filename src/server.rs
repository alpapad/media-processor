//! The HTTP server (axum on tokio). It never starts a media library. It keeps a pool of worker processes (the same
//! binary, run again as `worker`), each in its own process group with RLIMIT_AS, and sends each request to one
//! idle worker as a JSON line. A worker that crashes or times out is killed (its whole process group) and a new one
//! is started. A worker is also replaced after MMP_WORKER_MAX_JOBS jobs or when its RSS is above
//! MMP_WORKER_MAX_RSS_MB, so a slow leak or heap fragmentation in a library cannot grow without end.

use std::collections::{BTreeMap, VecDeque};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::job::{check_media_paths, temp_output, Envelope, Request, Work};

const STDERR_TAIL: usize = 200;

#[derive(Default)]
struct Stats {
    requests: AtomicU64,
    ok: AtomicU64,
    bad_requests: AtomicU64,
    busy: AtomicU64,
    failed: AtomicU64,
    timeouts: AtomicU64,
    workers_started: AtomicU64,
    workers_recycled: AtomicU64,
    workers_lost: AtomicU64,
}

struct Worker {
    child: Child,
    pid: u32,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// The last lines the worker wrote on stderr (libvips, glib, ImageMagick); FFmpeg's go to the job's `log`.
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

struct AppState {
    config: Config,
    exe: PathBuf,
    /// Every worker.
    slots: Arc<Semaphore>,
    /// The workers that `/v1/process` and `/v1/media/process` may use: all but MMP_CHECK_WORKERS, so an upload's
    /// check always finds a worker when long video jobs hold the others.
    heavy: Arc<Semaphore>,
    idle: Mutex<Vec<Worker>>,
    /// pid -> what the worker reported after its last job (jobs, rss_kb, threads, fds).
    workers: Mutex<BTreeMap<u32, Value>>,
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
    let state = Arc::new(AppState {
        slots: Arc::new(Semaphore::new(config.max_workers)),
        heavy: Arc::new(Semaphore::new(config.max_workers - config.check_workers)),
        idle: Mutex::new(Vec::new()),
        workers: Mutex::new(BTreeMap::new()),
        config,
        exe,
        stats: Stats::default(),
    });
    // Pre-fork the whole pool, so the first requests do not wait for a start.
    for _ in 0..state.config.max_workers {
        let w = spawn_worker(&state).expect("cannot start a worker");
        state.idle.lock().unwrap().push(w);
    }
    let c = &state.config;
    eprintln!(
        "media-processor {} listening on {} ({} workers, {} threads and {} MB each, recycled after {} jobs \
         or {} MB RSS, root {:?})",
        env!("CARGO_PKG_VERSION"),
        c.listen,
        c.max_workers,
        c.worker_threads,
        c.worker_memory_mb,
        c.worker_max_jobs,
        c.worker_max_rss_mb,
        c.root
    );
    let app = Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route("/v1/process", post(process))
        .route("/v1/media/check", post(media_check))
        .route("/v1/media/process", post(media_process))
        .layer(DefaultBodyLimit::max(1 << 20))
        .with_state(state.clone());
    axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await.expect("server failed");
    let idle = std::mem::take(&mut *state.idle.lock().unwrap());
    for w in idle {
        retire(w);
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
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

fn spawn_worker(st: &AppState) -> std::io::Result<Worker> {
    let memory = st.config.worker_memory_mb << 20;
    let mut cmd = tokio::process::Command::new(&st.exe);
    cmd.arg("worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    // Between fork and exec: only async-signal-safe calls (setrlimit). The worker sets its own CPU limit per job.
    unsafe {
        cmd.pre_exec(move || {
            let set = |res, v: u64| {
                let lim = libc::rlimit { rlim_cur: v as libc::rlim_t, rlim_max: v as libc::rlim_t };
                libc::setrlimit(res, &lim);
            };
            if memory > 0 {
                set(libc::RLIMIT_AS, memory);
            }
            set(libc::RLIMIT_CORE, 0);
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let pid = child.id().unwrap_or(0);
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let stderr = child.stderr.take().unwrap();
    let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
    let tail = stderr_tail.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("[worker {pid}] {line}");
            let mut t = tail.lock().unwrap();
            if t.len() == STDERR_TAIL {
                t.pop_front();
            }
            t.push_back(line);
        }
    });
    st.stats.workers_started.fetch_add(1, Ordering::Relaxed);
    st.workers.lock().unwrap().insert(pid, json!({ "jobs": 0 }));
    Ok(Worker { child, pid, stdin, stdout, stderr_tail })
}

/// Ends a worker normally: no more input, so it exits; reaped in the background.
fn retire(w: Worker) {
    let Worker { mut child, stdin, .. } = w;
    drop(stdin);
    tokio::spawn(async move {
        if tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await.is_err() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    });
}

/// Kills a worker and its process group, and waits for it.
async fn kill(w: &mut Worker) -> Option<std::process::ExitStatus> {
    unsafe { libc::kill(-(w.pid as i32), libc::SIGKILL) };
    w.child.wait().await.ok()
}

async fn health(State(st): State<Arc<AppState>>) -> Json<Value> {
    let busy = st.config.max_workers - st.slots.available_permits();
    let workers: Vec<Value> =
        st.workers.lock().unwrap().iter().map(|(pid, info)| json!({ "pid": pid, "last": info })).collect();
    Json(json!({
        "ok": true,
        "pid": std::process::id(),
        "version": env!("CARGO_PKG_VERSION"),
        "busy": busy,
        "max_workers": st.config.max_workers,
        "workers": workers,
    }))
}

async fn metrics(State(st): State<Arc<AppState>>) -> Response {
    let busy = st.config.max_workers - st.slots.available_permits();
    let s = &st.stats;
    let c = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let mut body = format!(
        "# TYPE mmp_workers_busy gauge\nmmp_workers_busy {busy}\n\
# TYPE mmp_workers_max gauge\nmmp_workers_max {}\n\
# TYPE mmp_requests_total counter\nmmp_requests_total {}\n\
# TYPE mmp_responses_total counter\n\
mmp_responses_total{{status=\"200\"}} {}\n\
mmp_responses_total{{status=\"400\"}} {}\n\
mmp_responses_total{{status=\"500\"}} {}\n\
mmp_responses_total{{status=\"503\"}} {}\n\
mmp_responses_total{{status=\"504\"}} {}\n\
# TYPE mmp_workers_started_total counter\nmmp_workers_started_total {}\n\
# TYPE mmp_workers_recycled_total counter\nmmp_workers_recycled_total {}\n\
# TYPE mmp_workers_lost_total counter\nmmp_workers_lost_total {}\n\
# TYPE mmp_worker_rss_bytes gauge\n",
        st.config.max_workers,
        c(&s.requests),
        c(&s.ok),
        c(&s.bad_requests),
        c(&s.failed),
        c(&s.busy),
        c(&s.timeouts),
        c(&s.workers_started),
        c(&s.workers_recycled),
        c(&s.workers_lost),
    );
    for (pid, info) in st.workers.lock().unwrap().iter() {
        if let Some(kb) = info["rss_kb"].as_u64() {
            body.push_str(&format!("mmp_worker_rss_bytes{{pid=\"{pid}\"}} {}\n", kb * 1024));
        }
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response()
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn bad_request(st: &AppState, e: String) -> Response {
    st.stats.bad_requests.fetch_add(1, Ordering::Relaxed);
    reply(StatusCode::BAD_REQUEST, json!({ "ok": false, "status": "bad_request", "retryable": false, "error": e }))
}

async fn process(State(st): State<Arc<AppState>>, body: Bytes) -> Response {
    st.stats.requests.fetch_add(1, Ordering::Relaxed);
    let request = serde_json::from_slice::<Request>(&body)
        .map_err(|e| format!("bad request: {e}"))
        .and_then(|r| r.validate(&st.config));
    match request {
        Ok(r) => {
            let timeout = r.timeout(&st.config);
            dispatch(st, Work::Ops(r), timeout, true).await
        }
        Err(e) => bad_request(&st, e),
    }
}

async fn media_check(State(st): State<Arc<AppState>>, body: Bytes) -> Response {
    st.stats.requests.fetch_add(1, Ordering::Relaxed);
    let parsed = serde_json::from_slice::<crate::media::CheckRequest>(&body)
        .map_err(|e| format!("bad request: {e}"))
        .and_then(|r| r.validate().map(|()| (r.time_limit_seconds, Work::Check(r))));
    media(st, parsed, false).await
}

async fn media_process(State(st): State<Arc<AppState>>, body: Bytes) -> Response {
    st.stats.requests.fetch_add(1, Ordering::Relaxed);
    let parsed = serde_json::from_slice::<crate::media::ProcessRequest>(&body)
        .map_err(|e| format!("bad request: {e}"))
        .and_then(|r| r.validate().map(|()| (r.time_limit_seconds, Work::Process(r))));
    media(st, parsed, true).await
}

async fn media(st: Arc<AppState>, parsed: Result<(u64, Work), String>, heavy: bool) -> Response {
    let checked = parsed.and_then(|(secs, mut work)| {
        if secs == 0 || secs > st.config.max_timeout_secs {
            return Err(format!("time_limit_seconds: 1 to {} (MMP_MAX_TIMEOUT_SECS)", st.config.max_timeout_secs));
        }
        check_media_paths(&mut work, &st.config)?;
        Ok((secs, work))
    });
    match checked {
        Ok((secs, work)) => dispatch(st, work, std::time::Duration::from_secs(secs), heavy).await,
        Err(e) => bad_request(&st, e),
    }
}

fn busy(st: &AppState) -> Response {
    st.stats.busy.fetch_add(1, Ordering::Relaxed);
    let mut r = reply(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({ "ok": false, "status": "retry", "retryable": true, "error": "all workers are busy" }),
    );
    r.headers_mut().insert(header::RETRY_AFTER, "1".parse().unwrap());
    r
}

async fn dispatch(st: Arc<AppState>, work: Work, timeout: std::time::Duration, heavy: bool) -> Response {
    // No queue here: when every worker is busy, the caller retries (or another replica takes it).
    let heavy_permit = if heavy {
        match st.heavy.clone().try_acquire_owned() {
            Ok(p) => Some(p),
            Err(_) => return busy(&st),
        }
    } else {
        None
    };
    let Ok(permit) = st.slots.clone().try_acquire_owned() else {
        return busy(&st);
    };
    // The job runs in its own task: when the caller goes away (its HTTP timeout), axum drops this handler, but the
    // job still ends normally, renames its outputs and gives its worker back. Nothing half-written stays behind.
    let job = tokio::spawn(async move {
        let response = run_on_worker(&st, work, timeout).await;
        drop(permit);
        drop(heavy_permit);
        response
    });
    job.await.unwrap_or_else(|e| {
        reply(StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "status": "retry", "retryable": true, "reason": "WORKER_DIED", "error": format!("job task: {e}") }))
    })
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

fn take_tail(w: &Worker) -> Vec<String> {
    w.stderr_tail.lock().unwrap().drain(..).map(|l| format!("stderr: {l}")).collect()
}

async fn run_on_worker(st: &AppState, request: Work, timeout: std::time::Duration) -> Response {
    let popped = st.idle.lock().unwrap().pop();
    let mut w = match popped {
        Some(w) => w,
        None => match spawn_worker(st) {
            Ok(w) => w,
            Err(e) => {
                st.stats.failed.fetch_add(1, Ordering::Relaxed);
                return reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "ok": false, "status": "retry", "retryable": true, "reason": "WORKER_DIED", "error": format!("cannot start a worker: {e}") }),
                );
            }
        },
    };
    w.stderr_tail.lock().unwrap().clear();
    let mut line = serde_json::to_vec(&Envelope { timeout_secs: timeout.as_secs(), work: request.clone() }).unwrap();
    line.push(b'\n');
    let started = Instant::now();

    let exchange = async {
        w.stdin.write_all(&line).await?;
        w.stdin.flush().await?;
        let mut answer = String::new();
        let n = w.stdout.read_line(&mut answer).await?;
        Ok::<_, std::io::Error>((n, answer))
    };
    let outcome = tokio::time::timeout(timeout, exchange).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let pid = w.pid;

    let answer = match outcome {
        Err(_) => {
            // The whole process group: FFmpeg, libvips and ImageMagick threads all go.
            kill(&mut w).await;
            lost(st, &w, &request);
            st.stats.timeouts.fetch_add(1, Ordering::Relaxed);
            return reply(
                StatusCode::GATEWAY_TIMEOUT,
                json!({ "ok": false, "pid": pid, "elapsed_ms": elapsed_ms, "status": "retry", "retryable": true,
                        "code": "OPTIMIZATION_TRANSIENT_FAILURE", "reason": "TIMEOUT",
                        "error": format!("timeout after {} s; the worker was killed", timeout.as_secs()) }),
            );
        }
        Ok(Ok((n, answer))) if n > 0 => serde_json::from_str::<Value>(&answer).ok(),
        Ok(_) => None,
    };

    let Some(mut body) = answer else {
        // No answer: the worker died (crash, out of memory, CPU limit), or it wrote something that is not JSON.
        let status = match tokio::time::timeout(std::time::Duration::from_secs(2), w.child.wait()).await {
            Ok(Ok(s)) => Some(s),
            _ => kill(&mut w).await,
        };
        lost(st, &w, &request);
        st.stats.failed.fetch_add(1, Ordering::Relaxed);
        let error = match status.map(|s| (s.signal(), s.code())) {
            Some((Some(sig), _)) => format!("the worker was killed by signal {sig} {}", signal_name(sig)),
            Some((None, Some(code))) => format!("the worker ended with code {code}"),
            _ => "the worker gave no answer".to_string(),
        };
        return reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "pid": pid, "elapsed_ms": elapsed_ms, "status": "retry", "retryable": true,
                    "code": "OPTIMIZATION_TRANSIENT_FAILURE", "reason": "WORKER_DIED", "error": error,
                    "log": take_tail(&w) }),
        );
    };

    if let Some(log) = body.get_mut("log").and_then(Value::as_array_mut) {
        log.extend(take_tail(&w).into_iter().map(Value::String));
    }
    let info = body["worker"].clone();
    let jobs = info["jobs"].as_u64().unwrap_or(0);
    let rss_mb = info["rss_kb"].as_u64().unwrap_or(0) / 1024;
    let c = &st.config;
    let recycle = (c.worker_max_jobs > 0 && jobs >= c.worker_max_jobs)
        || (c.worker_max_rss_mb > 0 && rss_mb >= c.worker_max_rss_mb)
        || body["retire"] == json!(true);
    if recycle {
        st.workers.lock().unwrap().remove(&pid);
        st.stats.workers_recycled.fetch_add(1, Ordering::Relaxed);
        retire(w);
    } else {
        st.workers.lock().unwrap().insert(pid, info);
        st.idle.lock().unwrap().push(w);
    }
    st.stats.ok.fetch_add(1, Ordering::Relaxed);
    reply(StatusCode::OK, body)
}

/// A worker that is gone: forget it and remove the half-written outputs of its job (their names have its pid).
fn lost(st: &AppState, w: &Worker, work: &Work) {
    st.workers.lock().unwrap().remove(&w.pid);
    st.stats.workers_lost.fetch_add(1, Ordering::Relaxed);
    match work {
        Work::Ops(request) => {
            for output in request.outputs() {
                let _ = std::fs::remove_file(temp_output(output, w.pid));
            }
        }
        Work::Check(r) => crate::media::remove_temp_files(std::path::Path::new(&r.output_dir), w.pid),
        Work::Process(r) => crate::media::remove_temp_files(std::path::Path::new(&r.output_dir), w.pid),
    }
}
