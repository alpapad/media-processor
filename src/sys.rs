//! The few libc calls that the server needs, declared by hand (no libc crate). Linux x86_64 and aarch64 values.

use std::os::raw::{c_int, c_short, c_ulong};

pub type Pid = c_int;

pub const WNOHANG: c_int = 1;
pub const SIGKILL: c_int = 9;
pub const POLLIN: c_short = 0x1;
pub const RLIMIT_CPU: c_int = 0;
pub const RLIMIT_AS: c_int = 9;

#[repr(C)]
pub struct PollFd {
    pub fd: c_int,
    pub events: c_short,
    pub revents: c_short,
}

#[repr(C)]
struct RLimit {
    cur: u64,
    max: u64,
}

extern "C" {
    fn fork() -> Pid;
    fn waitpid(pid: Pid, status: *mut c_int, options: c_int) -> Pid;
    fn kill(pid: Pid, signal: c_int) -> c_int;
    fn poll(fds: *mut PollFd, count: c_ulong, timeout_ms: c_int) -> c_int;
    fn setrlimit(resource: c_int, limit: *const RLimit) -> c_int;
    fn setpgid(pid: Pid, pgid: Pid) -> c_int;
    fn getpid() -> Pid;
    fn _exit(status: c_int) -> !;
}

pub enum Fork {
    Parent(Pid),
    Child,
}

/// Safe to call only while the process has one thread (the server loop; see main.rs).
pub fn fork_process() -> std::io::Result<Fork> {
    match unsafe { fork() } {
        -1 => Err(std::io::Error::last_os_error()),
        0 => Ok(Fork::Child),
        pid => Ok(Fork::Parent(pid)),
    }
}

/// How a child ended.
pub enum ChildEnd {
    Exited(i32),
    Signaled(i32),
}

/// A child that ended, without waiting. None when no child has ended.
pub fn reap_one() -> Option<(Pid, ChildEnd)> {
    let mut status: c_int = 0;
    let pid = unsafe { waitpid(-1, &mut status, WNOHANG) };
    if pid <= 0 {
        return None;
    }
    let signal = status & 0x7f;
    let end = if signal == 0 { ChildEnd::Exited((status >> 8) & 0xff) } else { ChildEnd::Signaled(signal) };
    Some((pid, end))
}

/// Kills the child and its process group.
pub fn kill_hard(pid: Pid) {
    unsafe {
        kill(-pid, SIGKILL);
        kill(pid, SIGKILL);
    }
}

/// Waits until the socket can be read, at most `timeout_ms`.
pub fn wait_readable(fd: c_int, timeout_ms: i32) {
    let mut fds = [PollFd { fd, events: POLLIN, revents: 0 }];
    unsafe {
        poll(fds.as_mut_ptr(), 1, timeout_ms);
    }
}

pub fn set_limit(resource: c_int, value: u64) -> bool {
    let limit = RLimit { cur: value, max: value };
    unsafe { setrlimit(resource, &limit) == 0 }
}

/// Own process group, so the parent can kill the child and all that it starts.
pub fn own_process_group() {
    unsafe {
        setpgid(0, 0);
    }
}

pub fn pid() -> Pid {
    unsafe { getpid() }
}

/// Ends the child at once: no destructors, no atexit handlers of the libraries, no flush of buffers shared with
/// the parent.
pub fn exit_now(code: i32) -> ! {
    unsafe { _exit(code) }
}
