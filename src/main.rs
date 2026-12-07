//! media-processor (PoC): an HTTP server for media work. ffmpeg (libav*), libvips and ImageMagick are
//! linked into this binary, and each request runs in its own forked process.
//!
//! The server process has ONE thread and never starts a media library: after fork() the child has only the
//! forking thread, so no lock of another thread can be held in the child. The child starts the libraries (and
//! their threads) itself, handles the request and ends.
//!
//! The server:
//! - accepts a connection and forks a child for it, at most MMP_MAX_WORKERS at the same time;
//! - kills a child (and its process group) after MMP_TIMEOUT_SECS and answers 504;
//! - answers 500 when a child dies of a signal (a crash, or the kernel because of the memory limit).

mod config;
mod http;
mod json;
mod magick;
mod probe;
mod sys;
mod vips;
mod worker;

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use config::Config;
use json::Json;

struct Child {
    /// The server keeps its copy of the connection, to answer when the child cannot.
    stream: TcpStream,
    started: Instant,
    timed_out: bool,
}

fn log(message: &str) {
    eprintln!("{{\"pid\":{},\"msg\":{}}}", sys::pid(), Json::from(message).to_string_compact());
}

fn main() {
    let config = Config::from_env();
    let listener = TcpListener::bind(&config.listen).unwrap_or_else(|e| panic!("bind {}: {e}", config.listen));
    listener.set_nonblocking(true).expect("non-blocking listener");
    log(&format!(
        "listening on {} (max workers {}, timeout {} s, worker memory {} MB, root {:?})",
        config.listen,
        config.max_workers,
        config.timeout_secs,
        config.worker_memory_bytes / (1024 * 1024),
        config.root
    ));

    let mut children: HashMap<sys::Pid, Child> = HashMap::new();
    let timeout = Duration::from_secs(config.timeout_secs);
    loop {
        reap(&mut children);
        for (pid, child) in children.iter_mut() {
            if !child.timed_out && child.started.elapsed() > timeout {
                child.timed_out = true;
                sys::kill_hard(*pid);
            }
        }

        if children.len() >= config.max_workers {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        match listener.accept() {
            Ok((stream, _peer)) => {
                let _ = stream.set_nonblocking(false);
                match sys::fork_process() {
                    Ok(sys::Fork::Child) => {
                        // The child does not accept connections.
                        drop(listener);
                        worker::serve(stream, &config);
                    }
                    Ok(sys::Fork::Parent(pid)) => {
                        children.insert(pid, Child { stream, started: Instant::now(), timed_out: false });
                    }
                    Err(e) => {
                        let mut stream = stream;
                        http::write_json(&mut stream, 503, &Json::obj().with("ok", false)
                            .with("error", format!("fork failed: {e}")));
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                // Wake up for a new connection, or every 100 ms to reap children and check timeouts.
                sys::wait_readable(listener.as_raw_fd(), 100);
            }
            Err(e) => {
                log(&format!("accept failed: {e}"));
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Collects the children that ended. A child that did not end normally gets an error response from here.
fn reap(children: &mut HashMap<sys::Pid, Child>) {
    while let Some((pid, end)) = sys::reap_one() {
        let Some(mut child) = children.remove(&pid) else { continue };
        let ms = child.started.elapsed().as_millis();
        match end {
            sys::ChildEnd::Exited(0) => {}
            sys::ChildEnd::Exited(code) => {
                log(&format!("worker {pid} exited with code {code} after {ms} ms"));
                answer(&mut child.stream, 500, &format!("worker exited with code {code}"), pid);
            }
            sys::ChildEnd::Signaled(signal) if child.timed_out => {
                log(&format!("worker {pid} killed after the timeout ({ms} ms, signal {signal})"));
                answer(&mut child.stream, 504, "timeout: the worker was killed", pid);
            }
            sys::ChildEnd::Signaled(signal) => {
                log(&format!("worker {pid} died of signal {signal} after {ms} ms"));
                answer(&mut child.stream, 500, &format!("worker died of signal {signal}"), pid);
            }
        }
        // Dropping child.stream closes the server's copy of the connection.
    }
}

fn answer(stream: &mut TcpStream, status: u16, message: &str, pid: sys::Pid) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    http::write_json(stream, status, &Json::obj().with("ok", false).with("error", message).with("worker_pid", pid));
}
